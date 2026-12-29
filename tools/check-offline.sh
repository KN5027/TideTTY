#!/bin/bash
# This check never resolves Cargo dependencies, runs a shell command from the
# mock terminal, or opens a network connection.
set -euo pipefail
cd "$(dirname "$0")/.."
if command -v rustup >/dev/null 2>&1; then
    export PATH="$(dirname "$(rustup which rustc)"):$PATH"
fi
tmp="$(mktemp -d "${TMPDIR:-/tmp}/tidetty-preview.XXXXXXXX")"
trap 'rm -rf -- "$tmp"' EXIT
rustc --test --edition 2024 tools/preview.rs -o "$tmp/tests"
"$tmp/tests"
rustc --edition 2024 tools/preview.rs -o "$tmp/render"
"$tmp/render" "${1:-target/preview}"
