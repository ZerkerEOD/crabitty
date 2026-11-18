#!/usr/bin/env bash
# Named-limit literal guard (docs/specs/supporter-services.md principle 4,
# 9.4, 23.6), run by `just limit-guard` and by CI (the same script); the
# services repository runs the same rule in its own `just ci`.
#
# The product knows no caps: limit names are protocol, their values come
# only from the entitlement answer, an operator's credential file or
# nowhere. Fails on a value next to one of the names of 9.4, within 40
# characters and across line breaks (`"tunnel.clients": 4`,
# `("sync.blobs",\n    256)`, `"relay.watches" => 8`), where the value is a
# numeric literal or a SCREAMING_CASE constant (`("tunnel.clients", N)`,
# `"sync.blobs" => MAX_BLOBS`), outside test code and fixtures. Searched:
# Rust sources and manifests, TOML and JSON outside `tests/`, `fuzz/`,
# `testdata/`, `fixtures/` and `benches/` directories and the crates'
# `src/testing` modules (in-process fakes of the services for tests: the
# fake sync server mirrors the Go server's technical maxima); the
# specifications are not searched.
#
# What it cannot see (spec 9.4 states it): a name built at run time
# (`format!("tunnel.{}", ..)`), a name outside the list below (a limit
# added later must be added here), a value further than 40 characters from
# the name or reached through a lower-case binding or a function call.
set -euo pipefail
cd "$(dirname "$0")/.."
names='relay\.(watches|pushes_day|push_devices)|sync\.(bytes|blobs)|tunnel\.(clients|bytes_day|bytes_month|idle_s)'
files=$(grep -rlE --include='*.rs' --include='*.toml' --include='*.json' "$names" \
    crates shells plugins sdk 2>/dev/null \
    | grep -vE '/(tests|fuzz|testdata|fixtures|benches|target)/' \
    | grep -vE '/src/testing(\.rs|/)' || true)
hits=""
if [ -n "$files" ]; then
    # One file at a time, read whole, so a value on the next line counts.
    hits=$(NAMES="$names" perl -0777 -ne '
        my $n = $ENV{NAMES};
        while (/["\x27`]($n)["\x27`][^"\x27`]{0,40}?[=:,>][^"\x27`0-9A-Za-z_]{0,8}([0-9]|[A-Z](?:[A-Z0-9_]*[A-Z0-9])?\b)/g) {
            my $line = 1 + (substr($_, 0, $-[0]) =~ tr/\n//);
            my $what = $&;
            $what =~ s/\s+/ /g;
            print "$ARGV:$line: $what\n";
        }' $files)
fi
if [ -n "$hits" ]; then
    echo "$hits"
    echo 'a value is assigned to a named limit (spec 9.4): values are data, never code'
    exit 1
fi
echo 'limit literal guard ok'
