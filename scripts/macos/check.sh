#!/usr/bin/env bash
# `just check-macos`: clippy with -D warnings, tests included, for
# aarch64-apple-darwin of the session daemon and the command line:
# the `crabitty-session` and `crabitty` executables, the plugin tool (the
# service and the command line run its `secret` helper, which serves the
# Keychain on macOS, though neither depends on it as a crate), the window
# app (the `crabitty-gui` executable and the AppKit shell it links), the
# bundled plugins that are native programs, and every
# workspace crate in their dependency trees (normal, build and the
# executables' test dependencies), found with `cargo tree` on each run.
#
# A type check, not a test: nothing is linked and nothing runs, so a pass says
# only that the code compiles and lints clean for the target. There is no Apple
# SDK here, which shapes two things:
#
# - aws-lc-sys (under the cryptography crates) compiles its C sources for the
#   target. Its build script is replaced by the outputs it gives on this target
#   with its default features: the cfg that selects the crate's committed
#   aarch64-apple-darwin bindings and the include metadata aws-lc-rs reads, as
#   `check-windows` does for Windows. The key names the aws-lc-sys version
#   (`links`); after a version bump the real build script runs again and fails,
#   so update it then.
# - wasmtime (under the plugin host) compiles a small C file of helpers on
#   every Unix. It has no `links` key, so its build script cannot be replaced;
#   instead `no-c-compiler.sh` stands in for the target's C compiler and
#   archiver and writes an empty object and an empty archive. A type check
#   never links them.
#
# The window app adds the renderer, wgpu with its Metal backend and the
# Objective-C runtime crates; they are pure Rust here and need no stand-in
# beyond the two above. The AppKit, CoreGraphics and CoreFoundation
# frameworks are only named for the linker, which a type check never runs.
#
# The bundled plugins are found by their manifests: every `plugins/<name>`
# whose plugin.toml names a macOS program. They run on macOS as they do on
# Linux and nothing above depends on them, so without this a fault in one
# would first show on a Mac. The other bundled plugins are components, built
# for wasm and the same on every system.
#
# The rest of the workspace (the GTK and Windows shells, the OpenGL renderer,
# the phone crates and the test-only tools) is not in these trees and is left
# out.
set -euo pipefail
cd "$(dirname "$0")/../.."
target=aarch64-apple-darwin
if ! rustup target list --installed 2>/dev/null | grep -qx "$target"; then
    echo "check-macos: the Rust target $target is not installed in the pinned toolchain ($(rustc -V 2>/dev/null))."
    echo "check-macos: rustup target add $target"
    exit 1
fi
root=$(pwd)
programs=(-p crabitty -p crabitty-session -p crabitty-plugin-tool
    -p crabitty-gui -p crabitty-shell-macos)
for manifest in plugins/*/plugin.toml; do
    grep -q '^macos *= *"' "$manifest" || continue
    programs+=(-p "$(sed -n 's/^name *= *"\([^"]*\)".*/\1/p' "${manifest%plugin.toml}Cargo.toml" | head -n 1)")
done
mapfile -t crates < <(
    cargo tree "${programs[@]}" \
        -e normal,build,dev --target "$target" \
        --prefix none --format '{p}' |
        awk -v root="($root/" 'index($0, root) { print $1 }' | sort -u
)
if [ "${#crates[@]}" -lt 2 ]; then
    echo "check-macos: no workspace crates found in the executables' trees"
    exit 1
fi
echo "check-macos: ${#crates[@]} crates: ${crates[*]}"
args=()
for c in "${crates[@]}"; do args+=(-p "$c"); done
stub="$root/scripts/macos/no-c-compiler.sh"
CC_aarch64_apple_darwin=$stub AR_aarch64_apple_darwin=$stub \
    cargo clippy --keep-going "${args[@]}" --all-targets --all-features --target "$target" \
    --config "target.$target.aws_lc_0_47_0.rustc-cfg=[\"aarch64_apple_darwin\"]" \
    --config "target.$target.aws_lc_0_47_0.include=\"unused-by-a-type-check\"" \
    -- -D warnings
echo "check-macos: type-checked only; nothing was linked or run on a Mac."
