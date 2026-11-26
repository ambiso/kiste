use crate::fsutil;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    io::{Read, Write},
    path::{Path, PathBuf},
};
use unicode_normalization::UnicodeNormalization;

pub const CONFIG: &str = "kiste.ncl";
pub const LOCKFILE: &str = "kiste.lock";
pub const LOCK_LIMIT: usize = 32 * 1024 * 1024;
pub const DESCRIPTOR_LIMIT: usize = 16 * 1024 * 1024;
pub const CHUNK_LIMIT: usize = 16 * 1024 * 1024;
pub const FILE_LIMIT: u64 = 16 * 1024 * 1024 * 1024 * 1024;
const MAX_CHUNKS: usize = 180_000;
const MAX_DEPTH: usize = 48;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Hash([u8; 32]);

impl Hash {
    pub fn bytes(data: &[u8]) -> Self {
        Self(Sha256::digest(data).into())
    }

    pub fn finish(hash: Sha256) -> Self {
        Self(hash.finalize().into())
    }

    pub fn reader(mut reader: impl Read) -> Result<Self> {
        let mut hash = Sha256::new();
        let mut buffer = [0; 64 * 1024];
        loop {
            let count = match reader.read(&mut buffer) {
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            if count == 0 {
                break;
            }
            hash.update(&buffer[..count]);
        }
        Ok(Self::finish(hash))
    }

    pub fn parse(hex: &str) -> Result<Self> {
        ensure!(
            hex.len() == 64
                && hex
                    .bytes()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)),
            "expected 64 lowercase hexadecimal digits"
        );
        let mut digest = [0; 32];
        hex::decode_to_slice(hex, &mut digest)?;
        Ok(Self(digest))
    }

    pub fn qualified(self) -> String {
        format!("sha256:{self}")
    }
}

impl fmt::Display for Hash {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(&hex::encode(self.0))
    }
}

impl Serialize for Hash {
    fn serialize<S: Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        ser.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Hash {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        Self::parse(&String::deserialize(de)?).map_err(de::Error::custom)
    }
}

pub fn fold(name: &str) -> String {
    name.nfkc().flat_map(char::to_uppercase).nfkc().collect()
}

pub fn component(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 255
            && name.encode_utf16().count() <= 255
            && !name.ends_with(['.', ' '])
            && !name
                .chars()
                .any(|ch| ch.is_control() || "/\\<>:\"|?*".contains(ch)),
        "invalid portable path component {name:?}"
    );
    let folded = fold(name);
    let base = folded
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ');
    let device = matches!(base, "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || (base.len() == 4
            && (base.starts_with("COM") || base.starts_with("LPT"))
            && base.as_bytes()[3].is_ascii_digit());
    ensure!(!device, "reserved Windows path component {name:?}");
    ensure!(
        !matches!(folded.as_str(), "." | ".."),
        "invalid path component {name:?}"
    );
    Ok(())
}

pub fn portable(path: &str) -> Result<()> {
    ensure!(
        path.split('/').count() <= MAX_DEPTH && path.len() <= 4096,
        "managed path is too long or deeply nested"
    );
    for part in path.split('/') {
        component(part)?;
    }
    Ok(())
}

pub fn reserved_project_path(path: &str) -> Result<()> {
    for part in path.split('/') {
        ensure!(
            !matches!(
                fold(part).as_str(),
                ".GIT" | ".JJ" | "KISTE.NCL" | "KISTE.LOCK"
            ),
            "reserved project path {path:?}"
        );
    }
    Ok(())
}

pub fn beneath(path: &str, dir: &str) -> bool {
    path.strip_prefix(dir)
        .is_some_and(|suffix| suffix.starts_with('/'))
}

pub fn local_path(project: &Path, path: &str) -> PathBuf {
    project.join(path)
}

pub type Files = BTreeMap<String, Hash>;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Lock {
    version: u32,
    tree: Tree,
}

#[derive(Default)]
struct Tree(BTreeMap<String, Node>);

enum Node {
    File(Hash),
    Dir(Tree),
}

impl<'de> Deserialize<'de> for Tree {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct TreeVisitor;
        impl<'de> de::Visitor<'de> for TreeVisitor {
            type Value = Tree;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a directory object")
            }

            fn visit_map<M: de::MapAccess<'de>>(self, mut map: M) -> Result<Tree, M::Error> {
                let mut tree = BTreeMap::new();
                let mut portable_names = BTreeSet::new();
                while let Some((name, node)) = map.next_entry::<String, Node>()? {
                    component(&name).map_err(de::Error::custom)?;
                    if !portable_names.insert(fold(&name)) {
                        return Err(de::Error::custom(format!(
                            "duplicate or colliding name {name:?}"
                        )));
                    }
                    tree.insert(name, node);
                }
                Ok(Tree(tree))
            }
        }
        d.deserialize_map(TreeVisitor)
    }
}

