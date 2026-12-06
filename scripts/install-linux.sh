#!/usr/bin/env bash
# Installs (or removes) a per-user or packaged Linux copy (docs/user/install.md):
#
#   <prefix>/bin/<BINARY_NAME>                       the launcher
#   <prefix>/bin/<HELPER_BINARY_NAME>                the helper commands
#                                                    (plugins, audit log
#                                                    checks, themes, terminfo)
#   <prefix>/lib/<DIR_NAME>/<GUI_BINARY_NAME>        the GTK host
#   <prefix>/lib/<DIR_NAME>/<SESSION_BINARY_NAME>    the session executable
#   <prefix>/lib/<DIR_NAME>/<PLUGIN_TOOL_BINARY_NAME>
#   <prefix>/lib/<DIR_NAME>/plugins/<id>/            the bundled plugins
#   <prefix>/share/applications/<APP_ID>.desktop
#   <prefix>/share/metainfo/<APP_ID>.metainfo.xml
#   <prefix>/share/icons/hicolor/512x512/apps/<APP_ID>.svg   64 pixels and up
#   <prefix>/share/icons/hicolor/<N>x<N>/apps/<APP_ID>.svg   N = 16 22 24 32 48,
#                                                            and <N>x<N>@2
#   <prefix>/share/icons/hicolor/symbolic/apps/<APP_ID>-symbolic.svg
#   <systemd user dir>/<unit>                        not enabled
#   <terminfo dir>/<letter>/<TERM_NAME>              compiled with tic
#
# The names come from crates/brand/src/lib.rs, the one source of naming.
# Helpers are found by the launcher in <prefix>/lib/<DIR_NAME>/ and the
# bundled plugins by every helper in <prefix>/lib/<DIR_NAME>/plugins
# (crabitty_config::dirs::bundled_candidates).
#
#   scripts/install-linux.sh install
#   scripts/install-linux.sh uninstall
#
# Environment:
#   PREFIX     install prefix (default ~/.local)
#   DESTDIR    staging root prepended to every path written (packaging);
#              paths written into files (Exec=, ExecStart=) omit it
#   NO_BUILD=1 skip `cargo build`; take the binaries from BIN_DIR
#   BIN_DIR    the built binaries (default <cargo target dir>/release)
#   SYSTEMD_USER_DIR  where the user unit goes (default: <prefix>/share/
#              systemd/user for a prefix that ends in /.local, the default
#              one or another home's when packaging with DESTDIR, else
#              <prefix>/lib/systemd/user; both are on systemd's user unit
#              load path, systemd.unit(5), while <home>/.local/lib/systemd/
#              user is not)
#   TERMINFO_DIR      where tic writes (default ~/.terminfo for a per-user
#              install without DESTDIR, else <prefix>/share/terminfo)
#   UPGRADE_DAEMON    after a live install, when a session daemon of this
#              account is running: 1 moves it to the installed program at
#              once (`<launcher> sessiond --upgrade`, which keeps every
#              session running), 0 only says how. Unset: the script asks
#              when it runs in a terminal, and only says how otherwise. The
#              script never stops the daemon or ends a session.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
action="${1:?usage: $0 install|uninstall}"

brand() {
    sed -n "s/^pub const $1: &str = \"\\([^\"]*\\)\";/\\1/p" "$root/crates/brand/src/lib.rs"
}
binary="$(brand BINARY_NAME)"
gui="$(brand GUI_BINARY_NAME)"
session="$(brand SESSION_BINARY_NAME)"
tool="$(brand PLUGIN_TOOL_BINARY_NAME)"
helper="$(brand HELPER_BINARY_NAME)"
app_id="$(brand APP_ID)"
dir="$(brand DIR_NAME)"
term="$(brand TERM_NAME)"
for v in binary gui session tool helper app_id dir term; do
    if [[ -z "${!v}" ]]; then
        echo "cannot read $v from crates/brand/src/lib.rs" >&2
        exit 1
    fi
done

user_prefix="${HOME:?HOME is not set}/.local"
prefix="${PREFIX:-$user_prefix}"
prefix="${prefix%/}"
if [[ "$prefix" != /* ]]; then
    echo "PREFIX must be absolute: $prefix" >&2
    exit 1
fi
destdir="${DESTDIR:-}"
destdir="${destdir%/}"
if [[ -n "${SYSTEMD_USER_DIR:-}" ]]; then
    unit_dir="$SYSTEMD_USER_DIR"
elif [[ "$prefix" == "$user_prefix" || "$prefix" == */.local ]]; then
    unit_dir="$prefix/share/systemd/user"
else
    unit_dir="$prefix/lib/systemd/user"
fi
if [[ -n "${TERMINFO_DIR:-}" ]]; then
    terminfo_dir="$TERMINFO_DIR"
