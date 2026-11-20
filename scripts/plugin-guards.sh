#!/usr/bin/env bash
# Plugin and TLS dependency guards, run by `just plugin-guards` and by CI
# (the same script, so the two cannot drift). See the justfile comment.
set -euo pipefail
deps() { cargo tree "$@" --prefix none --format '{p}' | awk '{print $1}' | sort -u; }

# ADR 0101 as amended by ADR 0127: the rig never enters a product crate; the
# oracle's wasmtime (50.x) only in the rig.
oracle_users=$(deps --workspace -i wasmtime@50.0.3 -e normal,build | grep '^crabitty-' || true)
rig_users=$(deps --workspace -i crabitty-vt-conformance -e all)
if [[ "$oracle_users" != crabitty-vt-conformance ]]; then
    echo "the oracle's wasmtime reaches: $oracle_users"; exit 1
fi
if [[ "$rig_users" != crabitty-vt-conformance ]]; then
    echo "the conformance rig reaches: $rig_users"; exit 1
fi

# The plugin runtime (48.x LTS) only in the plugin host and what links it:
# the plugin tool, the test kit, the GUI and the shells, and (since Phase 5,
# remote-sessions spec 3.2) the session daemon, which hosts plugins, and the
# session executable.
users=$(deps --workspace -i wasmtime@48.0.10 -e normal,build | grep '^crabitty-' || true)
allowed='^crabitty-(plugin-host|plugin-tool|plugin-testkit|gui|shell-gtk|shell-windows|sessiond|session)$'
for u in $users; do
    [[ "$u" =~ $allowed ]] || { echo "wasmtime reaches $u"; exit 1; }
done
# The test kit links the host, so wasmtime; it stays a dev-dependency only.
testkit_users=$(deps --workspace -i crabitty-plugin-testkit -e normal,build)
if [[ "$testkit_users" != crabitty-plugin-testkit ]]; then
    echo "a crate depends on the plugin test kit outside dev-dependencies: $testkit_users"; exit 1
fi
if deps -p crabitty --target x86_64-unknown-linux-gnu -e normal,build | grep -E '^(wasmtime|crabitty-plugin-)'; then
    echo 'the Linux launcher links plugin code'; exit 1
fi
if deps -p crabitty-core -e normal | grep -E '^(wasmtime|crabitty-plugin-host)$'; then
    echo 'the core depends on the plugin host or wasmtime'; exit 1
fi

# ADR 0108 amendment "Registry transport": no bundled root store and no
# C-built TLS provider in any product crate, on any target.
for p in crabitty crabitty-gui crabitty-plugin-tool crabitty-shell-gtk crabitty-shell-windows \
    crabitty-plugin-host crabitty-plugin-registry crabitty-plugin-package crabitty-core; do
    if deps -p "$p" -e normal,build --target all | grep -E '^(webpki-roots|webpki-root-certs|ring|aws-lc-rs|aws-lc-sys)$'; then
        echo "$p reaches a bundled root store or a C-built TLS provider"; exit 1
    fi
done
# ADR 0127 amendment of 2026-11-16: the GUI process links no TLS stack
# (plugin network fetches run in the plugin tool).
if deps -p crabitty-gui --target all -e normal | grep -E '^(openssl|openssl-sys|native-tls|ureq|schannel)$'; then
    echo 'the GUI links a TLS stack'; exit 1
fi
if deps -p crabitty-shell-windows --target x86_64-pc-windows-msvc -e normal \
    | grep -E '^(openssl|openssl-sys|native-tls|ureq|schannel)$'; then
    echo 'the Windows executable links a TLS stack'; exit 1
fi
echo "plugin guards ok (wasmtime users: ${users:-none})"
