#!/usr/bin/env bash
# Exit test E10 (docs/specs/mobile.md 20.4, 20.3): the instrumented
# `Exit7Test` of the mobile repository on the x86_64 API 35 emulator,
# against a daemon on this machine (the emulator reaches it at 10.0.2.2).
# `scripts/phase7/exit.sh --android` runs it; it FAILS (never skips) when
# the emulator, the mobile repository or the pairing URI is missing, as
# 20.4 says. Needs owner items O5 (targets, NDK), O6 (Gradle artifacts)
# and O8 (the emulator image).
#
# Before running (the owner's device checklist, item M-E10, has the full
# steps): the daemon listening for devices on an address the emulator
# reaches, a session named "exit7" with a shell, and an invitation:
#   EXIT7_PAIR_URI='<scheme>://...'   the pairing URI (read-write, direct)
#   EXIT7_SESSION=exit7               (optional) the session to attach to
# The phone library must be built for x86_64 (`just mobile-lib`).
set -uo pipefail
cd "$(dirname "$0")/../.."
root=$(pwd)
prefix=$(sed -n 's/^pub const ENV_PREFIX: &str = "\(.*\)";/\1/p' crates/brand/src/lib.rs)
bin=$(sed -n 's/^pub const BINARY_NAME: &str = "\(.*\)";/\1/p' crates/brand/src/lib.rs)
pkg=$(sed -n 's/^pub const ANDROID_PACKAGE: &str = "\(.*\)";/\1/p' crates/brand/src/lib.rs)
var="${prefix}_MOBILE_REPO"
m=${!var:-$root/../$bin-mobile}
[ -d "$m/android" ] || { echo "E10: the mobile repository was not found (set $var)"; exit 1; }
command -v adb >/dev/null || { echo "E10: adb is not on PATH (owner item O8)"; exit 1; }
if ! adb devices | grep -q '^emulator-[0-9]*[[:space:]]*device$'; then
    echo "E10: no emulator is running (owner item O8: the x86_64 API 35 image; see android/README.md)"
    exit 1
fi
[ -n "${EXIT7_PAIR_URI:-}" ] || { echo "E10: set EXIT7_PAIR_URI to a pairing URI of a daemon the emulator reaches"; exit 1; }
[ -n "$pkg" ] || { echo "E10: cannot read ANDROID_PACKAGE from crates/brand"; exit 1; }
cd "$m/android" || exit 1
./gradlew --offline :app:connectedFossDebugAndroidTest \
    "-Pandroid.testInstrumentationRunnerArguments.class=$pkg.exit7.Exit7Test" \
    "-Pandroid.testInstrumentationRunnerArguments.exit7PairUri=$EXIT7_PAIR_URI" \
    "-Pandroid.testInstrumentationRunnerArguments.exit7Session=${EXIT7_SESSION:-exit7}"
