#!/usr/bin/env bash
# Builds the component (notify_channels.wasm, the manifest's entry) from
# this crate. Needs `rustup target add wasm32-wasip2`; offline works once
# the dependencies are in the cargo cache. Run from anywhere inside the
# checkout; CARGO_TARGET_DIR may point elsewhere (default: the workspace's
# target directory).
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../.." && pwd)"
target="${CARGO_TARGET_DIR:-$root/target}"
(cd "$root" && CARGO_TARGET_DIR="$target" cargo build --release \
    -p hermitty-plugin-notify-channels --lib --target wasm32-wasip2 "$@")
cp "$target/wasm32-wasip2/release/hermitty_plugin_notify_channels.wasm" "$here/notify_channels.wasm"
if command -v wasm-tools >/dev/null; then
    wasm-tools validate "$here/notify_channels.wasm"
fi
ls -l "$here/notify_channels.wasm"
