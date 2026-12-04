#!/usr/bin/env bash
# Builds the macOS application bundle, unsigned, from executables already
# built for this Mac: `scripts/macos/bundle.sh [profile] [out-folder]`
# (profile `debug` or `release`, default `debug`; out-folder default
# `target/<profile>/bundle`). Runs on a Mac only (iconutil, sips, qlmanage).
#
# The bundle holds, in Contents/MacOS, the launcher (the bundle's executable:
# opened from the Finder it hands the launch to a running window app or
# replaces itself with the one beside it), the window app, the background
# session service and the plugin tool; Contents/Info.plist from the brand
# crate (the `info_plist` example of the macOS shell); the bundled plugins in
# Contents/MacOS/plugins when they were built; and, when the tracked icon can
# be drawn at 1024 pixels on this Mac, Contents/Resources/AppIcon.icns.
#
# Nothing is signed: macOS's Gatekeeper refuses to open the app from the
# Finder the first time; see docs/user/macos.md.
# Written for the bash 3.2 macOS ships.
set -euo pipefail
cd "$(dirname "$0")/../.."
profile=${1:-debug}
out=${2:-target/$profile/bundle}
info() { cargo run -q -p crabitty-shell-macos --example info_plist -- "$@"; }
name=$(info --name)
app_id=$(info --app-id)
binaries=$(info --binaries)
app="$out/$name.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
# Names without spaces (brand constants); bash 3.2 has no mapfile.
for b in $binaries; do
    src="target/$profile/$b"
    if [ ! -x "$src" ]; then
        echo "bundle: $src is missing; build it first (cargo build -p ...)" >&2
        exit 1
    fi
    cp "$src" "$app/Contents/MacOS/"
done

# The bundled plugins beside the executables, where the window app's plugin
# host and the background session service look first (`<exe dir>/plugins`),
# when their executables were built (cargo build -p crabitty-plugin-...).
plugins=no
if scripts/stage-bundled-plugins.sh "target/$profile" "$app/Contents/MacOS/plugins" >/dev/null 2>&1; then
    plugins=yes
else
    rm -rf "$app/Contents/MacOS/plugins"
    echo "bundle: no bundled plugins (their executables are not built)" >&2
fi

# The icon: the tracked scalable icon drawn by Quick Look at 1024 pixels,
# then every size an .icns holds. Without it the bundle has no icon.
icon=no
svg="packaging/linux/icons/$app_id.svg"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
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
echo "bundle: $app (icon: $icon, plugins: $plugins, unsigned)"