elif [[ "$prefix" == "$user_prefix" && -z "$destdir" ]]; then
    terminfo_dir="$HOME/.terminfo"
else
    terminfo_dir="$prefix/share/terminfo"
fi

d="$destdir$prefix"
lib="$d/lib/$dir"
unit_src="$root/packaging/systemd/$binary-$(brand SESSION_SOCKET_NAME).service"
unit_name="$(basename "$unit_src")"
desktop="$d/share/applications/$app_id.desktop"
metainfo="$d/share/metainfo/$app_id.metainfo.xml"
# The large drawing is a vector, but it does not go to scalable/apps: that
# directory answers every size from 1 pixel up, and a desktop shell that
# keeps one file per icon name takes it first, so the detailed drawing
# ended up in 16 pixel panels. The hicolor index declares 512x512/apps
# scalable from 64 to 512 pixels, which is the range it is drawn for.
icon="$d/share/icons/hicolor/512x512/apps/$app_id.svg"
# Where earlier installs put it; removed on install and on uninstall.
stale_icon="$d/share/icons/hicolor/scalable/apps/$app_id.svg"
symbolic="$d/share/icons/hicolor/symbolic/apps/$app_id-symbolic.svg"
# The sizes with their own drawing (packaging/linux/icons/hicolor/): the
# large icon is too detailed below 64 pixels. Each also goes to the "@2"
# directory of its size, or a display with a scale of 2 gets the large
# drawing for a 32 or 48 pixel icon.
icon_sizes=(16 22 24 32 48)
icon_scales=("" "@2")
# sized_icon <size> <scale suffix>
sized_icon() {
    echo "share/icons/hicolor/${1}x${1}${2}/apps/$app_id.svg"
}

# The release binaries, each package built on its own so that features do
# not unify across them (`just session-guards`: the launcher links
# session-proto without its codec, the session executable no GTK). The
# launcher's package also builds the helper program.
build() {
    local p
    for p in "$binary" "$gui" "$session" "$binary-plugin-tool" \
        "$binary-plugin-agents" "$binary-plugin-audit-log" \
        "$binary-plugin-notify-email" "$binary-plugin-ssh-manager"; do
        (cd "$root" && cargo build --release -p "$p")
    done
}

