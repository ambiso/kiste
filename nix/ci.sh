#!/usr/bin/env bash
set -euo pipefail

cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings

# Check the current advisory database outside the Nix build sandbox.
audit_status=0
cargo deny --locked check || audit_status=1
cargo audit --file Cargo.lock --deny unsound || audit_status=1
(( audit_status == 0 ))

nix flake check -L
nix build -L .#ci-artifacts --out-link result-ci
