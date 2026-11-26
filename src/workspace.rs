use crate::{
    config::{CONFIG_LIMIT, Config, Storage},
    content::{Content, snapshot, snapshot_stream, upload, verify_remote},
    fsutil,
    model::{
        CONFIG, Files, Hash, LOCK_LIMIT, LOCKFILE, beneath, component, file_hash, fold, local_path,
        lock_bytes, parse_lock, portable, reserved_project_path,
    },
    state::{Baseline, Pending, State},
    storage::{Kind, Lease, Object, Store},
};
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Component, Path, PathBuf},
};

pub struct Workspace {
    pub root: PathBuf,
    pub config: Config,
    pub effective_storage: Storage,
    pub config_raw: Vec<u8>,
    pub lock_raw: Vec<u8>,
    pub desired: Files,
    pub state: State,
    baseline: Baseline,
}

#[derive(Default)]
struct LocalTree {
    files: Files,
    dirs: BTreeSet<String>,
    names: BTreeMap<String, String>,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
enum Status {
    Clean,
    Missing,
    Modified,
    Untracked,
    Stale,
    Conflict,
    DeletedLocally,
}

#[derive(Serialize)]
struct StatusEntry<'a> {
    path: &'a str,
    status: Status,
}

fn classify(b: Option<Hash>, l: Option<Hash>, d: Option<Hash>) -> Status {
    if l == d {
        return Status::Clean;
    }
    match (b, l, d) {
        (None, None, Some(_)) => Status::Missing,
        (Some(_), None, Some(_)) => Status::DeletedLocally,
        (None, Some(_), None) => Status::Untracked,
        (Some(_), Some(_), _) if l == b => Status::Stale,
        (Some(_), Some(_), _) if b == d => Status::Modified,
        _ => Status::Conflict,
    }
}

impl LocalTree {
    fn record_name(&mut self, name: &str) -> Result<()> {
        if let Some(existing) = self.names.insert(fold(name), name.to_owned()) {
            ensure!(
                existing == name,
                "managed paths {existing:?} and {name:?} collide on Windows"
            );
        }
        Ok(())
    }

    fn visit(&mut self, project: &Path, path: &str, is_root: bool) -> Result<()> {
        portable(path)?;
        reserved_project_path(path)?;
        let full_path = local_path(project, path);
        let Some(meta) = fsutil::check_path(&full_path)? else {
            return Ok(());
        };
        self.record_name(path)?;
        if meta.is_dir() {
            self.dirs.insert(path.to_owned());
            for entry in fs::read_dir(&full_path)
                .with_context(|| format!("read managed directory {path:?}"))?
            {
                let entry = entry?;
                let name = entry.file_name();
                let name = name.to_str().context("managed filename is not UTF-8")?;
                component(name)?;
                self.visit(project, &format!("{path}/{name}"), false)?;
            }
        } else {
            ensure!(
                !is_root && meta.is_file(),
                "expected a regular managed file below a directory root at {path:?}"
            );
            self.files.insert(path.to_owned(), file_hash(&full_path)?);
        }
        Ok(())
    }

    fn load(project: &Path, config: &Config) -> Result<Self> {
        let mut tree = Self::default();
        for root in &config.roots {
            check_spelling(project, root)?;
            tree.visit(project, root, true)?;
        }
        Ok(tree)
    }
}

fn check_spelling(project: &Path, path: &str) -> Result<()> {
    let mut directory = project.to_owned();
    for name in path.split('/') {
        let Some(meta) = fsutil::check_path(&directory)? else {
            return Ok(());
        };
        if !meta.is_dir() {
            return Ok(());
        }
        let normalized = fold(name);
        for sibling in fs::read_dir(&directory)? {
            let sibling = sibling?.file_name();
            if let Some(value) = sibling.to_str() {
                ensure!(
                    value == name || fold(value) != normalized,
                    "path component {name:?} collides with existing spelling {value:?} in {}",
                    directory.display()
                );
            }
        }
        directory.push(name);
    }
    Ok(())
}

fn current(project: &Path, path: &str) -> Result<Option<Hash>> {
    let path = local_path(project, path);
    if fsutil::check_path(&path)?.is_some_and(|meta| meta.is_file()) {
        Ok(Some(file_hash(&path)?))
    } else {
        Ok(None)
    }
}

fn release_after_save(lease: Option<Box<dyn Lease + '_>>) {
    if let Some(guard) = lease
        && let Err(err) = guard.release()
    {
        eprintln!(
            "Saved kiste.lock. WebDAV unlock could not be confirmed. The lease expires automatically. {err:#}"
        );
    }
}

