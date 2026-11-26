use super::{Kind, Lease, Listed, OBJECTS_DIRECTORY, OBJECTS_NAMESPACE, Object, Store};
use crate::{
    fsutil,
    model::{CHUNK_LIMIT, DESCRIPTOR_LIMIT, Hash},
    transfers::Upload,
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::ErrorKind,
    path::{Path, PathBuf},
};

pub struct Local {
    root: PathBuf,
}

struct LocalLease {
    _file: File,
}

impl Lease for LocalLease {
    fn check(&self) -> Result<()> {
        Ok(())
    }
}

impl Local {
    pub fn new(root: &Path, project: &Path) -> Result<Self> {
        ensure!(
            fsutil::check_path(root)?.is_some_and(|meta| meta.is_dir()),
            "create the local storage directory first: {}",
            root.display()
        );
        let root = root.canonicalize()?;
        ensure!(
            !root.starts_with(project) && !project.starts_with(&root),
            "local storage and the project must be separate directories"
        );
        Ok(Self { root })
    }

    pub(crate) fn inventory_at(root: &Path, tick: &dyn Fn() -> Result<()>) -> Result<Vec<Listed>> {
        let mut entries = Vec::new();
        for kind in [Kind::File, Kind::Chunk] {
            let dir = root
                .join(OBJECTS_DIRECTORY)
                .join(OBJECTS_NAMESPACE)
                .join(kind.directory());
            if fsutil::check_path(&dir)?.is_none() {
                continue;
            }
            for shard in fs::read_dir(&dir)? {
                tick()?;
                let shard = shard?;
                let name = shard.file_name();
                let Some(prefix) = name.to_str() else {
                    continue;
                };
                if prefix.len() != 2
                    || !prefix
                        .bytes()
                        .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
                {
                    continue;
                }
                ensure!(
                    fsutil::metadata(&shard.path())?.is_some_and(|m| m.is_dir()),
                    "invalid object shard"
                );
                for entry in fs::read_dir(shard.path())? {
                    let entry = entry?;
                    let name = entry.file_name();
                    let Some(suffix) = name.to_str() else {
                        continue;
                    };
                    if suffix.len() != 62 {
                        continue;
                    }
                    let Ok(hash) = Hash::parse(&format!("{prefix}{suffix}")) else {
                        continue;
                    };
                    let m = fsutil::metadata(&entry.path())?
                        .context("object disappeared during listing")?;
                    ensure!(m.is_file(), "canonical object is not a file");
                    entries.push(Listed {
                        object: Object { kind, hash },
                        size: m.len(),
                        modified: m.modified()?,
                        etag: None,
                    });
                }
            }
        }
        Ok(entries)
    }

    fn path(&self, object: Object) -> PathBuf {
        self.root
            .join(object.segments().iter().collect::<PathBuf>())
    }
}

impl Store for Local {
    fn get(&self, object: Object) -> Result<Option<Vec<u8>>> {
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

    fn chunk_sizes(&self, hashes: &[Hash]) -> Result<BTreeMap<Hash, u64>> {
        hashes
            .iter()
            .map(|&hash| {
                let path = self.path(Object {
                    kind: Kind::Chunk,
                    hash,
                });
                let meta = fsutil::check_path(&path)?
                    .with_context(|| format!("missing stored chunk {hash}"))?;
                ensure!(meta.is_file(), "stored chunk {hash} is not a regular file");
                Ok((hash, meta.len()))
            })
            .collect()
    }

    fn publish(
        &self,
        object: Object,
        bytes: &[u8],
        guard: Option<&dyn Lease>,
        progress: &Upload<'_>,
        raw_size: u64,
    ) -> Result<bool> {
        ensure!(
            guard.is_some(),
            "local object publication requires the store lock"
        );
        let path = self.path(object);
        if fsutil::check_path(&path)?.is_some() {
            return Ok(false);
        }
        let parent = path.parent().context("missing object parent")?;
        fs::create_dir_all(parent)?;
        let source = progress.body("Saving", bytes, bytes.len() as u64, raw_size);
        match fsutil::atomic_write(&path, source, false) {
            Ok(()) => Ok(true),
            Err(err)
                if err
                    .downcast_ref::<tempfile::PersistError>()
                    .is_some_and(|err| err.error.kind() == ErrorKind::AlreadyExists) =>
            {
                Ok(false)
            }
            Err(err) => Err(err),
        }
    }

    fn lock(&self) -> Result<Option<Box<dyn Lease + '_>>> {
        let path = self.root.join(".kiste-store-lock");
        fsutil::check_path(&path)?;
        Ok(Some(Box::new(LocalLease {
            _file: fsutil::process_lock(&path, true)?,
        })))
    }

    fn inventory(&self, tick: &dyn Fn() -> Result<()>) -> Result<Vec<Listed>> {
        Self::inventory_at(&self.root, tick)
    }

    fn delete(&self, item: &Listed, guard: Option<&dyn Lease>) -> Result<()> {
        ensure!(
            guard.is_some(),
            "local object deletion requires the store lock"
        );
        let path = self.path(item.object);
        let m = fsutil::check_path(&path)?.context("object disappeared after listing")?;
        ensure!(
            m.is_file() && m.len() == item.size && m.modified()? == item.modified,
            "object changed since listing"
        );
        fs::remove_file(&path)?;
        fsutil::sync_dir(path.parent().context("missing object directory")?)
    }
}
