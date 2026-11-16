# Local gate. `just ci` must be green before any merge; GitHub Actions runs the same steps.
default: ci

fmt:
    cargo fmt --all --check

lint:
    cargo clippy --workspace --all-targets --all-features -- -D warnings

# The launcher's tests exec the GUI binary, which `cargo test` does not build
# on its own (it is another package's binary), so build the binaries first.
test:
    cargo build --workspace --all-features --bins
    cargo test --workspace --all-features

deny:
    cargo deny check

# The product name may appear only in crates/brand, docs and manifests.
# Paths into the plugin API's generated bindings (`hermitty::plugin::...`,
# the WIT package `hermitty:plugin`) are the public contract's names and are
# allowed (docs/specs/plugins.md 6.1).
brand-check:
    @! grep -rnI --include='*.rs' -i 'hermitty' crates shells plugins sdk 2>/dev/null \
        | grep -v '^crates/brand/' \
        | grep -v -E '(use|extern crate) hermitty_|hermitty_[a-z_]+::|hermitty_[a-z_]+!|hermitty::plugin::' \
        || (echo 'product name hard-coded outside crates/brand' && exit 1)

# Replays committed fuzz seeds and regressions on stable (no nightly needed).
fuzz-regressions:
    cargo test --manifest-path crates/vt-core/fuzz/harness/Cargo.toml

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
    allowed='^hermitty-(plugin-host|plugin-tool|plugin-testkit|gui|shell-gtk|shell-windows)$'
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
    echo "plugin guards ok (wasmtime users: ${users:-none})"

# Builds the SDK's hello-world template into a component and validates it.
# Needs `rustup target add wasm32-wasip2` and wasm-tools; not part of `ci`.
plugin-template:
    cd sdk/rust/template && cargo build --release --target wasm32-wasip2
    wasm-tools validate sdk/rust/template/target/wasm32-wasip2/release/hello_plugin.wasm
    cargo run -q -p hermitty-plugin-tool -- check sdk/rust/template

ci: fmt lint test fuzz-regressions deny brand-check plugin-guards

# Type-checks and lints the Windows build from Linux. Needs
# `rustup target add x86_64-pc-windows-msvc`; nothing is linked, so no Windows
# SDK is needed. The test-only crates are excluded because ring's build script
# needs an MSVC C toolchain. Not part of `ci`: Windows CI covers it.
check-windows:
    cargo clippy --workspace --exclude hermitty-vt-conformance --exclude hermitty-vt-unicode-gen \
        --all-targets --all-features --target x86_64-pc-windows-msvc -- -D warnings