impl Workspace {
    pub fn open(
        root: PathBuf,
        allow_http: bool,
        directory: Option<&str>,
        exclusive_cache: bool,
    ) -> Result<Self> {
        let config_raw = fsutil::read(&root.join(CONFIG), CONFIG_LIMIT)?;
        let config = Config::parse(&config_raw, allow_http)?;
        let mut effective = config.storage.clone();
        if let Some(directory) = directory {
            effective.set_directory(directory)?;
        }
        let state = State::open(
            &root,
            &format!("{}\0{}", config.storage.identity(), effective.identity()),
            exclusive_cache,
        )?;
        let lock_raw = fsutil::read(&root.join(LOCKFILE), LOCK_LIMIT)?;
        let desired = parse_lock(&lock_raw, &config.roots)?;
        let baseline = state.baseline(&root, &lock_raw, &config.roots)?;
        let workspace = Self {
            root,
            config,
            effective_storage: effective,
            config_raw,
            lock_raw,
            desired,
            state,
            baseline,
        };
        workspace.check_revision()?;
        Ok(workspace)
    }

    pub fn check_revision(&self) -> Result<()> {
        ensure!(
            fsutil::read(&self.root.join(CONFIG), CONFIG_LIMIT)? == self.config_raw
                && fsutil::read(&self.root.join(LOCKFILE), LOCK_LIMIT)? == self.lock_raw,
            "project configuration or lockfile changed during the operation; retry against the current revision"
        );
        Ok(())
    }

    fn paths<'a>(&'a self, local: &'a LocalTree) -> BTreeSet<&'a str> {
        local
            .files
            .keys()
            .chain(self.desired.keys())
            .chain(
                self.baseline
                    .files
                    .keys()
                    .filter(|p| self.config.roots.iter().any(|root| beneath(p, root))),
            )
            .map(String::as_str)
            .collect()
    }

    pub fn status(&self, json: bool, quiet: bool) -> Result<()> {
        let local = LocalTree::load(&self.root, &self.config)?;
        let entries: Vec<_> = self
            .paths(&local)
            .into_iter()
            .map(|path| StatusEntry {
                path,
                status: classify(
                    self.baseline.files.get(path).copied(),
                    local.files.get(path).copied(),
                    self.desired.get(path).copied(),
                ),
            })
            .collect();
        if json {
            println!("{}", serde_json::to_string_pretty(&entries)?);
        } else if !quiet {
            for entry in &entries {
                println!("{:<16} {}", status_name(entry.status), entry.path);
            }
        }
        Ok(())
    }

    pub fn add(
        &mut self,
        arguments: &[String],
        cwd: &Path,
        allow_stale: bool,
        remote: &dyn Store,
        quiet: bool,
    ) -> Result<()> {
        let mut selected = Files::new();
        let mut names = BTreeMap::new();
        for argument in arguments {
            let path = self.selection(argument, cwd)?;
            check_spelling(&self.root, &path)?;
            let mut scanned = LocalTree::default();
            let is_root = self.config.roots.contains(&path);
            scanned.visit(&self.root, &path, is_root)?;
            ensure!(
                !scanned.files.is_empty() || scanned.dirs.contains(&path),
                "managed path {path:?} is missing"
            );
            for (key, value) in scanned.files {
                let folded = fold(&key);
                if let Some(existing) = names.insert(folded, key.clone()) {
                    ensure!(
                        existing == key,
                        "selected paths {existing:?} and {key:?} collide"
                    );
                }
                selected.insert(key, value);
            }
        }
        ensure!(!selected.is_empty(), "no regular files selected");
        let mut next = self.desired.clone();
        for (path, hash) in &selected {
            let baseline = self.baseline.files.get(path);
            let desired = self.desired.get(path);
            ensure!(
                allow_stale || baseline != Some(hash) || desired == Some(hash),
                "{path:?} is unchanged from the previous checkout but differs from kiste.lock; sync first or use --allow-stale"
            );
            next.insert(path.clone(), *hash);
        }
        let encoded = lock_bytes(&next, &self.config.roots)?;
        let lease = remote.lock()?;
        remote.begin_publish(lease.as_deref())?;
        let mut uploaded = BTreeSet::new();
        for (path, hash) in &selected {
            if uploaded.insert(*hash) {
                let (staged_hash, file) =
                    snapshot(&local_path(&self.root, path), &self.state.directory)?;
                ensure!(
                    staged_hash == *hash,
                    "{path:?} changed before it could be staged"
                );
                upload(
                    &file,
                    *hash,
                    (&self.config.chunking, self.config.compression),
                    remote,
                    &self.state.cache,
                    lease.as_deref(),
                )?;
            }
            if !quiet {
                eprintln!("Verified {path}");
            }
        }
        for (path, hash) in &selected {
            ensure!(
                current(&self.root, path)? == Some(*hash),
                "{path:?} changed while uploading; run add again when editing is finished"
            );
        }
        if let Some(guard) = lease.as_deref() {
            guard.check()?;
        }
        self.commit_lock(
            encoded,
            selected.into_iter().map(|(p, h)| (p, Some(h))).collect(),
        )?;
        release_after_save(lease);
        Ok(())
    }

