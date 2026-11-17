#!/usr/bin/env bash
# Named-limit literal guard (docs/specs/supporter-services.md principle 4,
# 9.4, 23.6), run by `just limit-guard` and by CI (the same script); the
# services repository runs the same rule in its own `just ci`.
#
# The product knows no caps: limit names are protocol, their values come
# only from the entitlement answer, an operator's credential file or
# nowhere. A numeric literal next to one of the names of 9.4 on the same
# line (`"tunnel.clients": 4`, `("sync.blobs", 256)`, `"relay.watches" =>
# 8`) outside test code and fixtures fails. Searched: Rust sources and
# manifests, TOML and JSON outside `tests/`, `fuzz/`, `testdata/` and
# `fixtures/` directories and the specifications.
set -euo pipefail
cd "$(dirname "$0")/.."
names='relay\.(watches|pushes_day|push_devices)|sync\.(bytes|blobs)|tunnel\.(clients|bytes_day|bytes_month|idle_s)'
pattern="[\"'\`]($names)[\"'\`][^\"'\`]{0,40}[=:,>][^\"'\`0-9]{0,8}[0-9]"
hits=$(grep -rnE --include='*.rs' --include='*.toml' --include='*.json' "$pattern" \
    crates shells plugins sdk 2>/dev/null \
    | grep -vE '^[^:]*/(tests|fuzz|testdata|fixtures|benches)/' \
    | grep -vE '^[^:]*/target/' || true)
if [ -n "$hits" ]; then
    echo "$hits"
    echo 'a numeric value is assigned to a named limit (spec 9.4): values are data, never code'
    exit 1
fi
echo 'limit literal guard ok'
