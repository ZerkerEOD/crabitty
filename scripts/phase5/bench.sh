#!/usr/bin/env bash
# Phase 5 budgets (docs/specs/remote-sessions.md 22), measured in a release
# build and printed as one table:
#   - crates/sessiond/tests/exit_bench.rs: protocol and in-terminal attach,
#     keystroke overhead, flood throughput against a direct PTY, snapshot
#     time and size, daemon idle CPU, wake-ups and memory (PSS);
#   - crates/tui/tests/bench.rs: the in-terminal client's full 200x60 frame;
#   - crates/notify/tests/rules_bench.rs: one event against 256 rules.
# Nothing is asserted here: the budgets apply to the reference machine of
# ADR 0117. Run it on a quiet machine (no other build, plugged in); the
# numbers of a shared CI host are a sanity check only.
#
#   scripts/phase5/bench.sh            build in release, run, print the table
#   scripts/phase5/bench.sh --no-build reuse the release binaries
set -uo pipefail
cd "$(dirname "$0")/../.."

build=1
[ "${1:-}" = --no-build ] && build=0
if [ "$build" -eq 1 ]; then
    echo "== building the workspace in release"
    cargo build --release --workspace --all-features --bins || exit 1
fi

out=$(mktemp)
trap 'rm -f "$out"' EXIT
run() {
    echo "== $*" >&2
    "$@" -- --ignored --nocapture --test-threads=1 >>"$out" 2>&1 || echo "BENCH|$*|FAILED|||see the log" >>"$out"
}
run cargo test --release -q -p hermitty-sessiond --all-features --test exit_bench
run cargo test --release -q -p hermitty-tui --all-features --test bench
run cargo test --release -q -p hermitty-notify --all-features --test rules_bench

{
    printf '%s\n' "BENCH|metric|value|budget|note"
    # `-q` prints libtest's progress dots without a newline, so a line can
    # start with them.
    grep -o 'BENCH|.*' "$out"
    # The tui and rules benches print their own lines.
    sed -n 's/^\([A-Za-z0-9]*\): best full-change frame \(.*\) ms, at most \(.*\) bytes$/BENCH|in-terminal frame, full 200x60 repaint (\1)|\2 ms|<= 2 ms|at most \3 bytes/p' "$out"
    sed -n 's/^\([a-z]*\): \([0-9]*\) rules, \(.*\) per event (\(.*\) deliveries each)$/BENCH|rules, one event against \2 rules (\1)|\3|<= 50 us|\4 deliveries/p' "$out"
} | awk -F'|' '{ printf "%-78s %-18s %-26s %s\n", $2, $3, $4, $5 }'

if grep -q 'FAILED' "$out"; then
    echo
    echo "some benches failed; their output:"
    grep -B2 -A20 -E 'panicked|FAILED' "$out" | head -80
    exit 1
fi
