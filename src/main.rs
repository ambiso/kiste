#![forbid(unsafe_code)]

mod auth;
mod config;
mod content;
mod du;
mod fsutil;
mod gc;
mod model;
mod project_fs;
mod state;
mod storage;
mod transfers;
mod update;
mod workspace;
mod worktrees;

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Parser, Subcommand};
use config::{Config, Storage, nickel_string};
use model::{CONFIG, LOCKFILE, Pins, lock_bytes};
use project_fs::ProjectDir;
use std::{
    cell::OnceCell,
    env,
    path::{Path, PathBuf},
    process::ExitCode,
};
use storage::{Store, dav::Dav, local::Local};
use workspace::Workspace;

#[derive(Parser)]
#[command(
    version,
    about = "Content-addressed assets for version-controlled projects"
)]
struct Cli {
    #[arg(long, global = true, value_name = "PATH")]
    project: Option<PathBuf>,

    #[arg(
        long,
        global = true,
        help = "Use only the workspace and verified local cache"
    )]
    offline: bool,

    #[arg(long, global = true)]
    non_interactive: bool,

    #[arg(long, global = true)]
    quiet: bool,

    #[arg(
        long,
        global = true,
        help = "Allow a loopback HTTP storage URL for testing"
    )]
    allow_local_http: bool,

    #[arg(
        long,
        global = true,
        help = "Approve the configured storage location for this project"
    )]
    trust_store: bool,

    #[arg(
        long,
        global = true,
        help = "Read storage credentials as JSON from stdin"
    )]
    credentials_stdin: bool,

    #[arg(
        long,
        global = true,
        value_name = "SHARE_PATH",
        help = "Override the account-specific share mount path"
    )]
    directory: Option<String>,

    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Check for or install a newer Kiste release.
    Update {
        #[arg(long, help = "Report whether a newer release is available")]
        check: bool,
    },
    /// Create kiste.ncl and an empty kiste.lock.
    Init(Init),
    /// Save credentials for the configured storage.
    Login,
    /// Forget saved credentials for the configured storage.
    Logout,
    /// Print the configured Nextcloud folder's server-assigned file ID.
    FolderId,
    /// Record selected files or directories in the local cache and kiste.lock.
    Add {
        #[arg(required = true)]
        paths: Vec<String>,
        #[arg(
            long,
            help = "Allow recording unchanged files from an earlier checkout"
        )]
        allow_stale: bool,
        #[arg(
            long,
            conflicts_with = "offline",
            help = "Publish verified objects before updating kiste.lock"
        )]
        to_remote: bool,
    },
    /// Publish the files pinned by the current kiste.lock.
    Push {
        #[arg(short = 'j', long, default_value_t = 4, value_parser = clap::value_parser!(u8).range(1..=16), help = "Maximum number of files to verify or publish concurrently")]
        jobs: u8,
        #[arg(
            long,
            help = "Check that existing objects are present without verifying their contents"
        )]
        skip_verify_existing: bool,
    },
    /// Record existing files from a WebDAV collection in kiste.lock.
    Enroll {
        #[arg(
            value_name = "REMOTE_SUBDIR",
            help = "Source path within the configured collection"
        )]
        source: Option<String>,
        #[arg(
            long,
            value_name = "MANAGED_PATH",
            help = "Project-relative destination. Defaults to the only managed root."
        )]
        into: Option<String>,
        #[command(flatten)]
        downloads: DownloadOptions,
    },
    /// Remove selected references from kiste.lock and retain working files.
    Rm {
        #[arg(required = true)]
        paths: Vec<String>,
    },
    /// Materialize the current lockfile while preserving unrecorded changes.
    Sync {
        #[arg(long, help = "Restore locked files that were deleted locally")]
        restore_missing: bool,
        #[command(flatten)]
        downloads: DownloadOptions,
    },
    /// Give selected assets independent writable copies.
    Unprotect {
        #[arg(required = true)]
        paths: Vec<String>,
    },
    /// Show workspace differences and untracked files.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Show the size of locked assets before and after deduplication and compression.
    Du,
    /// Verify working files and their cached content, or fully verify the remote objects.
    Verify {
        #[arg(long, conflicts_with = "clean")]
        remote: bool,
        #[arg(long, help = "Fail if configured roots contain untracked files")]
        clean: bool,
    },
    /// Preview or execute local cache pruning or remote mark-and-sweep.
    Gc(Gc),
}

