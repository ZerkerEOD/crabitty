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
brand-check:
    @! grep -rnI --include='*.rs' -i 'hermitty' crates shells plugins sdk 2>/dev/null \
        | grep -v '^crates/brand/' \
        | grep -v -E '(use|extern crate) hermitty_|hermitty_[a-z_]+::' \
        || (echo 'product name hard-coded outside crates/brand' && exit 1)

# Replays committed fuzz seeds and regressions on stable (no nightly needed).
fuzz-regressions:
    cargo test --manifest-path crates/vt-core/fuzz/harness/Cargo.toml

ci: fmt lint test fuzz-regressions deny brand-check

# Type-checks and lints the Windows build from Linux. Needs
# `rustup target add x86_64-pc-windows-msvc`; nothing is linked, so no Windows
# SDK is needed. The test-only crates are excluded because ring's build script
# needs an MSVC C toolchain. Not part of `ci`: Windows CI covers it.
check-windows:
    cargo clippy --workspace --exclude hermitty-vt-conformance --exclude hermitty-vt-unicode-gen \
        --all-targets --all-features --target x86_64-pc-windows-msvc -- -D warnings
