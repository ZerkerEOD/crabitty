#!/usr/bin/env bash
# Rebuilds the committed components the SDK tests run (build.sh rebuilds the
# host's probe and the Rust template):
#   notes.wasm             from sdk/rust/examples/notes
#   windows.wasm           from sdk/rust/examples/windows (API 1.2)
#   conformance-rust.wasm  from sdk/rust/conformance
#   conformance-go.wasm    from sdk/go/examples/conformance
# Needs `rustup target add wasm32-wasip2`, wasm-tools, Go >= 1.27.1 and
# componentize-go 0.5.3 on PATH (sdk/go/README.md). The tests compare the
# Rust and Go conformance logs, so rebuild both after changing either.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../../.." && pwd)"
(cd "$root/sdk/rust/examples/notes" && cargo build --release --target wasm32-wasip2)
cp "$root/sdk/rust/examples/notes/target/wasm32-wasip2/release/notes_plugin.wasm" "$here/notes.wasm"
(cd "$root/sdk/rust/examples/windows" && cargo build --release --target wasm32-wasip2)
cp "$root/sdk/rust/examples/windows/target/wasm32-wasip2/release/windows_plugin.wasm" "$here/windows.wasm"
(cd "$root/sdk/rust/conformance" && cargo build --release --target wasm32-wasip2)
cp "$root/sdk/rust/conformance/target/wasm32-wasip2/release/conformance_plugin.wasm" "$here/conformance-rust.wasm"
# Inside the SDK's own module componentize-go resolves componentize-go.toml's
# relative WIT path against the working directory, so the world is named
# explicitly here (a plugin in its own module needs no flags).
(cd "$root/sdk/go/examples/conformance" && \
    componentize-go --ignore-toml-files -d ../../wit -w plugin-ext build -o "$here/conformance-go.wasm")
for f in notes windows conformance-rust conformance-go; do
    wasm-tools validate "$here/$f.wasm"
done
ls -l "$here"/notes.wasm "$here"/windows.wasm "$here"/conformance-*.wasm
