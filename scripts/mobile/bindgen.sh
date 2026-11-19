#!/usr/bin/env bash
# Generates the Kotlin and Swift bindings of crabitty-mobile-core and
# crabitty-mobile-push (docs/specs/mobile.md 19.2), run by
# `just mobile-bindgen [out-dir]`. Default out-dir: ../<mobile repo>/bindings.
#
# 1. brand-gen writes crates/mobile-{core,push}/uniffi.toml from the brand
#    constants (Kotlin packages, Swift modules, library names; untracked).
# 2. The host cdylib is built unstripped (DD 16: stripped Android libraries
#    carry no UniFFI metadata), with the `bindgen` feature so the same build
#    also gives the generator binary.
# 3. Library-mode generation for both namespaces into <out>/kotlin and
#    <out>/swift. Offline: nothing is fetched.
# Regenerate whenever crates/mobile-core/src/api/** or the UniFFI items of
# crates/mobile-push/src/lib.rs change (integration owner, spec 23.3).
set -euo pipefail
cd "$(dirname "$0")/../.."
root=$(pwd)
export CARGO_NET_OFFLINE=true
out=${1:-"$root/../$(cargo run -q --offline -p crabitty-brand --features gen --bin brand-gen -- mobile-repo-name)/bindings"}
cargo run -q --offline -p crabitty-brand --features gen --bin brand-gen -- uniffi "$root" >/dev/null
cargo build -q --offline -p crabitty-mobile-core --features bindgen --lib --bins
target=$(cargo metadata --offline --format-version 1 --no-deps \
    | perl -MJSON::PP -0777 -ne 'print decode_json($_)->{target_directory}')
lib=$(ls "$target"/debug/lib*_mobile_core.so)
gen="$target/debug/uniffi-bindgen"
mkdir -p "$out/kotlin" "$out/swift"
"$gen" generate --library "$lib" --language kotlin --out-dir "$out/kotlin" --no-format
"$gen" generate --library "$lib" --language swift --out-dir "$out/swift" --no-format
echo "bindings written to $out"
