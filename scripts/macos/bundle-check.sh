#!/usr/bin/env bash
# Opens a built bundle once, as a person's first start would, with private
# folders (HOME and every XDG folder in a new temporary folder), and checks
# with the bundle's own command line that the window is a session of the
# background session service the window started itself from the bundle:
# `scripts/macos/bundle-check.sh [--plugins] <path/to/Name.app> [pictures-folder]`.
# Runs on a Mac only. With a pictures folder it saves a picture of the screen
# there once the window is a session.
#
# With --plugins it also checks that a plugin of each kind runs from the
# bundle, which is what matters once the bundle is signed with the hardened
# runtime:
#   - a component plugin: its code compiled by the bundle's plugin tool
#     appears in the private cache folder, and the window app is still
#     alive a while after, having loaded that precompiled code (under the
#     hardened runtime a refusal ends the window app);
#   - a service plugin: a program from the bundle's plugins folder is
#     running, started through the bundle's plugin tool and its sandbox, and
#     is still running a while after.
# The bundled plugins that start with the window (a component and two
# service plugins) are what it sees. On a failure it prints the newest
# crash reports of the bundle's programs.
#
# The background session service it started, and the plugin program it
# saw, are stopped at the end.
# Written for the bash 3.2 macOS ships.
set -euo pipefail
want_plugins=no
if [ "${1:-}" = --plugins ]; then
    want_plugins=yes
    shift
fi
app=${1:?usage: bundle-check.sh [--plugins] <path/to/Name.app> [pictures-folder]}
shots=${2:-}
app=$(cd "$app" && pwd)
plist="$app/Contents/Info.plist"
exe="$app/Contents/MacOS/$(/usr/libexec/PlistBuddy -c 'Print :CFBundleExecutable' "$plist")"
real_home=$HOME
root=$(mktemp -d /tmp/cmb.XXXXXX)
export HOME="$root/home" XDG_CONFIG_HOME="$root/config" XDG_DATA_HOME="$root/data"
export XDG_STATE_HOME="$root/state" XDG_CACHE_HOME="$root/cache" XDG_RUNTIME_DIR="$root/run"
for d in "$HOME" "$XDG_CONFIG_HOME" "$XDG_DATA_HOME" "$XDG_STATE_HOME" "$XDG_CACHE_HOME" "$XDG_RUNTIME_DIR"; do
    mkdir -m 700 -p "$d"
done
started=$(date +%s)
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

# A running program started from the bundle's plugins folders (the plugin
# tool replaces itself with the plugin's program inside the sandbox, so the
# command starts with the program's path): its process id, or nothing. The
# plugin tool compiling a component names the component as an argument
# only, and does not count.
plugin_process() {
    ps -axww -o pid= -o command= | awk -v p="$app/Contents/" '{
        cmd = $0
        sub(/^ *[0-9]+ +/, "", cmd)
        if (index(cmd, p) != 1) next
        rest = substr(cmd, length(p) + 1)
        if (rest ~ /^(MacOS|Resources)\/plugins\//) { print $1; exit }
    }' || true
}

component=skipped
service=skipped
if [ "$want_plugins" = yes ] && [ "$found" = yes ]; then
    component=no
    service=no
    aot=
    svc=
    i=0
    # Up to 90 seconds: the first compile of a component takes a while on
    # a debug build.
    while [ $i -lt 450 ]; do
        if [ -z "$aot" ] && [ -d "$XDG_CACHE_HOME" ]; then
            aot=$(find "$XDG_CACHE_HOME" -path '*/plugins/aot/*' -type f 2>/dev/null | head -n 1 || true)
        fi
        if [ -z "$svc" ]; then
            svc=$(plugin_process)
        fi
        if [ -n "$aot" ] && [ -n "$svc" ]; then
            break
        fi
        if ! kill -0 "$pid" 2>/dev/null; then
            break
        fi
        sleep 0.2
        i=$((i + 1))
    done
    # Long enough for the window app to load the compiled code and for a
    # program that fails at its start to end.
    sleep 5
    echo "bundle-check: compiled component code: ${aot:-none}"
    if [ -n "$aot" ] && kill -0 "$pid" 2>/dev/null; then
        component=yes
    fi
    if [ -n "$svc" ]; then
        echo "bundle-check: service plugin process: $(ps -o command= -p "$svc" 2>/dev/null || echo "$svc, ended")"
        if kill -0 "$svc" 2>/dev/null; then
            service=yes
        fi
    else
        echo "bundle-check: service plugin process: none"
    fi
fi

"$exe" kill-server >/dev/null 2>&1 || true
kill "$pid" 2>/dev/null || true
wait "$pid" 2>/dev/null || true
# A plugin program the window app started does not outlive the check.
if [ -n "${svc:-}" ]; then
    kill "$svc" 2>/dev/null || true
fi
echo "bundle-check: the window app's own output:"
cat "$root/app.log" || true

# The newest crash reports, written since this check started, of the
# bundle's programs.
crash_reports() {
    local names n
    names=$(cd "$app/Contents/MacOS" && ls)
    for n in $names $(cd "$app/Contents" && find . -path '*/plugins/*' -type f -perm -u+x -exec basename {} \;); do
        { ls -t "$real_home/Library/Logs/DiagnosticReports/$n"* 2>/dev/null || true; } | head -n 1
    done | sort -u | while IFS= read -r f; do
        [ -n "$f" ] || continue
        if [ "$(stat -f %m "$f")" -ge "$started" ]; then
            echo "bundle-check: crash report $f:"
            head -c 20000 "$f" || true
            echo
        fi
    done
}

status=0
if [ "$found" != yes ]; then
    echo "bundle-check: FAILED: no session with a pane process appeared"
    status=1
else
    echo "bundle-check: the bundled window started the service and is a session of it"
fi
if [ "$want_plugins" = yes ]; then
    if [ "$component" = yes ]; then
        echo "bundle-check: a component plugin ran in the bundle's window app"
    else
        echo "bundle-check: FAILED: no component plugin ran in the bundle's window app (compiled: ${aot:-none})"
        status=1
    fi
    if [ "$service" = yes ]; then
        echo "bundle-check: a service plugin ran from the bundle"
    else
        echo "bundle-check: FAILED: no service plugin from the bundle kept running"
        status=1
    fi
fi
if [ "$status" != 0 ]; then
    crash_reports || true
fi
exit "$status"
