#!/usr/bin/env bash
# Phase 7 exit tests (docs/specs/mobile.md 20.4), one command. Not part of
# `just ci`: the owner's process rule (spec 21) runs it once, at the end of
# the product, beside `scripts/phase6/exit.sh --strict`.
#
# Builds the workspace binaries first (E4, E6, E7 and E9 run the plugin
# tool's net-fetch helper and sandbox launcher, the agents plugin's
# executable and the session executable), then runs every exit test one
# test function at a time and prints, for each, PASS, FAIL or SKIP with
# the reason the test gave. A skip is never counted as a pass: with
# --strict any skip makes the script fail, and so does a missing file.
#
#   scripts/phase7/exit.sh                 E1 to E9, E11, E12
#   scripts/phase7/exit.sh E4 E9           only targets whose label matches
#   scripts/phase7/exit.sh --strict        fail on any skip
#   scripts/phase7/exit.sh --android       also E10 (the emulator must run)
#   scripts/phase7/exit.sh --no-build      reuse the binaries already built
#
# Targets:
#   E1  exit7_vpn_attach      pairing from the URI, sessions, attach over
#                             TLS, typing, echo, roaming, detach
#   E2  exit7_hosted_attach   the same through the Go broker (brokertap),
#                             blind check, ticket renewal at 6 h, expiry
#   E3  exit7_short_code      fingerprint first, wrong key, right key
#   E4  exit7_push            rule push and dead-man's switch through the
#                             Go relay's fake provider; epoch rollover
#   E5  exit7_providers       (the mobile-push crate) APNs, FCM, Web Push
#                             requests from the Go packages, opened by the
#                             phone; plus `go test` of those packages
#   E6  exit7_roles           read-only, grant prompts, OSC 52, decide
#   E7  exit7_agents          agents channel without an attachment, demo
#                             sessions, permission, no-watcher
#   E8  scripts/phase7/wording.sh   wording guards with positive controls
#   E9  exit7_secrets + scripts/phase7/static.sh
#   E10 the Android instrumented Exit7Test (only with --android)
#   E11 scripts/phase7/check.sh     check-android, check-ios, size budget
#   E12 crates/core exit7_session_picker (GUI7's picker on Xvfb)
#
# The Go programs are built offline from the services repository
# (<ENV_PREFIX>_SERVICES_REPO, else the sibling checkout) with
# GOPROXY=off; nothing listens beyond 127.0.0.1 and nothing contacts the
# network.
set -uo pipefail
cd "$(dirname "$0")/../.."

prefix=$(sed -n 's/^pub const ENV_PREFIX: &str = "\(.*\)";/\1/p' crates/brand/src/lib.rs)
[ -n "$prefix" ] || { echo "cannot read ENV_PREFIX from crates/brand" >&2; exit 2; }
bin=$(sed -n 's/^pub const BINARY_NAME: &str = "\(.*\)";/\1/p' crates/brand/src/lib.rs)
dirname_=$(sed -n 's/^pub const DIR_NAME: &str = "\(.*\)";/\1/p' crates/brand/src/lib.rs)

strict=0
build=1
android=0
filters=()
for a in "$@"; do
    case $a in
        --strict) strict=1 ;;
        --no-build) build=0 ;;
        --android) android=1 ;;
        -h|--help) sed -n 2,43p "$0"; exit 0 ;;
        *) filters+=("$a") ;;
    esac
done

# kind | package or script | target | features | label
targets=(
    "cargo|$bin-mobile-core|exit7_vpn_attach|testing|E1 exit7_vpn_attach"
    "cargo|$bin-mobile-core|exit7_hosted_attach|testing|E2 exit7_hosted_attach"
    "cargo|$bin-mobile-core|exit7_short_code|testing|E3 exit7_short_code"
    "cargo|$bin-mobile-core|exit7_push|testing|E4 exit7_push"
    "cargo|$bin-mobile-push|exit7_providers||E5 exit7_providers"
    "go|internal/push/apns internal/push/fcm internal/push/webpush|||E5 go test (providers)"
    "cargo|$bin-mobile-core|exit7_roles|testing|E6 exit7_roles"
    "cargo|$bin-mobile-core|exit7_agents|testing|E7 exit7_agents"
    "script|scripts/phase7/wording.sh|||E8 wording guards"
    "cargo|$bin-mobile-core|exit7_secrets|testing|E9 exit7_secrets"
    "script|scripts/phase7/static.sh|||E9 static checks"
    "script|scripts/phase7/check.sh|||E11 phone checks and size"
    "cargo|$bin-core|exit7_session_picker||E12 exit7_session_picker"
)
[ "$android" -eq 1 ] && targets+=("android|Exit7Test|||E10 Android Exit7Test")

