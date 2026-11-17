# Local gate. `just ci` must be green before any merge; GitHub Actions runs the same steps.
default: ci

fmt:
    cargo fmt --all --check

lint:
    cargo clippy --workspace --all-targets --all-features -- -D warnings

# The launcher's tests exec the GUI binary, which `cargo test` does not build
# on its own (it is another package's binary), so build the binaries first.
# `gate-skips.sh` lists the tests that skipped (missing tools, no user
# namespaces) at the end, so a skip is never read as a pass.
test:
    cargo build --workspace --all-features --bins
    scripts/phase5/gate-skips.sh cargo test --workspace --all-features
    # The launcher links session-proto without `codec` (remote-sessions 3.1).
    cargo test -p hermitty-session-proto --no-default-features

deny:
    cargo deny check

# The product name may appear only in crates/brand, docs and manifests.
# Paths into the plugin API's generated bindings (`hermitty::plugin::...`,
# the WIT package `hermitty:plugin`) are the public contract's names and are
# allowed (docs/specs/plugins.md 6.1), and so is the one module of the Rust
# SDK's `export!` facade that repeats that package path (sdk/rust/src/lib.rs,
# `bindings::exports::hermitty::plugin`).
brand-check:
    @! grep -rnI --include='*.rs' -i 'hermitty' crates shells plugins sdk 2>/dev/null \
        | grep -v '^crates/brand/' \
        | grep -v -E '(use|extern crate) hermitty_|hermitty_[a-z_]+::|hermitty_[a-z_]+!|hermitty::plugin::' \
        | grep -v -E '^sdk/rust/src/lib\.rs:[0-9]+: +pub mod hermitty \{$' \
        || (echo 'product name hard-coded outside crates/brand' && exit 1)

# Replays committed fuzz seeds and regressions on stable (no nightly needed):
# the VT parser's harness, and the plugin package archive reader's and the
# plugin RPC wire's and the plugin manifest parser's and the plugin tool's
# plain-HTTP response parser's seeds and regressions, the IPC frame reader's,
# and the Phase 5 parsers' (session protocol, TUI, tmux control mode, notify,
# relay client, daemon, agents plugin; remote-sessions spec 23.4) (their
# cargo-fuzz projects keep their own workspaces; the replays are stable tests
# of the crates).
fuzz-regressions:
    cargo test --manifest-path crates/vt-core/fuzz/harness/Cargo.toml
    cargo test -p hermitty-plugin-package --test archive_hostile -- fuzz_corpus_replays
    cargo test -p hermitty-plugin-rpc --test wire_mutation -- fuzz_seeds_and_regressions_replay
    cargo test -p hermitty-plugin-api --test manifest_fuzz_replay -- fuzz_seeds_and_regressions_replay
    cargo test -p hermitty-plugin-tool --test plain_http_fuzz_replay
    cargo test -p hermitty-ipc --test hostile_bytes -- committed_seeds_and_regressions_replay
    cargo test -p hermitty-plugin-audit-log --test record_mutation -- --exact fuzz_seeds_and_regressions_replay
    cargo test -p hermitty-plugin-ssh-manager --test hostile -- --exact fuzz_seeds_and_regressions_replay
    cargo test -p hermitty-session-proto -p hermitty-tui -p hermitty-tmux-cc -p hermitty-notify \
        -p hermitty-relay-client -p hermitty-sessiond -p hermitty-plugin-agents --test fuzz_replay

