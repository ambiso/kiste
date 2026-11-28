pub mod dav;
pub mod local;

use crate::{
    model::{FilePin, Hash},
    transfers::{ReadProgress, Upload},
};
use anyhow::{Result, bail};
use serde::Serialize;
use std::{collections::BTreeMap, fmt, fs::File, io::Read, time::SystemTime};

const OBJECTS_DIRECTORY: &str = "objects";
const OBJECTS_NAMESPACE: &str = "kiste-v1";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    File,
    Chunk,
    Whole,
}

impl Kind {
    pub const ALL: [Self; 3] = [Self::File, Self::Chunk, Self::Whole];

    pub fn directory(self) -> &'static str {
        match self {
            Self::File => "files",
            Self::Chunk => "chunks",
            Self::Whole => "whole",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Object {
    pub kind: Kind,
    pub hash: Hash,
}

impl Object {
    pub fn for_pin(pin: FilePin) -> Self {
        Self {
            kind: match pin {
                FilePin::Chunked(_) => Kind::File,
                FilePin::Whole { .. } => Kind::Whole,
            },
            hash: pin.hash(),
        }
    }

    pub fn segments(self) -> [String; 5] {
        let hash = self.hash.to_string();
        [
            OBJECTS_DIRECTORY.into(),
            OBJECTS_NAMESPACE.into(),
            self.kind.directory().into(),
            hash[..2].into(),
            hash[2..].into(),
        ]
    }
}

#[derive(Debug, Serialize)]
pub struct Listed {
    #[serde(flatten)]
    pub object: Object,
    pub size: u64,
    #[serde(skip)]
    pub modified: SystemTime,
    #[serde(skip)]
    pub etag: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct EnrollmentFile {
    pub size: u64,
    pub etag: String,
}

pub trait Lease: Sync {
    fn check(&self) -> Result<()>;

    fn condition(&self) -> Option<(&url::Url, &str)> {
        None
    }

    fn release(&self) -> Result<()> {
        Ok(())
    }
}

pub trait Store: Sync {
    fn get(&self, object: Object) -> Result<Option<Vec<u8>>>;

    fn download_chunk(&self, hash: Hash, transfer: &dyn ReadProgress) -> Result<Option<Vec<u8>>> {
        let data = self.get(Object {
            kind: Kind::Chunk,
            hash,
        })?;
        if let Some(bytes) = &data {
            transfer.start_body(Some(bytes.len() as u64));
            transfer.advance(bytes.len() as u64);
        }
        Ok(data)
    }

    fn object_sizes(&self, kind: Kind, hashes: &[Hash]) -> Result<BTreeMap<Hash, u64>>;

    fn object_size(&self, object: Object) -> Result<Option<u64>>;

    /// Compute a fresh SHA-256 of the stored bytes when the backend supports it.
    fn sha256(&self, _object: Object, _guard: Option<&dyn Lease>) -> Result<Option<Hash>> {
        Ok(None)
    }

    fn open_whole(&self, hash: Hash) -> Result<Option<Box<dyn Read>>>;

    fn publish_whole(
        &self,
        hash: Hash,
        size: u64,
        source: &File,
        guard: Option<&dyn Lease>,
        progress: &Upload<'_>,
    ) -> Result<bool>;

    /// True if this call published the bytes; false if the final name already exists.
    fn publish(
        &self,
        object: Object,
        bytes: &[u8],
        guard: Option<&dyn Lease>,
        progress: &Upload<'_>,
        raw_size: u64,
    ) -> Result<bool>;

    fn lock(&self) -> Result<Option<Box<dyn Lease + '_>>>;

    fn lock_for_gc(&self) -> Result<Option<Box<dyn Lease + '_>>> {
        self.lock()
    }

    fn begin_publish(&self, _guard: Option<&dyn Lease>) -> Result<()> {
        Ok(())
    }

    fn publication_stamp(&self) -> Result<Option<uuid::Uuid>> {
        Ok(None)
    }

    fn folder_id(&self) -> Result<String> {
        bail!("folder IDs are available for Nextcloud storage")
    }

    fn enrollment_files(
        &self,
        _directory: Option<&str>,
        _tick: &dyn Fn() -> Result<()>,
    ) -> Result<BTreeMap<String, EnrollmentFile>> {
        bail!("remote directory enrollment requires WebDAV storage")
    }

    fn open_enrollment_file(
        &self,
        _directory: Option<&str>,
        _path: &str,
        _file: &EnrollmentFile,
    ) -> Result<Box<dyn Read>> {
        bail!("remote directory enrollment requires WebDAV storage")
    }

    fn inventory(&self, tick: &dyn Fn() -> Result<()>) -> Result<Vec<Listed>>;

    fn delete(&self, item: &Listed, guard: Option<&dyn Lease>) -> Result<()>;
}

#[derive(Debug)]
pub struct Interrupted(pub String);

impl fmt::Display for Interrupted {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(&self.0)
    }
}

impl std::error::Error for Interrupted {}
