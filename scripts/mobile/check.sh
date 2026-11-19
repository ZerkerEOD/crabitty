#!/usr/bin/env bash
# `just check-android` and `just check-ios` (docs/specs/mobile.md 19.4):
# clippy with -D warnings of the five phone crates for each phone target.
# Type-check only, nothing linked. Not part of `just ci` (the CI host's
# container has neither the targets nor the NDK: owner items O5, O7).
#
#   check.sh android   aarch64-linux-android, x86_64-linux-android (NDK clang
#                      for aws-lc-sys's C sources)
#   check.sh ios       aarch64-apple-ios, aarch64-apple-ios-sim, with
#                      aws-lc-sys's build script replaced by the `universal`
#                      bindings, as `check-windows` does (no Xcode here, O2)
set -euo pipefail
cd "$(dirname "$0")/../.."
crates=(-p crabitty-mobile-core -p crabitty-mobile-push -p crabitty-mobile-surface
    -p crabitty-mobile-net -p crabitty-device-agent)
installed=$(rustup target list --installed 2>/dev/null || true)
need_target() {
    if ! grep -qx "$1" <<<"$installed"; then
        echo "$2: the Rust target $1 is not installed in the pinned toolchain ($(rustc -V 2>/dev/null))."
        echo "$2: owner item O5 (mobile spec 3.3): rustup target add $1; the CI host's container lacks it too (O7)."
        exit 1
    fi
}
case "${1:-}" in
android)
    # shellcheck source=android-env.sh
    . scripts/mobile/android-env.sh
    mobile_android_env
    for t in "${mobile_android_targets[@]}"; do
        echo "== $t"
        cargo clippy --offline "${crates[@]}" --target "$t" -- -D warnings
    done
    ;;
ios)
    for t in aarch64-apple-ios aarch64-apple-ios-sim; do
        need_target "$t" ios
        echo "== $t"
        # The key names the aws-lc-sys version (`links`); after a version
        # bump the real build script runs again and fails (no Xcode): update
        # it then, as in `check-windows`.
        cargo clippy --offline "${crates[@]}" --target "$t" \
            --config "target.$t.aws_lc_0_47_0.rustc-cfg=[\"universal\"]" \
            --config "target.$t.aws_lc_0_47_0.include=\"unused-by-a-type-check\"" \
            -- -D warnings
    done
    echo "ios: type-checked only; building and linking need a Mac with Xcode (owner item O2)."
    ;;
*)
    echo "usage: check.sh (android|ios)"
    exit 2
    ;;
esac
