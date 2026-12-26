#!/usr/bin/env bash
# Rebuilds pkg/agents-ui.wasm, the component of the agents plugin's GUI side,
# from this crate (a workspace member: the workspace's lock file pins its
# dependencies). Needs `rustup target add wasm32-wasip2`; works offline once
# the SDK's dependencies are in the cargo cache. The tests and the bundled
# package use the committed pkg/agents-ui.wasm; the gate never builds
# WebAssembly. Also writes agents-ui.sources, the hash of what the component
# was built from: commit both.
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
# The sources the component was built from (tests/sources.rs refuses a stale
# component): SHA-256 over Cargo.toml, then every src/**/*.rs in byte order of
# its path, then the daemon side's files that src/lib.rs compiles in, each as
# path, NUL, contents.
(cd "$here" && {
    cat Cargo.toml
    {
        find src -name '*.rs' | LC_ALL=C sort
        printf '%s\n' ../agents/src/cmdline.rs ../agents/src/sanitize.rs ../agents/src/schema.rs
    } | while IFS= read -r f; do
        printf '%s\0' "$f"
        cat "$f"
    done
} | sha256sum | cut -d' ' -f1 > agents-ui.sources)
if command -v wasm-tools >/dev/null; then
    wasm-tools validate "$here/pkg/agents-ui.wasm"
fi
ls -l "$here/pkg/agents-ui.wasm"
