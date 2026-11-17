#!/usr/bin/env bash
# Remote-sessions dependency guards (docs/specs/remote-sessions.md 3.1, 3.2,
# 23.6), run by `just session-guards` and by CI. See the justfile comment.
set -euo pipefail
graph() { cargo tree -p "$1" -e normal,build --prefix none --format '{p}' "${@:2}" | awk '{print $1}' | sort -u; }
new='^hermitty-(session|session-proto|session-transport|session-client|sessiond|tui|notify|tmux-cc|crypto|relay-client)$'
launcher=$(graph hermitty --target x86_64-unknown-linux-gnu)
if grep -E "$new" <<<"$launcher" | grep -v -x hermitty-session-proto; then
    echo 'the Linux launcher links a session crate other than session-proto'; exit 1
fi
if grep -E '^(ruzstd|aws-lc-rs|aws-lc-sys|ring|rustls)$' <<<"$launcher"; then
    echo 'the Linux launcher links session-proto with `codec`, or cryptography'; exit 1
fi
gui_allowed='^hermitty-(session-proto|session-transport|session-client|notify|tmux-cc)$'
for exe in "hermitty-gui --target x86_64-unknown-linux-gnu" "hermitty-shell-windows --target x86_64-pc-windows-msvc"; do
    g=$(graph $exe)
    for c in $(grep -E "$new" <<<"$g" || true); do
        [[ "$c" =~ $gui_allowed ]] || { echo "${exe%% *} links $c"; exit 1; }
    done
    if grep -E '^(aws-lc-rs|aws-lc-sys|ring|rustls|openssl|openssl-sys|native-tls|ureq)$' <<<"$g"; then
        echo "${exe%% *} links cryptography or a TLS stack"; exit 1
    fi
done
daemon=$(graph hermitty-session --target all)
if grep -E '^(gtk4|gtk4-sys|gio|gio-sys|glib|wgpu|wgpu-core|wgpu-hal)$' <<<"$daemon"; then
    echo 'the session executable links GTK, GIO or wgpu'; exit 1
fi
users=$(cargo tree --workspace -i aws-lc-rs -e normal --prefix none --format '{p}' --target all \
    | awk '{print $1}' | grep '^hermitty-' | sort -u)
for u in $users; do
    [[ "$u" =~ ^hermitty-(crypto|relay-client|sessiond|session)$ ]] || { echo "aws-lc-rs reaches $u"; exit 1; }
done
for p in hermitty-session-proto hermitty-session-transport hermitty-session-client hermitty-sessiond \
    hermitty-session hermitty-tui hermitty-notify hermitty-tmux-cc hermitty-crypto hermitty-relay-client; do
    if graph "$p" --target all | grep -E '^(rustls|openssl|openssl-sys|native-tls|ureq|schannel)$'; then
        echo "$p reaches a TLS stack"; exit 1
    fi
done
echo "session guards ok (aws-lc-rs users: ${users:-none})"
