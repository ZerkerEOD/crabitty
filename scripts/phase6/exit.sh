#!/usr/bin/env bash
# Phase 6 exit tests (docs/specs/supporter-services.md 23.5), one command.
#
# Builds the workspace binaries first (exit test 3 runs the session
# executable and the plugin tool's net-fetch helper), then runs every exit
# test one test function at a time and prints, for each, PASS, FAIL or SKIP
# with the reason the test gave. A skip is never counted as a pass: the
# summary lists skips separately, and with --strict any skip makes the
# script fail (spec 23: `exit.sh --strict` on the CI host is the bar).
#
#   scripts/phase6/exit.sh                   every exit test
#   scripts/phase6/exit.sh hosted blind      only targets whose label matches
#   scripts/phase6/exit.sh --strict          fail on any skip
#   scripts/phase6/exit.sh --no-build        reuse the binaries already built
#
# Targets (each file's header says what it covers and what it leaves out):
#    1  exit6_hosted_attach            fake entitlement server, Go broker
#                                      (remote authorizer), grant flow,
#                                      pairing and attach through the broker
#    2  exit6_broker_blind             brokertap build, canary search, the
#                                      ClientHello check, positive control
#    3  exit6_selfhost_nokey           none and static authorizers, TLS and
#                                      broker pairing, sync round trip,
#                                      dead-man's switch by SIGSTOP, no
#                                      TESTKEY- anywhere
#    4  exit6_vpn_attach               5  exit6_pairing
#    6  exit6_revocation (direct TLS), exit6_revocation_hosted (broker)
#    7  exit6_grants                   8  exit6_push
#    9  exit6_sync                    10  exit6_managed_rules
#   11  exit6_rotation
#   12  exit6_unpaired_limits, exit6_unpaired_limits_hosted (broker counters)
#    +  any other crates/{sessiond,session}/tests/exit6_*.rs, and the
#       library's Go runs (broker::hosted_tests, sync::go_tests)
#
# A target whose file does not exist is reported as MISSING and fails the
# run. The Go programs are built offline from the services repository
# (<ENV_PREFIX>_SERVICES_REPO, else the sibling checkout
# ../<binary>-services) with GOPROXY=off; nothing listens beyond 127.0.0.1
# and nothing contacts the network.
set -uo pipefail
cd "$(dirname "$0")/../.."

prefix=$(sed -n 's/^pub const ENV_PREFIX: &str = "\(.*\)";/\1/p' crates/brand/src/lib.rs)
[ -n "$prefix" ] || { echo "cannot read ENV_PREFIX from crates/brand" >&2; exit 2; }
bin=$(sed -n 's/^pub const BINARY_NAME: &str = "\(.*\)";/\1/p' crates/brand/src/lib.rs)

strict=0
build=1
filters=()
for a in "$@"; do
    case $a in
        --strict) strict=1 ;;
        --no-build) build=0 ;;
        -h|--help) sed -n 2,37p "$0"; exit 0 ;;
        *) filters+=("$a") ;;
    esac
done

# package | cargo target selector | label
targets=(
    "$bin-sessiond|--test exit6_hosted_attach|1 exit_hosted_attach"
    "$bin-sessiond|--test exit6_broker_blind|2 exit_broker_blind"
    "$bin-sessiond|--test exit6_selfhost_nokey|3 exit_selfhost_nokey"
    "$bin-sessiond|--test exit6_vpn_attach|4 exit_vpn_attach"
    "$bin-sessiond|--test exit6_pairing|5 exit_pairing"
    "$bin-sessiond|--test exit6_revocation|6 exit_revocation (TLS)"
    "$bin-sessiond|--test exit6_revocation_hosted|6 exit_revocation (broker)"
    "$bin-sessiond|--test exit6_grants|7 exit_grants"
    "$bin-sessiond|--test exit6_push|8 exit_push"
    "$bin-sessiond|--test exit6_sync|9 exit_sync"
    "$bin-sessiond|--test exit6_managed_rules|10 exit_managed_rules"
    "$bin-sessiond|--test exit6_rotation|11 exit_rotation"
    "$bin-sessiond|--test exit6_unpaired_limits|12 exit_unpaired_limits"
    "$bin-sessiond|--test exit6_unpaired_limits_hosted|12 exit_unpaired_limits (broker counters)"
    "$bin-sessiond|--lib broker::hosted_tests|+ broker_hosted_go"
    "$bin-sessiond|--lib sync::go_tests|+ sync_go"
)
# Other exit6 files (a package may split a test across files).
listed=" $(printf '%s\n' "${targets[@]}" | sed -n 's/.*--test \([^|]*\)|.*/\1/p' | tr '\n' ' ') "
for dir in sessiond session; do
    for f in crates/$dir/tests/exit6_*.rs; do
        [ -e "$f" ] || continue
        t=$(basename "$f" .rs)
        [[ "$listed" == *" $t "* ]] && continue
        targets+=("$bin-$dir|--test $t|+ $t")
    done
done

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
    if [ "$kind" = --lib ]; then
        target=(--lib)
        filter=$name
    else
        dir=${pkg#"$bin-"}
        if [ ! -e "crates/$dir/tests/$name.rs" ]; then
            rows+=("MISSING|$label|crates/$dir/tests/$name.rs is not written")
            fail=$((fail + 1))
            continue
        fi
        target=(--test "$name")
        filter=""
    fi
    list=$(cargo test -q -p "$pkg" --all-features "${target[@]}" -- --list --format terse $filter 2>"$scratch/list.err")
    if [ $? -ne 0 ]; then
        rows+=("FAIL|$label|does not build: $(tail -3 "$scratch/list.err" | tr '\n' ' ')")
        fail=$((fail + 1))
        continue
    fi
    # Ignored tests are helpers or opt-in runs: listed, never run here.
    ignored=$(cargo test -q -p "$pkg" --all-features "${target[@]}" -- --list --format terse --ignored $filter 2>/dev/null \
        | sed -n 's/: test$//p')
    tests=$(sed -n 's/: test$//p' <<<"$list" | grep -vxF -f <(printf '%s\n' $ignored) || true)
    for t in $ignored; do
        notes+=("$label :: $t is #[ignore]d")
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
        why=$(grep -m1 -E '^(skipping|skipped)' "$out" | sed -E 's/^(skipping|skipped)[^:]*: ?//')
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
echo "== Phase 6 exit tests"
printf '%-7s %-78s %s\n' RESULT TEST REASON
for r in "${rows[@]}"; do
    IFS='|' read -r res name why <<<"$r"
    printf '%-7s %-78s %s\n' "$res" "$name" "$why"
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
