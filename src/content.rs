use crate::{
    config::{Chunking, Compression},
    fsutil,
    model::{CHUNK_LIMIT, Chunk, DESCRIPTOR_LIMIT, Descriptor, FILE_LIMIT, FilePin, Hash},
    project_fs::{ProjectDir, StagedFile},
    storage::{Interrupted, Kind, Lease, Object, Store},
    transfers::{self, FileDownload, PushProgress, ReadProgress, Transfers, Upload},
};
use anyhow::{Context, Result, bail, ensure};
use fastcdc::v2020::StreamCDC;
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    fs::{self, File},
    io::{self, Read, Seek, Write},
    path::{Path, PathBuf},
};

pub struct Cache {
    pub objects: PathBuf,
}

impl Cache {
    pub fn path(&self, object: Object) -> PathBuf {
        self.objects
            .join(object.segments().iter().collect::<PathBuf>())
    }

    pub fn get(&self, object: Object) -> Result<Option<Vec<u8>>> {
        let path = self.path(object);
        if fsutil::check_path(&path)?.is_none() {
            return Ok(None);
        }
        let limit = match object.kind {
            Kind::File => DESCRIPTOR_LIMIT,
            Kind::Chunk => CHUNK_LIMIT + 1,
            Kind::Whole => bail!("whole files must be streamed"),
        };
        Ok(Some(fsutil::read(&path, limit)?))
    }

    pub fn size(&self, object: Object) -> Result<Option<u64>> {
        let path = self.path(object);
        let Some(meta) = fsutil::check_path(&path)? else {
            return Ok(None);
        };
        ensure!(
            meta.is_file(),
            "expected a cached file at {}",
            path.display()
        );
        Ok(Some(meta.len()))
    }

    fn save(&self, object: Object, bytes: &[u8]) -> Result<()> {
        Self::install(&self.path(object), bytes)
    }

