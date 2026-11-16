#!/usr/bin/env bash
# Rebuilds the committed fixture components of the plugin testkit:
#   probe.wasm  from probe/ (the host's test plugin)
#   hello.wasm  from sdk/rust/template (the SDK's template plugin)
# probe-without-links.wasm is the probe as built before the optional
# `links` export existed (kept as is: it tests a component without it).
# Needs `rustup target add wasm32-wasip2` and wasm-tools. The WAT fixtures
# (*.wat) are compiled by the tests themselves.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../../.." && pwd)"
(cd "$here/probe" && cargo build --release --target wasm32-wasip2)
cp "$here/probe/target/wasm32-wasip2/release/probe_plugin.wasm" "$here/probe.wasm"
(cd "$root/sdk/rust/template" && cargo build --release --target wasm32-wasip2)
cp "$root/sdk/rust/template/target/wasm32-wasip2/release/hello_plugin.wasm" "$here/hello.wasm"
wasm-tools validate "$here/probe.wasm"
wasm-tools validate "$here/hello.wasm"
ls -l "$here"/*.wasm
