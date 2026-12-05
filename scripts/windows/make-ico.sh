#!/usr/bin/env bash
# Makes the Windows icon, packaging/windows/app.ico, from the icon drawings
# of the Linux package: the claw drawn for small sizes at 16, 24, 32 and 48
# pixels, and the large mark at 64, 128 and 256 pixels (the 256 image is
# stored as PNG, as Windows expects; the smaller ones as bitmaps). The
# result is committed; run this again when a drawing changes.
#
# Needs rsvg-convert (librsvg) and icotool (icoutils).
#
#   scripts/windows/make-ico.sh
set -euo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"
icons="$root/packaging/linux/icons"
out="$root/packaging/windows/app.ico"

for tool in rsvg-convert icotool; do
    command -v "$tool" >/dev/null || { echo "make-ico: $tool is needed" >&2; exit 1; }
done

# The drawings are named by the application id; there is one large one.
large="$(find "$icons" -maxdepth 1 -name '*.svg' ! -name '*-symbolic.svg' | head -n 1)"
[[ -n "$large" ]] || { echo "make-ico: no large drawing in $icons" >&2; exit 1; }
small() { find "$icons/hicolor/${1}x${1}/apps" -name '*.svg' | head -n 1; }

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

pngs=()
for size in 16 24 32 48; do
    svg="$(small "$size")"
    [[ -n "$svg" ]] || { echo "make-ico: no ${size} px drawing" >&2; exit 1; }
    rsvg-convert -w "$size" -h "$size" -o "$tmp/$size.png" "$svg"
    pngs+=("$tmp/$size.png")
done
for size in 64 128; do
    rsvg-convert -w "$size" -h "$size" -o "$tmp/$size.png" "$large"
    pngs+=("$tmp/$size.png")
done
rsvg-convert -w 256 -h 256 -o "$tmp/256.png" "$large"

mkdir -p "$(dirname "$out")"
icotool --create --output="$out" "${pngs[@]}" --raw="$tmp/256.png"
echo "wrote $out"
icotool --list "$out"
