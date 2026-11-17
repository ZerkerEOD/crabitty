#!/usr/bin/env bash
# Runs a test command (the gate's `cargo test --workspace --all-features`)
# with <ENV_PREFIX>_TEST_SKIP_LOG set, then prints every test that skipped
# and why, so a skipped exit test is visible at the end of the gate instead
# of passing silently. The exit code is the command's.
#
#   scripts/phase5/gate-skips.sh cargo test --workspace --all-features
#
# Tests record a skip through `support::skip` (crates/sessiond/tests) or by
# appending `<test>\t<reason>` to the file the variable names.
set -uo pipefail
cd "$(dirname "$0")/../.."
prefix=$(sed -n 's/^pub const ENV_PREFIX: &str = "\(.*\)";/\1/p' crates/brand/src/lib.rs)
[ -n "$prefix" ] || { echo "cannot read ENV_PREFIX from crates/brand" >&2; exit 2; }
log=$(mktemp)
trap 'rm -f "$log"' EXIT
export "${prefix}_TEST_SKIP_LOG=$log"
"$@"
rc=$?
echo
if [ -s "$log" ]; then
    echo "== SKIPPED exit tests (not passes):"
    sort -u "$log" | sed 's/\t/: /; s/^/  /'
else
    echo "== no exit test skipped"
fi
exit $rc