    fn install(path: &Path, bytes: &[u8]) -> Result<()> {
        if fsutil::check_path(path)?.is_some() {
            return Ok(());
        }
        fs::create_dir_all(path.parent().context("missing cache directory")?)?;
        match fsutil::atomic_write(path, bytes, false) {
            Ok(()) => Ok(()),
            Err(err)
                if err
                    .chain()
                    .filter_map(|e| e.downcast_ref::<std::io::Error>())
                    .any(|e| e.kind() == std::io::ErrorKind::AlreadyExists) =>
            {
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    fn pending_path(&self, pin: FilePin) -> PathBuf {
        let name = match pin {
            FilePin::Chunked(hash) => hash.to_string(),
            FilePin::Whole { hash, .. } => format!("whole-{hash}"),
        };
        self.objects.join("pending").join(name)
    }

    pub fn is_pending(&self, pin: FilePin) -> Result<bool> {
        Ok(fsutil::check_path(&self.pending_path(pin))?.is_some())
    }

    pub fn protect(&self, pin: FilePin) -> Result<()> {
        Self::install(&self.pending_path(pin), b"")
    }

    pub fn acknowledge_push(&self, pin: FilePin) -> Result<()> {
        match fs::remove_file(self.pending_path(pin)) {
            Ok(()) => fsutil::sync_dir(&self.objects.join("pending")),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.into()),
        }
    }

    pub fn pending_objects(&self) -> Result<BTreeSet<Object>> {
        let pending = self.objects.join("pending");
        let mut objects = BTreeSet::new();
        if fsutil::check_path(&pending)?.is_some() {
            for entry in fs::read_dir(pending)? {
                let entry = entry?;
                let name = entry.file_name();
                let name = name.to_str().context("invalid pending publication name")?;
                // Atomic installation can leave a temporary file if a process is killed.
                if name.starts_with(".tmp") {
                    continue;
                }
                if let Some(hex) = name.strip_prefix("whole-") {
                    let key = object(Kind::Whole, Hash::parse(hex)?);
                    ensure!(
                        self.size(key)?.is_some(),
                        "missing pending whole file {}",
                        key.hash
                    );
                    objects.insert(key);
                    continue;
                }
                let hash = Hash::parse(name)?;
                let key = object(Kind::File, hash);
                let descriptor = Descriptor::parse(&self.require(key)?)?;
                objects.insert(key);
                objects.extend(
                    descriptor
                        .chunks
                        .iter()
                        .map(|chunk| object(Kind::Chunk, chunk.sha256)),
                );
            }
        }
        Ok(objects)
    }

    pub fn remove(&self, key: Object) -> Result<()> {
        let path = self.path(key);
        fs::remove_file(&path).with_context(|| format!("prune {}", path.display()))
    }

    fn require(&self, key: Object) -> Result<Vec<u8>> {
        self.get(key)?
            .with_context(|| format!("{} object {} is not cached", key.kind.directory(), key.hash))
    }

    fn open_whole(&self, hash: Hash) -> Result<Option<File>> {
        let path = self.path(object(Kind::Whole, hash));
        fsutil::check_path(&path)?
            .map(|_| fsutil::open(&path))
            .transpose()
    }

    fn save_whole(&self, hash: Hash, write: impl FnOnce(&mut File) -> Result<()>) -> Result<File> {
        let path = self.path(object(Kind::Whole, hash));
        let parent = path.parent().context("missing cache directory")?;
        fsutil::check_path(parent)?;
        fs::create_dir_all(parent)?;
        let root = ProjectDir::open(parent)?;
        let dir = root.directory("", false)?.context("open cache directory")?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .context("invalid object name")?;
        let mut temp = StagedFile::new(&dir)?;
        write(&mut temp.file)?;
        #[cfg(windows)]
        let _ = crate::worktrees::protect_whole(&temp);
        match temp.persist(name, false) {
            Ok(()) => {}
            Err(err)
                if err
                    .downcast_ref::<io::Error>()
                    .is_some_and(|err| err.kind() == io::ErrorKind::AlreadyExists) => {}
            Err(err) => return Err(err),
        }
        crate::project_fs::open_at(&dir, name)
    }
}

fn object(kind: Kind, hash: Hash) -> Object {
    Object { kind, hash }
}

pub fn verify_whole_stream(
    mut reader: impl Read,
    mut output: impl Write,
    hash: Hash,
    size: u64,
    tick: &dyn Fn() -> Result<()>,
) -> Result<()> {
    let mut hasher = Sha256::new();
    let mut read = 0u64;
    let mut buffer = [0; 64 * 1024];
    loop {
        tick()?;
        let n = match reader.read(&mut buffer) {
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) if err.get_ref().is_some_and(|inner| inner.is::<Interrupted>()) => {
                let interrupted = err
                    .into_inner()
                    .expect("interrupted stream cause")
                    .downcast::<Interrupted>()
                    .expect("checked interruption");
                return Err((*interrupted).into());
            }
            Err(err) => return Err(err.into()),
        };
        if n == 0 {
            break;
        }
        read += n as u64;
        ensure!(read <= size, "whole file {hash} exceeds its locked size");
        hasher.update(&buffer[..n]);
        output.write_all(&buffer[..n])?;
    }
    ensure!(
        read == size && Hash::finish(hasher) == hash,
        "SHA-256 or size mismatch for whole file {hash}"
    );
    Ok(())
}

pub fn verify_remote_whole(
    store: &dyn Store,
    hash: Hash,
    size: u64,
    tick: &dyn Fn() -> Result<()>,
) -> Result<()> {
    read_remote_whole(store, hash, size, tick, None, |source| {
        verify_whole_stream(source, io::sink(), hash, size, tick)
    })?
    .with_context(|| format!("missing remote whole file {hash}"))
}

fn read_remote_whole<T>(
    store: &dyn Store,
    hash: Hash,
    size: u64,
    tick: &dyn Fn() -> Result<()>,
    progress: Option<&dyn ReadProgress>,
    mut read: impl FnMut(&mut dyn Read) -> Result<T>,
) -> Result<Option<T>> {
    let mut delays = [1, 2].into_iter();
    loop {
        tick()?;
        let Some(mut source) = store.open_whole(hash)? else {
            return Ok(None);
        };
        let result = if let Some(progress) = progress {
            progress.start_body(Some(size));
            read(&mut transfers::track_read(source, progress))
        } else {
            read(&mut *source)
        };
        let Err(error) = result else {
            return result.map(Some);
        };
        let Some(delay) = delays.next().filter(|_| error.is::<Interrupted>()) else {
            return Err(error);
        };
        // A stale lease needs a fresh mark phase before any further reads.
        tick()?;
        if let Some(progress) = progress {
            progress.retrying();
        }
        tracing::warn!(
            %hash,
            %error,
            retry_in_seconds = delay,
            "retrying interrupted whole-file read"
        );
        std::thread::sleep(std::time::Duration::from_secs(delay));
    }
}

fn encode_chunk(raw: &[u8], compression: Compression) -> Result<Vec<u8>> {
    if matches!(compression, Compression::Zstd) {
        let frame = zstd::bulk::compress(raw, 3)?;
        if frame.len() < raw.len() {
            let mut encoded = Vec::with_capacity(frame.len() + 1);
            encoded.push(1);
            encoded.extend_from_slice(&frame);
            return Ok(encoded);
        }
    }
    let mut encoded = Vec::with_capacity(raw.len() + 1);
    encoded.push(0);
    encoded.extend_from_slice(raw);
    Ok(encoded)
}

fn decode_chunk(encoded: &[u8], chunk: &Chunk) -> Result<Vec<u8>> {
    let (&codec, payload) = encoded
        .split_first()
        .context("missing chunk encoding byte")?;
    let decoded = match codec {
        0 => {
            ensure!(
                payload.len() == chunk.size,
                "raw chunk has the wrong length"
            );
            payload.to_vec()
        }
        1 => {
            let mut decoder = zstd::stream::read::Decoder::new(payload)?;
            decoder.window_log_max(24)?;
            fsutil::read_limited(decoder, chunk.size)?
        }
        _ => bail!("unsupported chunk encoding {codec}"),
    };
    ensure!(
        decoded.len() == chunk.size && Hash::bytes(&decoded) == chunk.sha256,
        "SHA-256 or size mismatch for chunk {}",
        chunk.sha256
    );
    Ok(decoded)
}

fn verify_file(
    hash: Hash,
    descriptor: &Descriptor,
    mut load: impl FnMut(&Chunk) -> Result<Vec<u8>>,
    mut out: impl Write,
) -> Result<()> {
    let mut hasher = Sha256::new();
    for chunk in &descriptor.chunks {
        let data = load(chunk)?;
        hasher.update(&data);
        out.write_all(&data)?;
    }
    ensure!(
        Hash::finish(hasher) == hash,
        "whole-file SHA-256 mismatch for {hash}"
    );
    Ok(())
}

#[derive(Clone, Copy)]
pub enum ExistingChecks<'a> {
    Download,
    StorageHash(Option<&'a dyn Lease>),
    Presence,
}

fn read_remote_chunk(
    store: &dyn Store,
    chunk: &Chunk,
    cache: Option<&Cache>,
    progress: Option<&Upload<'_>>,
    checks: ExistingChecks<'_>,
) -> Result<Option<Vec<u8>>> {
    let key = object(Kind::Chunk, chunk.sha256);
    // The object key hashes decoded bytes. A server checksum hashes the entire encoded blob,
    // so compare with a known encoding and decode it as usual to check the raw chunk hash.
    if let ExistingChecks::StorageHash(guard) = checks
        && let Some(cache) = cache
        && let Some(bytes) = cache.get(key)?
        && store.sha256(key, guard)? == Some(Hash::bytes(&bytes))
    {
        return Ok(Some(bytes));
    }
    match progress {
        Some(progress) => {
            store.download_chunk(chunk.sha256, &progress.read_chunk(chunk.size as u64))
        }
        None => store.get(key),
    }
}

pub fn verify_remote(
    store: &dyn Store,
    hash: Hash,
    existing: Option<&[u8]>,
    cache: Option<&Cache>,
    tick: &dyn Fn() -> Result<()>,
    progress: Option<&Upload<'_>>,
    checks: ExistingChecks<'_>,
) -> Result<Descriptor> {
    tick()?;
    let key = object(Kind::File, hash);
    let owned;
    let encoded = if let Some(raw) = existing {
        raw
    } else {
        owned = store
            .get(key)?
            .with_context(|| format!("missing remote descriptor {hash}"))?;
        &owned
    };
    let descriptor =
        Descriptor::parse(encoded).with_context(|| format!("read remote descriptor {hash}"))?;
    verify_file(
        hash,
        &descriptor,
        |chunk| {
            tick()?;
            let key = object(Kind::Chunk, chunk.sha256);
            let bytes = read_remote_chunk(store, chunk, cache, progress, checks)?
                .with_context(|| format!("missing remote chunk {}", chunk.sha256))?;
            if let Some(progress) = progress {
                progress.phase("Verifying");
            }
            let data = decode_chunk(&bytes, chunk)?;
            if let Some(cache) = cache {
                cache.save(key, &bytes)?;
            }
            if let Some(progress) = progress {
                progress.complete_chunk(chunk.size as u64);
            }
            Ok(data)
        },
        std::io::sink(),
    )?;
    if let Some(cache) = cache {
        cache.save(key, encoded)?;
    }
    Ok(descriptor)
}

pub struct Content<'a, 'store> {
    pub cache: &'a Cache,
    pub remote: &'a dyn Fn() -> Result<&'store dyn Store>,
}

pub struct PreparedFile {
    hash: Hash,
    descriptor: Descriptor,
    new_descriptor: Option<Vec<u8>>,
}

struct ChunkDownload<'a> {
    chunk: &'a Chunk,
    path: &'a str,
}

