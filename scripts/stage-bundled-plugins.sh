#!/usr/bin/env bash
# Lays out the bundled plugins beside built binaries (docs/specs/plugins.md
# 12.3): for every `plugins/<name>/plugin.toml` of this repository (or
# `plugins/<name>/pkg/plugin.toml`, where a component plugin keeps its
# package apart from its sources),
#
#   <dest>/<plugin id>/plugin.toml
#   <dest>/<plugin id>/<the manifest's Linux entry, e.g. bin/ssh-manager>
#
# where the executable is taken from BIN_DIR (the cargo target directory of
# the profile, after `cargo build --workspace --bins`). DEST defaults to
# BIN_DIR/plugins, the first place the GUI's host looks
# (`crabitty_config::dirs::AppDirs`: `<exe dir>/plugins`). Files are hard
# links where the file system allows it, else copies.
#
# With a third argument `windows`, the manifests' Windows entries are
# staged instead (`bin/<name>.exe`, from BIN_DIR/<name>.exe; for example a
# cross build's target/x86_64-pc-windows-msvc/release). The Windows package
# itself is laid out by scripts/windows/stage.ps1, which follows the same
# rules.
#
#   scripts/stage-bundled-plugins.sh target/debug [DEST [linux|windows]]
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
bin_dir="${1:?usage: $0 BIN_DIR [DEST]}"
dest="${2:-$bin_dir/plugins}"
os="${3:-linux}"
case "$os" in
    linux | windows) ;;
    *) echo "unknown system $os: linux or windows" >&2; exit 2 ;;
esac
for manifest in "$root"/plugins/*/plugin.toml "$root"/plugins/*/pkg/plugin.toml; do
    [[ -f "$manifest" ]] || continue
    id="$(sed -n 's/^id *= *"\([^"]*\)".*/\1/p' "$manifest" | head -n 1)"
    entry="$(sed -n "/^\\[entry\\]/,/^\\[/s/^$os *= *\"\\([^\"]*\\)\".*/\\1/p" "$manifest" | head -n 1)"
    # A component plugin has no executable: its committed .wasm is taken from
    # its plugin directory.
    component="$(sed -n '/^\[entry\]/,/^\[/s/^component *= *"\([^"]*\)".*/\1/p' "$manifest" | head -n 1)"
    if [[ -n "$id" && -z "$entry" && -n "$component" ]]; then
        wasm="$(dirname "$manifest")/$component"
        if [[ ! -f "$wasm" ]]; then
            echo "$wasm is missing: run that plugin's build.sh" >&2
            exit 1
        fi
        out="$dest/$id"
        rm -rf "$out"
        mkdir -p "$out/$(dirname "$component")"
        cp "$manifest" "$out/plugin.toml"
        ln "$wasm" "$out/$component" 2>/dev/null || cp "$wasm" "$out/$component"
        echo "staged $id in $out"
        continue
    fi
    if [[ -z "$id" || -z "$entry" ]]; then
        echo "$manifest: no id or $os entry" >&2
        exit 1
    fi
    exe="$bin_dir/$(basename "$entry")"
    # A Windows program built on another system has no execute bit.
    if [[ ! -f "$exe" || ( "$os" == linux && ! -x "$exe" ) ]]; then
        echo "$exe is missing: build the workspace binaries first" >&2
        exit 1
    fi
    out="$dest/$id"
    rm -rf "$out"
    mkdir -p "$out/$(dirname "$entry")"
    cp "$manifest" "$out/plugin.toml"
    ln "$exe" "$out/$entry" 2>/dev/null || cp "$exe" "$out/$entry"
    echo "staged $id in $out"
done
