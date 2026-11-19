#!/usr/bin/env bash
# `just mobile-lib [release] [out-dir]` (docs/specs/mobile.md 19.1, 19.4):
# builds the phone library (crabitty-mobile-core's cdylib, which holds the
# push crate too) for the two Android ABIs with the NDK r28c linkers at API
# level 26 and copies it to <out-dir>/<abi>/, then prints the sizes.
#
#   arm64-v8a  aarch64-linux-android  (devices)
#   x86_64     x86_64-linux-android   (the emulator image, android-35 x86_64)
#
# Default out-dir: ../<mobile repo>/android/core/src/main/jniLibs. `release`
# uses the `mobile-release` profile (LTO, one codegen unit, opt-level "z"
# outside the per-frame paths, packed relocations,
# symbols stripped; spec 19.1, budget ≤ 12 MB for arm64-v8a, spec 17); the
# bindings come from the unstripped host build (`just mobile-bindgen`), so
# stripping loses nothing. Runs on the laptop: the CI host's container has
# no NDK and no Android targets (owner item O7).
set -euo pipefail
cd "$(dirname "$0")/../.."
root=$(pwd)
profile=dev
dir=debug
if [ "${1:-}" = release ]; then
    profile=mobile-release
    dir=mobile-release
    shift
fi
# shellcheck source=android-env.sh
. scripts/mobile/android-env.sh
mobile_android_env
repo=$(cargo run -q --offline -p crabitty-brand --features gen --bin brand-gen -- mobile-repo-name)
out=${1:-"$root/../$repo/android/core/src/main/jniLibs"}
target_dir=$(cargo metadata --offline --format-version 1 --no-deps \
    | perl -MJSON::PP -0777 -ne 'print decode_json($_)->{target_directory}')
declare -A abi=([aarch64-linux-android]=arm64-v8a [x86_64-linux-android]=x86_64)
for t in "${mobile_android_targets[@]}"; do
    echo "== $t (${abi[$t]}, profile $profile)"
    cargo build --offline -p crabitty-mobile-core --lib --target "$t" --profile "$profile"
    so=$(find "$target_dir/$t/$dir" -maxdepth 1 -name 'lib*_mobile_core.so' | head -n 1)
    [ -n "$so" ] || { echo "android: no library built for $t"; exit 1; }
    mkdir -p "$out/${abi[$t]}"
    cp "$so" "$out/${abi[$t]}/"
    ls -l "$out/${abi[$t]}/$(basename "$so")" | awk -v a="${abi[$t]}" '{printf "%s: %.1f MB\n", a, $5 / 1048576}'
done
echo "libraries written to $out"