#[derive(Args)]
struct DownloadOptions {
    #[arg(short = 'j', long, default_value_t = 4, value_parser = clap::value_parser!(u8).range(1..=16), help = "Maximum number of concurrent transfers")]
    jobs: u8,
}

#[derive(Args)]
#[command(
    subcommand_value_name = "BACKEND",
    subcommand_help_heading = "Storage backends"
)]
struct Init {
    #[arg(long, global = true, value_name = "PATH", default_value = "assets")]
    root: Vec<String>,
    #[arg(long, global = true)]
    storage_id: Option<String>,
    #[command(subcommand)]
    backend: InitBackend,
}

#[derive(Subcommand)]
enum InitBackend {
    /// Use a shared folder on a Nextcloud server.
    Nextcloud {
        #[arg(
            long,
            value_name = "HOST_OR_URL",
            help = "Nextcloud host or URL. A bare host uses HTTPS."
        )]
        server: String,
        #[arg(
            long,
            value_name = "SHARE_PATH",
            required_unless_present = "remote_file_id"
        )]
        remote_directory: Option<String>,
        #[arg(
            long,
            value_name = "FILE_ID",
            help = "Resolve the folder by its Nextcloud file ID"
        )]
        remote_file_id: Option<String>,
    },
    /// Use an existing WebDAV collection.
    Webdav {
        #[arg(
            long,
            value_name = "COLLECTION_URL",
            help = "Full HTTPS URL of the WebDAV collection"
        )]
        url: String,
    },
    /// Use an existing filesystem directory separate from the project.
    Local {
        #[arg(value_name = "PATH")]
        store_path: PathBuf,
    },
}

#[derive(Args)]
struct Gc {
    #[arg(long, conflicts_with = "remote", required_unless_present = "remote")]
    local: bool,
    #[arg(long, conflicts_with = "local", required_unless_present = "local")]
    remote: bool,
    #[arg(long)]
    execute: bool,
    #[arg(long, requires_all = ["remote", "execute"], help = "Confirm coordinated maintenance, complete retention roots, and a verified backup")]
    maintenance: bool,
    #[arg(long, requires_all = ["remote", "execute", "maintenance"], help = "Permit deletion if the server demonstrably lacks enforced locks")]
    allow_unlocked: bool,
    #[arg(long = "root", value_name = "LOCKFILE", requires = "remote")]
    roots: Vec<PathBuf>,
    #[arg(long = "git-ref", value_name = "REF", requires = "remote")]
    git_refs: Vec<String>,
    #[arg(long, value_name = "HOURS", default_value_t = 24, requires = "remote")]
    grace_hours: u32,
    #[arg(long, value_name = "PATH", requires = "remote")]
    report: Option<PathBuf>,
    #[arg(long, requires = "remote")]
    json: bool,
}

