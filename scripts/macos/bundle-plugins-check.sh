#!/usr/bin/env bash
# Checks the bundled plugins of an application bundle built by
# scripts/macos/bundle.sh: `scripts/macos/bundle-plugins-check.sh
# <path/to/Name.app> [profile]` (the profile the bundle was built from,
# default `debug`). Runs on a Mac only, without a window.
#
#   1. The bundle holds every plugin of this repository, each with its
#      manifest and its program or component. Broken, the installed app
#      would come without a plugin and nobody would be told.
#   2. bundle.sh stops, and names the program, when the program of a plugin
#      was not built: tried for each plugin that has one, with a folder of
#      links to the other programs. Broken, a build that forgot a plugin
#      would be packed and shipped all the same.
#   3. The launcher's word `repos` opens the Repositories screen from the
#      bundle, with the plugins' programs in Contents/Resources (this
#      bundle) and in Contents/MacOS (a second bundle, built here with
#      PLUGIN_PROGRAMS=macos): the word is run in a pane of a session daemon
#      with private folders and the pane is read. With the plugin switched
#      off it says so and ends with 1. Broken, the screen could not be
#      opened from the terminal client or over ssh on a Mac.
#
# Every check runs whatever failed before it. Written for the bash 3.2 macOS
# ships.
set -euo pipefail
app=${1:?usage: bundle-plugins-check.sh <path/to/Name.app> [profile]}
profile=${2:-debug}
app=$(cd "$app" && pwd)
cd "$(dirname "$0")/../.."
root=$(pwd)
work=$(mktemp -d /tmp/cmq.XXXXXX)
work=$(cd "$work" && pwd -P)
# bundle.sh takes a profile's name below `target`.
without=bundle-check-$$
failed=0
running=
cleanup() {
    if [ -n "$running" ]; then
        "$running" kill-server -y >/dev/null 2>&1 || true
    fi
    rm -rf "$work" "$root/target/$without"
}
trap cleanup EXIT
ok() { echo "ok $1"; }
bad() {
    echo "FAILED $1"
    failed=$((failed + 1))
}

# A value of a manifest's [entry] table.
entry() {
    sed -n "/^\\[entry\\]/,/^\\[/s/^$2 *= *\"\\([^\"]*\\)\".*/\\1/p" "$1" | head -n 1
}

# ---- 1. every plugin is there
count=0
programs=
repositories=no
for manifest in plugins/*/plugin.toml plugins/*/pkg/plugin.toml; do
    [ -f "$manifest" ] || continue
    id=$(sed -n 's/^id *= *"\([^"]*\)".*/\1/p' "$manifest" | head -n 1)
    program=$(entry "$manifest" macos)
    component=$(entry "$manifest" component)
    in_bundle="$app/Contents/Resources/plugins/$id"
    count=$((count + 1))
    if ! cmp -s "$manifest" "$in_bundle/plugin.toml"; then
        bad "$id: no manifest, or an older one, in the bundle"
    elif [ -n "$program" ]; then
        if [ -x "$in_bundle/$program" ]; then
            ok "$id is in the bundle with its program"
        else
            bad "$id: its program $program is not in the bundle"
        fi
    elif [ -n "$component" ] && [ -s "$in_bundle/$component" ]; then
        ok "$id is in the bundle with its component"
    else
        bad "$id: neither a program for macOS nor a component in the bundle"
    fi
    if [ -n "$program" ]; then
        programs="$programs $(basename "$program")"
    fi
    if [ "$id" = io.zerkersec.repositories ]; then
        repositories=yes
    fi
done
echo "OBSERVED: $count plugins in this repository, with the programs$programs"
if [ "$repositories" = yes ]; then
    ok "the Repositories plugin is one of them"
else
    bad "the Repositories plugin is not one of them"
fi

