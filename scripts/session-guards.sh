#!/usr/bin/env bash
# Remote-sessions dependency guards (docs/specs/remote-sessions.md 3.1, 3.2,
# 23.6), extended for Phase 6 (docs/specs/supporter-services.md 3.5, 23.6),
# run by `just session-guards` and by CI. See the justfile comment.
# Phase 7 (docs/specs/mobile.md 4.3) adds the mobile crates: none is in the
# GUI's graph; mobile-core, mobile-push, mobile-net and device-agent may reach
# aws-lc-rs; mobile-net and mobile-core may link rustls directly (the rest of
# 4.3 is scripts/mobile/guards.sh).
set -euo pipefail
graph() { cargo tree -p "$1" -e normal,build --prefix none --format '{p}' "${@:2}" | awk '{print $1}' | sort -u; }
# `<package> <enabled features>` per line.
features() { cargo tree -p "$1" -e normal,build --prefix none --format '{p} {f}' "${@:2}" | sed 's/ v[^ ]*//' | sort -u; }
new='^crabitty-(session|session-proto|session-transport|session-client|sessiond|tui|notify|tmux-cc|crypto|relay-client|session-tls|ws|broker-client|grant|pairing|qr|sync|mobile-core|mobile-push|mobile-surface|mobile-net|device-agent)$'
launcher=$(graph crabitty --target x86_64-unknown-linux-gnu)
if grep -E "$new" <<<"$launcher" | grep -v -x crabitty-session-proto; then
    echo 'the Linux launcher links a session crate other than session-proto'; exit 1
fi
if grep -E '^(ruzstd|aws-lc-rs|aws-lc-sys|ring|rustls)$' <<<"$launcher"; then
    echo 'the Linux launcher links session-proto with `codec`, or cryptography'; exit 1
fi
# The GUI links of the session and Phase 6 crates only these (Phase 6 adds
# the QR encoder, which holds no cryptography; spec 3.5).
gui_allowed='^crabitty-(session-proto|session-transport|session-client|notify|tmux-cc|qr)$'
for exe in "crabitty-gui --target x86_64-unknown-linux-gnu" "crabitty-shell-windows --target x86_64-pc-windows-msvc"; do
    g=$(graph $exe)
    for c in $(grep -E "$new" <<<"$g" || true); do
        [[ "$c" =~ $gui_allowed ]] || { echo "${exe%% *} links $c"; exit 1; }
    done
    if grep -E '^(aws-lc-rs|aws-lc-sys|ring|rustls|openssl|openssl-sys|native-tls|ureq)$' <<<"$g"; then
        echo "${exe%% *} links cryptography or a TLS stack"; exit 1
    fi
done
daemon=$(graph crabitty-session --target all)
if grep -E '^(gtk4|gtk4-sys|gio|gio-sys|glib|wgpu|wgpu-core|wgpu-hal)$' <<<"$daemon"; then
    echo 'the session executable links GTK, GIO or wgpu'; exit 1
fi
# aws-lc-rs: the Phase 5 crates and the Phase 6 crates that use
# crabitty-crypto, and the audit log plugin (its own sandboxed process: it
# seals stored command output); never the QR encoder. In the workspace graph Cargo
# unifies rustls's features, so every rustls user (notify-email and the
# plugin registry with ring) shows an aws-lc-rs edge it does not have on
# its own: each candidate's own graph decides.
candidates=$(cargo tree --workspace -i aws-lc-rs -e normal --prefix none --format '{p}' --target all \
    | awk '{print $1}' | grep '^crabitty-' | sort -u)
users=""
for u in $candidates; do
    if graph "$u" --target all | grep -q -x aws-lc-rs; then
        users="$users $u"
    fi
done
for u in $users; do
    [[ "$u" =~ ^crabitty-(crypto|relay-client|sessiond|session|session-tls|ws|broker-client|grant|pairing|sync|mobile-core|mobile-push|mobile-net|device-agent|plugin-audit-log)$ ]] \
        || { echo "aws-lc-rs reaches $u"; exit 1; }
done
# rustls is linked directly only by session-tls and broker-client (and the
# sandboxed notify-email plugin with ring, as in Phase 5); the daemon, the
# session executable and pairing (for the broker ticket) reach it through
# them (spec 3.5).
direct=$(cargo tree --workspace -i rustls -e normal --depth 1 --prefix none --format '{p}' --target all \
    | awk '{print $1}' | grep '^crabitty-' | sort -u)
for u in $direct; do
    [[ "$u" =~ ^crabitty-(session-tls|broker-client|plugin-notify-email|mobile-net|mobile-core)$ ]] \
        || { echo "$u links rustls directly"; exit 1; }
done
for p in crabitty-session-proto crabitty-session-transport crabitty-session-client \
    crabitty-tui crabitty-notify crabitty-tmux-cc crabitty-crypto crabitty-relay-client \
    crabitty-ws crabitty-grant crabitty-qr crabitty-sync; do
    if graph "$p" --target all | grep -E '^(rustls|openssl|openssl-sys|native-tls|ureq|schannel)$'; then
        echo "$p reaches a TLS stack"; exit 1
    fi
done
# Where rustls is linked, only with aws-lc-rs: no ring, no TLS 1.2, no
# logging, and never the test-only plaintext transport (spec 3.5, 5.1,
# 23.5 test 2) in a product executable's own graph.
for p in crabitty-session-tls crabitty-broker-client crabitty-pairing crabitty-sessiond crabitty-session; do
    f=$(features "$p" --target all)
    if grep -E '^(ring|openssl|openssl-sys|native-tls|ureq) ' <<<"$f"; then
        echo "$p reaches ring or another TLS stack"; exit 1
    fi
    if grep -E '^rustls ' <<<"$f" | grep -E '(^|[ ,])(tls12|ring|logging)(,|$)'; then
        echo "$p links rustls with tls12, ring or logging"; exit 1
    fi
done
for p in crabitty-session crabitty-sessiond crabitty-gui crabitty; do
    if features "$p" --target all | grep -E '^crabitty-session-tls .*insecure-test-plaintext'; then
        echo "$p enables session-tls/insecure-test-plaintext"; exit 1
    fi
done
# The check's positive control: exit test 2's plaintext control enables the
# feature through sessiond's dev-dependency, so the same query with dev
# edges must see it (the check above is not vacuous).
if ! cargo tree -p crabitty-sessiond -e normal,build,dev --prefix none --format '{p} {f}' --target all \
    | grep -qE '^crabitty-session-tls .*insecure-test-plaintext'; then
    echo 'the plaintext check cannot see the feature in sessiond test builds (its positive control)'; exit 1
fi
echo "session guards ok (aws-lc-rs users: ${users:-none}; rustls linked by: ${direct:-none})"
