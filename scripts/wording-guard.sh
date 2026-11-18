#!/usr/bin/env bash
# Phone-build wording guard (docs/specs/supporter-services.md principle 8,
# 3.5, 23.6), run by `just wording-guard` and by CI (the same script).
#
# The crates a Phase 7 phone build will link may carry no supporter, tier,
# price or purchase wording in a string literal (Apple guideline 3.1.1: the
# app takes a service URL only). Desktop-only wording lives in
# crates/core's settings page module and in the services. Only the crates'
# `src/` is searched (tests and fixtures do not ship). Every string literal
# is read, as a small Rust tokenizer finds it: plain, byte and raw strings
# (`r"…"`, `r#"…"#`), also across lines; comments and character literals
# are skipped. A literal that is exactly a protocol identifier (the attach
# protocol's `Subscribe`, `Unsubscribe` and `EventsSubscribe` kinds, the
# `subscribe` field) is not wording.
#
# What it cannot see (spec 3.5 states it): comments and doc comments, files
# pulled in with `include_str!`/`include_bytes!`, text assembled at run
# time (`concat!`, `format!` pieces each pass on their own), crates outside
# the list below, and words outside the list.
set -euo pipefail
cd "$(dirname "$0")/.."
crates=(session-proto session-client session-tls ws broker-client grant pairing qr sync crypto vt-core render relay-client)
words='supporter|tier|price|pricing|purchase|subscribe|subscription|upgrade to|patreon|license key|donate|donation|sponsor|premium'
# Protocol identifiers that contain a word above, allowed as exact literals.
allowed='^(Subscribe|Unsubscribe|EventsSubscribe|subscribe)$'
dirs=()
for c in "${crates[@]}"; do
    dir="crates/$c/src"
    [ -d "$dir" ] || { echo "wording guard: $dir is missing"; exit 1; }
    dirs+=("$dir")
done
hits=$(find "${dirs[@]}" -name '*.rs' -print0 | WORDS="$words" ALLOWED="$allowed" xargs -0 perl -0777 -ne '
    my ($w, $ok) = ($ENV{WORDS}, $ENV{ALLOWED});
    while (/\G(?:
        (\/\/[^\n]*)
      | (\/\*.*?\*\/)
      | b?r(\#*)"(.*?)"\3
      | b?"((?:[^"\\]|\\.)*)"
      | \x27(?:[^\x27\\\n]|\\[^\x27\n]{1,10})\x27
      | [A-Za-z_][A-Za-z0-9_]*
      | .
    )/gsx) {
        my $lit = defined $4 ? $4 : $5;
        next unless defined $lit;
        next if $lit =~ /$ok/;
        if ($lit =~ /(^|[^a-z])($w)/i) {
            my $line = 1 + (substr($_, 0, $-[0]) =~ tr/\n//);
            (my $show = $lit) =~ s/\s+/ /g;
            print "$ARGV:$line: \"$show\"\n";
        }
    }' || true)
if [ -n "$hits" ]; then
    echo "$hits"
    echo 'supporter, tier, price or purchase wording in a crate a phone build links'
    exit 1
fi
echo "wording guard ok (${#crates[@]} crates)"