impl Content<'_, '_> {
    pub fn prepare_whole(
        &self,
        hash: Hash,
        size: u64,
        download: Option<&dyn ReadProgress>,
    ) -> Result<File> {
        let tick = || Ok(());
        let verify = |file: &File| verify_whole_stream(file, io::sink(), hash, size, &tick);
        let file = if let Some(file) = self.cache.open_whole(hash)? {
            verify(&file)?;
            file
        } else {
            read_remote_whole((self.remote)()?, hash, size, &tick, download, |source| {
                self.cache.save_whole(hash, |file| {
                    verify_whole_stream(source, file, hash, size, &tick)
                })
            })?
            .with_context(|| format!("missing remote whole file {hash}"))?
        };
        Ok(file)
    }

    pub fn materialize(&self, hash: Hash, writer: impl Write) -> Result<()> {
        self.write_prepared(self.prepare(hash)?, writer)
    }

    pub fn prepare(&self, hash: Hash) -> Result<PreparedFile> {
        let key = object(Kind::File, hash);
        let (encoded, fetched) = self
            .get(key)
            .with_context(|| format!("obtain descriptor {hash}"))?;
        let descriptor = Descriptor::parse(&encoded)?;
        Ok(PreparedFile {
            hash,
            descriptor,
            new_descriptor: fetched.then_some(encoded),
        })
    }

