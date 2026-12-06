#!/bin/bash
# Installs (or removes) a per-user macOS copy of the session daemon and the command line:
#
#   <prefix>/bin/<BINARY_NAME>                        the launcher
#   <prefix>/bin/<HELPER_BINARY_NAME>                 the helper commands
#                                                     (plugins, audit log
#                                                     checks, themes,
#                                                     terminfo)
#   <prefix>/lib/<DIR_NAME>/<SESSION_BINARY_NAME>     the session executable
#   <prefix>/lib/<DIR_NAME>/<PLUGIN_TOOL_BINARY_NAME> the plugin tool (its
#                                                     secret helper reaches
#                                                     the Keychain)
#   <agents>/<APP_ID>.<SESSION_SOCKET_NAME>.plist     the launchd agent, not
#                                                     started at login
#
# The names come from crates/brand/src/lib.rs. The window app is built and
# bundled by its own scripts. Written for the system's bash 3.2.
#
#   scripts/macos/install.sh install
#   scripts/macos/install.sh uninstall
#
# Environment:
#   PREFIX      install prefix (default ~/.local)
#   AGENTS_DIR  where the agent goes (default ~/Library/LaunchAgents)
#   NO_BUILD=1  skip `cargo build`; take the binaries from BIN_DIR
#   BIN_DIR     the built binaries (default <cargo target dir>/release)
#   UPGRADE_DAEMON  after installing, when a session daemon of this account
#               is running: 1 moves it to the installed program at once
#               (`<launcher> sessiond --upgrade`, which keeps every session
#               running), 0 only says how. Unset: the script asks when it
#               runs in a terminal, and only says how otherwise. The script
#               never stops the daemon or ends a session.
set -euo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"
action="${1:?usage: $0 install|uninstall}"

brand() {
    sed -n "s/^pub const $1: &str = \"\\([^\"]*\\)\";/\\1/p" "$root/crates/brand/src/lib.rs"
}
binary="$(brand BINARY_NAME)"
session="$(brand SESSION_BINARY_NAME)"
tool="$(brand PLUGIN_TOOL_BINARY_NAME)"
helper="$(brand HELPER_BINARY_NAME)"
app_id="$(brand APP_ID)"
dir="$(brand DIR_NAME)"
socket_name="$(brand SESSION_SOCKET_NAME)"
for v in binary session tool helper app_id dir socket_name; do
    if [ -z "${!v}" ]; then
        echo "cannot read $v from crates/brand/src/lib.rs" >&2
        exit 1
    fi
done

prefix="${PREFIX:-${HOME:?HOME is not set}/.local}"
prefix="${prefix%/}"
case "$prefix" in
/*) ;;
*)
    echo "PREFIX must be absolute: $prefix" >&2
    exit 1
    ;;
esac
agents="${AGENTS_DIR:-$HOME/Library/LaunchAgents}"
lib="$prefix/lib/$dir"
label="$app_id.$socket_name"
agent_src="$root/packaging/launchd/$label.plist"
agent="$agents/$label.plist"

# put <source> <target>: the new file takes the name in one rename, so a
# program that starts meanwhile never finds a half-written file, and a
# running one keeps the file it runs.
put() {
    install -m 755 "$1" "$2.part"
    mv -f "$2.part" "$2"
}

# After installing: a session daemon of this account that answers still
# runs the program it was started with. Offers to move it to the installed
# program (`sessiond --upgrade`: its sessions and their programs keep
# running; when it cannot, it says why and goes on serving), as
# UPGRADE_DAEMON says (see the top), and prints the result.
offer_upgrade() {
    local launcher="$prefix/bin/$binary"
    [ -x "$launcher" ] || return 0
    "$launcher" sessiond --status >/dev/null 2>&1 || return 0
    echo "A session daemon is running for this account; it goes on running the program it was started with until it is updated."
    local answer="${UPGRADE_DAEMON:-}"
    if [ -z "$answer" ]; then
        answer=0
        if [ -t 0 ] && [ -t 1 ]; then
            local reply=""
            read -r -p "Update it now? Your sessions keep running. [y/N] " reply || reply=""
            case "$reply" in
            [yY]*) answer=1 ;;
            esac
        fi
    fi
    if [ "$answer" != 1 ]; then
        echo "To update it without ending a session, run: $launcher sessiond --upgrade"
        return 0
    fi
    local out
    if out="$("$launcher" sessiond --upgrade 2>&1)"; then
        [ -z "$out" ] || echo "$out"
        echo "The session daemon was updated; your sessions kept running."
    else
        [ -z "$out" ] || echo "$out" >&2
        echo "The session daemon was not updated and goes on serving your sessions." >&2
    fi
}

install_all() {
    local target="${CARGO_TARGET_DIR:-$root/target}"
    local bin_dir="${BIN_DIR:-$target/release}"
    local f
    # The launcher's package also builds the helper program.
    if [ "${NO_BUILD:-}" != 1 ]; then
        for f in "$binary" "$session" "$binary-plugin-tool"; do
            (cd "$root" && cargo build --release -p "$f")
        done
    fi
    for f in "$binary" "$helper" "$session" "$tool"; do
        if [ ! -x "$bin_dir/$f" ]; then
            echo "$bin_dir/$f is missing: build first (or unset NO_BUILD)" >&2
            exit 1
        fi
    done
    mkdir -p "$prefix/bin" "$lib"
    put "$bin_dir/$binary" "$prefix/bin/$binary"
    put "$bin_dir/$helper" "$prefix/bin/$helper"
    for f in "$session" "$tool"; do
        put "$bin_dir/$f" "$lib/$f"
    done
    # The agent, pointed at this prefix; launchd reads it at the next
    # login and never starts it then (RunAtLoad is false).
    mkdir -p "$agents"
    sed -e "s|<string>/usr/local/lib/$dir/|<string>$lib/|" "$agent_src" >"$agent.part"
    chmod 644 "$agent.part"
    mv "$agent.part" "$agent"
    if command -v plutil >/dev/null; then
        plutil -lint "$agent" >/dev/null
    fi
    echo "installed to $prefix (launcher $prefix/bin/$binary, helper commands $prefix/bin/$helper)"
    echo "the launchd agent $agent is installed; the first window or command that needs the session daemon starts it"
    offer_upgrade
}

uninstall_all() {
    rm -f "$prefix/bin/$binary" "$prefix/bin/$helper"
    # Only our own folder under lib: never a parent.
    if [ -n "$dir" ] && [ -d "$lib" ]; then
        rm -rf "$lib"
    fi
    if [ -f "$agent" ]; then
        # A loaded agent stays loaded until it is unloaded or the login
        # ends; unloading stops a running daemon and ends its sessions.
        if launchctl print "gui/$(id -u)/$label" >/dev/null 2>&1; then
            echo "note: the agent is still loaded; to stop the daemon and unload it now, run: launchctl bootout gui/$(id -u)/$label" >&2
        fi
        rm -f "$agent"
    fi
    echo "removed from $prefix (settings, sessions and data under ~/.config, ~/.local/share and ~/.local/state are kept)"
}

case "$action" in
install) install_all ;;
uninstall) uninstall_all ;;
*)
    echo "usage: $0 install|uninstall" >&2
    exit 2
    ;;
esac
