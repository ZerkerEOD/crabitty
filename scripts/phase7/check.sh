#!/usr/bin/env bash
# Exit test E11 (docs/specs/mobile.md 20.4, 17, 19.4): the phone crates
# type-check for both phone platforms and the Android library stays within
# its size budget.
#   1. `just check-android` (clippy -D warnings, aarch64 and x86_64
#      Android, NDK clang for aws-lc-sys);
#   2. `just check-ios` (clippy -D warnings, iOS device and simulator,
#      type-check only: no Xcode here, owner item O2);
#   3. `just mobile-lib release <scratch>`: the `mobile-release` build of
#      the phone library for arm64-v8a and x86_64; arm64-v8a must be at
#      most 12 MiB (spec 17).
# Where the phone targets or the NDK are not installed (the CI host's
# container: owner items O5, O7) it says so on a `skipping:` line: a skip
# is not a pass, and `exit.sh --strict` fails on it. Heavy: a release
# build with LTO for two targets (several GB of disk).
set -uo pipefail
cd "$(dirname "$0")/../.."
budget=$((12 * 1024 * 1024))
installed=$(rustup target list --installed 2>/dev/null || true)
missing=()
for t in aarch64-linux-android x86_64-linux-android aarch64-apple-ios aarch64-apple-ios-sim; do
    grep -qx "$t" <<<"$installed" || missing+=("$t")
done
ndk=${ANDROID_NDK_HOME:-${ANDROID_NDK_ROOT:-}}
[ -z "$ndk" ] && [ -d /opt/android-sdk/ndk ] && ndk=/opt/android-sdk/ndk
if [ ${#missing[@]} -gt 0 ] || [ -z "$ndk" ] || [ ! -d "$ndk" ]; then
    echo "skipping: E11: phone targets or the NDK are missing here (${missing[*]:-targets ok}; NDK ${ndk:-unset}): owner items O5, O7"
    exit 0
fi
fail=0
echo "== just check-android"
just check-android || { echo "E11: check-android failed"; fail=1; }
echo "== just check-ios"
just check-ios || { echo "E11: check-ios failed"; fail=1; }
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
echo "== just mobile-lib release"
if just mobile-lib release "$scratch/jniLibs"; then
    so=$(find "$scratch/jniLibs/arm64-v8a" -name 'lib*_mobile_core.so' | head -n 1)
    if [ -z "$so" ]; then
        echo "E11: no arm64-v8a library was written"
        fail=1
    else
        size=$(stat -c %s "$so")
        if [ "$size" -gt "$budget" ]; then
            echo "E11: arm64-v8a is $size bytes, over the 12 MiB budget"
            fail=1
        else
            echo "arm64-v8a: $size bytes (budget $budget)"
        fi
    fi
else
    echo "E11: mobile-lib release failed"
    fail=1
fi
[ "$fail" -eq 0 ] && echo "E11 ok"
exit $fail
