# Kiste

Track large assets alongside your code. Kiste stores the files in Nextcloud, WebDAV, or a separate local directory. A small lockfile in Git or Jujutsu pins the exact asset versions for each checkout.

## Install

### Install on Windows

On x86-64 Windows, run this in PowerShell.

```powershell
irm https://github.com/ambiso/kiste/releases/latest/download/install-kiste.ps1 | iex
```

The installer verifies the executable, installs it for your user, and adds it to your PATH. [Installer source](scripts/install-kiste.ps1)

### Install on Linux

On x86-64 or ARM64 Linux with Nix, run this command.

```sh
nix profile add github:ambiso/kiste
```

For a standalone x86-64 build, download `kiste-linux-x86_64` and `SHA256SUMS` to the same directory. [Downloads](https://github.com/ambiso/kiste/releases/latest)

```sh
sha256sum --check --ignore-missing SHA256SUMS &&
  install -Dm755 kiste-linux-x86_64 ~/.local/bin/kiste
```

Make sure `~/.local/bin` is on your PATH.

`kiste update` upgrades a standalone installation. For a Nix profile, run `nix profile upgrade kiste`.

## Get an existing project's assets

Run this from a checkout containing `kiste.ncl` and `kiste.lock`.

```sh
kiste sync
```

Approve the configured store and sign in if prompted. Run `kiste sync` again after switching to a revision with different asset versions.

## Start a project

Create a shared folder named `GameAssets` in Nextcloud. Put the files you want Kiste to manage in `assets/` and run these commands from the project root.

```sh
kiste init nextcloud --server cloud.example.org --remote-directory GameAssets
kiste add assets
kiste push
```

Add `/assets/` to `.gitignore`. After the push succeeds, commit `kiste.ncl`, `kiste.lock`, and `.gitignore`. For later asset edits, run `kiste add` on the changed paths, then push and commit the updated lockfile.

## More help

- [Nextcloud setup, existing files, and garbage collection](docs/nextcloud.md)
- [Windows worktrees and project launchers](docs/windows.md)
- [Configuration and storage formats](docs/format-v1.md)

Run `kiste --help` to list commands or `kiste init --help` for storage backends.

## Development

On x86-64 Linux, run the same Nix checks and builds as CI.

```sh
nix develop --command bash nix/ci.sh
```

## AI assistance

![WARN: LLM GENERATED](https://img.shields.io/badge/WARN-LLM%20GENERATED-FF6347)

Most of Kiste’s code and documentation was written with AI assistance.

## Licence

[EUPL-1.2](LICENSE)
