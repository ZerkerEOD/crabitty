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
# guard): the oracle's wasmtime and the conformance rig stay in the rig; the
# plugin runtime is a normal dependency of the plugin host (and, through it,
# of the plugin tool, the GUI, the shells and, since Phase 5, the session
# daemon and executable, remote-sessions spec 3.2) only; the test kit is a
# dev-dependency only; the Linux launcher links neither wasmtime nor any
# plugin crate; the core never depends on the host; no bundled root store,
# C-built TLS provider or (in the GUI) TLS stack. CI runs the same script.
plugin-guards:
    scripts/plugin-guards.sh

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
# needs an MSVC C toolchain. aws-lc-sys (under crypto, relay-client, sessiond
# and the session executable) compiles its C sources for the target, which
# needs the Windows headers; a type-check links nothing, so its build script
# is replaced by the outputs it gives on that target: the cfg that selects the
# crate's committed Windows bindings and the include metadata aws-lc-rs reads
# (ADR 0130, "aws-lc-sys and Windows"). The key names the aws-lc-sys version
# (`links`); after a version bump the real build script runs again and fails,
# so update it then. Windows CI builds and tests them for real.
# Not part of `ci`: Windows CI covers it.
check-windows:
    cargo clippy --workspace --exclude hermitty-vt-conformance --exclude hermitty-vt-unicode-gen \
        --config 'target.x86_64-pc-windows-msvc.aws_lc_0_47_0.rustc-cfg=["x86_64_pc_windows_msvc"]' \
        --config 'target.x86_64-pc-windows-msvc.aws_lc_0_47_0.include="unused-by-a-type-check"' \
        --all-targets --all-features --target x86_64-pc-windows-msvc -- -D warnings
