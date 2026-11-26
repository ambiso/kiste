use crate::{
    config::{Chunking, Compression},
    fsutil,
    model::{CHUNK_LIMIT, Chunk, DESCRIPTOR_LIMIT, Descriptor, FILE_LIMIT, Hash},
    storage::{Kind, Lease, Object, Store},
    transfers::{self, Transfers, Upload},
};
use anyhow::{Context, Result, bail, ensure};
use fastcdc::v2020::StreamCDC;
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, btree_map::Entry},
    fs::{self, File},
    io::{Read, Seek, Write},
    path::{Path, PathBuf},
};

pub struct Cache {
    pub objects: PathBuf,
}

impl Cache {
    fn path(&self, object: Object) -> PathBuf {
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
        let path = self.path(object);
        if fsutil::check_path(&path)?.is_some() {
            return Ok(());
        }
        fs::create_dir_all(path.parent().context("missing cache directory")?)?;
        match fsutil::atomic_write(&path, bytes, false) {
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
}

fn object(kind: Kind, hash: Hash) -> Object {
    Object { kind, hash }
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

pub fn verify_remote(
    store: &dyn Store,
    hash: Hash,
    existing: Option<&[u8]>,
    cache: Option<&Cache>,
    tick: &dyn Fn() -> Result<()>,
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
            let bytes = store
                .get(key)?
                .with_context(|| format!("missing remote chunk {}", chunk.sha256))?;
            let data = decode_chunk(&bytes, chunk)?;
            if let Some(cache) = cache {
                cache.save(key, &bytes)?;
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
    index: usize,
    count: usize,
}

impl Content<'_, '_> {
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
            let count = file.descriptor.chunks.len();
            for (index, chunk) in file.descriptor.chunks.iter().enumerate() {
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
                            entry.insert(ChunkDownload {
                                chunk,
                                path,
                                index,
                                count,
                            });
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
        transfers::parallel(
            jobs,
            chunks.into_values(),
            |job, _| {
                let hash = job.chunk.sha256;
                let span = tracing::debug_span!("chunk_download", %hash, path = job.path);
                let _guard = span.enter();
                let name = if job.count == 1 {
                    job.path.to_owned()
                } else {
                    format!("{}/{} {}", job.index + 1, job.count, job.path)
                };
                let transfer = transfers.start(name, job.chunk.size as u64, None);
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

pub fn upload(
    source: File,
    hash: Hash,
    policy: (&Chunking, Compression),
    store: &dyn Store,
    cache: &Cache,
    lease: Option<&dyn Lease>,
    progress: &Upload<'_>,
) -> Result<()> {
    let tick = || {
        progress.check_active()?;
        lease.map_or(Ok(()), Lease::check)
    };
    tick()?;
    let key = object(Kind::File, hash);
    if let Some(existing) = store.get(key)? {
        progress.wait("Verifying existing file");
        verify_remote(store, hash, Some(&existing), Some(cache), &tick)?;
        return Ok(());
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
        progress.object(format_args!("chunk {}", descriptor.chunks.len() + 1));
        progress.wait("Checking store");
        let piece = piece.context("read FastCDC chunk")?;
        hasher.update(&piece.data);
        let chunk = Chunk {
            sha256: Hash::bytes(&piece.data),
            size: piece.data.len(),
        };
        let chunk_key = object(Kind::Chunk, chunk.sha256);
        let encoded = match store.get(chunk_key)? {
            Some(bytes) => {
                decode_chunk(&bytes, &chunk)?;
                bytes
            }
            None => {
                let bytes = encode_chunk(&piece.data, compression)?;
                if store.publish(chunk_key, &bytes, lease, progress)? {
                    bytes
                } else {
                    let winner = store
                        .get(chunk_key)?
                        .context("published chunk disappeared")?;
                    decode_chunk(&winner, &chunk)?;
                    winner
                }
            }
        };
        cache.save(chunk_key, &encoded)?;
        descriptor.chunks.push(chunk);
    }
    ensure!(
        Hash::finish(hasher) == hash,
        "staged file changed while chunking"
    );
    let encoded = descriptor.encode()?;
    tick()?;
    progress.object("descriptor");
    if store.publish(key, &encoded, lease, progress)? {
        cache.save(key, &encoded)?;
    } else {
        progress.wait("Verifying existing file");
        verify_remote(store, hash, None, Some(cache), &tick)?;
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
