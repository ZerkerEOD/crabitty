# Local gate. `just ci` must be green before any merge; GitHub Actions runs the same steps.
default: ci

fmt:
    cargo fmt --all --check

lint:
    cargo clippy --workspace --all-targets --all-features -- -D warnings

test:
    cargo test --workspace --all-features

deny:
    cargo deny check

# The product name may appear only in crates/brand, docs and manifests.
brand-check:
    @! grep -rnI --include='*.rs' -i 'hermitty' crates shells plugins sdk 2>/dev/null \
        | grep -v '^crates/brand/' \
        | grep -v -E '(use|extern crate) hermitty_|hermitty_[a-z_]+::' \
        || (echo 'product name hard-coded outside crates/brand' && exit 1)

ci: fmt lint test deny brand-check