    pub fn download_chunks<'a>(
        &self,
        files: impl Iterator<Item = (&'a str, &'a PreparedFile)>,
        jobs: u8,
        quiet: bool,
    ) -> Result<()> {
        let cache = self.cache;
        let mut chunks = BTreeMap::new();
        for (path, file) in files {
            for chunk in &file.descriptor.chunks {
                match chunks.entry(chunk.sha256) {
                    Entry::Occupied(entry) => {
                        let existing: &ChunkDownload<'_> = entry.get();
                        ensure!(
                            existing.chunk.size == chunk.size,
                            "conflicting raw sizes for chunk {}",
                            chunk.sha256
                        );
                    }
                    Entry::Vacant(entry) => {
                        if cache.size(object(Kind::Chunk, chunk.sha256))?.is_none() {
                            entry.insert(ChunkDownload { chunk, path });
                        }
                    }
                }
            }
        }
        if chunks.is_empty() {
            return Ok(());
        }
        let store = (self.remote)()?;
        let total = chunks.values().try_fold(0u64, |total, job| {
            total
                .checked_add(job.chunk.size as u64)
                .context("download size overflow")
        })?;
        let transfers = Transfers::new(total, quiet);
        let mut chunks: Vec<_> = chunks.into_values().collect();
        chunks.sort_unstable_by_key(|job| job.path);
        let files: BTreeMap<_, _> = chunks
            .chunk_by(|a, b| a.path == b.path)
            .map(|group| {
                let path = group[0].path;
                let size = group.iter().map(|job| job.chunk.size as u64).sum();
                (path, FileDownload::new(path, size, group.len()))
            })
            .collect();
        transfers::parallel(
            jobs,
            chunks.into_iter(),
            |job, _| {
                let hash = job.chunk.sha256;
                let span = tracing::debug_span!("chunk_download", %hash, path = job.path);
                let _guard = span.enter();
                let transfer = transfers.start_chunk(&files[job.path], job.chunk.size as u64);
                let bytes = store
                    .download_chunk(hash, &transfer)?
                    .with_context(|| format!("missing remote chunk {hash}"))?;
                decode_chunk(&bytes, job.chunk)?;
                cache.save(object(Kind::Chunk, hash), &bytes)?;
                transfer.finish();
                Ok(())
            },
            Ok,
            || Ok(()),
        )?;
        transfers.summarize("chunks");
        Ok(())
    }

    pub fn write_prepared(&self, file: PreparedFile, writer: impl Write) -> Result<()> {
        verify_file(
            file.hash,
            &file.descriptor,
            |chunk| {
                let key = object(Kind::Chunk, chunk.sha256);
                let (bytes, fetched) = self
                    .get(key)
                    .with_context(|| format!("obtain chunk {}", chunk.sha256))?;
                let decoded = decode_chunk(&bytes, chunk)?;
                if fetched {
                    self.cache.save(key, &bytes)?;
                }
                Ok(decoded)
            },
            writer,
        )?;
        if let Some(encoded) = file.new_descriptor {
            self.cache.save(object(Kind::File, file.hash), &encoded)?;
        }
        Ok(())
    }

    fn get(&self, key: Object) -> Result<(Vec<u8>, bool)> {
        if let Some(bytes) = self.cache.get(key)? {
            return Ok((bytes, false));
        }
        let bytes = (self.remote)()?.get(key)?.with_context(|| {
            format!(
                "missing remote {} object {}",
                key.kind.directory(),
                key.hash
            )
        })?;
        Ok((bytes, true))
    }
}

