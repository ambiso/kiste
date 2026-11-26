![WARN: LLM GENERATED](https://img.shields.io/badge/WARN-LLM%20GENERATED-FF6347)

# Lode

Lode stores large project assets in a shared Nextcloud folder. Track `lode.ncl` and `lode.lock` in Git or Jujutsu and ignore the managed directories. Each revision of the lockfile identifies the exact assets for that revision.

`lode add` publishes immutable FastCDC chunks and a file descriptor before updating the lockfile. SHA-256 addresses the original bytes. Lode uses zstd by default and stores a chunk raw when compression would increase its size. `lode sync` restores verified files from the local cache or Nextcloud and preserves edits you have yet to record.

## Start a project

Create a shared folder in Nextcloud, then run these commands in the project.

```sh
lode init nextcloud --server cloud.example.org --remote-directory GameAssets --root assets
lode add assets
```

`lode init` takes a storage backend. The Nextcloud backend accepts a hostname or a full HTTPS URL. A hostname uses HTTPS by default.

Use `lode folder-id` to look up the Nextcloud folder’s ID and store it as `storage.file_id` in `lode.ncl`. Collaborators can then use the same configuration even if the share appears under different names in their accounts. [Identify a folder by file ID](docs/nextcloud.md#identify-a-folder-by-file-id)

Add the suggested managed root patterns to `.gitignore`. The first network operation asks you to trust the configured Nextcloud instance and folder, then opens browser login if it needs a credential. Commit `lode.ncl`, `lode.lock`, and the ignore patterns. Have your build or launcher run `lode sync` first and stop if sync fails.

If the configured Nextcloud folder already contains the originals, initialize the project and then run `lode enroll` followed by `lode sync`. Enrollment preserves the folder layout and records it in `lode.lock`. The originals stay in Nextcloud. [Enrollment options](docs/nextcloud.md#enroll-existing-nextcloud-files)

Run commands from the project root or a subdirectory. Lode searches upward for `lode.ncl`. Use `--project PATH` to select a project explicitly. File arguments resolve from the current directory when it is inside that project, and from the project root otherwise.

- `lode status` reports clean, stale, modified, missing, untracked, deleted locally, and conflicting files. Use `--json` for scripts.
- `lode add PATH...` explicitly records those files or directories. A directory selection leaves any missing lockfile entries in place.
- `lode rm PATH...` removes references and retains working files. Historical objects remain available.
- `lode sync --offline` uses the verified local cache. Use `--restore-missing` to restore locked files you deleted locally.
- `lode verify` checks working files and available cached objects for the current lockfile. Use `--clean` to check for untracked files, or `--remote` to verify entire files from the store.
- `lode gc --local` previews pruning this store’s cache. Use `--execute` to prune it. Future materialization may need the remote store.

Sync preflights conflicts and stages verified replacement bytes. It removes only unchanged, previously materialized files and removes empty directories when needed for a file/directory transition. Close editors and the game during revision switches. Lode’s workspace lock coordinates Lode processes. Other programs can still change files in the interval between a check and a filesystem operation.

See [Nextcloud setup and remote GC](docs/nextcloud.md), [configuration and object formats](docs/format-v1.md), and [Windows distribution and launcher integration](docs/windows.md).

## Development

Build with Rust 1.91 or newer and a C toolchain for zstd. Run `cargo test --locked` and `cargo clippy --locked --all-targets -- -D warnings`. Use `nix develop` for development tools, `nix build` for the Linux package, and `nix flake check` for the Nix-built test suite. If using direnv, review `.envrc` and run `direnv allow` once.

Nix builds Rust dependencies individually using crate2nix. Regenerate the checked-in graph after changing Cargo manifests or `Cargo.lock`.

```sh
nix develop --command crate2nix generate -f Cargo.toml \
  -o nix/crate2nix/Cargo.nix -h nix/crate2nix/crate-hashes.json
```

Run `cargo deny --locked check` and `cargo audit --file Cargo.lock --deny unsound` to check dependencies. CI runs both commands, and the Nix development shell provides both tools.

Windows and Linux CI build portable binaries and generate SHA-256 checksums as workflow artifacts. Public package naming and release signing remain owner decisions.

## License

Lode is licensed under the European Union Public Licence 1.2. [EUPL-1.2](LICENSE)
