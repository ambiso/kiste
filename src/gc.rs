use crate::{
    config::{CONFIG_LIMIT, Config},
    content::{ExistingChecks, verify_remote, verify_remote_whole},
    fsutil,
    model::{CONFIG, FilePin, Hash, LOCK_LIMIT, LOCKFILE, parse_lock},
    storage::{Interrupted, Kind, Lease, Listed, Object, Store, dav, local::Local},
    workspace::Workspace,
};
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime},
};

const MAX_REVISIONS: usize = 100_000;
const MAX_OBJECTS: usize = 2_000_000;
const RECOVERY_WINDOW: Duration = Duration::from_secs(150);

pub struct Options<'a> {
    pub roots: &'a [PathBuf],
    pub git_refs: &'a [String],
    pub execute: bool,
    pub maintenance: bool,
    pub allow_unlocked: bool,
    pub grace_hours: u32,
    pub report: Option<&'a Path>,
    pub allow_http: bool,
    pub quiet: bool,
    pub json: bool,
}

#[derive(Serialize)]
struct Roots {
    lockfiles: Vec<PathBuf>,
    git_refs: BTreeMap<String, String>,
    git_commits_scanned: usize,
    distinct_lockfiles: usize,
    #[serde(skip)]
    files: BTreeSet<FilePin>,
}

#[derive(Serialize)]
struct Plan {
    version: u32,
    storage: String,
    roots: Roots,
    cutoff_unix_seconds: u64,
    retained_files: usize,
    retained_chunks: usize,
    reclaimable_bytes: u64,
    candidates: Vec<Listed>,
}

fn add_root(
    roots: &mut Roots,
    seen: &mut BTreeSet<(Hash, Hash)>,
    options: &Options<'_>,
    workspace: &Workspace,
    config: &[u8],
    lock: &[u8],
) -> Result<()> {
    if !seen.insert((Hash::bytes(config), Hash::bytes(lock))) {
        return Ok(());
    }
    let config = Config::parse(config, options.allow_http)?;
    ensure!(
        workspace
            .config
            .storage
            .retains_history_from(&config.storage),
        "retention root storage differs from kiste.ncl"
    );
    roots
        .files
        .extend(parse_lock(lock, &config.roots)?.into_values());
    roots.distinct_lockfiles += 1;
    Ok(())
}

fn roots(
    workspace: &Workspace,
    options: &Options<'_>,
    tick: &dyn Fn() -> Result<()>,
) -> Result<Roots> {
    ensure!(
        !options.roots.is_empty() || !options.git_refs.is_empty(),
        "specify historical retention roots with --root or --git-ref"
    );
    workspace.check_revision()?;
    let mut result = Roots {
        lockfiles: vec![workspace.root.join(LOCKFILE)],
        git_refs: BTreeMap::new(),
        git_commits_scanned: 0,
        distinct_lockfiles: 0,
        files: BTreeSet::new(),
    };
    let mut seen = BTreeSet::new();
    add_root(
        &mut result,
        &mut seen,
        options,
        workspace,
        &workspace.config_raw,
        &workspace.lock_raw,
    )?;
    for path in options.roots {
        tick()?;
        let dir = path
            .parent()
            .context("root lockfile needs a parent directory")?;
        let lock = fsutil::read(path, LOCK_LIMIT)?;
        let config = fsutil::read(&dir.join(CONFIG), CONFIG_LIMIT).with_context(|| {
            format!("retention root {} needs a sibling {CONFIG}", path.display())
        })?;
        add_root(&mut result, &mut seen, options, workspace, &config, &lock)
            .with_context(|| format!("validate retention root {}", path.display()))?;
        result.lockfiles.push(path.to_owned());
    }
    if !options.git_refs.is_empty() {
        scan_git(workspace, options, &mut result, &mut seen, tick)?;
    }
    Ok(result)
}

