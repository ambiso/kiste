use crate::{
    config::{CONFIG_LIMIT, Config, Storage},
    content::{
        Content, ExistingChecks, push_file, save_file, snapshot, snapshot_stream,
        verify_published_file, verify_remote, verify_remote_whole,
    },
    model::{
        CONFIG, FilePin, Files, Hash, LOCK_LIMIT, LOCKFILE, Pins, beneath, component, fold,
        lock_bytes, parse_lock, portable, reserved_project_path,
    },
    project_fs::{self, ProjectDir},
    state::{Baseline, Pending, State},
    storage::{Interrupted, Lease, Object, Store},
    transfers::{self, PushProgress, ReadProgress, Transfers, Upload},
    worktrees::{self, Worktrees},
};
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

pub struct Workspace {
    pub root: PathBuf,
    pub config: Config,
    pub effective_storage: Storage,
    pub config_raw: Vec<u8>,
    pub lock_raw: Vec<u8>,
    pub desired: Pins,
    pub state: State,
    files: ProjectDir,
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

    fn visit(&mut self, project: &ProjectDir, path: &str, is_root: bool) -> Result<()> {
        portable(path)?;
        reserved_project_path(path)?;
        let Some(meta) = project.metadata(path)? else {
            return Ok(());
        };
        self.record_name(path)?;
        if meta.is_dir() {
            self.dirs.insert(path.to_owned());
            let dir = project
                .directory(path, false)?
                .context("managed directory disappeared")?;
            for entry in dir
                .entries()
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
            self.files
                .insert(path.to_owned(), Hash::reader(project.open_file(path)?)?);
        }
        Ok(())
    }

    fn load(project: &ProjectDir, config: &Config) -> Result<Self> {
        let mut tree = Self::default();
        for root in &config.roots {
            check_spelling(project, root)?;
            tree.visit(project, root, true)?;
        }
        Ok(tree)
    }
}

fn check_spelling(project: &ProjectDir, path: &str) -> Result<()> {
    let mut directory = String::new();
    for name in path.split('/') {
        let Some(dir) = project.directory(&directory, false)? else {
            return Ok(());
        };
        let normalized = fold(name);
        for sibling in dir.entries()? {
            let sibling = sibling?.file_name();
            if let Some(value) = sibling.to_str() {
                ensure!(
                    value == name || fold(value) != normalized,
                    "path component {name:?} collides with existing spelling {value:?}"
                );
            }
        }
        if !directory.is_empty() {
            directory.push('/');
        }
        directory.push_str(name);
    }
    Ok(())
}

fn release_publication_lock(lease: Option<Box<dyn Lease + '_>>) {
    if let Some(guard) = lease
        && let Err(err) = guard.release()
    {
        transfers::suspend_display(|| {
            eprintln!(
                "WebDAV unlock could not be confirmed. The lease expires automatically. {err:#}"
            );
        });
    }
}

impl Workspace {
    pub fn open(
        root: PathBuf,
        allow_http: bool,
        directory: Option<&str>,
        exclusive_cache: bool,
    ) -> Result<Self> {
        let files = ProjectDir::open(&root)?;
        let config_raw = files.read(CONFIG, CONFIG_LIMIT)?;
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
        let lock_raw = files.read(LOCKFILE, LOCK_LIMIT)?;
        let desired = parse_lock(&lock_raw, &config.roots)?;
        let baseline = state.baseline(&files, &lock_raw, &config.roots)?;
        let workspace = Self {
            root,
            config,
            effective_storage: effective,
            config_raw,
            lock_raw,
            desired,
            state,
            files,
            baseline,
        };
        workspace.check_revision()?;
        Ok(workspace)
    }

