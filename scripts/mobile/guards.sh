#!/usr/bin/env bash
# Phase 7 dependency rules (docs/specs/mobile.md 4.3), run by
# `just mobile-guards` (with the wording guard) and by CI. Each phone
# library's own graph (`cargo tree -p`, so features do not unify across
# packages), per phone target; needs no target installed (resolution only).
# The GUI-side rules (no mobile crate in the GUI, the Windows shell or
# hermitty-core) and the aws-lc-rs / rustls user lists are in
# scripts/session-guards.sh.
set -euo pipefail
cd "$(dirname "$0")/../.."
graph() { cargo tree --offline -p "$1" -e normal,build --prefix none --format '{p}' "${@:2}" | awk '{print $1}' | sort -u; }
features() { cargo tree --offline -p "$1" -e normal,build --prefix none --format '{p} {f}' "${@:2}" | sed 's/ v[^ ]*//' | sort -u; }
for target in aarch64-linux-android x86_64-linux-android aarch64-apple-ios aarch64-apple-ios-sim; do
    # The iOS extension's crate: no rustls, wgpu, hermitty-core, render or
    # pairing (its size; 4.3, 6.3).
    push=$(graph hermitty-mobile-push --target "$target")
    if grep -E '^(rustls|ring|wgpu|wgpu-core|wgpu-hal|hermitty-core|hermitty-render|hermitty-render-wgpu|hermitty-pairing)$' <<<"$push"; then
        echo "hermitty-mobile-push links one of the crates above ($target)"; exit 1
    fi
    # The phone library: no ring; rustls only with aws-lc-rs, without
    # tls12 or logging; hermitty-core without `desktop` (19.5).
    f=$(features hermitty-mobile-core --target "$target")
    if grep -E '^(ring|openssl|openssl-sys|native-tls|ureq) ' <<<"$f"; then
        echo "hermitty-mobile-core reaches ring or another TLS stack ($target)"; exit 1
    fi
    if grep -E '^rustls ' <<<"$f" | grep -E '(^|[ ,])(tls12|ring|logging)(,|$)'; then
        echo "hermitty-mobile-core links rustls with tls12, ring or logging ($target)"; exit 1
    fi
    if grep -E '^hermitty-core .*(^|[ ,])desktop(,|$)' <<<"$f"; then
        echo "hermitty-mobile-core links hermitty-core with \`desktop\` ($target)"; exit 1
    fi
    # The binding generator stays out of product builds.
    if grep -E '^(clap|cargo_metadata|askama|uniffi_bindgen) ' <<<"$f"; then
        echo "hermitty-mobile-core links the binding generator ($target)"; exit 1
    fi
done
# Positive control: the `bindgen` feature does bring the generator in, so
# the check above is not vacuous.
if ! features hermitty-mobile-core --target aarch64-linux-android --features bindgen \
    | grep -qE '^uniffi_bindgen '; then
    echo 'the generator check cannot see uniffi_bindgen with `bindgen` (its positive control)'; exit 1
fi
echo "mobile guards ok"
