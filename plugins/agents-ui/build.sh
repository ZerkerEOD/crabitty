#!/usr/bin/env bash
# Rebuilds pkg/agents-ui.wasm, the component of the agents plugin's GUI side,
# from this crate (a workspace member: the workspace's lock file pins its
# dependencies). Needs `rustup target add wasm32-wasip2`; works offline once
# the SDK's dependencies are in the cargo cache. The tests and the bundled
# package use the committed pkg/agents-ui.wasm; the gate never builds
# WebAssembly.
#
#   plugins/agents-ui/build.sh            # CARGO_TARGET_DIR may point elsewhere
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../.." && pwd)"
target="${CARGO_TARGET_DIR:-$root/target}"
(cd "$root" && CARGO_TARGET_DIR="$target" \
    CARGO_PROFILE_RELEASE_OPT_LEVEL=s CARGO_PROFILE_RELEASE_LTO=true \
    CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1 CARGO_PROFILE_RELEASE_STRIP=true \
    CARGO_PROFILE_RELEASE_DEBUG=0 \
    cargo build -p crabitty-plugin-agents-ui --release --target wasm32-wasip2 "$@")
cp "$target/wasm32-wasip2/release/crabitty_plugin_agents_ui.wasm" "$here/pkg/agents-ui.wasm"
if command -v wasm-tools >/dev/null; then
    wasm-tools validate "$here/pkg/agents-ui.wasm"
fi
ls -l "$here/pkg/agents-ui.wasm"
