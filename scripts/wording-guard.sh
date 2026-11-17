#!/usr/bin/env bash
# Phone-build wording guard (docs/specs/supporter-services.md principle 8,
# 3.5, 23.6), run by `just wording-guard` and by CI (the same script).
#
# The crates a Phase 7 phone build will link may carry no supporter, tier,
# price or purchase wording in a string literal (Apple guideline 3.1.1: the
# app takes a service URL only). Desktop-only wording lives in
# crates/core's settings page module and in the services. Only the crates'
# `src/` is searched (tests and fixtures do not ship); a literal that is
# exactly a protocol identifier (the attach protocol's `Subscribe`,
# `Unsubscribe` and `EventsSubscribe` kinds, the `subscribe` field) is not
# wording.
set -euo pipefail
cd "$(dirname "$0")/.."
crates=(session-proto session-client session-tls ws broker-client grant pairing qr sync crypto vt-core render)
words='supporter|tier|price|purchase|subscribe|upgrade to|patreon|license key'
# Protocol identifiers that contain a word above, allowed as exact literals.
allowed='^"(Subscribe|Unsubscribe|EventsSubscribe|subscribe)"$'
bad=0
for c in "${crates[@]}"; do
    dir="crates/$c/src"
    [ -d "$dir" ] || { echo "wording guard: $dir is missing"; exit 1; }
    while IFS= read -r hit; do
        file=${hit%%:*}
        rest=${hit#*:}
        line=${rest%%:*}
        lit=${rest#*:}
        if grep -Eq "$allowed" <<<"$lit"; then
            continue
        fi
        echo "$file:$line: $lit"
        bad=1
    done < <(grep -rnoE --include='*.rs' '"([^"\\]|\\.)*"' "$dir" \
        | grep -iE "(^|[^a-z])($words)" || true)
done
if [ "$bad" -ne 0 ]; then
    echo 'supporter, tier, price or purchase wording in a crate a phone build links'
    exit 1
fi
echo "wording guard ok (${#crates[@]} crates)"
