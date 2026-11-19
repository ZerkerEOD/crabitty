#!/usr/bin/env bash
# Phone-build wording guard (docs/specs/mobile.md 16 item 1, replacing the
# fixed crate list of supporter-services spec 3.5), run by
# `just wording-guard` (and `just mobile-guards`) and by CI.
#
# No supporter, tier, price or purchase wording in a string literal of any
# workspace crate the phone libraries link (Apple guideline 3.1.1; ADR 0001
# item 11): the normal dependency graph of crabitty-mobile-core and
# crabitty-mobile-push, computed with `cargo metadata --filter-platform
# aarch64-linux-android` so the list cannot go stale. Only `src/` is read
# (tests and fixtures do not ship), plus every file a graph crate pulls in
# with `#[path = "…"]` (the agents schema, sanitiser and model, spec 9).
# crabitty-core's desktop-only modules (behind its `desktop` feature, off
# in the phone library, spec 19.5) are skipped, after checking that
# `crates/core/src/lib.rs` still gates each of them.
#
# Every string literal is read, as a small Rust tokenizer finds it: plain,
# byte and raw strings (`r"…"`, `r#"…"#`), also across lines; comments and
# character literals are skipped. A literal that is exactly an allowed
# protocol identifier is not wording. Each run first checks a planted
# fixture (positive control, 16 item 3).
#
# What it cannot see (spec 16 item 4): comments and doc comments, files
# pulled in with `include_str!`/`include_bytes!`, text assembled at run
# time, text in images, text from daemons and services.
set -euo pipefail
cd "$(dirname "$0")/.."
words='supporter|tier|price|pricing|purchase|subscribe|subscription|upgrade to|patreon|license key|donate|donation|sponsor|premium'
# Exact literals that are identifiers, not wording: the attach protocol's
# `Subscribe`, `Unsubscribe`, `EventsSubscribe` kinds and `subscribe`
# field; the config keys and plugin RPC methods `session.subscribe`,
# `events.subscribe`, `events2.subscribe`, `terminal2.subscribe`; the tmux
# control-mode notification `%subscription-changed` and its parser's error
# text (crates/tmux-cc/src/parser.rs; mobile spec 16 item 1).
allowed='^(Subscribe|Unsubscribe|EventsSubscribe|subscribe|session\.subscribe|events2?\.subscribe|terminal2\.subscribe|%subscription-changed|no .:. in %subscription-changed)$'
# crabitty-core's modules behind `desktop` (crates/core/Cargo.toml).
desktop_mods=(window services_page sync_page pairing_ui devices_ui tray)

scan() {
    WORDS="$words" ALLOWED="$allowed" xargs -0 perl -0777 -ne '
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
            my $at = $-[0];
            my $lit = defined $4 ? $4 : $5;
            next unless defined $lit;
            next if $lit =~ /$ok/;
            if ($lit =~ /(^|[^a-z])($w)/i) {
                my $line = 1 + (substr($_, 0, $at) =~ tr/\n//);
                (my $show = $lit) =~ s/\s+/ /g;
                print "$ARGV:$line: \"$show\"\n";
            }
        }' || true
}

# 1. Positive control: the planted fixture must be caught.
fixture=scripts/mobile/wording-guard-fixture.rs
if [ -z "$(printf '%s\0' "$fixture" | scan)" ]; then
    echo "wording guard: the planted fixture $fixture was not caught (positive control)"
    exit 1
fi

# 2. The desktop modules must still be gated in crabitty-core.
for m in "${desktop_mods[@]}"; do
    if ! perl -0777 -ne "exit(!/#\[cfg\(feature = \"desktop\"\)\]\n(pub )?mod $m;/)" crates/core/src/lib.rs; then
        echo "wording guard: crates/core/src/lib.rs no longer gates \`$m\` behind \`desktop\`"
        exit 1
    fi
done

# 3. The phone graph's workspace crates (normal dependencies only).
dirs=$(cargo metadata --offline --format-version 1 --filter-platform aarch64-linux-android \
    | perl -MJSON::PP -0777 -ne '
        my $m = decode_json($_);
        my %ws = map { $_ => 1 } @{$m->{workspace_members}};
        my %dir = map { $_->{id} => ($_->{manifest_path} =~ s{/Cargo\.toml$}{}r) } @{$m->{packages}};
        my %name = map { $_->{id} => $_->{name} } @{$m->{packages}};
        my %deps = map { $_->{id} => [ map { $_->{pkg} } grep {
            grep { !defined $_->{kind} } @{$_->{dep_kinds}} } @{$_->{deps}} ] } @{$m->{resolve}{nodes}};
        my @todo = grep { $name{$_} =~ /^crabitty-mobile-(core|push)$/ } keys %ws;
        die "mobile crates missing\n" unless @todo == 2;
        my %seen;
        while (my $id = shift @todo) {
            next if $seen{$id}++;
            push @todo, @{$deps{$id} || []};
        }
        print "$dir{$_}\n" for sort grep { $ws{$_} } keys %seen;')
root=$(pwd)
files=()
while IFS= read -r d; do
    rel=${d#"$root"/}
    [ -d "$rel/src" ] || { echo "wording guard: $rel/src is missing"; exit 1; }
    while IFS= read -r -d '' f; do
        if [ "$rel" = crates/core ]; then
            skip=
            for m in "${desktop_mods[@]}"; do
                case "$f" in "crates/core/src/$m.rs" | "crates/core/src/$m/"*) skip=1 ;; esac
            done
            [ -n "$skip" ] && continue
        fi
        files+=("$f")
    done < <(find "$rel/src" -name '*.rs' -print0)
done <<<"$dirs"
crates=$(wc -l <<<"$dirs")

# 4. Files pulled in with #[path = "…"], relative to the including file.
while IFS= read -r p; do
    files+=("$p")
done < <(printf '%s\0' "${files[@]}" | xargs -0 perl -ne '
    if (/#\[path\s*=\s*"([^"]+)"\]/) {
        (my $d = $ARGV) =~ s{/[^/]*$}{};
        print "$d/$1\n";
    }' | sort -u)

hits=$(printf '%s\0' "${files[@]}" | scan)
if [ -n "$hits" ]; then
    echo "$hits"
    echo 'supporter, tier, price or purchase wording in a crate a phone build links'
    exit 1
fi
echo "wording guard ok ($crates crates, ${#files[@]} files; positive control caught)"
