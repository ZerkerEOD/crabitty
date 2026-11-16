#!/usr/bin/env bash
# Generates the 20-plugin start-up fixture of docs/specs/plugins.md 13.2 into
# an isolated store, with the real plugin tool:
#
#   20 component plugins from the SDK template (perf/fixture-plugin: the
#   template plus 200 dynamic palette entries), each with 16 actions,
#   8 settings and 4 panels; p01..p04 `onStartupFinished` in the `idle`
#   band, p05..p20 on demand. Each is packed (`hermitty-plugin pack`) and
#   installed (`hermitty-plugin install --yes`, which also compiles it into
#   the AOT cache); then the real host activates each once
#   (tests/perf_fixture.rs) so the index caches the 200 palette entries,
#   as a user's earlier session would have.
#
# Usage: crates/plugin-testkit/perf/fixture20.sh ROOT [TOOL]
#   ROOT  an empty directory; gets home/ config/ data/ state/ cache/
#   TOOL  the plugin tool (default target/release/<tool name>, built with
#         `cargo build --release -p hermitty-plugin-tool`)
#
# Nothing outside ROOT is touched: HOME and every XDG directory point into
# it. Needs the wasm32-wasip2 target.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
repo="$(cd "$here/../../.." && pwd)"
root="${1:?usage: fixture20.sh ROOT [TOOL]}"
tool="${2:-$repo/target/release/hermitty-plugin}"
mkdir -p "$root"
root="$(cd "$root" && pwd)"
[[ -x "$tool" ]] || { echo "no plugin tool at $tool (cargo build --release -p hermitty-plugin-tool)" >&2; exit 1; }
if [[ -e "$root/data" ]]; then echo "$root is not empty" >&2; exit 1; fi
mkdir -p "$root"/{home,config,data,state,cache,src,pkg}
# The fixture's environment, for the tool only (cargo and rustup keep the
# real HOME: a changed HOME would make rustup look for, and fetch, a
# toolchain there).
in_fixture() {
    env -u XDG_RUNTIME_DIR -u DBUS_SESSION_BUS_ADDRESS HOME="$root/home" \
        XDG_CONFIG_HOME="$root/config" XDG_DATA_HOME="$root/data" \
        XDG_STATE_HOME="$root/state" XDG_CACHE_HOME="$root/cache" "$@"
}
export RUSTUP_AUTO_INSTALL=0

(cd "$here/fixture-plugin" && cargo build --quiet --release --target wasm32-wasip2)
wasm="$here/fixture-plugin/target/wasm32-wasip2/release/fixture_plugin.wasm"
wasm-tools validate "$wasm" 2>/dev/null || true

python3 -I "$here/fixture20_manifests.py" "$root/src" "$wasm"
for d in "$root"/src/*/; do
    n="$(basename "$d")"
    in_fixture "$tool" pack "$d" "$root/pkg/$n.hermitty-plugin" >/dev/null
    in_fixture "$tool" install "$root/pkg/$n.hermitty-plugin" --yes >/dev/null
done
in_fixture "$tool" list | head -n 25

FIXTURE_ROOT="$root" cargo test --quiet --release -p hermitty-plugin-testkit \
    --test perf_fixture -- --ignored --nocapture warm_palette_cache 2>&1 | grep -E '^index:|SKIPPED|panicked' || true
echo "fixture ready in $root"
