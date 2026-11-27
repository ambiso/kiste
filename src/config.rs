use crate::{
    fsutil,
    model::{CONFIG, FILE_LIMIT, FilePin, Hash, beneath, fold, portable, reserved_project_path},
};
use anyhow::{Context, Result, bail, ensure};
use fastcdc::v2020;
use nickel_lang_core::{
    eval::cache::CacheImpl,
    parser::lexer::{Lexer, NormalToken, Token},
    program::ProgramBuilder,
};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    io::Cursor,
    path::{Path, PathBuf},
};
use url::Url;

pub const CONFIG_LIMIT: usize = 128 * 1024;

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub version: u32,
    pub roots: Vec<String>,
    pub storage: Storage,
    #[serde(default)]
    pub chunking: Chunking,
    #[serde(default)]
    pub compression: Compression,
    #[serde(default)]
    pub whole_file_extensions: Vec<String>,
}

#[derive(Clone, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum Storage {
    Nextcloud {
        server: Url,
        directory: Option<String>,
        file_id: Option<String>,
        id: Option<String>,
    },
    Webdav {
        url: Url,
        id: Option<String>,
    },
    Local {
        directory: PathBuf,
        id: Option<String>,
    },
}

impl Storage {
    pub fn identity(&self) -> String {
        match self {
            Self::Nextcloud {
                server,
                directory,
                file_id,
                id,
            } => {
                let id = id.as_deref().unwrap_or_default();
                match file_id {
                    Some(file_id) => format!("nextcloud-file-id\0{server}\0{file_id}\0{id}"),
                    None => format!(
                        "nextcloud\0{server}\0{}\0{id}",
                        directory.as_deref().unwrap_or_default()
                    ),
                }
            }
            Self::Webdav { url, id } => {
                format!("webdav\0{url}\0{}", id.as_deref().unwrap_or_default())
            }
            Self::Local { directory, id } => format!(
                "local\0{}\0{}",
                directory.display(),
                id.as_deref().unwrap_or_default()
            ),
        }
    }

    pub fn set_directory(&mut self, value: &str) -> Result<()> {
        match self {
            Self::Nextcloud { directory, .. } => {
                portable(value)?;
                *directory = Some(value.to_owned());
                Ok(())
            }
            _ => bail!("--directory is available for Nextcloud share mounts"),
        }
    }

    pub fn retains_history_from(&self, historical: &Self) -> bool {
        self.identity() == historical.identity()
            || matches!((self, historical), (
                Self::Nextcloud { server, directory: Some(path), file_id: Some(_), id },
                Self::Nextcloud { server: old_server, directory: Some(old_path), file_id: None, id: old_id },
            ) if server == old_server && path == old_path && id == old_id)
    }
}

pub fn valid_file_id(id: &str) -> bool {
    id.parse::<i64>()
        .is_ok_and(|number| number > 0 && number.to_string() == id)
}

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Chunking {
    pub min: ByteSize,
    pub avg: ByteSize,
    pub max: ByteSize,
}