fn init(cwd: &Path, cli: &Cli, options: &Init) -> Result<()> {
    let root = cwd
        .join(cli.project.as_deref().unwrap_or(cwd))
        .canonicalize()
        .context("resolve project location")?;
    ensure!(root.is_dir(), "the project path must be a directory");
    let storage_id = options
        .storage_id
        .as_ref()
        .map(|id| format!("    id = {},\n", nickel_string(id)))
        .unwrap_or_default();
    let storage = match &options.backend {
        InitBackend::Local { store_path } => {
            let directory = cwd
                .join(store_path)
                .canonicalize()
                .context("resolve local storage path; create the directory first")?;
            Local::new(&directory, &root)?;
            let directory = directory
                .to_str()
                .context("local store path must be UTF-8")?;
            format!(
                "    type = 'local,\n    directory = {},\n",
                nickel_string(directory)
            )
        }
        InitBackend::Nextcloud {
            server,
            remote_directory,
            remote_file_id,
        } => {
            let server = if server.contains("://") {
                server.clone()
            } else {
                format!("https://{server}")
            };
            let mut fields = format!(
                "    type = 'nextcloud,\n    server = {},\n",
                nickel_string(&server)
            );
            if let Some(directory) = remote_directory {
                fields.push_str(&format!("    directory = {},\n", nickel_string(directory)));
            }
            if let Some(id) = remote_file_id {
                fields.push_str(&format!("    file_id = {},\n", nickel_string(id)));
            }
            fields
        }
        InitBackend::Webdav { url } => {
            format!("    type = 'webdav,\n    url = {},\n", nickel_string(url))
        }
    };
    let roots = options
        .root
        .iter()
        .map(|root| nickel_string(root))
        .collect::<Vec<_>>()
        .join(", ");
    let source = format!(
        "{{\n  version = 1,\n  roots = [{roots}],\n  storage = {{\n{storage}{storage_id}  }},\n  chunking = {{ min = \"1 MiB\", avg = \"4 MiB\", max = \"16 MiB\" }},\n  compression = 'zstd,\n}}\n"
    );
    let config = Config::parse(source.as_bytes(), cli.allow_local_http)?;
    let identity = config.storage.identity();
    let _state = state::State::open(&root, &format!("{identity}\0{identity}"), false)?;
    let files = ProjectDir::open(&root)?;
    ensure!(
        files.metadata(CONFIG)?.is_none() && files.metadata(LOCKFILE)?.is_none(),
        "{CONFIG} or {LOCKFILE} already exists"
    );
    files.write(LOCKFILE, &lock_bytes(&Pins::new(), &config.roots)?, false)?;
    files
        .write(CONFIG, source.as_bytes(), false)
        .with_context(|| format!("write {CONFIG}; an empty {LOCKFILE} was created"))?;
    if !cli.quiet {
        println!("Initialized {CONFIG} and {LOCKFILE} in {}", root.display());
        println!("Add managed roots to .gitignore, then track {CONFIG} and {LOCKFILE}.");
        for path in config.roots {
            println!("  /{}/", path.replace('[', "\\[").replace(']', "\\]"));
        }
        if matches!(
            config.storage,
            Storage::Nextcloud { .. } | Storage::Webdav { .. }
        ) {
            println!("Make the configured collection available before publishing assets.");
            println!("Run kiste enroll to record any files already in that collection.");
        }
    }
    Ok(())
}

fn remote<'a>(
    cell: &'a OnceCell<Box<dyn Store>>,
    effective: &Storage,
    cli: &Cli,
    project: &Path,
    trust_path: &Path,
) -> Result<&'a dyn Store> {
    ensure!(
        !cli.offline,
        "required content is unavailable in the verified cache or the command requires storage access; retry without --offline"
    );
    if cell.get().is_none() {
        if !matches!(effective, Storage::Local { .. }) {
            auth::trust(
                trust_path,
                effective,
                !cli.non_interactive && !cli.credentials_stdin,
                cli.trust_store,
            )?;
        }
        let store: Box<dyn Store> = match effective {
            Storage::Local { directory, .. } => Box::new(Local::new(directory, project)?),
            Storage::Webdav { url, .. } => {
                let credentials = if cli.credentials_stdin {
                    Some(auth::BasicCredentials::from_stdin()?)
                } else {
                    auth::BasicCredentials::stored(url)?
                };
                let store = Dav::webdav(auth::client()?, url.clone(), credentials);
                store.check_collection()?;
                Box::new(store)
            }
            Storage::Nextcloud {
                server,
                directory,
                file_id,
                ..
            } => {
                let client = auth::client()?;
                let credentials = if cli.credentials_stdin {
                    auth::Credentials::from_stdin(server, cli.allow_local_http, &client)?
                } else {
                    match auth::stored(server, cli.allow_local_http)? {
                        Some(creds) => creds,
                        None if !cli.non_interactive => {
                            auth::login(server, cli.allow_local_http, &client)?
                        }
                        None => bail!(
                            "no Nextcloud credential; run kiste login interactively or use --credentials-stdin"
                        ),
                    }
                };
                Box::new(Dav::nextcloud(
                    client,
                    credentials,
                    directory.as_deref(),
                    file_id.as_deref(),
                    cli.directory.is_some(),
                )?)
            }
        };
        let _ = cell.set(store);
    }
    Ok(cell.get().context("missing storage connection")?.as_ref())
}