    pub fn check_revision(&self) -> Result<()> {
        ensure!(
            self.files.read(CONFIG, CONFIG_LIMIT)? == self.config_raw
                && self.files.read(LOCKFILE, LOCK_LIMIT)? == self.lock_raw,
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
        let local = LocalTree::load(&self.files, &self.config)?;
        let entries: Vec<_> = self
            .paths(&local)
            .into_iter()
            .map(|path| StatusEntry {
                path,
                status: classify(
                    self.baseline.files.get(path).copied(),
                    local.files.get(path).copied(),
                    self.desired.get(path).copied().map(FilePin::hash),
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
        remote: Option<&dyn Store>,
        quiet: bool,
    ) -> Result<()> {
        let selected = self.selected_files(arguments, cwd)?;
        let mut next = self.desired.clone();
        for (path, hash) in &selected {
            let baseline = self.baseline.files.get(path);
            let desired = self.desired.get(path).copied().map(FilePin::hash);
            ensure!(
                allow_stale || baseline != Some(hash) || desired == Some(*hash),
                "{path:?} is unchanged from the previous checkout but differs from kiste.lock; sync first or use --allow-stale"
            );
            let size = self
                .files
                .metadata(path)?
                .context("selected file disappeared")?
                .len();
            next.insert(path.clone(), self.config.pin(path, *hash, size));
        }
        let encoded = lock_bytes(&next, &self.config.roots)?;
        let lease = remote.map(Store::lock).transpose()?.flatten();
        if let Some(remote) = remote {
            remote.begin_publish(lease.as_deref())?;
        }
        let mut saved = BTreeSet::new();
        for path in selected.keys() {
            let pin = next[path];
            if saved.insert(pin) {
                let source = self.files.open_file(path)?;
                let file = if matches!(pin, FilePin::Chunked(_)) {
                    let (staged_hash, file) = snapshot(source, &self.state.directory)
                        .with_context(|| format!("stage {path:?}"))?;
                    ensure!(
                        staged_hash == pin.hash(),
                        "{path:?} changed before it could be staged"
                    );
                    file
                } else {
                    source
                };
                let progress = Upload::new(path, file.metadata()?.len(), quiet);
                save_file(
                    file,
                    pin,
                    (&self.config.chunking, self.config.compression),
                    remote,
                    &self.state.cache,
                    lease.as_deref(),
                    &progress,
                )?;
            }
            if !quiet {
                let action = if remote.is_some() {
                    "Verified"
                } else {
                    "Recorded"
                };
                eprintln!("{action} {path}");
            }
        }
        for (path, hash) in &selected {
            ensure!(
                self.files.hash(path)? == Some(*hash),
                "{path:?} changed during add; run add again when editing is finished"
            );
        }
        if let Some(guard) = lease.as_deref() {
            guard.check()?;
        }
        for hash in saved {
            if remote.is_some() {
                self.state.cache.acknowledge_push(hash)?;
            } else {
                self.state.cache.protect(hash)?;
            }
        }
        self.commit_lock(
            encoded,
            selected.into_iter().map(|(p, h)| (p, Some(h))).collect(),
        )?;
        release_publication_lock(lease);
        Ok(())
    }

    pub fn push(
        &self,
        remote: &dyn Store,
        jobs: u8,
        skip_verify_existing: bool,
        interrupted: &AtomicBool,
        progress: &PushProgress,
    ) -> Result<()> {
        let check_active = || {
            ensure!(!interrupted.load(Ordering::Relaxed), "push interrupted");
            Ok(())
        };
        check_active()?;
        self.check_revision()?;
        progress.phase("Acquiring storage lock");
        let lease = remote.lock()?;
        let guard = lease.as_deref();
        let checks = if skip_verify_existing {
            ExistingChecks::Presence
        } else {
            ExistingChecks::StorageHash(guard)
        };
        let cache = &self.state.cache;
        let result = (|| {
            check_active()?;
            progress.phase("Preparing publication");
            remote.begin_publish(guard)?;
            let check_lease = || {
                check_active()?;
                guard.map_or(Ok(()), Lease::check)
            };
            let tick = || {
                check_lease()?;
                self.check_revision()
            };
            let mut unique = BTreeSet::new();
            let files: Vec<_> = self
                .desired
                .iter()
                .filter_map(|(path, &hash)| unique.insert(hash).then_some((path.as_str(), hash)))
                .collect();
            progress.phase("Checking and publishing");
            progress.set_total(files.len());
            transfers::parallel(
                jobs,
                files.into_iter(),
                |(path, hash), cancelled| {
                    let check = || {
                        ensure!(!cancelled.load(Ordering::Relaxed), "push cancelled");
                        check_lease()
                    };
                    if !verify_published_file(hash, path, remote, cache, &check, progress, checks)
                        .with_context(|| format!("verify locked asset {path:?} in storage"))?
                    {
                        push_file((path, hash), remote, cache, guard, &check, progress, checks)
                            .with_context(|| format!("push locked asset {path:?}"))?;
                    }
                    Ok(hash)
                },
                |hash| {
                    cache.acknowledge_push(hash)?;
                    progress.complete_file();
                    Ok(())
                },
                tick,
            )?;
            tick()
        })();
        if lease.is_some() {
            progress.phase("Releasing storage lock");
        }
        release_publication_lock(lease);
        result
    }

    pub fn enroll<'a>(
        &mut self,
        directory: Option<&str>,
        into: Option<&str>,
        remote: &dyn Fn() -> Result<&'a dyn Store>,
        jobs: u8,
        quiet: bool,
    ) -> Result<()> {
        ensure!(
            matches!(
                self.effective_storage,
                Storage::Nextcloud { .. } | Storage::Webdav { .. }
            ),
            "remote directory enrollment requires WebDAV storage"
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
            "the enrollment collection has no source files"
        );
        let mut next = self.desired.clone();
        for path in files.keys() {
            // Validate the complete prospective tree before writing objects.
            next.entry(format!("{destination}/{path}"))
                .or_insert_with(|| FilePin::Chunked(Hash::bytes(b"")));
        }
        lock_bytes(&next, &self.config.roots)?;

        let lease = remote.lock()?;
        remote.begin_publish(lease.as_deref())?;
        let tick = || lease.as_deref().map_or(Ok(()), Lease::check);
        let total = files.values().try_fold(0u64, |total, file| {
            total
                .checked_add(file.size)
                .context("enrollment download size overflow")
        })?;
        let transfers = Transfers::new(total, quiet);
        let workdir = &self.state.directory;
        let desired = &self.desired;
        let cache = &self.state.cache;
        let policy = (&self.config.chunking, self.config.compression);
        let lease_ref = lease.as_deref();
        let config = &self.config;
        let published = Mutex::new(BTreeMap::<FilePin, Arc<Mutex<bool>>>::new());
        transfers::parallel(
            jobs,
            files.iter(),
            |(path, file), cancelled| {
                let check_active = || {
                    ensure!(!cancelled.load(Ordering::Relaxed), "enrollment cancelled");
                    Ok(())
                };
                let span = tracing::debug_span!("source_download", %path);
                let downloading = span.enter();
                let transfer = transfers.start(path, file.size);
                let read_source = || {
                    check_active()?;
                    let source = remote.open_enrollment_file(directory, path, file)?;
                    snapshot_stream(
                        transfers::track_read(source, &transfer),
                        file.size,
                        workdir,
                        &check_active,
                    )
                };
                let mut result = read_source();
                for (retry, delay) in [1, 2].into_iter().enumerate() {
                    let Err(error) = &result else { break };
                    let interrupted_body = error
                        .downcast_ref::<io::Error>()
                        .and_then(io::Error::get_ref)
                        .is_some_and(|cause| cause.is::<Interrupted>());
                    if !error.is::<Interrupted>() && !interrupted_body {
                        break;
                    }
                    check_active()?;
                    tracing::warn!(%path, retry = retry + 1, %error, "retrying enrollment download");
                    transfer.start_body(Some(file.size));
                    thread::sleep(Duration::from_secs(delay));
                    result = read_source();
                }
                let (hash, snapshot) =
                    result.with_context(|| format!("read enrollment source {path:?}"))?;
                transfer.finish();
                drop(downloading);
                let target = format!("{destination}/{path}");
                ensure!(
                    desired
                        .get(&target)
                        .is_none_or(|locked| locked.hash() == hash),
                    "destination {target:?} is already recorded with different content; choose a different --into directory"
                );
                let pin = config.pin(&target, hash, file.size);
                let span = tracing::debug_span!("source_publish", %path, %hash);
                let _publishing = span.enter();
                tracing::debug!("publishing source");
                let progress = transfers.start_upload(path, file.size, cancelled);
                let entry = published
                    .lock()
                    .expect("enrollment publication map lock poisoned")
                    .entry(pin)
                    .or_default()
                    .clone();
                let mut done = entry.lock().expect("enrollment publication lock poisoned");
                if !*done {
                    save_file(
                        snapshot,
                        pin,
                        policy,
                        Some(remote),
                        cache,
                        lease_ref,
                        &progress,
                    )
                    .with_context(|| format!("publish enrollment source {path:?}"))?;
                    cache.acknowledge_push(pin)?;
                    *done = true;
                }
                tracing::debug!("source published");
                Ok((target, pin))
            },
            |(target, hash)| {
                next.insert(target, hash);
                Ok(())
            },
            tick,
        )?;
        transfers.summarize("files");
        ensure!(
            remote.enrollment_files(directory, &tick)? == files,
            "source directory changed during enrollment. Rerun kiste enroll"
        );
        let encoded = lock_bytes(&next, &self.config.roots)?;
        tick()?;
        self.commit_lock(encoded, BTreeMap::new())?;
        release_publication_lock(lease);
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

    fn selected_files(&self, arguments: &[String], cwd: &Path) -> Result<Files> {
        let mut selected = Files::new();
        let mut names = BTreeMap::new();
        for argument in arguments {
            let path = self.selection(argument, cwd)?;
            check_spelling(&self.files, &path)?;
            let mut scanned = LocalTree::default();
            let is_root = self.config.roots.contains(&path);
            scanned.visit(&self.files, &path, is_root)?;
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
        Ok(selected)
    }

    pub fn unprotect(&self, arguments: &[String], cwd: &Path, quiet: bool) -> Result<()> {
        for (path, hash) in self.selected_files(arguments, cwd)? {
            let (parent, name) = project_fs::split(&path);
            let parent = self
                .files
                .directory(parent, false)?
                .context("managed parent disappeared")?;
            let source = project_fs::open_at(&parent, name)?;
            let temp = worktrees::materialize(&parent, source, None, None)?;
            let mut copy = &temp.file;
            std::io::Seek::rewind(&mut copy)?;
            self.check_revision()?;
            ensure!(
                Hash::reader(copy)? == hash
                    && Hash::reader(project_fs::open_at(&parent, name)?)? == hash,
                "local file {path:?} changed during unprotect"
            );
            temp.persist(name, true)
                .with_context(|| format!("unprotect {path:?}"))?;
            if !quiet {
                eprintln!("Made writable {path}");
            }
        }
        Ok(())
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
            self.files.write(LOCKFILE, &next, true)?;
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
        jobs: u8,
        quiet: bool,
    ) -> Result<()> {
        let local = LocalTree::load(&self.files, &self.config)?;
        let mut conflicts = Vec::new();
        let mut plan = BTreeMap::new();
        let mut baseline_updates = BTreeMap::new();
        for path in self.paths(&local) {
            let b = self.baseline.files.get(path).copied();
            let l = local.files.get(path).copied();
            let d = self.desired.get(path).copied().map(FilePin::hash);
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
            check_spelling(&self.files, path)?;
            for (offset, _) in path.match_indices('/') {
                let parent = &path[..offset];
                if self
                    .files
                    .metadata(parent)?
                    .is_some_and(|meta| !meta.is_dir())
                {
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
        let writes = plan.values().filter(|(_, hash)| hash.is_some()).count();
        let worktrees = (writes != 0)
            .then(|| Worktrees::discover(&self.root))
            .flatten();
        let mut staged = BTreeMap::new();
        let mut prepared = BTreeMap::new();
        let mut whole = BTreeMap::new();
        for (path, (_, to)) in &plan {
            let Some(hash) = *to else { continue };
            let pin = self.desired[path];
            if let FilePin::Whole { size, .. } = pin {
                if !staged.contains_key(&pin) && !whole.contains_key(&pin) {
                    if content.cache.size(Object::for_pin(pin))?.is_some() {
                        staged.insert(pin, content.prepare_whole(hash, size, None)?);
                    } else {
                        whole.insert(pin, (path.as_str(), hash, size));
                    }
                }
            } else if !staged.contains_key(&pin) && !prepared.contains_key(&pin) {
                if let Some(file) = worktrees.as_ref().and_then(|trees| trees.stage(path, hash)) {
                    staged.insert(pin, file);
                } else {
                    prepared.insert(pin, (path.as_str(), content.prepare(hash)?));
                }
            }
        }
        if !whole.is_empty() {
            let store = remote()?;
            let cache = content.cache;
            let total = whole.values().try_fold(0u64, |total, (_, _, size)| {
                total
                    .checked_add(*size)
                    .context("whole-file download size overflow")
            })?;
            let transfers = Transfers::new(total, quiet);
            transfers::parallel(
                jobs,
                whole.into_iter(),
                |(pin, (path, hash, size)), _| {
                    let download = transfers.start(path, size);
                    let file = Content {
                        cache,
                        remote: &|| Ok(store),
                    }
                    .prepare_whole(hash, size, Some(&download))
                    .with_context(|| format!("download locked asset {path:?} ({hash})"))?;
                    download.finish();
                    Ok((pin, file))
                },
                |(pin, file)| {
                    staged.insert(pin, file);
                    Ok(())
                },
                || Ok(()),
            )?;
            transfers.summarize("files");
        }
        content.download_chunks(
            prepared.values().map(|(path, file)| (*path, file)),
            jobs,
            quiet,
        )?;
        for (pin, (_, prepared)) in prepared {
            let mut file = match worktrees
                .as_ref()
                .and_then(|trees| trees.temporary_file().ok())
            {
                Some(file) => file,
                None => tempfile::NamedTempFile::new_in(&self.state.directory)?,
            };
            content.write_prepared(prepared, file.as_file_mut())?;
            staged.insert(pin, file.into_file());
        }
        self.check_revision()?;
        let removed = deletes.len();
        for path in deletes {
            self.apply_sync(path, plan[path].0, None, None)?;
        }
        for dir in remove_dirs.iter().rev() {
            self.check_revision()?;
            let (parent, name) = project_fs::split(dir);
            let parent = self
                .files
                .directory(parent, false)?
                .context("managed directory parent disappeared")?;
            ensure!(
                project_fs::metadata_at(&parent, name)?.is_some_and(|m| m.is_dir()),
                "directory {dir:?} changed during sync"
            );
            parent.remove_dir(name).with_context(|| {
                format!("remove empty directory {dir:?} for file/directory transition")
            })?;
        }
        for (path, (from, to)) in &plan {
            if let Some(hash) = to {
                let pin = self.desired[path];
                self.apply_sync(
                    path,
                    *from,
                    Some(*hash),
                    Some((&staged[&pin], worktrees.as_ref(), pin)),
                )?;
            }
        }
        self.check_revision()?;
        for (path, hash) in baseline_updates {
            if self.files.hash(&path)? == hash {
                self.baseline.record(path, hash);
            }
        }
        self.state.save_baseline(&self.baseline)?;
        if !quiet && (writes != 0 || removed != 0) {
            eprintln!("Materialized {writes} files and removed {removed} files.");
        }
        Ok(())
    }

    fn apply_sync(
        &mut self,
        path: &str,
        from: Option<Hash>,
        to: Option<Hash>,
        staged: Option<(&std::fs::File, Option<&Worktrees>, FilePin)>,
    ) -> Result<()> {
        self.check_revision()?;
        check_spelling(&self.files, path)?;
        ensure!(
            self.files.hash(path)? == from,
            "local file {path:?} changed during sync"
        );
        let (parent, name) = project_fs::split(path);
        let parent = self
            .files
            .directory(parent, staged.is_some())?
            .with_context(|| format!("open parent directory for {path:?}"))?;
        let replacement = match (staged, to) {
            (Some((staged, trees, pin)), Some(hash)) => Some(worktrees::materialize(
                &parent,
                staged.try_clone()?,
                trees.map(|trees| (trees, hash)),
                matches!(pin, FilePin::Whole { .. })
                    .then(|| self.state.cache.path(Object::for_pin(pin)))
                    .as_deref()
                    .map(|path| (path, hash)),
            )?),
            _ => None,
        };
        self.baseline.pending = Some(Pending::Sync {
            path: path.to_owned(),
            from,
            to,
        });
        self.state.save_baseline(&self.baseline)?;
        self.check_revision()?;
        ensure!(
            self.files.hash(path)? == from,
            "local file {path:?} changed during sync"
        );
        if let Some(temp) = replacement {
            temp.persist(name, from.is_some()).with_context(|| format!("replace {path:?}; close applications with the file open and check Windows path length"))?;
        } else {
            parent
                .remove_file(name)
                .with_context(|| format!("remove managed file {path:?}"))?;
            project_fs::sync_dir(&parent)?;
        }
        self.baseline.pending = None;
        self.baseline.record(path.to_owned(), to);
        self.state.save_baseline(&self.baseline)
    }

    pub fn verify(&self, remote: Option<&dyn Store>, clean: bool, quiet: bool) -> Result<()> {
        if let Some(store) = remote {
            for pin in self.desired.values().copied().collect::<BTreeSet<_>>() {
                let hash = pin.hash();
                match pin {
                    FilePin::Chunked(_) => {
                        verify_remote(
                            store,
                            hash,
                            None,
                            Some(&self.state.cache),
                            &|| Ok(()),
                            None,
                            ExistingChecks::Download,
                        )?;
                    }
                    FilePin::Whole { size, .. } => {
                        verify_remote_whole(store, hash, size, &|| Ok(()))?
                    }
                }
                if !quiet {
                    eprintln!("Verified remote {}", hash.qualified());
                }
            }
            return Ok(());
        }
        let local = LocalTree::load(&self.files, &self.config)?;
        let mut mismatches: Vec<_> = self
            .desired
            .iter()
            .filter(|(path, pin)| local.files.get(*path).copied() != Some(pin.hash()))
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
        for pin in self.desired.values().copied().collect::<BTreeSet<_>>() {
            if self.state.cache.size(Object::for_pin(pin))?.is_some() {
                match pin {
                    FilePin::Chunked(hash) => content.materialize(hash, std::io::sink())?,
                    FilePin::Whole { hash, size } => {
                        content.prepare_whole(hash, size, None)?;
                    }
                }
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