impl Default for Chunking {
    fn default() -> Self {
        Self {
            min: ByteSize(1 << 20),
            avg: ByteSize(4 << 20),
            max: ByteSize(16 << 20),
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(try_from = "SizeInput")]
pub struct ByteSize(pub usize);

#[derive(Deserialize)]
#[serde(untagged)]
enum SizeInput {
    Bytes(usize),
    Display(String),
}

impl TryFrom<SizeInput> for ByteSize {
    type Error = anyhow::Error;

    fn try_from(input: SizeInput) -> Result<Self> {
        let bytes = match input {
            SizeInput::Bytes(value) => value,
            SizeInput::Display(s) => {
                let (count, units) = s
                    .split_once(' ')
                    .context("expected bytes or a size like 1 MiB")?;
                let scale = match units {
                    "B" => 1,
                    "KiB" => 1 << 10,
                    "MiB" => 1 << 20,
                    _ => bail!("expected B, KiB or MiB"),
                };
                count
                    .parse::<usize>()?
                    .checked_mul(scale)
                    .context("chunk size overflow")?
            }
        };
        Ok(Self(bytes))
    }
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Compression {
    #[default]
    Zstd,
    None,
}

pub fn discover(cwd: &Path, project: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = project {
        return cwd
            .join(path)
            .canonicalize()
            .context("resolve --project directory");
    }
    for dir in cwd.ancestors() {
        if fsutil::metadata(&dir.join(CONFIG))?.is_some() {
            return Ok(dir.to_owned());
        }
    }
    bail!("no {CONFIG} found; run kiste init --help or supply --project")
}

pub fn normalize_server(url: &mut Url, allow_http: bool) -> Result<()> {
    let localhost = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    ensure!(
        url.scheme() == "https" || (allow_http && url.scheme() == "http" && localhost),
        "network storage requires HTTPS. --allow-local-http permits loopback testing"
    );
    ensure!(
        url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "server URL must have a host and contain no credentials, query or fragment"
    );
    while url.path() != "/" && url.path().ends_with('/') {
        url.path_segments_mut()
            .map_err(|_| anyhow::anyhow!("invalid server path"))?
            .pop_if_empty();
    }
    Ok(())
}

pub fn url_path(base: &Url, parts: impl IntoIterator<Item = impl AsRef<str>>) -> Url {
    let mut url = base.clone();
    url.path_segments_mut()
        .expect("validated hierarchical URL")
        .pop_if_empty()
        .extend(parts);
    url
}

impl Config {
    pub fn pin(&self, path: &str, hash: Hash, size: u64) -> FilePin {
        if let Some((_, extension)) = path
            .rsplit('/')
            .next()
            .and_then(|name| name.rsplit_once('.'))
            && size <= FILE_LIMIT
            && self
                .whole_file_extensions
                .iter()
                .any(|item| item.eq_ignore_ascii_case(extension))
        {
            return FilePin::Whole { hash, size };
        }
        FilePin::Chunked(hash)
    }

    pub fn parse(bytes: &[u8], allow_http: bool) -> Result<Self> {
        ensure!(
            bytes.len() <= CONFIG_LIMIT,
            "project config exceeds {CONFIG_LIMIT} bytes"
        );
        let source = std::str::from_utf8(bytes).context("project config must be UTF-8")?;
        for token in Lexer::new(source) {
            match token {
                Ok((_, Token::Normal(NormalToken::Import), _)) => {
                    bail!("Nickel imports are disabled in project configuration")
                }
                Ok(_) => {}
                Err(err) => bail!("invalid Nickel token in {CONFIG}: {err:?}"),
            }
        }
        let mut program = ProgramBuilder::new()
            .add_source(Cursor::new(bytes.to_owned()), CONFIG)
            .build::<CacheImpl>()
            .map_err(|err| anyhow::anyhow!("cannot load {CONFIG}: {err:?}"))?;
        let value = program
            .eval_full_for_export()
            .map_err(|err| anyhow::anyhow!("cannot evaluate {CONFIG}: {err:?}"))?;
        let mut config: Self = serde_json::from_value(serde_json::to_value(value)?)
            .context("invalid project configuration")?;
        config.validate(allow_http)?;
        Ok(config)
    }

    fn validate(&mut self, allow_http: bool) -> Result<()> {
        for extension in &self.whole_file_extensions {
            ensure!(
                !extension.is_empty()
                    && extension.len() <= 32
                    && extension.bytes().all(|byte| byte.is_ascii_alphanumeric()),
                "invalid whole-file extension {extension:?}; use letters and digits without a dot"
            );
        }
        ensure!(
            self.version == 1,
            "unsupported config version {}",
            self.version
        );
        ensure!(
            (1..=256).contains(&self.roots.len()),
            "specify 1–256 managed roots"
        );
        let mut folded = Vec::new();
        let mut spellings = BTreeMap::new();
        for root in &self.roots {
            portable(root)?;
            reserved_project_path(root)?;
            for prefix in root
                .match_indices('/')
                .map(|(i, _)| &root[..i])
                .chain(std::iter::once(root.as_str()))
            {
                if let Some(other) = spellings.insert(fold(prefix), prefix) {
                    ensure!(
                        other == prefix,
                        "managed roots disagree on spelling {other:?} and {prefix:?}"
                    );
                }
            }
            let key = fold(root);
            ensure!(
                !folded.iter().any(|other: &String| *other == key
                    || beneath(other, &key)
                    || beneath(&key, other)),
                "overlapping managed root {root:?}"
            );
            folded.push(key);
        }
        let min = self.chunking.min.0;
        let avg = self.chunking.avg.0;
        let max = self.chunking.max.0;
        ensure!(
            (v2020::MINIMUM_MIN..=v2020::MINIMUM_MAX).contains(&min)
                && (v2020::AVERAGE_MIN..=v2020::AVERAGE_MAX).contains(&avg)
                && (v2020::MAXIMUM_MIN..=v2020::MAXIMUM_MAX).contains(&max)
                && min <= avg
                && avg <= max,
            "invalid FastCDC sizes; require min <= avg <= max within FastCDC v2020 bounds"
        );
        let id = match &mut self.storage {
            Storage::Nextcloud {
                server,
                directory,
                file_id,
                id,
            } => {
                normalize_server(server, allow_http)?;
                ensure!(
                    directory.is_some() || file_id.is_some(),
                    "Nextcloud storage requires directory or file_id"
                );
                if let Some(directory) = directory {
                    portable(directory)?;
                }
                if let Some(file_id) = file_id {
                    ensure!(valid_file_id(file_id), "invalid Nextcloud file_id");
                }
                id
            }
            Storage::Webdav { url, id } => {
                normalize_server(url, allow_http)?;
                id
            }
            Storage::Local { directory, id } => {
                ensure!(
                    directory.is_absolute() && directory.to_str().is_some(),
                    "local storage requires an absolute UTF-8 directory"
                );
                ensure!(
                    !directory
                        .components()
                        .any(|part| matches!(part, std::path::Component::ParentDir)),
                    "local storage directory may not contain '..'"
                );
                id
            }
        };
        if let Some(id) = id {
            ensure!(
                !id.is_empty() && id.len() <= 256 && !id.chars().any(char::is_control),
                "invalid storage id"
            );
        }
        Ok(())
    }
}

pub fn nickel_string(input: &str) -> String {
    let mut quoted = String::from("\"");
    for ch in input.chars() {
        match ch {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            '%' => quoted.push_str("\\%"),
            ch if ch.is_control() => quoted.push_str(&format!("\\u{{{:x}}}", u32::from(ch))),
            ch => quoted.push(ch),
        }
    }
    quoted.push('"');
    quoted
}