fn run(cli: Cli) -> Result<()> {
    if let Action::Update { check } = &cli.command {
        ensure!(!cli.offline, "checking for updates requires network access");
        return update::run(*check, cli.quiet);
    }
    let cwd = env::current_dir()?.canonicalize()?;
    if let Action::Init(options) = &cli.command {
        return init(&cwd, &cli, options);
    }
    if let Action::Gc(options) = &cli.command
        && options.remote
    {
        ensure!(
            !options.execute || options.maintenance,
            "remote deletion requires --maintenance after coordinating all writers, collecting all roots, and verifying a backup"
        );
        ensure!(
            !options.roots.is_empty() || !options.git_refs.is_empty(),
            "specify historical retention roots with --root or --git-ref"
        );
    }
    let push_progress = matches!(&cli.command, Action::Push { .. })
        .then(|| transfers::PushProgress::new(cli.quiet));
    let root = config::discover(&cwd, cli.project.as_deref())?;
    let exclusive_cache = matches!(
        &cli.command,
        Action::Gc(Gc {
            local: true,
            execute: true,
            ..
        })
    );
    let mut workspace = Workspace::open(
        root.clone(),
        cli.allow_local_http,
        cli.directory.as_deref(),
        exclusive_cache,
    )?;
    let effective = workspace.effective_storage.clone();
    let trust_path = workspace.state.trust.clone();
    let cell = OnceCell::new();
    let remote = || remote(&cell, &effective, &cli, &root, &trust_path);
    match &cli.command {
        Action::Update { .. } => unreachable!("handled update before loading the workspace"),
        Action::Init(_) => unreachable!("handled init before loading the workspace"),
        Action::Login => {
            ensure!(!cli.offline, "login requires storage access");
            match &effective {
                Storage::Nextcloud { server, .. } => {
                    ensure!(
                        !cli.non_interactive && !cli.credentials_stdin,
                        "Nextcloud browser login requires an interactive session"
                    );
                    auth::trust(&trust_path, &effective, true, cli.trust_store)?;
                    auth::login(server, cli.allow_local_http, &auth::client()?)?;
                }
                Storage::Webdav { url, .. } => {
                    ensure!(
                        cli.credentials_stdin,
                        "run kiste login --credentials-stdin with a JSON object containing username and password"
                    );
                    auth::trust(&trust_path, &effective, false, cli.trust_store)?;
                    let credentials = auth::BasicCredentials::from_stdin()?;
                    Dav::webdav(auth::client()?, url.clone(), Some(credentials.clone()))
                        .check_collection()?;
                    credentials.save(url)?;
                }
                Storage::Local { .. } => bail!("login is available for network storage"),
            }
            if !cli.quiet {
                println!("Saved the storage credential.");
            }
            Ok(())
        }
        Action::Logout => {
            match &effective {
                Storage::Nextcloud { server, .. } => auth::logout(server)?,
                Storage::Webdav { url, .. } => auth::BasicCredentials::logout(url)?,
                Storage::Local { .. } => bail!("logout is available for network storage"),
            }
            if !cli.quiet {
                println!("Forgot the local storage credential.");
            }
            Ok(())
        }
        Action::FolderId => {
            ensure!(
                matches!(effective, Storage::Nextcloud { .. }),
                "folder IDs are available for Nextcloud storage"
            );
            println!("{}", remote()?.folder_id()?);
            Ok(())
        }
        Action::Add {
            paths,
            allow_stale,
            to_remote,
        } => workspace.add(
            paths,
            &cwd,
            *allow_stale,
            to_remote.then(remote).transpose()?,
            cli.quiet,
        ),
        Action::Push { .. } if workspace.desired.is_empty() => Ok(()),
        Action::Push {
            jobs,
            skip_verify_existing,
        } => {
            use std::sync::{
                Arc,
                atomic::{AtomicBool, Ordering},
            };
            let interrupted = Arc::new(AtomicBool::new(false));
            let on_interrupt = interrupted.clone();
            ctrlc::set_handler(move || {
                if on_interrupt.swap(true, Ordering::Relaxed) {
                    std::process::exit(130);
                }
            })
            .context("install Ctrl-C handler")?;
            let progress = push_progress.expect("push progress");
            progress.phase("Connecting to storage");
            let result = remote().and_then(|remote| {
                workspace.push(
                    remote,
                    *jobs,
                    *skip_verify_existing,
                    &interrupted,
                    &progress,
                )
            });
            drop(progress);
            if result.is_err() && interrupted.load(Ordering::Relaxed) {
                return Err(PushInterrupted.into());
            }
            result?;
            if !cli.quiet {
                let action = if *skip_verify_existing {
                    "Confirmed"
                } else {
                    "Verified"
                };
                eprintln!("{action} {} files in storage.", workspace.desired.len());
            }
            Ok(())
        }
        Action::Enroll {
            source,
            into,
            downloads,
        } => workspace.enroll(
            source.as_deref(),
            into.as_deref(),
            &remote,
            downloads.jobs,
            cli.quiet,
        ),
        Action::Rm { paths } => workspace.remove(paths, &cwd),
        Action::Sync {
            restore_missing,
            downloads,
        } => workspace.sync(&remote, *restore_missing, downloads.jobs, cli.quiet),
        Action::Unprotect { paths } => workspace.unprotect(paths, &cwd, cli.quiet),
        Action::Status { json } => workspace.status(*json, cli.quiet),
        Action::Du => du::print(&workspace, (!cli.offline).then_some(&remote)),
        Action::Verify { remote: true, .. } => workspace.verify(Some(remote()?), false, cli.quiet),
        Action::Verify { clean, .. } => workspace.verify(None, *clean, cli.quiet),
        Action::Gc(options) if options.local => gc::local(&workspace, options.execute, cli.quiet),
        Action::Gc(options) => {
            let roots: Vec<_> = options.roots.iter().map(|path| cwd.join(path)).collect();
            let report = options.report.as_ref().map(|path| cwd.join(path));
            gc::remote(
                remote()?,
                &workspace,
                gc::Options {
                    roots: &roots,
                    git_refs: &options.git_refs,
                    execute: options.execute,
                    maintenance: options.maintenance,
                    allow_unlocked: options.allow_unlocked,
                    grace_hours: options.grace_hours,
                    report: report.as_deref(),
                    allow_http: cli.allow_local_http,
                    quiet: cli.quiet,
                    json: options.json,
                },
            )
        }
    }
}

#[derive(Debug)]
struct PushInterrupted;

impl std::fmt::Display for PushInterrupted {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("push interrupted; rerun kiste push to resume")
    }
}

impl std::error::Error for PushInterrupted {}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let filter = if cli.quiet {
        tracing_subscriber::EnvFilter::new("off")
    } else {
        tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"))
    };
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(transfers::TraceWriter::default)
        .init();
    if let Err(err) = run(cli) {
        eprintln!("kiste: {err:#}");
        if err.is::<PushInterrupted>() {
            ExitCode::from(130)
        } else {
            ExitCode::FAILURE
        }
    } else {
        ExitCode::SUCCESS
    }
}