pub fn snapshot(source: File, workdir: &Path) -> Result<(Hash, File)> {
    let before = source.metadata()?;
    let staged = snapshot_stream(&source, before.len(), workdir, &|| Ok(()))?;
    let after = source.metadata()?;
    ensure!(
        before.len() == after.len() && before.modified()? == after.modified()?,
        "file changed while being read"
    );
    Ok(staged)
}

pub fn snapshot_stream(
    source: impl Read,
    size: u64,
    workdir: &Path,
    tick: &dyn Fn() -> Result<()>,
) -> Result<(Hash, File)> {
    ensure!(size <= FILE_LIMIT, "file exceeds the v1 file size limit");
    let mut temp = tempfile::tempfile_in(workdir)?;
    let hash = Hash::reader(Snapshot {
        reader: source.take(size + 1),
        writer: &mut temp,
        tick,
    })?;
    temp.flush()?;
    ensure!(
        temp.metadata()?.len() == size,
        "file size changed while being read"
    );
    temp.rewind()?;
    Ok((hash, temp))
}

struct Snapshot<'a, R, W> {
    reader: R,
    writer: W,
    tick: &'a dyn Fn() -> Result<()>,
}

impl<R: Read, W: Write> Read for Snapshot<'_, R, W> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        (self.tick)().map_err(std::io::Error::other)?;
        let read = self.reader.read(buf)?;
        self.writer.write_all(&buf[..read])?;
        Ok(read)
    }
}