impl<'de> Deserialize<'de> for Node {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct NodeVisitor;
        impl<'de> de::Visitor<'de> for NodeVisitor {
            type Value = Node;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a directory object or sha256 digest")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Node, E> {
                let hex = v
                    .strip_prefix("sha256:")
                    .ok_or_else(|| E::custom("expected a sha256: digest"))?;
                Ok(Node::File(Hash::parse(hex).map_err(E::custom)?))
            }

            fn visit_map<M: de::MapAccess<'de>>(self, map: M) -> Result<Node, M::Error> {
                Ok(Node::Dir(Tree::deserialize(
                    de::value::MapAccessDeserializer::new(map),
                )?))
            }
        }
        d.deserialize_any(NodeVisitor)
    }
}

impl Serialize for Tree {
    fn serialize<S: Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(ser)
    }
}

impl Serialize for Node {
    fn serialize<S: Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Dir(tree) => tree.serialize(ser),
            Self::File(digest) => ser.serialize_str(&digest.qualified()),
        }
    }
}

impl Tree {
    fn flatten(self, parent: &str, depth: usize, files: &mut Files) -> Result<()> {
        ensure!(depth < MAX_DEPTH, "lockfile tree is too deep");
        for (name, node) in self.0 {
            let path = if parent.is_empty() {
                name
            } else {
                format!("{parent}/{name}")
            };
            ensure!(path.len() <= 4096, "lockfile path is too long");
            reserved_project_path(&path)?;
            match node {
                Node::File(hash) => {
                    files.insert(path, hash);
                }
                Node::Dir(dir) => {
                    ensure!(
                        !dir.0.is_empty(),
                        "unexpected empty directory {path:?} in lockfile"
                    );
                    dir.flatten(&path, depth + 1, files)?;
                }
            }
        }
        Ok(())
    }

    fn insert(&mut self, path: &str, hash: Hash) -> Result<()> {
        if let Some((name, suffix)) = path.split_once('/') {
            match self
                .0
                .entry(name.to_owned())
                .or_insert_with(|| Node::Dir(Self::default()))
            {
                Node::Dir(tree) => tree.insert(suffix, hash),
                Node::File(_) => bail!("file/directory conflict at {path:?}"),
            }
        } else {
            ensure!(
                self.0.insert(path.to_owned(), Node::File(hash)).is_none(),
                "file/directory conflict at {path:?}"
            );
            Ok(())
        }
    }
}

pub fn parse_lock(bytes: &[u8], roots: &[String]) -> Result<Files> {
    let lock: Lock = serde_json::from_slice(bytes)
        .context("invalid kiste.lock; resolve any VCS conflict before continuing")?;
    ensure!(
        lock.version == 1,
        "unsupported lockfile version {}",
        lock.version
    );
    let mut files = Files::new();
    lock.tree.flatten("", 0, &mut files)?;
    for path in files.keys() {
        ensure!(
            roots.iter().any(|root| beneath(path, root)),
            "locked file {path:?} is outside managed roots"
        );
    }
    Ok(files)
}

pub fn lock_bytes(files: &Files, roots: &[String]) -> Result<Vec<u8>> {
    let mut tree = Tree::default();
    for (path, hash) in files {
        portable(path)?;
        tree.insert(path, *hash)?;
    }
    let mut raw = serde_json::to_vec_pretty(&Lock { version: 1, tree })?;
    raw.write_all(b"\n")?;
    ensure!(raw.len() <= LOCK_LIMIT, "lockfile exceeds supported size");
    parse_lock(&raw, roots)?;
    Ok(raw)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Chunk {
    pub sha256: Hash,
    pub size: usize,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Descriptor {
    pub version: u32,
    pub size: u64,
    pub chunks: Vec<Chunk>,
}

impl Descriptor {
    pub fn parse(raw: &[u8]) -> Result<Self> {
        let descriptor: Self = serde_json::from_slice(raw).context("invalid file descriptor")?;
        descriptor.validate()?;
        Ok(descriptor)
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        self.validate()?;
        let raw = serde_json::to_vec(self)?;
        ensure!(
            raw.len() <= DESCRIPTOR_LIMIT,
            "file descriptor exceeds supported size"
        );
        Ok(raw)
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.version == 1,
            "unsupported descriptor version {}",
            self.version
        );
        ensure!(
            self.size <= FILE_LIMIT && self.chunks.len() <= MAX_CHUNKS,
            "file exceeds v1 size or chunk count limits"
        );
        let mut size = 0u64;
        for chunk in &self.chunks {
            ensure!(
                (1..=CHUNK_LIMIT).contains(&chunk.size),
                "invalid descriptor chunk size"
            );
            size = size
                .checked_add(chunk.size as u64)
                .context("descriptor size overflow")?;
        }
        ensure!(
            size == self.size,
            "descriptor size does not match its chunks"
        );
        Ok(())
    }
}

pub fn file_hash(path: &Path) -> Result<Hash> {
    Hash::reader(fsutil::open(path)?).with_context(|| format!("hash {}", path.display()))
}
