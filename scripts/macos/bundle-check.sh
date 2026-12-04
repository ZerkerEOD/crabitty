#!/usr/bin/env bash
# Opens a built bundle once, as a person's first start would, with private
# folders (HOME and every XDG folder in a new temporary folder), and checks
# with the bundle's own command line that the window is a session of the
# background session service the window started itself from the bundle:
# `scripts/macos/bundle-check.sh <path/to/Name.app> [pictures-folder]`.
# Runs on a Mac only. With a pictures folder it saves a picture of the screen
# there once the window is a session. Written for the bash 3.2 macOS ships.
set -euo pipefail
app=$1
shots=${2:-}
plist="$app/Contents/Info.plist"
exe="$app/Contents/MacOS/$(/usr/libexec/PlistBuddy -c 'Print :CFBundleExecutable' "$plist")"
root=$(mktemp -d /tmp/cmb.XXXXXX)
export HOME="$root/home" XDG_CONFIG_HOME="$root/config" XDG_DATA_HOME="$root/data"
export XDG_STATE_HOME="$root/state" XDG_CACHE_HOME="$root/cache" XDG_RUNTIME_DIR="$root/run"
for d in "$HOME" "$XDG_CONFIG_HOME" "$XDG_DATA_HOME" "$XDG_STATE_HOME" "$XDG_CACHE_HOME" "$XDG_RUNTIME_DIR"; do
    mkdir -m 700 -p "$d"
done
"$exe" >"$root/app.log" 2>&1 &
pid=$!
found=no
out=
i=0
while [ $i -lt 300 ]; do
    out=$("$exe" ls --json --panes 2>/dev/null || true)
    if printf '%s' "$out" | grep -q '"pid":[0-9]'; then
        found=yes
        break
    fi
    if ! kill -0 "$pid" 2>/dev/null; then
        break
    fi
    sleep 0.2
    i=$((i + 1))
done
echo "bundle-check: ls --json --panes: $out"
if [ -n "$shots" ]; then
    mkdir -p "$shots"
    screencapture -x "$shots/bundle-screen.png" || true
fi
kill "$pid" 2>/dev/null || true
wait "$pid" 2>/dev/null || true
echo "bundle-check: the window app's own output:"
cat "$root/app.log" || true
if [ "$found" != yes ]; then
    echo "bundle-check: FAILED: no session with a pane process appeared"
    exit 1
fi
echo "bundle-check: the bundled window started the service and is a session of it"