fn store_chunk(
    chunk: &Chunk,
    store: Option<&dyn Store>,
    cache: &Cache,
    lease: Option<&dyn Lease>,
    progress: &Upload<'_>,
    checks: ExistingChecks<'_>,
    encoded: impl FnOnce() -> Result<Vec<u8>>,
) -> Result<Vec<u8>> {
    let key = object(Kind::Chunk, chunk.sha256);
    if let (Some(store), ExistingChecks::Presence) = (store, checks) {
        let bytes = encoded()?;
        let decoded = decode_chunk(&bytes, chunk)?;
        if store.object_size(key)?.is_none() {
            store.publish(key, &bytes, lease, progress, chunk.size as u64)?;
        }
        progress.complete_chunk(chunk.size as u64);
        return Ok(decoded);
    }
    let existing = match store {
        Some(store) => read_remote_chunk(store, chunk, Some(cache), Some(progress), checks)?,
        None => cache.get(key)?,
    };
    let (bytes, decoded) = if let Some(bytes) = existing {
        progress.phase("Verifying");
        let decoded = decode_chunk(&bytes, chunk)?;
        (bytes, decoded)
    } else {
        progress.phase("Checking");
        let bytes = encoded()?;
        let decoded = decode_chunk(&bytes, chunk)?;
        if let Some(store) = store
            && !store.publish(key, &bytes, lease, progress, chunk.size as u64)?
        {
            let winner = store.get(key)?.context("published chunk disappeared")?;
            let decoded = decode_chunk(&winner, chunk)?;
            (winner, decoded)
        } else {
            (bytes, decoded)
        }
    };
    cache.save(key, &bytes)?;
    progress.complete_chunk(chunk.size as u64);
    Ok(decoded)
}

fn store_descriptor(
    hash: Hash,
    encoded: &[u8],
    store: Option<&dyn Store>,
    cache: &Cache,
    lease: Option<&dyn Lease>,
    progress: &Upload<'_>,
    tick: &dyn Fn() -> Result<()>,
) -> Result<()> {
    tick()?;
    let key = object(Kind::File, hash);
    progress.phase("Saving");
    if let Some(store) = store
        && !store.publish(key, encoded, lease, progress, 0)?
    {
        progress.phase("Verifying");
        verify_remote(
            store,
            hash,
            None,
            Some(cache),
            tick,
            None,
            ExistingChecks::Download,
        )?;
        return Ok(());
    }
    cache.save(key, encoded)
}

pub fn save_file(
    source: File,
    pin: FilePin,
    policy: (&Chunking, Compression),
    store: Option<&dyn Store>,
    cache: &Cache,
    lease: Option<&dyn Lease>,
    progress: &Upload<'_>,
) -> Result<()> {
    let tick = || {
        progress.check_active()?;
        lease.map_or(Ok(()), Lease::check)
    };
    tick()?;
    if let FilePin::Whole { hash, size } = pin {
        let file = if let Some(file) = cache.open_whole(hash)? {
            verify_whole_stream(&file, io::sink(), hash, size, &tick)?;
            file
        } else {
            cache.save_whole(hash, |file| {
                if reflink_copy::reflink_file(&source, file).is_ok() {
                    return verify_whole_stream(&*file, io::sink(), hash, size, &tick);
                }
                file.set_len(0)?;
                file.rewind()?;
                let mut source = source;
                source.rewind()?;
                verify_whole_stream(source, file, hash, size, &tick)
            })?
        };
        if let Some(store) = store {
            let download = progress.read_chunk(size);
            let verified =
                read_remote_whole(store, hash, size, &tick, Some(&download), |source| {
                    verify_whole_stream(source, io::sink(), hash, size, &tick)
                })?;
            if verified.is_none() {
                publish_whole(store, hash, size, &file, lease, progress, &tick)?;
            }
        }
        return Ok(());
    }
    let hash = pin.hash();
    let key = object(Kind::File, hash);
    if let Some(store) = store {
        if let Some(existing) = store.get(key)? {
            progress.phase("Verifying");
            verify_remote(
                store,
                hash,
                Some(&existing),
                Some(cache),
                &tick,
                Some(progress),
                ExistingChecks::Download,
            )?;
            return Ok(());
        }
    } else if let Some(existing) = cache.get(key)? {
        let descriptor = Descriptor::parse(&existing)?;
        progress.phase("Verifying");
        return verify_file(
            hash,
            &descriptor,
            |chunk| {
                let bytes = cache.require(object(Kind::Chunk, chunk.sha256))?;
                let decoded = decode_chunk(&bytes, chunk)?;
                progress.complete_chunk(chunk.size as u64);
                Ok(decoded)
            },
            std::io::sink(),
        );
    }
    let size = source.metadata()?.len();
    let (chunking, compression) = policy;
    let stream = StreamCDC::new(source, chunking.min.0, chunking.avg.0, chunking.max.0);
    let mut descriptor = Descriptor {
        version: 1,
        size,
        chunks: Vec::new(),
    };
    let mut hasher = Sha256::new();
    for piece in stream {
        tick()?;
        progress.phase(if store.is_some() {
            "Checking"
        } else {
            "Caching"
        });
        let piece = piece.context("read FastCDC chunk")?;
        hasher.update(&piece.data);
        let chunk = Chunk {
            sha256: Hash::bytes(&piece.data),
            size: piece.data.len(),
        };
        store_chunk(
            &chunk,
            store,
            cache,
            lease,
            progress,
            ExistingChecks::Download,
            || encode_chunk(&piece.data, compression),
        )?;
        descriptor.chunks.push(chunk);
    }
    ensure!(
        Hash::finish(hasher) == hash,
        "staged file changed while chunking"
    );
    store_descriptor(
        hash,
        &descriptor.encode()?,
        store,
        cache,
        lease,
        progress,
        &tick,
    )
}

