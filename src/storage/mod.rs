pub mod dav;
pub mod local;

use crate::model::Hash;
use anyhow::Result;
use serde::Serialize;
use std::{fmt, time::SystemTime};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    File,
    Chunk,
}

impl Kind {
    pub fn directory(self) -> &'static str {
        match self {
            Self::File => "files",
            Self::Chunk => "chunks",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Object {
    pub kind: Kind,
    pub hash: Hash,
}

impl Object {
    pub fn segments(self) -> [String; 5] {
        let hash = self.hash.to_string();
        [
            "objects".into(),
            "v1".into(),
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

pub trait Lease {
    fn check(&self) -> Result<()>;

    fn condition(&self) -> Option<(&url::Url, &str)> {
        None
    }

    fn release(&self) -> Result<()> {
        Ok(())
    }
}

pub trait Store {
    fn get(&self, object: Object) -> Result<Option<Vec<u8>>>;

    /// True if this call published the bytes; false if the final name already exists.
    fn publish(&self, object: Object, bytes: &[u8], guard: Option<&dyn Lease>) -> Result<bool>;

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
