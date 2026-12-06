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
    cargo test -p crabitty-session-proto --no-default-features

deny:
    cargo deny check

# The tests that type a secret ahead of a prompt into real terminals (the
# pty crate's terminal flags, the pane's typed-echo cases, the daemon's
# pane) and the GTK audit smoke test, which judges every recording line and
# every stored output of a session window, 20 times in one go: no run may
# keep a typed secret. A failed or skipped run does not stop the others;
# each is counted and named at the end. Not part of `ci`: it takes long.
typed-echo-20:
    #!/usr/bin/env bash
    set -u
    cargo build --workspace --all-features --bins || exit 1
    names=(terminal-flags pane-cases daemon-pane audit-smoke)
    cmds=(
        "cargo test --all-features -p crabitty-pty --test unix_echo -- --nocapture"
        "cargo test --all-features -p crabitty-core --lib -- pane::echo_tests:: --nocapture"
        "cargo test --all-features -p crabitty-sessiond --test typed_echo -- --nocapture"
        "cargo test --all-features -p crabitty-shell-gtk --test smoke -- sessions_audit_under_xvfb --exact --nocapture"
    )
    log=$(mktemp)
    failed=()
    for i in $(seq 1 20); do
        for k in "${!cmds[@]}"; do
            echo "== run $i of 20: ${names[$k]}"
            if ! ${cmds[$k]} >"$log" 2>&1; then
                failed+=("run $i ${names[$k]}")
            elif grep -qE '^(SKIPPED|skipping):' "$log"; then
                failed+=("run $i ${names[$k]} (skipped)")
            fi
            grep -E '^(test result:|echo: |audit_recording_secret|SKIPPED|skipping:)|FAILED|panicked' "$log" || true
            # What a failed test said, so that one failure in twenty rounds
            # can be read afterwards.
            awk '/^failures:$/{f=1} f{print} /^test result:/{f=0}' "$log" | cut -c1-60000 | head -n 60
        done
    done
    rm -f "$log"
    echo "typed-echo-20: ${#failed[@]} of $((20 * ${#cmds[@]})) runs failed or skipped"
    for f in "${failed[@]+"${failed[@]}"}"; do echo "  $f"; done
    [ "${#failed[@]}" -eq 0 ]

# The product name may appear only in crates/brand, docs and manifests.
# Paths into the plugin API's generated bindings (`crabitty::plugin::...`,
# the WIT package `crabitty:plugin`) are the public contract's names and are
# allowed (docs/specs/plugins.md 6.1), and so is the one module of the Rust
# SDK's `export!` facade that repeats that package path (sdk/rust/src/lib.rs,
# `bindings::exports::crabitty::plugin`).
brand-check:
    @! grep -rnI --include='*.rs' -i 'crabitty' crates shells plugins sdk 2>/dev/null \
        | grep -v '^crates/brand/' \
        | grep -v -E '(use|extern crate) crabitty_|crabitty_[a-z_]+::|crabitty_[a-z_]+!|crabitty::plugin::' \
        | grep -v -E '^sdk/rust/src/lib\.rs:[0-9]+: +pub mod crabitty \{$' \
        || (echo 'product name hard-coded outside crates/brand' && exit 1)

# Replays committed fuzz seeds and regressions on stable (no nightly needed):
# the VT parser's harness, and the plugin package archive reader's and the
# plugin RPC wire's and the plugin manifest parser's and the plugin tool's
# plain-HTTP response parser's seeds and regressions, the IPC frame reader's,
# and the Phase 5 parsers' (session protocol, TUI, tmux control mode, notify,
# relay client, daemon, agents plugin; remote-sessions spec 23.4) (their
# cargo-fuzz projects keep their own workspaces; the replays are stable tests
# of the crates). CI runs the same script.
fuzz-regressions:
    scripts/fuzz-regressions.sh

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
    cargo run -q -p crabitty-plugin-tool -- check sdk/rust/template

# Remote sessions (docs/specs/remote-sessions.md 3.1, 3.2, 23.6): each
# executable's own dependency graph (`cargo tree -p`, so features do not
# unify across packages as they do in a workspace build).
# - The Linux launcher links no new crate except crabitty-session-proto
#   without its `codec` feature (so no ruzstd), and no cryptography.
# - The GUI (crabitty-gui; crabitty-shell-windows on Windows) links of the
#   new crates only session-client, session-proto, session-transport and
#   notify; no aws-lc-sys, ring, rustls, openssl, native-tls or ureq.
# - The session executable (crabitty-session) links no gtk4, gio or wgpu.
# - Only crypto, relay-client, sessiond, the session executable and the
#   audit log plugin (a sandboxed process of its own, which seals stored
#   command output) reach aws-lc-rs; no new crate reaches a TLS stack.
# Phase 6 (docs/specs/supporter-services.md 3.5): the GUI may link the QR
# encoder and no other Phase 6 crate; rustls is linked directly only by
# session-tls and broker-client, with aws-lc-rs (no ring, tls12 or
# logging); `session-tls/insecure-test-plaintext` is in no product graph.
session-guards:
    scripts/session-guards.sh