pub fn verify_published_file(
    pin: FilePin,
    path: &str,
    store: &dyn Store,
    cache: &Cache,
    tick: &dyn Fn() -> Result<()>,
    push: &PushProgress,
    checks: ExistingChecks<'_>,
) -> Result<bool> {
    tick()?;
    if let FilePin::Whole { hash, size } = pin {
        let key = Object::for_pin(pin);
        if matches!(checks, ExistingChecks::Presence) {
            return Ok(store.object_size(key)?.is_some());
        }
        let progress = push.start_file(path, size);
        if let ExistingChecks::StorageHash(guard) = checks {
            progress.phase("Checking SHA-256");
            if let Some(actual) = store.sha256(key, guard)? {
                tick()?;
                ensure!(
                    actual == hash && store.object_size(key)? == Some(size),
                    "SHA-256 or size mismatch for whole file {hash}"
                );
                return Ok(true);
            }
        }
        let download = progress.read_chunk(size);
        let verified = read_remote_whole(store, hash, size, tick, Some(&download), |source| {
            verify_whole_stream(source, io::sink(), hash, size, tick)
        })?;
        return Ok(verified.is_some());
    }
    let hash = pin.hash();
    let key = object(Kind::File, hash);
    let Some(existing) = store.get(key)? else {
        return Ok(false);
    };
    let descriptor = Descriptor::parse(&existing)?;
    let progress = push.start_file(path, descriptor.size);
    if matches!(checks, ExistingChecks::Presence) {
        for chunk in &descriptor.chunks {
            tick()?;
            ensure!(
                store
                    .object_size(object(Kind::Chunk, chunk.sha256))?
                    .is_some(),
                "missing remote chunk {}",
                chunk.sha256
            );
        }
        return Ok(true);
    }
    progress.phase("Verifying");
    verify_remote(
        store,
        hash,
        Some(&existing),
        Some(cache),
        tick,
        Some(&progress),
        checks,
    )?;
    Ok(true)
}

pub fn push_file(
    (path, pin): (&str, FilePin),
    store: &dyn Store,
    cache: &Cache,
    lease: Option<&dyn Lease>,
    tick: &dyn Fn() -> Result<()>,
    push: &PushProgress,
    checks: ExistingChecks<'_>,
) -> Result<()> {
    tick()?;
    if let FilePin::Whole { hash, size } = pin {
        let file = cache.open_whole(hash)?.with_context(|| {
            format!("cannot push {path:?}; restore the locked bytes and run kiste add again")
        })?;
        verify_whole_stream(&file, io::sink(), hash, size, tick)?;
        let progress = push.start_file(path, size);
        return publish_whole(store, hash, size, &file, lease, &progress, tick);
    }
    let hash = pin.hash();
    let key = object(Kind::File, hash);
    let encoded = cache.require(key).with_context(|| {
        format!("cannot push {path:?}; restore the locked bytes and run kiste add again")
    })?;
    let descriptor = Descriptor::parse(&encoded)?;
    let progress = push.start_file(path, descriptor.size);
    verify_file(
        hash,
        &descriptor,
        |chunk| {
            tick()?;
            progress.phase("Checking");
            store_chunk(chunk, Some(store), cache, lease, &progress, checks, || {
                cache.require(object(Kind::Chunk, chunk.sha256))
            })
        },
        std::io::sink(),
    )?;
    store_descriptor(hash, &encoded, Some(store), cache, lease, &progress, tick)
}

