#!/usr/bin/env bash
set -euo pipefail

# Вне .cargo/config.toml ядра: хост использует штатные std и линкер.
root=$(cd "$(dirname "$0")/.." && pwd)
export RUSTUP_TOOLCHAIN="${RUSTUP_TOOLCHAIN:-nightly}"
host=$(rustc -vV | sed -n 's/^host: //p')
temp=$(mktemp -d)
trap 'rmdir "$temp"' EXIT
cd "$temp"
cargo test --locked --manifest-path "$root/Cargo.toml" -p vibra-host-tests --target "$host" "$@"
