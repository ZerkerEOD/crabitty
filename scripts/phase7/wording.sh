#!/usr/bin/env bash
# Exit test E8 (docs/specs/mobile.md 20.4, 16): the app-store wording guard
# passes over everything a phone build ships, and its positive controls
# fail as they must.
#
# 1. The Rust half (16 item 1): scripts/wording-guard.sh over the string
#    literals of every workspace crate in the phone libraries' normal
#    dependency graph. It checks its planted fixture first and refuses to
#    pass if the fixture is not caught; this script also requires the
#    guard to say so, and runs the guard's scanner once more on a copy of
#    the fixture to see it fail by itself.
# 2. The dependency rules of 4.3 (scripts/mobile/guards.sh, the rest of
#    `just mobile-guards`).
# 3. The mobile repository's half (16 item 2): its scripts/wording-guard.sh
#    over the Kotlin and Swift literals, resources, string catalogs and
#    Info.plist values, which first flags every planted fixture and passes
#    the clean one. The repository is <ENV_PREFIX>_MOBILE_REPO, else the
#    sibling checkout named by the brand (`<BINARY_NAME>-mobile`, as
#    `brand-gen mobile-repo-name` prints it).
#    Without it this half is a skip (a `skipping:` line), never a pass.
set -uo pipefail
cd "$(dirname "$0")/../.."
root=$(pwd)
fail=0

echo "== the Rust half (16 item 1)"
out=$(scripts/wording-guard.sh 2>&1)
rc=$?
echo "$out"
if [ $rc -ne 0 ]; then
    echo "E8: the Rust wording guard failed"
    fail=1
elif ! grep -q 'positive control caught' <<<"$out"; then
    echo "E8: the Rust wording guard did not report its positive control"
    fail=1
fi

# The positive control on its own: the guard run against a tree whose
# fixture is replaced by a clean one must fail (the guard does not pass
# when its control is not caught).
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
mkdir -p "$scratch/scripts/mobile"
cp scripts/wording-guard.sh "$scratch/scripts/"
printf '// clean\nconst X: &str = "nothing to see";\n' >"$scratch/scripts/mobile/wording-guard-fixture.rs"
if (cd "$scratch" && bash scripts/wording-guard.sh >/dev/null 2>&1); then
    echo "E8: the guard passed although its planted fixture was clean (positive control broken)"
    fail=1
else
    echo "positive control: a guard whose fixture is clean fails, as it must"
fi

echo "== the dependency rules (4.3)"
if ! scripts/mobile/guards.sh; then
    echo "E8: scripts/mobile/guards.sh failed"
    fail=1
fi

echo "== the mobile repository's half (16 item 2)"
prefix=$(sed -n 's/^pub const ENV_PREFIX: &str = "\(.*\)";/\1/p' crates/brand/src/lib.rs)
var="${prefix}_MOBILE_REPO"
mobile=${!var:-}
if [ -z "$mobile" ]; then
    # `brand-gen mobile-repo-name`: <BINARY_NAME>-mobile (read, not built).
    bin=$(sed -n 's/^pub const BINARY_NAME: &str = "\(.*\)";/\1/p' crates/brand/src/lib.rs)
    name=${bin:+$bin-mobile}
    [ -n "$name" ] && mobile="$root/../$name"
    # A worktree: the repositories sit beside the main checkout.
    if [ -n "$name" ] && [ ! -d "$mobile" ]; then
        main=$(git -C "$root" rev-parse --path-format=absolute --git-common-dir 2>/dev/null || true)
        [ -n "$main" ] && mobile="$(dirname "$main")/../$name"
    fi
fi
if [ -z "$mobile" ] || [ ! -f "$mobile/scripts/wording-guard.sh" ]; then
    echo "skipping: E8 mobile half: the mobile repository was not found (set $var)"
else
    if ! RUST_REPO="$root" bash "$mobile/scripts/wording-guard.sh"; then
        echo "E8: the mobile repository's wording guard failed"
        fail=1
    fi
fi
exit $fail