# Plugins (docs/specs/plugins.md 13.1; ADR 0127, amending the ADR 0101
# guard): wasmtime is a normal dependency of the plugin host (and, through
# it, of the GUI and the shells) and of the conformance rig only; the Linux
# launcher links neither wasmtime nor any plugin crate; the core never
# depends on the host.
plugin-guards:
    #!/usr/bin/env bash
    set -euo pipefail
    users=$(cargo tree --workspace -i wasmtime@48.0.8 -e normal,build --prefix none --format '{p}' \
        | awk '{print $1}' | grep '^hermitty-' | sort -u)
    allowed='^hermitty-(plugin-host|plugin-tool|plugin-testkit|gui|shell-gtk|shell-windows|sessiond|session)$'
    for u in $users; do
        [[ "$u" =~ $allowed ]] || { echo "wasmtime reaches $u"; exit 1; }
    done
    launcher=$(cargo tree -p hermitty --target x86_64-unknown-linux-gnu -e normal,build \
        --prefix none --format '{p}' | awk '{print $1}' | sort -u)
    if grep -E '^(wasmtime|hermitty-plugin-)' <<<"$launcher"; then
        echo 'the Linux launcher links plugin code'; exit 1
    fi
    if cargo tree -p hermitty-core -e normal --prefix none --format '{p}' | grep -q '^hermitty-plugin-host '; then
        echo 'the core depends on the plugin host'; exit 1
    fi
    # ADR 0108 amendment "Registry transport": no bundled root store and no
    # C-built TLS provider in any product crate, on any target.
    for p in hermitty hermitty-gui hermitty-plugin-tool hermitty-shell-gtk hermitty-shell-windows \
        hermitty-plugin-host hermitty-plugin-registry hermitty-plugin-package hermitty-core; do
        if cargo tree -p "$p" -e normal,build --target all --prefix none --format '{p}' \
            | awk '{print $1}' | grep -E '^(webpki-roots|webpki-root-certs|ring|aws-lc-rs|aws-lc-sys)$'; then
            echo "$p reaches a bundled root store or a C-built TLS provider"; exit 1
        fi
    done
    # ADR 0127 amendment of 2026-11-16: the GUI process links no TLS stack
    # (plugin network fetches run in the plugin tool).
    if cargo tree -p hermitty-gui --target all -e normal --prefix none --format '{p}' \
        | awk '{print $1}' | grep -E '^(openssl|openssl-sys|native-tls|ureq|schannel)$'; then
        echo 'the GUI links a TLS stack'; exit 1
    fi
    if cargo tree -p hermitty-shell-windows --target x86_64-pc-windows-msvc -e normal --prefix none --format '{p}' \
        | awk '{print $1}' | grep -E '^(openssl|openssl-sys|native-tls|ureq|schannel)$'; then
        echo 'the Windows executable links a TLS stack'; exit 1
    fi
    echo "plugin guards ok (wasmtime users: ${users:-none})"

# Builds the SDK's hello-world template into a component and validates it.
# Needs `rustup target add wasm32-wasip2` and wasm-tools; not part of `ci`.
plugin-template:
    cd sdk/rust/template && cargo build --release --target wasm32-wasip2
    wasm-tools validate sdk/rust/template/target/wasm32-wasip2/release/hello_plugin.wasm
    cargo run -q -p hermitty-plugin-tool -- check sdk/rust/template

# Remote sessions (docs/specs/remote-sessions.md 3.1, 3.2, 23.6): each
# executable's own dependency graph (`cargo tree -p`, so features do not
# unify across packages as they do in a workspace build).
# - The Linux launcher links no new crate except hermitty-session-proto
#   without its `codec` feature (so no ruzstd), and no cryptography.
# - The GUI (hermitty-gui; hermitty-shell-windows on Windows) links of the
#   new crates only session-client, session-proto, session-transport and
#   notify; no aws-lc-sys, ring, rustls, openssl, native-tls or ureq.
# - The session executable (hermitty-session) links no gtk4, gio or wgpu.
# - Only crypto, relay-client, sessiond and the session executable reach
#   aws-lc-rs; no new crate reaches a TLS stack.
session-guards:
    scripts/session-guards.sh

# Release packaging builds each executable on its own, so the session
# executable's features never unify with the GUI's (spec 3.1).
session-build:
    cargo build --release -p hermitty-session

ci: fmt lint test fuzz-regressions deny brand-check plugin-guards session-guards

# Type-checks and lints the Windows build from Linux. Needs
# `rustup target add x86_64-pc-windows-msvc`; nothing is linked, so no Windows
# SDK is needed. The test-only crates are excluded because ring's build script
# needs an MSVC C toolchain. The crates that link aws-lc-rs (crypto,
# relay-client, sessiond and the session executable) are excluded too:
# aws-lc-sys compiles its C sources for the target, which needs the Windows
# headers; Windows CI type-checks them (ADR 0130, "aws-lc-sys and Windows").
# Not part of `ci`: Windows CI covers it.
check-windows:
    cargo clippy --workspace --exclude hermitty-vt-conformance --exclude hermitty-vt-unicode-gen \
        --exclude hermitty-crypto --exclude hermitty-relay-client --exclude hermitty-sessiond \
        --exclude hermitty-session \
        --all-targets --all-features --target x86_64-pc-windows-msvc -- -D warnings
