#!/usr/bin/env bash
# Phase 5 exit tests (docs/specs/remote-sessions.md 23.5): the real daemon
# (`sessiond::testing::TestDaemon` on a private socket in a private root)
# with the real client library. Every `crates/sessiond/tests/exit_*.rs` file
# runs; each says in its header what it does not cover. Exit tests 5 to 8
# (relay host events, tmux, agents) arrive with waves 3 and 4.
#   scripts/phase5/exit.sh                 all exit tests
#   scripts/phase5/exit.sh resume events   only exit_resume and exit_events_route
set -euo pipefail
cd "$(dirname "$0")/../.."
tests=()
for f in crates/sessiond/tests/exit_*.rs; do
    t=$(basename "$f" .rs)
    want=$#
    for a in "$@"; do
        [[ "$t" == *"$a"* ]] && want=0
    done
    [ "$want" -eq 0 ] && tests+=(--test "$t")
done
[ ${#tests[@]} -gt 0 ] || { echo "no exit test matches: $*"; exit 2; }
exec cargo test -p hermitty-sessiond "${tests[@]}"
