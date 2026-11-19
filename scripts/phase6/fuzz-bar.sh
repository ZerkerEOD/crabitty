#!/usr/bin/env bash
# The fuzz exit bar (supporter-services 23.4, 23.6): every cargo-fuzz
# target of every fuzz workspace in this repository, and with `--go` every
# Go `Fuzz*` target of the services repository, run for SECONDS each
# (default 600, the 10 CPU-minute bar). One result line per target; a
# failing target does not stop the others; the exit status is 1 when any
# failed.
#
#   scripts/phase6/fuzz-bar.sh [SECONDS] [--go [SERVICES_DIR]] [--list]
#
# Run it on the CI host's fuzz lane (AGENT-RULES: `RCI_LANE=fuzz`), never
# on a laptop. The host's nightly is older than the workspace toolchain, so
# cargo-fuzz runs on the workspace toolchain with `RUSTC_BOOTSTRAP=1` and
# without a sanitizer (`--sanitizer none`), as the earlier campaigns did.
# A crash leaves its input under the workspace's `artifacts/<target>/`;
# minimise it (`cargo fuzz tmin`) and commit it under `regressions/`.
#
# The runner's container keeps no files, so for every failing target this
# script prints into its own output the last 60 lines of the target's log
# and every artifact the run left (cargo-fuzz `artifacts/<target>/`, Go
# `testdata/fuzz/<target>/`), each as a line `ARTIFACT <path>` followed by
# one line of its base64. `base64 -d` of that line gives the input back.
#
# Fuzz workspaces are found, not listed: every `*/fuzz/Cargo.toml` with
# `cargo-fuzz = true` anywhere in the repository (build output, `.git` and
# agent worktrees skipped), so a crate added later is covered with no edit.
set -uo pipefail
cd "$(dirname "$0")/../.."
secs=600
go=0
services=../crabitty-services
list=0
while [ $# -gt 0 ]; do
    case "$1" in
        --go)
            go=1
            if [ $# -gt 1 ] && [ "${2#--}" = "$2" ] && [ -d "$2" ]; then
                services=$2
                shift
            fi
            ;;
        --list) list=1 ;;
        *[!0-9]* | '') echo "usage: $0 [SECONDS] [--go [SERVICES_DIR]] [--list]" >&2; exit 2 ;;
        *) secs=$1 ;;
    esac
    shift
done
root=$PWD
results=()
failed=0
total=0
record() {
    results+=("$1")
    echo "fuzz-bar: $1"
}
# Files under directory $1, one path per line (nothing when it is missing).
snapshot() {
    [ -d "$1" ] && find "$1" -type f 2>/dev/null | sort
    return 0
}
# A failed target's evidence: the tail of log $1, then every file under
# directory $2 that the list $3 (a `snapshot` from before the run) lacks.
evidence() {
    local log=$1 dir=$2 before=$3 f
    echo "fuzz-bar: --- last 60 lines of the log ---"
    tail -n 60 "$log"
    echo "fuzz-bar: --- end of log ---"
    while IFS= read -r f; do
        [ -n "$f" ] || continue
        echo "ARTIFACT ${f#"$root"/}"
        base64 -w0 "$f"
        echo
    done < <(comm -13 <(printf '%s\n' "$before") <(snapshot "$dir"))
}
while IFS= read -r manifest; do
    dir=$(dirname "$manifest")
    grep -q 'cargo-fuzz = true' "$manifest" || continue
    targets=$(cd "$dir" && RUSTC_BOOTSTRAP=1 cargo fuzz list 2>/dev/null) || {
        record "FAIL  ${dir#"$root"/} (cargo fuzz list failed)"
        failed=1
        continue
    }
    for t in $targets; do
        total=$((total + 1))
        if [ "$list" -eq 1 ]; then
            record "list  ${dir#"$root"/} $t"
            continue
        fi
        log=$(mktemp)
        start=$(date +%s)
        before=$(snapshot "$root/$dir/artifacts/$t")
        if (cd "$dir" && RUSTC_BOOTSTRAP=1 cargo fuzz run --sanitizer none "$t" -- \
            -max_total_time="$secs" >"$log" 2>&1); then
            runs=$(grep -oE '#[0-9]+[[:space:]]+DONE' "$log" | tail -1 | grep -oE '[0-9]+' || true)
            record "ok    ${dir#"$root"/} $t $(( $(date +%s) - start ))s ${runs:+$runs execs}"
        else
            record "FAIL  ${dir#"$root"/} $t (log tail and artifacts below)"
            evidence "$log" "$root/$dir/artifacts/$t" "$before"
            failed=1
        fi
        rm -f "$log"
    done
done < <(find . \( -name target -o -name .git -o -name .claude -o -name node_modules \) -prune \
    -o -path '*/fuzz/Cargo.toml' -print 2>/dev/null | sed 's|^\./||' | sort)
if [ "$go" -eq 1 ]; then
    if [ ! -f "$services/go.mod" ]; then
        record "FAIL  go: no services repository at $services"
        failed=1
    else
        export GOFLAGS=${GOFLAGS:--mod=vendor} GOPROXY=off GOTOOLCHAIN=local
        while IFS= read -r pkg; do
            for t in $(cd "$services" && go test -list '^Fuzz' "$pkg" 2>/dev/null | grep '^Fuzz'); do
                total=$((total + 1))
                if [ "$list" -eq 1 ]; then
                    record "list  go $pkg $t"
                    continue
                fi
                log=$(mktemp)
                corpus="$services/$pkg/testdata/fuzz/$t"
                before=$(snapshot "$corpus")
                if (cd "$services" && go test -run='^$' -fuzz="^$t\$" -fuzztime="${secs}s" "$pkg" >"$log" 2>&1); then
                    record "ok    go $pkg $t ${secs}s"
                else
                    record "FAIL  go $pkg $t (log tail and artifacts below)"
                    evidence "$log" "$corpus" "$before"
                    failed=1
                fi
                rm -f "$log"
            done
        done < <(cd "$services" && grep -rl --include='*_test.go' '^func Fuzz' . | xargs -n1 dirname | sort -u)
    fi
fi
echo "fuzz-bar: $total targets, $([ "$failed" -eq 0 ] && echo 'all clean' || echo 'FAILURES above') (${secs}s each)"
exit "$failed"
