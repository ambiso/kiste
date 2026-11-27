#!/usr/bin/env bash
set -euo pipefail

inputs=$1
version=$(nix eval --raw .#kiste.version)
if [[ "$GITHUB_REF_NAME" != "v$version" || ! "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    echo "Release tag must be v$version and name a stable version." >&2
    exit 1
fi

(cd "$inputs/linux" && sha256sum --check SHA256SUMS)
(cd "$inputs/windows" && sha256sum --check SHA256SUMS)

stage=$(mktemp -d)
trap 'rm -r -- "$stage"' EXIT
install -m755 "$inputs/linux/kiste" "$stage/kiste-linux-x86_64"
install -m755 "$inputs/windows/kiste.exe" "$stage/kiste-windows-x86_64.exe"
install -m644 scripts/install-kiste.ps1 LICENSE "$stage/"
(cd "$stage" && sha256sum kiste-linux-x86_64 kiste-windows-x86_64.exe install-kiste.ps1 > SHA256SUMS)

gh release create "$GITHUB_REF_NAME" --repo "$GITHUB_REPOSITORY" --verify-tag --generate-notes "$stage"/*