# ---- 2. a program that was not built stops bundle.sh
for missing in $programs; do
    rm -rf "target/$without"
    mkdir -p "target/$without"
    for f in "target/$profile"/*; do
        if [ -f "$f" ] && [ -x "$f" ] && [ "$(basename "$f")" != "$missing" ]; then
            ln -s "$root/$f" "target/$without/"
        fi
    done
    if scripts/macos/bundle.sh "$without" "$work/without" >"$work/bundle.log" 2>&1; then
        bad "bundle.sh made a bundle although $missing was not built"
        cat "$work/bundle.log"
    elif grep "^bundle: " "$work/bundle.log" | grep -q "/$missing "; then
        ok "bundle.sh stops without $missing: $(grep "^bundle: " "$work/bundle.log" | tail -n 1)"
    else
        bad "bundle.sh stopped without $missing and did not name it"
        cat "$work/bundle.log"
    fi
done
rm -rf "target/$without"

# ---- 3. the word `repos` from both layouts
# cargo and rustup stay the account's own for the second bundle.
export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
export HOME="$work/home" XDG_CONFIG_HOME="$work/config" XDG_DATA_HOME="$work/data"
export XDG_STATE_HOME="$work/state" XDG_CACHE_HOME="$work/cache" XDG_RUNTIME_DIR="$work/run"
for d in "$HOME" "$XDG_CONFIG_HOME" "$XDG_DATA_HOME" "$XDG_STATE_HOME" "$XDG_CACHE_HOME" "$XDG_RUNTIME_DIR"; do
    mkdir -m 700 -p "$d"
done
launcher() {
    echo "$1/Contents/MacOS/$(/usr/libexec/PlistBuddy -c 'Print :CFBundleExecutable' "$1/Contents/Info.plist")"
}
opens() {
    local exe=$1 where=$2 i=0 text=
    running=$exe
    if ! "$exe" new -s repos -d -- "$exe" repos >"$work/new.log" 2>&1; then
        bad "no pane for the word repos (programs in Contents/$where)"
        cat "$work/new.log"
        return
    fi
    while [ $i -lt 150 ]; do
        text=$("$exe" capture -t repos 2>&1 || true)
        if printf '%s\n' "$text" | grep -qF 'Where are your repositories?'; then
            break
        fi
        sleep 0.2
        i=$((i + 1))
    done
    if [ $i -lt 150 ]; then
        ok "the word repos opens the screen (programs in Contents/$where)"
    else
        bad "the word repos did not open the screen (programs in Contents/$where)"
    fi
    echo "OBSERVED: the pane shows:"
    printf '%s\n' "$text" | head -n 24
    # Without -y the command asks, and with nobody to answer it refuses:
    # the next bundle's launcher would then reach this bundle's daemon.
    "$exe" kill-server -y >/dev/null 2>&1 || true
    if "$exe" ls >/dev/null 2>&1 && "$exe" ls 2>/dev/null | grep -q repos; then
        bad "the session daemon of the bundle with programs in Contents/$where did not end"
    fi
    running=
}
exe=$(launcher "$app")
opens "$exe" Resources
if PLUGIN_PROGRAMS=macos scripts/macos/bundle.sh "$profile" "$work/macos" >"$work/bundle.log" 2>&1; then
    second=$(ls -d "$work"/macos/*.app)
    opens "$(launcher "$second")" MacOS
else
    bad "the bundle with the programs in Contents/MacOS was not made"
    cat "$work/bundle.log"
fi

# Switched off.
folder=$(basename "$(ls -d "$XDG_STATE_HOME"/*/ 2>/dev/null | head -n 1)")
if [ -z "$folder" ]; then
    bad "no state folder names the product's folder, so the switched off case was not tried"
else
    mkdir -p "$XDG_CONFIG_HOME/$folder"
    printf '[plugins]\ndisabled = ["io.zerkersec.repositories"]\n' >"$XDG_CONFIG_HOME/$folder/config.toml"
    code=0
    said=$("$exe" repos 2>&1 </dev/null) || code=$?
    if [ "$code" = 1 ] && printf '%s' "$said" | grep -qF 'switched off'; then
        ok "switched off, the word says so: $said"
    else
        bad "switched off, the word ended with $code and said: $said"
    fi
fi

if [ "$failed" != 0 ]; then
    echo "bundle-plugins-check: $failed checks failed"
    exit 1
fi
echo "bundle-plugins-check: all checks passed"
