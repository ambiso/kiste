![WARN: LLM GENERATED](https://img.shields.io/badge/WARN-LLM%20GENERATED-FF6347)

# Kiste

Kiste stores large project assets in Nextcloud, a WebDAV collection, or a separate filesystem directory. Track `kiste.ncl` and `kiste.lock` in Git or Jujutsu and ignore the managed directories. Each revision of the lockfile identifies the exact assets for that revision.

`kiste add` records assets in the local cache and updates the lockfile. `kiste push` publishes the locked content to storage. SHA-256 addresses the original bytes, and FastCDC splits files into chunks. Kiste uses zstd by default and stores a chunk raw when compression would increase its size. `kiste sync` restores verified files from the local cache or configured storage and preserves edits you have yet to record.

## Install on Windows

Once the first stable release is published, paste this single line into PowerShell on x86-64 Windows.

```powershell
irm https://github.com/ambiso/kiste/releases/latest/download/install-kiste.ps1 | iex
```

This runs the PowerShell installer from the latest stable GitHub release. It verifies `kiste.exe` against the GitHub release digest, puts it in `%LOCALAPPDATA%\Kiste\bin`, and adds the directory to your user PATH. Run `kiste sync` from an existing project checkout. [Installer source](scripts/install-kiste.ps1) · [Kiste releases](https://github.com/ambiso/kiste/releases)

`kiste update` checks for a newer stable release and updates portable x86-64 Windows and Linux installations. Use `kiste update --check` to see whether an update is available. For Kiste installed with Nix, use `nix profile upgrade kiste`.

## Start a project

Create a shared folder in Nextcloud, then run these commands in the project.

```sh
kiste init nextcloud --server cloud.example.org --remote-directory GameAssets --root assets
kiste add assets
kiste push
```

`kiste init` takes a storage backend. The Nextcloud backend accepts a hostname or a full HTTPS URL. A hostname uses HTTPS by default.

Use `kiste folder-id` to look up the Nextcloud folder’s ID and store it as `storage.file_id` in `kiste.ncl`. Collaborators can then use the same configuration even if the share appears under different names in their accounts. [Identify a folder by file ID](docs/nextcloud.md#identify-a-folder-by-file-id)

Add the suggested managed root patterns to `.gitignore`. The first network operation asks you to trust the configured Nextcloud instance and folder, then opens browser login if it needs a credential. Commit `kiste.ncl`, `kiste.lock`, and the ignore patterns. Have your build or launcher run `kiste sync` first and stop if sync fails.

If the configured Nextcloud folder already contains the originals, initialize the project and then run `kiste enroll` followed by `kiste sync`. Enrollment preserves the folder layout and records it in `kiste.lock`. The originals stay in Nextcloud. [Enrollment options](docs/nextcloud.md#enroll-existing-nextcloud-files)

For a generic WebDAV server, create a collection and run `kiste init webdav --url https://dav.example.org/project-assets`. On an authenticated server, feed a JSON object with `username` and `password` fields to `kiste login --trust-store --credentials-stdin` to save an HTTP Basic credential. Add `--credentials-stdin` to a single command to use it for that invocation. Public collections can use anonymous access. Both WebDAV backends support enrollment and client-run storage GC. [GC retention and locking](docs/nextcloud.md#remote-garbage-collection)

Run commands from the project root or a subdirectory. Kiste searches upward for `kiste.ncl`. Use `--project PATH` to select a project explicitly. File arguments resolve from the current directory when it is inside that project, and from the project root otherwise.

- `kiste status` reports clean, stale, modified, missing, untracked, deleted locally, and conflicting files. Use `--json` for scripts.
- `kiste add PATH...` records those files or directories locally. A directory selection leaves any missing lockfile entries in place. Use `--to-remote` to publish the selected content before updating the lockfile.
- `kiste push` verifies existing files and publishes missing files in parallel with up to four workers by default. It uses server-computed SHA-256 when available and downloads objects when it needs their bytes to verify them. Use `--skip-verify-existing` to check only that existing objects are present. Use `--jobs` to choose between 1 and 16 workers. The overall progress bar counts distinct files after checking or publication. Ctrl-C stops the push at the next safe point and releases the store lock. Push before sharing a lockfile that refers to newly added assets.
- `kiste rm PATH...` removes references and retains working files. Historical objects remain available.
- `kiste sync --offline` uses the verified local cache. Use `--restore-missing` to restore locked files you deleted locally.
- `kiste unprotect assets/path` makes a file or directory of assets independently writable before editing. It works offline and preserves local edits.
- `kiste verify` checks working files and available cached objects for the current lockfile. Use `--clean` to check for untracked files, or `--remote` to verify entire files from the store.
- `kiste du` shows the original size of all paths in `kiste.lock`, the raw size of unique chunks and whole files, and their stored size. Each percentage compares with the preceding row. Kiste reads unpublished assets from the local cache and published assets from storage. Stored sizes include encoding bytes and exclude file descriptors and storage overhead. `kiste du --offline` uses the local object cache for the entire report.
- `kiste gc --local` previews pruning this store’s cache. Use `--execute` to prune it. The cache retains assets awaiting publication. Future materialization of published assets may need the remote store.

Sync preflights conflicts and stages verified replacement bytes. It removes only unchanged, previously materialized files and removes empty directories when needed for a file/directory transition. Close editors and the game during revision switches. Kiste’s workspace lock coordinates Kiste processes. Other programs can still change files in the interval between a check and a filesystem operation.

`kiste sync` downloads missing chunks in parallel. `kiste enroll` processes original files in parallel, and each worker downloads its file and saves the verified objects to the store. Both default to four simultaneous jobs. Set `--jobs 1` to process one at a time or choose up to 16. In a terminal, progress is shown per file in uncompressed bytes, with a download total at the bottom. Saving a file advances the bar as chunks upload or are verified in the store. Completed rows clear, and the download summary shows bytes, duration, and average speed. Use `--quiet` to suppress progress and `RUST_LOG=kiste=debug` to log individual download timings.

Git worktrees configured for the same store share the per-user object cache. During sync, Kiste tries to clone a file from the same relative path in a sibling worktree and verifies the clone against `kiste.lock`. On volumes with copy-on-write cloning, those files share disk blocks until edited. On Windows, same-volume worktrees can also share newly materialized assets as write-protected hard links. Use `kiste unprotect` before editing those files. [Windows worktree behavior](docs/windows.md)

For formats that gain little from chunking or compression, set `whole_file_extensions = ["jpg", "jpeg", "png", "webp", "zip"]` in `kiste.ncl`. Kiste matches extensions case-insensitively and stores each distinct file as one raw object. Rerun `kiste add` on existing files to change their pins. A lockfile with whole-file pins requires a Kiste client that supports lockfile version 2.

Whole-file assets can share disk blocks directly with the cache on copy-on-write filesystems, including Btrfs. On NTFS, files restored from a cache on the same volume can use write-protected hard links. Use `kiste unprotect` before editing a protected file. Kiste can fall back to copying when the filesystem cannot share storage.

See [Nextcloud setup and remote GC](docs/nextcloud.md), [configuration and object formats](docs/format-v1.md), and [Windows distribution and launcher integration](docs/windows.md).

## Development

Use `nix build` for the Linux package and `nix flake check` for the Nix-built test suite. Run development tools through the Nix dev shell. If using direnv, review `.envrc` and run `direnv allow` once.

```sh
nix develop --command cargo fmt --check
nix develop --command cargo test --locked
nix develop --command cargo clippy --locked --all-targets -- -D warnings
```

Nix builds Rust dependencies individually using crate2nix. Regenerate the checked-in graph after changing Cargo manifests or `Cargo.lock`.

```sh
nix develop --command crate2nix generate -f Cargo.toml \
  -o nix/crate2nix/Cargo.nix -h nix/crate2nix/crate-hashes.json
```

Run `nix develop --command cargo deny --locked check` and `nix develop --command cargo audit --file Cargo.lock --deny unsound` to check dependencies. CI runs both checks.

On x86-64 Linux, run `nix develop --command bash nix/ci.sh` to reproduce CI. It checks formatting, runs Clippy, audits dependencies, and runs the Linux test suite. It builds a static Linux binary and cross-builds a Windows binary with a smoke test under Wine. Both artifacts include SHA-256 checksums and are available locally under `result-ci`.

Pushing a stable tag matching `Cargo.toml`, such as `v0.1.0`, publishes the tested binaries and Windows installer to GitHub Releases after CI passes.

## AI assistance

Most of Kiste’s code and documentation was written with AI assistance. The automated tests cover local workflows and simulate WebDAV servers. Server locking and Windows filesystem behavior also depend on your deployment. [Tests](tests) · [WebDAV locking](docs/nextcloud.md#remote-garbage-collection) · [Windows worktree behavior](docs/windows.md)

## License

Kiste is licensed under the European Union Public Licence 1.2. [EUPL-1.2](LICENSE)