fn publish_whole(
    store: &dyn Store,
    hash: Hash,
    size: u64,
    file: &File,
    lease: Option<&dyn Lease>,
    progress: &Upload<'_>,
    tick: &dyn Fn() -> Result<()>,
) -> Result<()> {
    tick()?;
    let publish = || store.publish_whole(hash, size, file, lease, progress);
    let published = if let Some(guard) = lease.filter(|guard| guard.condition().is_some()) {
        std::thread::scope(|scope| {
            let (finish, stop) = std::sync::mpsc::channel::<()>();
            let keeper = scope.spawn(move || {
                while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                    stop.recv_timeout(std::time::Duration::from_secs(5))
                {
                    guard.check()?;
                }
                Ok::<(), anyhow::Error>(())
            });
            let result = publish();
            drop(finish);
            keeper.join().expect("lease refresh thread panicked")?;
            result
        })?
    } else {
        publish()?
    };
    if !published {
        verify_remote_whole(store, hash, size, tick)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vector(size: usize) -> Vec<u8> {
        let mut word = 0x12345678u32;
        (0..size)
            .map(|_| {
                word ^= word << 13;
                word ^= word >> 17;
                word ^= word << 5;
                word as u8
            })
            .collect()
    }

    #[test]
    fn fastcdc_streaming_golden_vector() {
        let data = vector(4096);
        let chunks: Vec<_> = StreamCDC::new(data.as_slice(), 64, 256, 1024)
            .collect::<Result<_, _>>()
            .unwrap();
        let sizes: Vec<_> = chunks.iter().map(|chunk| chunk.length).collect();
        assert_eq!(
            sizes,
            [322, 228, 522, 382, 295, 388, 224, 229, 431, 72, 809, 194]
        );
        assert_eq!(
            Hash::bytes(&chunks[0].data).to_string(),
            "9806b59ddf519787540ae88b4d68654072a410aa5a2c2b8a24346a1690426329"
        );
        assert_eq!(
            Hash::bytes(&data).to_string(),
            "56289d0e35f8f92467314c240e03dda1e54d316eaea404f7c552c8ff99ff2f93"
        );
    }

    #[test]
    fn localized_insert_reuses_content_defined_chunks() {
        let original = vector(64 * 1024);
        let mut edited = original.clone();
        edited.splice(2000..2000, b"localized insertion".iter().copied());
        let hashes = |input: &[u8]| {
            StreamCDC::new(input, 64, 256, 1024)
                .map(|chunk| Hash::bytes(&chunk.unwrap().data))
                .collect::<std::collections::BTreeSet<_>>()
        };
        let before = hashes(&original);
        let after = hashes(&edited);
        assert!(before.intersection(&after).count() > before.len() * 9 / 10);
    }

    #[test]
    fn chunk_decoding_checks_the_codec_length_and_sha256() {
        for (data, codec) in [(vector(4096), 0), (vec![b'a'; 4096], 1)] {
            let chunk = Chunk {
                sha256: Hash::bytes(&data),
                size: data.len(),
            };
            let mut bytes = encode_chunk(&data, Compression::Zstd).unwrap();
            assert_eq!(bytes[0], codec);
            assert_eq!(decode_chunk(&bytes, &chunk).unwrap(), data);
            let wrong = Chunk {
                sha256: Hash::bytes(b"wrong"),
                size: data.len(),
            };
            assert!(decode_chunk(&bytes, &wrong).is_err());
            bytes[0] = 255;
            assert!(decode_chunk(&bytes, &chunk).is_err());
        }
    }
}
