#!/usr/bin/env bash
# Rebuilds hook.wasm, the daemon-side test plugin of tests/hook_end_to_end.rs,
# from this directory's sources. Needs `rustup target add wasm32-wasip2`
# (offline works once the SDK's dependencies are in the cargo cache). The
# tests use the committed hook.wasm and never build WebAssembly.
# CARGO_TARGET_DIR may point elsewhere; default: ./target (ignored by git).
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
target="${CARGO_TARGET_DIR:-$here/target}"
(cd "$here" && CARGO_TARGET_DIR="$target" cargo build --release --target wasm32-wasip2 "$@")
cp "$target/wasm32-wasip2/release/hook_plugin.wasm" "$here/hook.wasm"
if command -v wasm-tools >/dev/null; then
    wasm-tools validate "$here/hook.wasm"
fi
ls -l "$here/hook.wasm"
