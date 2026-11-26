#!/usr/bin/env bash
# Builds the component (layouts.wasm, the manifest's entry) from this
# crate. Needs `rustup target add wasm32-wasip2`; offline works once the
# dependencies are in the cargo cache. Run from anywhere inside the
# checkout; CARGO_TARGET_DIR may point elsewhere (default: the workspace's
# target directory). The tests and the bundled package use the committed
# layouts.wasm; the gate never builds WebAssembly.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../.." && pwd)"
target="${CARGO_TARGET_DIR:-$root/target}"
(cd "$root" && CARGO_TARGET_DIR="$target" \
    CARGO_PROFILE_RELEASE_OPT_LEVEL=s CARGO_PROFILE_RELEASE_LTO=true \
    CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1 CARGO_PROFILE_RELEASE_STRIP=true \
    CARGO_PROFILE_RELEASE_DEBUG=0 \
    cargo build --release -p crabitty-plugin-layouts --lib --target wasm32-wasip2 "$@")
cp "$target/wasm32-wasip2/release/crabitty_plugin_layouts.wasm" "$here/layouts.wasm"
# The sources the component was built from (tests/component_host.rs refuses
# a stale component): SHA-256 over Cargo.toml, then every src/**/*.rs in
# byte order of its path, each as path, NUL, contents.
(cd "$here" && {
    cat Cargo.toml
    find src -name '*.rs' | LC_ALL=C sort | while IFS= read -r f; do
        printf '%s\0' "$f"
        cat "$f"
    done
} | sha256sum | cut -d' ' -f1 > layouts.sources)
if command -v wasm-tools >/dev/null; then
    wasm-tools validate "$here/layouts.wasm"
fi
ls -l "$here/layouts.wasm"