    pub fn enroll<'a>(
        &mut self,
        directory: Option<&str>,
        into: Option<&str>,
        remote: &dyn Fn() -> Result<&'a dyn Store>,
        quiet: bool,
    ) -> Result<()> {
        ensure!(
            matches!(self.effective_storage, Storage::Nextcloud { .. }),
            "remote directory enrollment requires Nextcloud storage"
        );
        let destination = match (into, self.config.roots.as_slice()) {
            (Some(path), _) => path,
            (None, [root]) => root,
            (None, _) => bail!("specify --into when the project has more than one managed root"),
        };
        portable(destination)?;
        ensure!(
            self.config
                .roots
                .iter()
                .any(|root| root == destination || beneath(destination, root)),
            "enrollment destination {destination:?} is outside configured roots"
        );

        let remote = remote()?;
        let files = remote.enrollment_files(directory, &|| Ok(()))?;
        ensure!(
            !files.is_empty(),
            "the Nextcloud enrollment directory has no source files"
        );
        let mut next = self.desired.clone();
        for path in files.keys() {
            // Validate the complete prospective tree before writing objects.
            next.entry(format!("{destination}/{path}"))
                .or_insert_with(|| Hash::bytes(b""));
        }
        lock_bytes(&next, &self.config.roots)?;

        let lease = remote.lock()?;
        remote.begin_publish(lease.as_deref())?;
        let tick = || lease.as_deref().map_or(Ok(()), Lease::check);
        let mut published = BTreeSet::new();
        for (path, file) in &files {
            let target = format!("{destination}/{path}");
            tick()?;
            let (hash, snapshot) = (|| {
                let source = remote.open_enrollment_file(directory, path, file)?;
                snapshot_stream(source, file.size, &self.state.directory, &tick)
            })()
            .with_context(|| format!("read Nextcloud source {path:?}"))?;
            ensure!(
                self.desired
                    .get(&target)
                    .is_none_or(|locked| *locked == hash),
                "destination {target:?} is already recorded with different content; choose a different --into directory"
            );
            if published.insert(hash) {
                upload(
                    &snapshot,
                    hash,
                    (&self.config.chunking, self.config.compression),
                    remote,
                    &self.state.cache,
                    lease.as_deref(),
                )?;
            }
            next.insert(target, hash);
            if !quiet {
                eprintln!("Verified {path}");
            }
        }
        ensure!(
            remote.enrollment_files(directory, &tick)? == files,
            "Nextcloud source directory changed during enrollment; rerun kiste enroll"
        );
        let encoded = lock_bytes(&next, &self.config.roots)?;
        tick()?;
        self.commit_lock(encoded, BTreeMap::new())?;
        release_after_save(lease);
        if !quiet {
            println!(
                "Recorded {} files in {LOCKFILE}. Run kiste sync to materialize them.",
                files.len()
            );
        }
        Ok(())
    }

    pub fn remove(&mut self, arguments: &[String], cwd: &Path) -> Result<()> {
        let mut next = self.desired.clone();
        let mut changes = BTreeMap::new();
        for argument in arguments {
            let path = self.selection(argument, cwd)?;
            let entries: Vec<_> = self
                .desired
                .keys()
                .filter(|key| *key == &path || beneath(key, &path))
                .cloned()
                .collect();
            ensure!(!entries.is_empty(), "no locked entries at {path:?}");
            for key in entries {
                next.remove(&key);
                changes.insert(key, None);
            }
        }
        self.commit_lock(lock_bytes(&next, &self.config.roots)?, changes)
    }

    fn selection(&self, raw: &str, cwd: &Path) -> Result<String> {
        let path = Path::new(raw);
        ensure!(
            !path.components().any(|part| part == Component::ParentDir),
            "parent traversal is not allowed in selections"
        );
        let base = if cwd.starts_with(&self.root) {
            cwd
        } else {
            &self.root
        };
        let joined = base.join(path);
        let stripped = joined
            .strip_prefix(&self.root)
            .context("selected path is outside the project")?;
        let path = stripped
            .components()
            .filter(|part| *part != Component::CurDir)
            .map(|part| {
                part.as_os_str()
                    .to_str()
                    .context("selected path is not UTF-8")
            })
            .collect::<Result<Vec<_>>>()?
            .join("/");
        portable(&path)?;
        reserved_project_path(&path)?;
        ensure!(
            self.config
                .roots
                .iter()
                .any(|root| root == &path || beneath(&path, root)),
            "selection {path:?} is outside configured roots"
        );
        Ok(path)
    }

    fn commit_lock(
        &mut self,
        next: Vec<u8>,
        changes: BTreeMap<String, Option<Hash>>,
    ) -> Result<()> {
        self.check_revision()?;
        self.baseline.pending = Some(Pending::Lock {
            from: Hash::bytes(&self.lock_raw),
            to: Hash::bytes(&next),
            changes: changes.clone(),
        });
        self.state.save_baseline(&self.baseline)?;
        self.check_revision()?;
        if next != self.lock_raw {
            fsutil::atomic_write(&self.root.join(LOCKFILE), next.as_slice(), true)?;
        }
        self.baseline.pending = None;
        for (path, digest) in changes {
            self.baseline.record(path, digest);
        }
        self.state.save_baseline(&self.baseline)
    }

    pub fn sync<'a>(
        &mut self,
        remote: &dyn Fn() -> Result<&'a dyn Store>,
        restore_missing: bool,
        quiet: bool,
    ) -> Result<()> {
        let local = LocalTree::load(&self.root, &self.config)?;
        let mut conflicts = Vec::new();
        let mut plan = BTreeMap::new();
        let mut baseline_updates = BTreeMap::new();
        for path in self.paths(&local) {
            let b = self.baseline.files.get(path).copied();
            let l = local.files.get(path).copied();
            let d = self.desired.get(path).copied();
            if l == d {
                if b != d {
                    baseline_updates.insert(path.to_owned(), d);
                }
                continue;
            }
            match classify(b, l, d) {
                Status::Stale | Status::Missing => {
                    plan.insert(path.to_owned(), (l, d));
                }
                Status::DeletedLocally if restore_missing => {
                    plan.insert(path.to_owned(), (l, d));
                }
                Status::Untracked => {}
                status => conflicts.push(format!("{path:?} {}", status_name(status))),
            }
        }
        ensure!(
            conflicts.is_empty(),
            "sync would discard local changes. Use kiste add to record edits, move conflicting files aside, or use --restore-missing for intentional restores.\n{}",
            conflicts.join("\n")
        );

        let deletes: BTreeSet<_> = plan
            .iter()
            .filter_map(|(path, (_, to))| to.is_none().then_some(path.as_str()))
            .collect();
        let mut remove_dirs = BTreeSet::new();
        for (path, (_, to)) in &plan {
            if to.is_none() {
                continue;
            }
            check_spelling(&self.root, path)?;
            for (offset, _) in path.match_indices('/') {
                let parent = &path[..offset];
                let parent_path = local_path(&self.root, parent);
                if fsutil::check_path(&parent_path)?.is_some_and(|meta| !meta.is_dir()) {
                    ensure!(
                        deletes.contains(parent),
                        "local file {parent:?} blocks {path:?}"
                    );
                }
            }
            if local.dirs.contains(path) {
                for descendant in local.files.keys().filter(|other| beneath(other, path)) {
                    ensure!(
                        deletes.contains(descendant.as_str()),
                        "untracked or modified file {descendant:?} blocks {path:?}"
                    );
                }
                remove_dirs.extend(
                    local
                        .dirs
                        .iter()
                        .filter(|d| *d == path || beneath(d, path))
                        .cloned(),
                );
            }
        }

        let content = Content {
            cache: &self.state.cache,
            remote,
        };
        let mut staged = BTreeMap::new();
        for (_, hash) in plan.values().filter(|(_, hash)| hash.is_some()) {
            let hash = hash.context("missing desired digest")?;
            if let std::collections::btree_map::Entry::Vacant(entry) = staged.entry(hash) {
                let mut file = tempfile::NamedTempFile::new_in(&self.state.directory)?;
                content.materialize(hash, file.as_file_mut())?;
                entry.insert(file);
            }
        }
        self.check_revision()?;
        for path in deletes {
            self.apply_sync(path, plan[path].0, None, None)?;
            if !quiet {
                eprintln!("Removed {path}");
            }
        }
        for dir in remove_dirs.iter().rev() {
            let path = local_path(&self.root, dir);
            self.check_revision()?;
            ensure!(
                fsutil::check_path(&path)?.is_some_and(|m| m.is_dir()),
                "directory {dir:?} changed during sync"
            );
            fs::remove_dir(&path).with_context(|| {
                format!("remove empty directory {dir:?} for file/directory transition")
            })?;
        }
        for (path, (from, to)) in &plan {
            if let Some(hash) = to {
                self.apply_sync(path, *from, Some(*hash), Some(&staged[hash]))?;
                if !quiet {
                    eprintln!("Materialized {path}");
                }
            }
        }
        self.check_revision()?;
        for (path, hash) in baseline_updates {
            if current(&self.root, &path)? == hash {
                self.baseline.record(path, hash);
            }
        }
        self.state.save_baseline(&self.baseline)
    }

    fn apply_sync(
        &mut self,
        path: &str,
        from: Option<Hash>,
        to: Option<Hash>,
        staged: Option<&tempfile::NamedTempFile>,
    ) -> Result<()> {
        let full_path = local_path(&self.root, path);
        let parent = full_path.parent().context("asset has no parent")?;
        self.check_revision()?;
        check_spelling(&self.root, path)?;
        ensure!(
            current(&self.root, path)? == from,
            "local file {path:?} changed during sync"
        );
        let mut replacement = None;
        if let Some(staged) = staged {
            fs::create_dir_all(parent).with_context(|| format!("create directory for {path:?}"))?;
            let mut temp = tempfile::NamedTempFile::new_in(parent)?;
            std::io::copy(&mut staged.reopen()?, &mut temp)?;
            replacement = Some(temp);
        }
        self.baseline.pending = Some(Pending::Sync {
            path: path.to_owned(),
            from,
            to,
        });
        self.state.save_baseline(&self.baseline)?;
        self.check_revision()?;
        ensure!(
            current(&self.root, path)? == from,
            "local file {path:?} changed during sync"
        );
        if let Some(temp) = replacement {
            fsutil::persist(temp, &full_path, from.is_some()).with_context(|| format!("replace {path:?}; close applications with the file open and check Windows path length"))?;
        } else {
            fs::remove_file(&full_path).with_context(|| format!("remove managed file {path:?}"))?;
            fsutil::sync_dir(parent)?;
        }
        self.baseline.pending = None;
        self.baseline.record(path.to_owned(), to);
        self.state.save_baseline(&self.baseline)
    }

    pub fn verify(&self, remote: Option<&dyn Store>, clean: bool, quiet: bool) -> Result<()> {
        if let Some(store) = remote {
            for hash in self.desired.values().copied().collect::<BTreeSet<_>>() {
                verify_remote(store, hash, None, Some(&self.state.cache), &|| Ok(()))?;
                if !quiet {
                    eprintln!("Verified remote {}", hash.qualified());
                }
            }
            return Ok(());
        }
        let local = LocalTree::load(&self.root, &self.config)?;
        let mut mismatches: Vec<_> = self
            .desired
            .iter()
            .filter(|(path, hash)| local.files.get(*path) != Some(*hash))
            .map(|(path, _)| path.as_str())
            .collect();
        if clean {
            mismatches.extend(
                local
                    .files
                    .keys()
                    .filter(|path| !self.desired.contains_key(*path))
                    .map(String::as_str),
            );
        }
        if !mismatches.is_empty() {
            bail!(
                "workspace verification failed for {}",
                mismatches.join(", ")
            );
        }
        let content = Content {
            cache: &self.state.cache,
            remote: &|| bail!("verified descriptor has a missing cached chunk"),
        };
        for hash in self.desired.values().copied().collect::<BTreeSet<_>>() {
            if self
                .state
                .cache
                .get(Object {
                    kind: Kind::File,
                    hash,
                })?
                .is_some()
            {
                content.materialize(hash, std::io::sink())?;
            }
        }
        if !quiet {
            eprintln!("Verified {} local files", self.desired.len());
        }
        Ok(())
    }
}

fn status_name(status: Status) -> &'static str {
    match status {
        Status::Clean => "clean",
        Status::Missing => "missing",
        Status::Modified => "modified",
        Status::Untracked => "untracked",
        Status::Stale => "stale",
        Status::Conflict => "conflict",
        Status::DeletedLocally => "deleted-locally",
    }
}
