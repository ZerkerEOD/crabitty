#!/usr/bin/env bash
# Builds the macOS application bundle, unsigned, from executables already
# built for this Mac: `scripts/macos/bundle.sh [profile] [out-folder]`
# (profile `debug` or `release`, default `debug`; out-folder default
# `target/<profile>/bundle`). Runs on a Mac only (iconutil, sips, qlmanage).
#
# The bundle holds, in Contents/MacOS, the launcher (the bundle's executable:
# opened from the Finder it hands the launch to a running window app or
# replaces itself with the one beside it), the window app, the session
# daemon, the plugin tool and the helper program people run inside
# a pane; Contents/Info.plist from the brand crate (the `info_plist` example
# of the macOS shell); the bundled plugins in Contents/Resources/plugins (a
# plugin program that was not built stops the bundle, by name); and, when the
# tracked icon can be drawn at 1024 pixels on this Mac,
# Contents/Resources/AppIcon.icns.
#
# Plugin data (`plugin.toml`, `.wasm`) never goes into Contents/MacOS:
# codesign refuses to seal a bundle with files there that are not programs.
# Where a plugin's own programs go is chosen by PLUGIN_PROGRAMS:
#
#   resources (default)  beside the plugin's data, in
#                        Contents/Resources/plugins/<id>/bin/, where the
#                        plugin host finds both today;
#   macos                in Contents/MacOS/plugins/<id>/bin/, the place
#                        Apple's guidance names for code; the plugin host
#                        does not join the two folders yet, so with this
#                        layout the bundled plugins are not found.
#
# Every file is copied, never linked, so that signing the bundle afterwards
# (scripts/macos/sign.sh) changes nothing in the target folder.
#
# Nothing is signed here: scripts/macos/sign.sh signs the bundle; without it
# macOS's Gatekeeper refuses to open the app from the Finder the first time;
# see docs/user/macos.md.
# Written for the bash 3.2 macOS ships.
set -euo pipefail
cd "$(dirname "$0")/../.."
profile=${1:-debug}
out=${2:-target/$profile/bundle}
layout=${PLUGIN_PROGRAMS:-resources}
case "$layout" in
resources | macos) ;;
*)
    echo "bundle: PLUGIN_PROGRAMS must be resources or macos, not $layout" >&2
    exit 2
    ;;
esac
info() { cargo run -q -p crabitty-shell-macos --example info_plist -- "$@"; }
name=$(info --name)
app_id=$(info --app-id)
binaries=$(info --binaries)
app="$out/$name.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
# Names without spaces (brand constants); bash 3.2 has no mapfile.
for b in $binaries; do
    src="target/$profile/$b"
    if [ ! -x "$src" ]; then
        echo "bundle: $src is missing; build it first (cargo build -p ...)" >&2
        exit 1
    fi
    cp "$src" "$app/Contents/MacOS/"
done

# Through a variable, not a pipe into `grep -q`: with pipefail, grep
# leaving early can fail the pipe.
is_macho() {
    case "$(file -b "$1")" in
    Mach-O*) return 0 ;;
    esac
    return 1
}

# The bundled plugins: laid out in a scratch folder first, then copied into
# the bundle, data to Contents/Resources and programs where the layout says.
# The window app's plugin host and the session daemon find them at
# `<exe dir>/../Resources/plugins`. A plugin whose program was not built
# (cargo build -p crabitty-plugin-...) stops the bundle: without this the app
# would come without any plugin.
stage="$work/plugins"
if ! scripts/stage-bundled-plugins.sh "target/$profile" "$stage" >"$work/stage.log" 2>&1; then
    echo "bundle: the bundled plugins could not be laid out: $(tail -n 1 "$work/stage.log")" >&2
    exit 1
fi
data_root="$app/Contents/Resources/plugins"
code_root="$app/Contents/MacOS/plugins"
mkdir -p "$data_root"
for dir in "$stage"/*/; do
    dir=${dir%/}
    id=$(basename "$dir")
    # Every file of the plugin, by its path inside the plugin's folder.
    (cd "$dir" && find . -type f) | while IFS= read -r rel; do
        rel=${rel#./}
        src="$dir/$rel"
        dest_root=$data_root
        if [ "$layout" = macos ] && is_macho "$src"; then
            dest_root=$code_root
        fi
        mkdir -p "$dest_root/$id/$(dirname "$rel")"
        cp "$src" "$dest_root/$id/$rel"
    done
done
# Nothing but programs may sit in Contents/MacOS.
stray=$(find "$app/Contents/MacOS" -type f | while IFS= read -r f; do
    is_macho "$f" || echo "$f"
done)
if [ -n "$stray" ]; then
    echo "bundle: files that are not programs in Contents/MacOS:" >&2
    echo "$stray" >&2
    exit 1
fi

# The icon: the tracked scalable icon drawn by Quick Look at 1024 pixels,
# then every size an .icns holds. Without it the bundle has no icon.
icon=no
svg="packaging/linux/icons/$app_id.svg"
if [ -f "$svg" ] && command -v qlmanage >/dev/null && command -v iconutil >/dev/null; then
    if qlmanage -t -s 1024 -o "$work" "$svg" >/dev/null 2>&1 && [ -f "$work/$(basename "$svg").png" ]; then
        set_dir="$work/AppIcon.iconset"
        mkdir -p "$set_dir"
        png="$work/$(basename "$svg").png"
        for s in 16 32 128 256 512; do
            sips -z "$s" "$s" "$png" --out "$set_dir/icon_${s}x${s}.png" >/dev/null
            d=$((s * 2))
            sips -z "$d" "$d" "$png" --out "$set_dir/icon_${s}x${s}@2x.png" >/dev/null
        done
        if iconutil -c icns "$set_dir" -o "$app/Contents/Resources/AppIcon.icns"; then
            icon=yes
        fi
    fi
fi
if [ "$icon" = yes ]; then
    info --plist icon >"$app/Contents/Info.plist"
else
    echo "bundle: no icon (the tracked icon could not be drawn here)" >&2
    info --plist >"$app/Contents/Info.plist"
fi
printf 'APPL????' >"$app/Contents/PkgInfo"
plutil -lint "$app/Contents/Info.plist"
echo "bundle: $app (icon: $icon, plugin programs: $layout, unsigned)"