refresh_caches() {
    # Only for a live install: a package's scripts do this on the target.
    [[ -z "$destdir" ]] || return 0
    if command -v update-desktop-database >/dev/null; then
        update-desktop-database -q "$d/share/applications" 2>/dev/null || true
    fi
    # Toolkits compare an icon cache with the time of the theme directory
    # itself, which a file added deeper down does not change.
    local theme="$d/share/icons/hicolor"
    touch -c "$theme" 2>/dev/null || true
    if command -v gtk4-update-icon-cache >/dev/null &&
        [[ -f "$theme/index.theme" || -f "$theme/icon-theme.cache" ]]; then
        gtk4-update-icon-cache -q -t "$theme" 2>/dev/null || true
    fi
    if command -v systemctl >/dev/null && [[ "$unit_dir" == "$user_prefix"/* ]]; then
        systemctl --user daemon-reload 2>/dev/null || true
    fi
}

# put <mode> <source> <target>: the new file takes the name in one rename,
# so a program that starts meanwhile never finds a half-written file, and
# a running one keeps the file it runs.
put() {
    install -Dm"$1" "$2" "$3.part"
    mv -f "$3.part" "$3"
}

# After a live install: a session daemon of this account that answers
# still runs the program from before. Offers to move it to the installed
# program (`sessiond --upgrade`: its sessions and their programs keep
# running; when it cannot, it says why and goes on serving), as
# UPGRADE_DAEMON says (see the top), and prints the result.
offer_upgrade() {
    [[ -z "$destdir" ]] || return 0
    local launcher="$prefix/bin/$binary"
    [[ -x "$launcher" ]] || return 0
    "$launcher" sessiond --status >/dev/null 2>&1 || return 0
    echo "A session daemon is running for this account; it goes on running the program it was started with until it is updated."
    local answer="${UPGRADE_DAEMON:-}"
    if [[ -z "$answer" ]]; then
        answer=0
        if [[ -t 0 && -t 1 ]]; then
            local reply=""
            read -r -p "Update it now? Your sessions keep running. [y/N] " reply || reply=""
            if [[ "$reply" == [yY]* ]]; then
                answer=1
            fi
        fi
    fi
    if [[ "$answer" != 1 ]]; then
        echo "To update it without ending a session, run: $launcher sessiond --upgrade"
        return 0
    fi
    local out
    if out="$("$launcher" sessiond --upgrade 2>&1)"; then
        [[ -z "$out" ]] || echo "$out"
        echo "The session daemon was updated; your sessions kept running."
    else
        [[ -z "$out" ]] || echo "$out" >&2
        echo "The session daemon was not updated and goes on serving your sessions." >&2
    fi
}

install_all() {
    if [[ "${NO_BUILD:-}" != 1 ]]; then
        build
    fi
    local target="${CARGO_TARGET_DIR:-$root/target}"
    local bin_dir="${BIN_DIR:-$target/release}"
    local f
    for f in "$binary" "$helper" "$gui" "$session" "$tool"; do
        if [[ ! -x "$bin_dir/$f" ]]; then
            echo "$bin_dir/$f is missing: build first (or unset NO_BUILD)" >&2
            exit 1
        fi
    done
    put 755 "$bin_dir/$binary" "$d/bin/$binary"
    put 755 "$bin_dir/$helper" "$d/bin/$helper"
    for f in "$gui" "$session" "$tool"; do
        put 755 "$bin_dir/$f" "$lib/$f"
    done
    # Bundled plugins: replaced as a whole, so a plugin dropped from the
    # repository does not linger.
    rm -rf "$lib/plugins"
    "$root/scripts/stage-bundled-plugins.sh" "$bin_dir" "$lib/plugins" >/dev/null

    # The desktop entry names the launcher by its installed path: a
    # desktop session's PATH often lacks ~/.local/bin.
    install -d "$(dirname "$desktop")"
    sed -e "s|^Exec=.*|Exec=$prefix/bin/$binary|" \
        -e "s|^TryExec=.*|TryExec=$prefix/bin/$binary|" \
        "$root/packaging/linux/$app_id.desktop" >"$desktop"
    chmod 644 "$desktop"
    install -Dm644 "$root/packaging/linux/$app_id.metainfo.xml" "$metainfo"
    install -Dm644 "$root/packaging/linux/icons/$app_id.svg" "$icon"
    install -Dm644 "$root/packaging/linux/icons/$app_id-symbolic.svg" "$symbolic"
    rm -f "$stale_icon"
    local s x
    for s in "${icon_sizes[@]}"; do
        for x in "${icon_scales[@]}"; do
            install -Dm644 "$root/packaging/linux/icons/hicolor/${s}x${s}/apps/$app_id.svg" \
                "$d/$(sized_icon "$s" "$x")"
        done
    done

    # The user unit, pointed at this prefix; installed, never enabled.
    install -d "$destdir$unit_dir"
    sed -e "s|^ExecStart=/usr/lib/$dir/|ExecStart=$prefix/lib/$dir/|" \
        "$unit_src" >"$destdir$unit_dir/$unit_name"
    chmod 644 "$destdir$unit_dir/$unit_name"

    if command -v tic >/dev/null; then
        install -d "$destdir$terminfo_dir"
        tic -x -o "$destdir$terminfo_dir" "$root/terminfo/$term.terminfo"
    else
        echo "tic not found: terminfo entry not installed ($term falls back to xterm-256color)" >&2
    fi
    refresh_caches
    echo "installed to $d (launcher $d/bin/$binary, helper commands $d/bin/$helper)"
    echo "the session unit is installed but not enabled: systemctl --user enable $unit_name"
    offer_upgrade
}

uninstall_all() {
    rm -f "$d/bin/$binary" "$d/bin/$helper" "$desktop" "$metainfo" "$icon" "$stale_icon" "$symbolic"
    local s x
    for s in "${icon_sizes[@]}"; do
        for x in "${icon_scales[@]}"; do
            rm -f "$d/$(sized_icon "$s" "$x")"
        done
    done
    # Only our own directory under lib: never a parent.
    if [[ -n "$dir" && -d "$lib" ]]; then
        rm -rf "$lib"
    fi
    local unit="$destdir$unit_dir/$unit_name"
    if [[ -f "$unit" ]]; then
        if [[ -z "$destdir" ]] && command -v systemctl >/dev/null &&
            systemctl --user is-enabled "$unit_name" >/dev/null 2>&1; then
            echo "note: $unit_name was enabled; run: systemctl --user disable $unit_name" >&2
        fi
        rm -f "$unit"
    fi
    # The compiled entry and its alias (the launcher's name), in the
    # letter and the hex directory layouts.
    local name
    for name in "$term" "$binary"; do
        rm -f "$destdir$terminfo_dir/${name:0:1}/$name" \
            "$destdir$terminfo_dir/$(printf '%x' "'${name:0:1}")/$name"
    done
    refresh_caches
    echo "removed from $d (settings, sessions and data under ~/.config, ~/.local/share and ~/.local/state are kept)"
}

case "$action" in
install) install_all ;;
uninstall) uninstall_all ;;
*)
    echo "usage: $0 install|uninstall" >&2
    exit 2
    ;;
esac
