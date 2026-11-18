# Sourced by the Android recipes (docs/specs/mobile.md 19.1): the NDK r28c
# clang linkers at API level 26 for the two Android ABIs, and a check that
# the pinned toolchain has the Rust targets. Fails with the owner item that
# unblocks it (spec 3.3):
# - O5: the Rust Android targets in the pinned toolchain (present on the
#   owner's laptop since 2026-11-18);
# - O7: the NDK and the targets on the CI host's container (not present).
# ANDROID_NDK_HOME overrides the NDK; default: the newest NDK under
# /opt/android-sdk/ndk/.
# shellcheck shell=bash

mobile_android_targets=(aarch64-linux-android x86_64-linux-android)

mobile_android_env() {
    local ndk=${ANDROID_NDK_HOME:-}
    if [ -z "$ndk" ]; then
        ndk=$(find /opt/android-sdk/ndk -mindepth 1 -maxdepth 1 -type d 2>/dev/null | sort -V | tail -n 1)
    fi
    local bin="$ndk/toolchains/llvm/prebuilt/linux-x86_64/bin"
    if [ -z "$ndk" ] || [ ! -x "$bin/aarch64-linux-android26-clang" ]; then
        echo "android: no Android NDK found (set ANDROID_NDK_HOME, or install NDK r28c under /opt/android-sdk/ndk)."
        echo "android: owner item O7 (mobile spec 3.3): the CI host's container has no NDK; run this recipe on the laptop."
        return 1
    fi
    local installed
    installed=$(rustup target list --installed 2>/dev/null || true)
    local t
    for t in "${mobile_android_targets[@]}"; do
        if ! grep -qx "$t" <<<"$installed"; then
            echo "android: the Rust target $t is not installed in the pinned toolchain ($(rustc -V 2>/dev/null))."
            echo "android: owner item O5 (mobile spec 3.3): rustup target add ${mobile_android_targets[*]}; on the CI host's container also O7."
            return 1
        fi
        local up=${t^^}
        up=${up//-/_}
        export "CC_${t//-/_}=$bin/${t}26-clang"
        export "CXX_${t//-/_}=$bin/${t}26-clang++"
        export "AR_${t//-/_}=$bin/llvm-ar"
        export "CARGO_TARGET_${up}_LINKER=$bin/${t}26-clang"
    done
    export ANDROID_NDK_HOME=$ndk
}