fn git(root: &Path, args: &[&str], limit: usize) -> Result<Vec<u8>> {
    let mut child = Command::new("git")
        .arg("--no-replace-objects")
        .args(args)
        .current_dir(root)
        .env("GIT_NO_LAZY_FETCH", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .context("start Git retention scan")?;
    let bytes = fsutil::read_limited(child.stdout.take().context("missing Git output")?, limit);
    if bytes.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    let bytes = bytes?;
    ensure!(
        status.success(),
        "Git retention scan failed during {}",
        args[0]
    );
    Ok(bytes)
}

fn exact_git_hash(hash: &str) -> Result<&str> {
    ensure!(
        matches!(hash.len(), 40 | 64) && hash.bytes().all(|b| b.is_ascii_hexdigit()),
        "unexpected Git object ID"
    );
    Ok(hash)
}

fn scan_git(
    workspace: &Workspace,
    options: &Options<'_>,
    roots: &mut Roots,
    seen: &mut BTreeSet<(Hash, Hash)>,
    tick: &dyn Fn() -> Result<()>,
) -> Result<()> {
    let dir = &workspace.root;
    ensure!(
        git(dir, &["rev-parse", "--is-shallow-repository"], 64)? == b"false\n",
        "shallow or incomplete Git history; supply complete exported roots"
    );
    let prefix = String::from_utf8(git(dir, &["rev-parse", "--show-prefix"], 4096)?)?;
    let prefix = prefix
        .strip_suffix('\n')
        .context("invalid Git project prefix")?;
    let config_path = format!("{prefix}{CONFIG}");
    let lock_path = format!("{prefix}{LOCKFILE}");
    for reference in options.git_refs {
        tick()?;
        let revision = format!("{reference}^{{commit}}");
        let id = String::from_utf8(git(
            dir,
            &["rev-parse", "--verify", "--end-of-options", &revision],
            128,
        )?)?;
        roots
            .git_refs
            .insert(reference.clone(), exact_git_hash(id.trim())?.to_owned());
    }
    let mut args = vec!["rev-list"];
    args.extend(roots.git_refs.values().map(String::as_str));
    args.push("--");
    let revisions = String::from_utf8(git(dir, &args, MAX_REVISIONS * 65)?)?;
    let mut blobs = BTreeSet::new();
    for revision in revisions.lines() {
        tick()?;
        roots.git_commits_scanned += 1;
        ensure!(
            roots.git_commits_scanned <= MAX_REVISIONS,
            "Git scan exceeds {MAX_REVISIONS} revisions; supply exported roots"
        );
        let revision = exact_git_hash(revision)?;
        let raw = git(
            dir,
            &[
                "ls-tree",
                "--full-tree",
                "-z",
                revision,
                "--",
                &format!(":(literal){config_path}"),
                &format!(":(literal){lock_path}"),
            ],
            16 * 1024,
        )?;
        let mut config_blob = None;
        let mut lock_blob = None;
        for entry in std::str::from_utf8(&raw)?.split_terminator('\0') {
            let (fields, name) = entry
                .split_once('\t')
                .context("invalid git ls-tree entry")?;
            let mut fields = fields.split(' ');
            ensure!(
                matches!(fields.next(), Some("100644" | "100755")) && fields.next() == Some("blob"),
                "unsupported Git retention root type in {revision}"
            );
            let oid = exact_git_hash(fields.next().context("missing Git blob id")?)?;
            if name == config_path {
                ensure!(
                    config_blob.replace(oid).is_none(),
                    "duplicate Git config entry"
                );
            } else if name == lock_path {
                ensure!(
                    lock_blob.replace(oid).is_none(),
                    "duplicate Git lockfile entry"
                );
            } else {
                bail!("unexpected Git retention root path");
            }
        }
        match (config_blob, lock_blob) {
            (None, None) => {}
            (Some(config), Some(lock)) => {
                if blobs.insert((config.to_owned(), lock.to_owned())) {
                    let cfg = git(dir, &["cat-file", "blob", config], CONFIG_LIMIT)?;
                    let raw = git(dir, &["cat-file", "blob", lock], LOCK_LIMIT)?;
                    add_root(roots, seen, options, workspace, &cfg, &raw).with_context(|| {
                        format!("validate retention root in Git commit {revision}")
                    })?;
                }
            }
            _ => bail!("Git commit {revision} has an incomplete Kiste config and lockfile pair"),
        }
    }
    Ok(())
}

fn plan(
    store: &dyn Store,
    workspace: &Workspace,
    options: &Options<'_>,
    cutoff: SystemTime,
    approved: Option<&BTreeSet<Object>>,
    tick: &dyn Fn() -> Result<()>,
) -> Result<Plan> {
    let roots = roots(workspace, options, tick)?;
    tick()?;
    let mut inventory = store.inventory(tick)?;
    ensure!(
        inventory.len() <= MAX_OBJECTS,
        "inventory exceeds supported GC size"
    );
    inventory.sort_unstable_by_key(|entry| entry.object);
    ensure!(
        inventory
            .windows(2)
            .all(|window| window[0].object != window[1].object),
        "duplicate canonical object in GC listing"
    );
    let listed: BTreeSet<_> = inventory.iter().map(|item| item.object).collect();
    let mut retained_files = BTreeSet::new();
    let mut retained_whole = BTreeSet::new();
    for &pin in &roots.files {
        match pin {
            FilePin::Chunked(hash) => {
                retained_files.insert(hash);
            }
            FilePin::Whole { hash, size } => {
                ensure!(
                    listed.contains(&Object::for_pin(pin)),
                    "retained whole file {hash} missing from the object listing"
                );
                verify_remote_whole(store, hash, size, tick)?;
                retained_whole.insert(hash);
            }
        }
    }
    let mut retained_chunks = BTreeSet::new();
    for item in &inventory {
        if item.object.kind == Kind::File
            && (item.modified >= cutoff
                || approved.is_some_and(|original| !original.contains(&item.object)))
        {
            retained_files.insert(item.object.hash);
        }
    }
    for hash in &retained_files {
        ensure!(
            listed.contains(&Object {
                kind: Kind::File,
                hash: *hash
            }),
            "retained file descriptor {hash} missing from the object listing"
        );
        let descriptor = verify_remote(
            store,
            *hash,
            None,
            None,
            tick,
            None,
            ExistingChecks::Download,
        )?;
        for chunk in descriptor.chunks {
            ensure!(
                listed.contains(&Object {
                    kind: Kind::Chunk,
                    hash: chunk.sha256
                }),
                "retained chunk {} missing from the object listing",
                chunk.sha256
            );
            retained_chunks.insert(chunk.sha256);
        }
    }
    let mut reclaimable_bytes = 0u64;
    let mut candidates = Vec::new();
    for item in inventory {
        let retained = match item.object.kind {
            Kind::File => retained_files.contains(&item.object.hash),
            Kind::Chunk => retained_chunks.contains(&item.object.hash),
            Kind::Whole => retained_whole.contains(&item.object.hash),
        };
        if !retained && item.modified < cutoff {
            reclaimable_bytes = reclaimable_bytes
                .checked_add(item.size)
                .context("GC candidate size overflow")?;
            candidates.push(item);
        }
    }
    Ok(Plan {
        version: 1,
        storage: workspace.effective_storage.identity().replace('\0', " / "),
        roots,
        cutoff_unix_seconds: cutoff.duration_since(SystemTime::UNIX_EPOCH)?.as_secs(),
        retained_files: retained_files.len() + retained_whole.len(),
        retained_chunks: retained_chunks.len(),
        reclaimable_bytes,
        candidates,
    })
}

fn report(plan: &Plan, workspace: &Workspace, options: &Options<'_>) -> Result<PathBuf> {
    let path = options
        .report
        .map(Path::to_owned)
        .unwrap_or_else(|| workspace.state.directory.join("gc-plan.json"));
    if options.report.is_some() {
        ensure!(
            fsutil::check_path(&path)?.is_none(),
            "report path already exists; select a new output path"
        );
    }
    let mut json = serde_json::to_vec_pretty(plan)?;
    json.push(b'\n');
    fsutil::atomic_write(&path, json.as_slice(), options.report.is_none())?;
    Ok(path)
}

fn release(lease: Option<Box<dyn Lease + '_>>, result: Result<()>) -> Result<()> {
    match (result, lease) {
        (Ok(()), Some(lease)) => {
            if let Err(err) = lease.release() {
                eprintln!(
                    "GC sweep completed. WebDAV unlock could not be confirmed. The lease expires automatically. {err:#}"
                );
            }
            Ok(())
        }
        (Err(error), Some(lease)) => {
            let _ = lease.release();
            Err(error)
        }
        (result, None) => result,
    }
}

pub fn remote(store: &dyn Store, workspace: &Workspace, options: Options<'_>) -> Result<()> {
    ensure!(
        !options.execute || options.maintenance,
        "remote deletion requires --maintenance after coordinating all writers, collecting all roots, and verifying a backup"
    );
    ensure!(
        !options.roots.is_empty() || !options.git_refs.is_empty(),
        "specify historical retention roots with --root or --git-ref"
    );
    let cutoff = SystemTime::now()
        .checked_sub(Duration::from_secs(u64::from(options.grace_hours) * 3600))
        .context("invalid GC grace interval")?;
    if !options.execute {
        let plan = plan(store, workspace, &options, cutoff, None, &|| Ok(()))?;
        let path = report(&plan, workspace, &options)?;
        show(&plan, &path, &options)?;
        return Ok(());
    }
    let mut approved: Option<BTreeSet<Object>> = None;
    let mut original_store = None;
    let mut reported = false;
    let mut deleted = 0usize;
    let mut recovering = None;
    let mut delay = Duration::from_secs(1);
    loop {
        let attempt = (|| {
            let lease = store.lock_for_gc()?;
            ensure!(
                lease.is_some() || options.allow_unlocked,
                "storage does not support enforced WebDAV locking; coordinated maintenance also requires --allow-unlocked"
            );
            let tick = || lease.as_deref().map_or(Ok(()), Lease::check);
            let result = (|| {
                let stamp = store.publication_stamp()?;
                if let Some((was_locked, original)) = original_store {
                    ensure!(
                        was_locked == lease.is_some(),
                        "storage locking capability changed during GC; restart coordinated maintenance"
                    );
                    ensure!(
                        original == stamp,
                        "another client started publishing during GC; refresh all retention roots before running GC again"
                    );
                } else {
                    original_store = Some((lease.is_some(), stamp));
                }
                let plan = plan(store, workspace, &options, cutoff, approved.as_ref(), &tick)?;
                let path = if reported && options.report.is_some() {
                    options.report.context("missing GC report path")?.to_owned()
                } else {
                    report(&plan, workspace, &options)?
                };
                if !reported {
                    show(&plan, &path, &options)?;
                    reported = true;
                }
                let first_plan = approved.get_or_insert_with(|| {
                    plan.candidates.iter().map(|item| item.object).collect()
                });
                workspace.check_revision()?;
                for item in &plan.candidates {
                    if first_plan.contains(&item.object) {
                        tick()?;
                        store.delete(item, lease.as_deref())?;
                        deleted += 1;
                        // A later interruption gets its own budget once sweeping has resumed.
                        recovering = None;
                        delay = Duration::from_secs(1);
                    }
                }
                Ok(())
            })();
            release(lease, result)
        })();
        match attempt {
            Ok(()) => {
                if !options.quiet {
                    eprintln!("GC completed with {deleted} confirmed deletions.");
                }
                return Ok(());
            }
            Err(err) => {
                if err.downcast_ref::<Interrupted>().is_some() {
                    recovering.get_or_insert_with(|| Instant::now() + RECOVERY_WINDOW);
                } else if !dav::is_busy(&err) || recovering.is_none() {
                    return Err(err).context(format!(
                        "remote GC stopped after {deleted} confirmed deletions"
                    ));
                }
                let deadline = recovering.context("missing GC recovery deadline")?;
                if Instant::now() + delay >= deadline {
                    return Err(err).context(format!("remote GC stopped after {deleted} confirmed deletions; rerun with the same retention roots to rescan and continue"));
                }
                if !options.quiet {
                    eprintln!(
                        "GC paused after {deleted} confirmed deletions: {err:#}. Retrying with a fresh lock and mark phase."
                    );
                }
                thread::sleep(delay);
                delay = (2 * delay).min(Duration::from_secs(8));
            }
        }
    }
}

fn show(plan: &Plan, path: &Path, options: &Options<'_>) -> Result<()> {
    if options.json {
        println!("{}", serde_json::to_string_pretty(plan)?);
    } else if !options.quiet {
        println!("GC plan saved to {}", path.display());
        println!(
            "{} lockfile snapshots, {} retained descriptors, {} referenced chunks, {} candidates, {} encoded bytes",
            plan.roots.distinct_lockfiles,
            plan.retained_files,
            plan.retained_chunks,
            plan.candidates.len(),
            plan.reclaimable_bytes
        );
    }
    Ok(())
}

pub fn local(workspace: &Workspace, execute: bool, quiet: bool) -> Result<()> {
    #[cfg(windows)]
    crate::worktrees::prune(&workspace.root, execute, quiet)?;
    let cache = &workspace.state.cache;
    let pending = cache.pending_objects()?;
    let path = &cache.objects;
    if fsutil::check_path(path)?.is_none() {
        if !quiet {
            println!("This store's local cache is empty.");
        }
        return Ok(());
    }
    if !pending.is_empty() {
        let inventory = Local::inventory_at(path, &|| Ok(()))?;
        let mut count = 0;
        for entry in inventory {
            if !pending.contains(&entry.object) {
                if execute {
                    cache.remove(entry.object)?;
                }
                count += 1;
            }
        }
        if !quiet {
            let action = if execute { "Pruned" } else { "Can prune" };
            println!(
                "{action} {count} cached objects. Retaining {} unpublished objects.",
                pending.len()
            );
        }
        return Ok(());
    }
    if execute {
        fs::remove_dir_all(path).with_context(|| format!("prune {}", path.display()))?;
        if !quiet {
            println!(
                "Pruned {}. Future materialization may need the remote store.",
                path.display()
            );
        }
    } else if !quiet {
        println!(
            "Disposable cache at {}. Use --execute to prune it. Future materialization may need the remote store.",
            path.display()
        );
    }
    Ok(())
}
