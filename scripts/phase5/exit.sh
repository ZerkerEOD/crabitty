#!/usr/bin/env bash
# Phase 5 exit tests (docs/specs/remote-sessions.md 23.5), one command.
#
# Builds the workspace binaries first (several tests run the session
# executable, the plugin tool or a bundled plugin's executable), then runs
# every exit test one test function at a time and prints, for each,
# PASS, FAIL or SKIP with the reason the test gave. A skip is never counted
# as a pass: the summary lists skips separately, and with --strict any
# skip makes the script fail.
#
#   scripts/phase5/exit.sh                   every exit test
#   scripts/phase5/exit.sh resume host       only targets whose name matches
#   scripts/phase5/exit.sh --strict          fail on any skip
#   scripts/phase5/exit.sh --no-build        reuse the binaries already built
#
# What each target covers (its header says what it leaves out):
#   1  exit_reattach_exact, exit_screen_mode, exit_outer_engine (sessiond)
#   2  exit_resume (sessiond)
#   3  exit_multi_client, exit_readonly_channel (sessiond)
#   4  exit_events_route, exit_events_kill (sessiond)
#   5  exit_host_unreachable: network namespaces (skips without
#      unprivileged user namespaces) and 6, the SIGSTOP variant (sessiond)
#   +  relay::go_tests: the relay service against the Go relay (sessiond)
#   7  exit_tmux, tmux_adopt (sessiond), live_tmux (tmux-cc), the session
#      client's live tmux link (needs a real tmux; skips without one)
#   8  exit_agents (agents plugin, headless host), exit_agents_daemon
#      (session executable, full daemon)
#   +  hook_end_to_end, askpass, exit_endpoint_grant, exit_hook_env
#      (session executable)
#   +  exit_daemon_features: what the daemon built and no other test covers
#
# The Go relay is built offline from the services repository
# (<ENV_PREFIX>_SERVICES_REPO, else the sibling checkout ../<binary>-services)
# with its modules vendored or in the Go cache. Nothing contacts the network.
set -uo pipefail
cd "$(dirname "$0")/../.."

prefix=$(sed -n 's/^pub const ENV_PREFIX: &str = "\(.*\)";/\1/p' crates/brand/src/lib.rs)
[ -n "$prefix" ] || { echo "cannot read ENV_PREFIX from crates/brand" >&2; exit 2; }

strict=0
build=1
filters=()
for a in "$@"; do
    case $a in
        --strict) strict=1 ;;
        --no-build) build=0 ;;
        -h|--help) sed -n 2,33p "$0"; exit 0 ;;
        *) filters+=("$a") ;;
    esac
done