# Release packaging builds each executable on its own, so the session
# executable's features never unify with the GUI's (spec 3.1).
session-build:
    cargo build --release -p crabitty-session

# Phase 6 (docs/specs/supporter-services.md principle 8, 3.5), since Phase 7
# over the phone libraries' whole graph (docs/specs/mobile.md 16): no
# supporter, tier, price or purchase wording in a string literal of the
# crates a phone build links. CI runs it through `mobile-guards`.
wording-guard:
    scripts/wording-guard.sh

# Phase 6 (spec principle 4, 9.4): no numeric value next to a named limit
# outside tests and fixtures; values are data from the entitlement answer.
# The services repository runs the same rule. CI runs the same script.
limit-guard:
    scripts/limit-literal-guard.sh

ci: fmt lint test fuzz-regressions deny brand-check plugin-guards session-guards mobile-guards limit-guard

# ------------------------------------------------------------- Phase 7
# Mobile (docs/specs/mobile.md 19.4). Only `mobile-guards` is part of `ci`:
# the others need the phone targets in the pinned toolchain and the Android
# NDK, which the CI host's container lacks (owner items O5, O7); each says
# so and names the owner item when something is missing.

# The wording guard over the phone libraries' graph (spec 16 item 1) and the
# dependency rules of spec 4.3. Resolution only; no target needed.
mobile-guards: wording-guard
    scripts/mobile/guards.sh

# Clippy (-D warnings) of the five phone crates for aarch64-linux-android
# and x86_64-linux-android, with the NDK clang for aws-lc-sys's C sources.
check-android:
    scripts/mobile/check.sh android

# Clippy of the five phone crates for aarch64-apple-ios and
# aarch64-apple-ios-sim, aws-lc-sys's build script replaced by its
# `universal` bindings as in `check-windows`. Type-check only: building and
# linking need a Mac with Xcode (owner item O2).
check-ios:
    scripts/mobile/check.sh ios

# The Android phone library for arm64-v8a and x86_64 (the emulator image)
# into the mobile repository's jniLibs; `release` for the size build.
mobile-lib *args:
    scripts/mobile/lib.sh {{args}}

# The Kotlin and Swift bindings (spec 19.2) into the mobile repository's
# bindings/ (or the directory given). Integration owner only.
mobile-bindgen *args:
    scripts/mobile/bindgen.sh {{args}}

# The mobile repository's generated brand files (spec 19.3).
mobile-brand *args:
    scripts/mobile/brand-gen.sh {{args}}

# Linux: builds the release binaries and installs the launcher, the helpers
# and bundled plugins (<prefix>/lib/<dir name>/), the desktop entry,
# AppStream metainfo, icons, the systemd user unit (not enabled) and the
# terminfo entry. PREFIX defaults to ~/.local; DESTDIR stages a package
# (docs/user/install.md).
install-user:
    scripts/install-linux.sh install

# Removes what `install-user` installed (same PREFIX and DESTDIR). Settings,
# sessions and data are kept.
uninstall-user:
    scripts/install-linux.sh uninstall

# macOS: builds the release launcher, session executable and plugin tool
# and installs them (<prefix>/bin, <prefix>/lib/<dir name>/) with the
# launchd agent of the session daemon in
# ~/Library/LaunchAgents (read at login, never started then: the first
# window or command that needs the daemon starts it). PREFIX defaults to
# ~/.local (docs/user/daemon.md).
install-user-macos:
    scripts/macos/install.sh install

# Removes what `install-user-macos` installed (same PREFIX). Settings,
# sessions and data are kept.
uninstall-user-macos:
    scripts/macos/install.sh uninstall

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
    cargo clippy --workspace --exclude crabitty-vt-conformance --exclude crabitty-vt-unicode-gen \
        --config 'target.x86_64-pc-windows-msvc.aws_lc_0_47_0.rustc-cfg=["x86_64_pc_windows_msvc"]' \
        --config 'target.x86_64-pc-windows-msvc.aws_lc_0_47_0.include="unused-by-a-type-check"' \
        --all-targets --all-features --target x86_64-pc-windows-msvc -- -D warnings

# Type-checks and lints, tests included, the session daemon and
# the command line (the session executable, the launcher and every workspace
# crate in their trees) for aarch64-apple-darwin from Linux. Needs
# `rustup target add aarch64-apple-darwin`; no Apple SDK: aws-lc-sys's build
# script is replaced as in `check-windows`, and wasmtime's C helpers go to a
# stand-in compiler that writes empty objects (scripts/macos/check.sh says
# why). Nothing is linked or run: a pass is not a test on a Mac. Not part of
# `ci`: the macOS workflow builds and tests on a Mac.
check-macos:
    scripts/macos/check.sh