wanted() {
    [ ${#filters[@]} -eq 0 ] && return 0
    local f
    for f in "${filters[@]}"; do
        [[ "$1" == *"$f"* ]] && return 0
    done
    return 1
}

services_repo() {
    local v="${prefix}_SERVICES_REPO"
    if [ -n "${!v:-}" ]; then
        printf '%s' "${!v}"
        return
    fi
    local d=$PWD
    while [ "$d" != / ]; do
        if [ -f "$d/$dirname_-services/go.mod" ]; then
            printf '%s' "$d/$dirname_-services"
            return
        fi
        d=$(dirname "$d")
    done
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
record() { # result label reason
    rows+=("$1|$2|$3")
    case $1 in
        PASS) pass=$((pass + 1)) ;;
        SKIP) skip=$((skip + 1)) ;;
        *) fail=$((fail + 1)) ;;
    esac
}

run_script() { # path label
    local out="$scratch/out" rc why
    echo "== $2"
    bash "$1" >"$out" 2>&1
    rc=$?
    why=$(grep -m1 -E '^(skipping|skipped)' "$out" | sed -E 's/^(skipping|skipped)[^:]*: ?//')
    if [ $rc -ne 0 ]; then
        record FAIL "$2" "$(grep -v '^$' "$out" | tail -1 | cut -c1-160)"
        tail -40 "$out"
    elif [ -n "$why" ]; then
        record SKIP "$2" "$why"
    else
        record PASS "$2" ""
    fi
}

for entry in "${targets[@]}"; do
    IFS='|' read -r kind pkg name feat label <<<"$entry"
    wanted "$label" || continue
    case $kind in
    script)
        if [ ! -e "$pkg" ]; then
            record MISSING "$label" "$pkg is not written"
            continue
        fi
        run_script "$pkg" "$label"
        continue
        ;;
    go)
        repo=$(services_repo)
        if [ -z "$repo" ] || ! command -v go >/dev/null; then
            record SKIP "$label" "the services checkout or Go is missing"
            continue
        fi
        echo "== $label"
        pkgs=()
        for p in $pkg; do pkgs+=("./$p"); done
        if (cd "$repo" && GOPROXY=off GOFLAGS= GOTOOLCHAIN=local CGO_ENABLED=0 go test -count=1 "${pkgs[@]}") >"$scratch/out" 2>&1; then
            record PASS "$label" ""
        else
            record FAIL "$label" "$(tail -1 "$scratch/out")"
            tail -40 "$scratch/out"
        fi
        continue
        ;;
    android)
        run_script scripts/phase7/android.sh "$label"
        continue
        ;;
    esac
    dir=${pkg#"$bin-"}
    if [ ! -e "crates/$dir/tests/$name.rs" ]; then
        record MISSING "$label" "crates/$dir/tests/$name.rs is not written"
        continue
    fi
    fflag=()
    [ -n "$feat" ] && fflag=(--features "$feat")
    list=$(cargo test -q -p "$pkg" "${fflag[@]}" --test "$name" -- --list --format terse 2>"$scratch/list.err")
    if [ $? -ne 0 ]; then
        record FAIL "$label" "does not build: $(tail -3 "$scratch/list.err" | tr '\n' ' ')"
        continue
    fi
    ignored=$(cargo test -q -p "$pkg" "${fflag[@]}" --test "$name" -- --list --format terse --ignored 2>/dev/null \
        | sed -n 's/: test$//p')
    tests=$(sed -n 's/: test$//p' <<<"$list" | grep -vxF -f <(printf '%s\n' $ignored) || true)
    for t in $ignored; do
        notes+=("$label :: $t is #[ignore]d (a known product defect; see the test's reason)")
    done
    if [ -z "$tests" ]; then
        record FAIL "$label" "no test found"
        continue
    fi
    while IFS= read -r t; do
        [ -n "$t" ] || continue
        out="$scratch/out"
        echo "== $label :: $t"
        cargo test -q -p "$pkg" "${fflag[@]}" --test "$name" -- --exact "$t" --nocapture --test-threads=1 >"$out" 2>&1
        rc=$?
        why=$(grep -m1 -E '^(skipping|skipped)' "$out" | sed -E 's/^(skipping|skipped)[^:]*: ?//')
        if [ $rc -ne 0 ]; then
            record FAIL "$label :: $t" "$(grep -m1 -A1 -E 'panicked' "$out" | tail -1 | cut -c1-160)"
            tail -40 "$out"
        elif [ -n "$why" ]; then
            record SKIP "$label :: $t" "$why"
        else
            record PASS "$label :: $t" ""
        fi
    done <<<"$tests"
done

echo
echo "== Phase 7 exit tests"
printf '%-7s %-78s %s\n' RESULT TEST REASON
for r in "${rows[@]}"; do
    IFS='|' read -r res name why <<<"$r"
    printf '%-7s %-78s %s\n' "$res" "$name" "$why"
done
for n in "${notes[@]}"; do
    echo "note: $n"
done
[ "$android" -eq 0 ] && echo "note: E10 (the Android instrumented test) not run; pass --android with the emulator running"
if [ -s "$scratch/skips.log" ]; then
    echo "skip log (${prefix}_TEST_SKIP_LOG):"
    sed 's/^/  /' "$scratch/skips.log"
fi
echo
echo "passed $pass, failed $fail, skipped $skip (a skip is not a pass)"
[ "$fail" -eq 0 ] || exit 1
[ "$strict" -eq 1 ] && [ "$skip" -gt 0 ] && exit 3
exit 0
