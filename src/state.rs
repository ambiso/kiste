use crate::{
    content::Cache,
    fsutil,
    model::{Files, Hash, LOCK_LIMIT, beneath, file_hash, local_path, portable},
};
use anyhow::{Context, Result, ensure};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    path::{Path, PathBuf},
};

pub struct State {
    pub directory: PathBuf,
    pub cache: Cache,
    pub trust: PathBuf,
    _workspace_lock: File,
    _cache_lock: File,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Baseline {
    pub files: Files,
    pub pending: Option<Pending>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Pending {
    Sync {
        path: String,
        from: Option<Hash>,
        to: Option<Hash>,
    },
    Lock {
        from: Hash,
        to: Hash,
        changes: BTreeMap<String, Option<Hash>>,
    },
}

impl State {
    pub fn open(project: &Path, store_id: &str, exclusive_cache: bool) -> Result<Self> {
        let dirs = ProjectDirs::from("", "", "kiste")
            .context("no per-user data or cache directory available")?;
        let workspace = Hash::bytes(project.as_os_str().as_encoded_bytes()).to_string();
        let storage = Hash::bytes(store_id.as_bytes()).to_string();
        let project_dir = dirs.data_local_dir().join("workspaces").join(workspace);
        let directory = project_dir.join(&storage);
        let cache_root = dirs.cache_dir().join("v1");
        fs::create_dir_all(&directory)?;
        fs::create_dir_all(&cache_root)?;
        let _workspace_lock = fsutil::process_lock(&project_dir.join(".lock"), true)?;
        let _cache_lock = fsutil::process_lock(&cache_root.join(".lock"), exclusive_cache)?;
        Ok(Self {
            directory: directory.clone(),
            cache: Cache {
                objects: cache_root.join("stores").join(storage),
            },
            trust: directory.join("trust"),
            _workspace_lock,
            _cache_lock,
        })
    }

    pub fn baseline(
        &self,
        project: &Path,
        lock_bytes: &[u8],
        roots: &[String],
    ) -> Result<Baseline> {
        let path = self.directory.join("baseline.json");
        let mut state: Baseline = if fsutil::check_path(&path)?.is_some() {
            self.read_json(&path)?
        } else {
            Baseline::default()
        };
        for path in state.files.keys() {
            portable(path)?;
            crate::model::reserved_project_path(path)?;
        }
        if let Some(pending) = state.pending.take() {
            match pending {
                Pending::Sync { path, from, to } => {
                    portable(&path)?;
                    crate::model::reserved_project_path(&path)?;
                    ensure!(
                        roots.iter().any(|root| beneath(&path, root)),
                        "pending path is outside currently managed roots; restore kiste.ncl to recover"
                    );
                    let local = local_path(project, &path);
                    let current = if fsutil::check_path(&local)?.is_some_and(|m| m.is_file()) {
                        Some(file_hash(&local)?)
                    } else {
                        None
                    };
                    if current == to {
                        state.record(path, to);
                    } else if current != from
                        && let Some(old) = from
                    {
                        // Retain the previous baseline so a post-crash edit remains visible.
                        state.files.insert(path, old);
                    }
                }
                Pending::Lock { from, to, changes } => {
                    let current = Hash::bytes(lock_bytes);
                    if current == to {
                        for (path, hash) in changes {
                            portable(&path)?;
                            crate::model::reserved_project_path(&path)?;
                            state.record(path, hash);
                        }
                    } else if current != from {
                        // An external checkout may have happened after the write. The old baseline
                        // keeps later sync operations conservative until the paths are reviewed.
                    }
                }
            }
            self.save_baseline(&state)?;
        }
        Ok(state)
    }

    fn read_json<T: DeserializeOwned>(&self, path: &Path) -> Result<T> {
        Ok(serde_json::from_slice(&fsutil::read(
            path,
            LOCK_LIMIT * 3,
        )?)?)
    }

    pub fn save_baseline(&self, state: &Baseline) -> Result<()> {
        let data = serde_json::to_vec(state)?;
        ensure!(
            data.len() <= LOCK_LIMIT * 3,
            "workspace baseline exceeds its size limit"
        );
        fsutil::atomic_write(&self.directory.join("baseline.json"), data.as_slice(), true)
    }
}

impl Baseline {
    pub fn record(&mut self, path: String, hash: Option<Hash>) {
        if let Some(hash) = hash {
            self.files.insert(path, hash);
        } else {
            self.files.remove(&path);
        }
    }
}