# package | cargo target selector | label
targets=(
    "hermitty-sessiond|--test exit_reattach_exact|1 exit_reattach_exact"
    "hermitty-sessiond|--test exit_screen_mode|1 exit_screen_mode"
    "hermitty-sessiond|--test exit_outer_engine|1 exit_outer_engine"
    "hermitty-sessiond|--test exit_resume|2 exit_resume"
    "hermitty-sessiond|--test exit_multi_client|3 exit_multi_client"
    "hermitty-sessiond|--test exit_readonly_channel|3 exit_readonly_channel"
    "hermitty-sessiond|--test exit_events_route|4 exit_events_route"
    "hermitty-sessiond|--test exit_events_kill|4 exit_events_kill"
    "hermitty-sessiond|--test exit_host_unreachable|5+6 exit_host_unreachable"
    "hermitty-sessiond|--lib relay::go_tests|5 relay_go_tests"
    "hermitty-sessiond|--test exit_tmux|7 exit_tmux"
    "hermitty-sessiond|--test tmux_adopt|7 tmux_adopt"
    "hermitty-tmux-cc|--test live_tmux|7 live_tmux"
    "hermitty-session-client|--lib tmux::tests::live_link_against_a_real_tmux|7 session_client_live_tmux"
    "hermitty-plugin-agents|--test exit_agents|8 exit_agents"
    "hermitty-session|--test exit_agents_daemon|8 exit_agents_daemon"
    "hermitty-session|--test hook_end_to_end|+ hook_end_to_end"
    "hermitty-session|--test askpass|+ askpass"
    "hermitty-session|--test exit_endpoint_grant|+ exit_endpoint_grant"
    "hermitty-session|--test exit_hook_env|+ exit_hook_env"
    "hermitty-sessiond|--test exit_daemon_features|+ exit_daemon_features"
)
wanted() {
    [ ${#filters[@]} -eq 0 ] && return 0
    local f
    for f in "${filters[@]}"; do
        [[ "$1" == *"$f"* ]] && return 0
    done
    return 1
}

if [ "$build" -eq 1 ]; then
    echo "== building the workspace binaries"
    cargo build --workspace --all-features --bins || { echo "build failed"; exit 1; }
fi

scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
export "${prefix}_TEST_SKIP_LOG=$scratch/skips.log"

pass=0 fail=0 skip=0
rows=()
notes=()
for entry in "${targets[@]}"; do
    IFS='|' read -r pkg sel label <<<"$entry"
    wanted "$label" || continue
    read -r kind name <<<"$sel"
    # `--lib FILTER` runs the library's tests under FILTER; `--test T`
    # one integration test target.
    if [ "$kind" = --lib ]; then
        target=(--lib)
        filter=$name
    else
        target=(--test "$name")
        filter=""
    fi
    list=$(cargo test -q -p "$pkg" --all-features "${target[@]}" -- --list --format terse $filter 2>"$scratch/list.err")
    if [ $? -ne 0 ]; then
        rows+=("FAIL|$label|does not build: $(tail -3 "$scratch/list.err" | tr '\n' ' ')")
        fail=$((fail + 1))
        continue
    fi
    # Ignored tests are helpers (a child process of another test) or
    # opt-in runs: listed, never run here.
    ignored=$(cargo test -q -p "$pkg" --all-features "${target[@]}" -- --list --format terse --ignored $filter 2>/dev/null \
        | sed -n 's/: test$//p')
    tests=$(sed -n 's/: test$//p' <<<"$list" | grep -vxF -f <(printf '%s\n' $ignored) || true)
    for t in $ignored; do
        notes+=("$label :: $t is #[ignore]d (not an exit test by itself)")
    done
    if [ -z "$tests" ]; then
        rows+=("FAIL|$label|no test found")
        fail=$((fail + 1))
        continue
    fi
    while IFS= read -r t; do
        [ -n "$t" ] || continue
        out="$scratch/out"
        echo "== $label :: $t"
        cargo test -q -p "$pkg" --all-features "${target[@]}" -- --exact "$t" --nocapture --test-threads=1 >"$out" 2>&1
        rc=$?
        why=$(grep -m1 -E '^(skipping|skipped):' "$out" | sed -E 's/^(skipping|skipped): ?//')
        if [ $rc -ne 0 ]; then
            rows+=("FAIL|$label :: $t|$(grep -m1 -E 'panicked|error' "$out" | cut -c1-160)")
            fail=$((fail + 1))
            tail -40 "$out"
        elif [ -n "$why" ]; then
            rows+=("SKIP|$label :: $t|$why")
            skip=$((skip + 1))
        else
            rows+=("PASS|$label :: $t|")
            pass=$((pass + 1))
        fi
    done <<<"$tests"
done

echo
echo "== Phase 5 exit tests"
printf '%-5s %-78s %s\n' RESULT TEST REASON
for r in "${rows[@]}"; do
    IFS='|' read -r res name why <<<"$r"
    printf '%-5s %-78s %s\n' "$res" "$name" "$why"
done
for n in "${notes[@]}"; do
    echo "note: $n"
done
if [ -s "$scratch/skips.log" ]; then
    echo "skip log (${prefix}_TEST_SKIP_LOG):"
    sed 's/^/  /' "$scratch/skips.log"
fi
echo
echo "passed $pass, failed $fail, skipped $skip (a skip is not a pass)"
[ "$fail" -eq 0 ] || exit 1
[ "$strict" -eq 1 ] && [ "$skip" -gt 0 ] && exit 3
exit 0
