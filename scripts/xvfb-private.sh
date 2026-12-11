#!/usr/bin/env bash
# Runs a command on a private Xvfb server, for the headless GUI tests.
#
#   scripts/xvfb-private.sh [-s "SERVER ARGS"] COMMAND [ARGS...]
#
# Replaces `xvfb-run -a` in the tests. `xvfb-run -a` picks a display number
# by looking for free `/tmp/.X<n>-lock` files, starts Xvfb in the background,
# sleeps and never checks that its server started. When two runs start at
# the same time both pick the same number: the second Xvfb exits ("server
# already active"), its command runs on the first run's server and dies with
# it, and `kill $XVFBPID` then fails ("kill: No such process"), which makes
# `xvfb-run` exit 1 even when the command passed.
#
# Here the server picks its own display with `-displayfd` (it takes the
# lock file atomically and writes the number once it accepts connections),
# so the command starts only on a running server of its own: no race and no
# fixed start-up sleep. The server listens on its Unix socket only and
# requires a fresh MIT-MAGIC-COOKIE-1 (an authority file in a private 0700
# directory). Exit status: the command's; 125 when the server did not start
# (its log is printed on standard error).
set -u
server_args="-screen 0 1280x800x24"
if [[ "${1:-}" == "-s" ]]; then
    server_args="$2"
    shift 2
fi
if [[ $# -eq 0 ]]; then
    echo "usage: $0 [-s \"SERVER ARGS\"] COMMAND [ARGS...]" >&2
    exit 2
fi

dir="$(mktemp -d "${TMPDIR:-/tmp}/xvfb-private.XXXXXX")" || exit 125
chmod 700 "$dir"
server_pid=""
cleanup() {
    if [[ -n "$server_pid" ]]; then
        kill "$server_pid" 2>/dev/null
        wait "$server_pid" 2>/dev/null
    fi
    rm -rf "$dir"
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

cookie="$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')"
: >"$dir/server.auth"
: >"$dir/client.auth"
# The server loads every cookie in its authority file whatever display the
# entry names; the client's file is written once the number is known.
xauth -q -f "$dir/server.auth" add :0 MIT-MAGIC-COOKIE-1 "$cookie" 2>"$dir/xauth.log" || {
    cat "$dir/xauth.log" >&2
    exit 125
}
mkfifo "$dir/displayfd"
# -r: no key repeat. A test types with press and release a moment apart;
# on a loaded machine the release can come later than the repeat delay, and
# the server would then type the letter a second time.
# shellcheck disable=SC2086 # the server arguments are words on purpose
Xvfb -displayfd 3 -nolisten tcp -r -auth "$dir/server.auth" $server_args \
    3>"$dir/displayfd" 2>"$dir/server.log" </dev/null &
server_pid=$!
# The read ends at the server's newline (ready), or at end of file when the
# server exits without writing one.
number=""
read -r -t 60 number <"$dir/displayfd"
if ! [[ "$number" =~ ^[0-9]+$ ]] || ! kill -0 "$server_pid" 2>/dev/null; then
    echo "xvfb-private: Xvfb did not start:" >&2
    cat "$dir/server.log" >&2
    exit 125
fi
xauth -q -f "$dir/client.auth" add ":$number" MIT-MAGIC-COOKIE-1 "$cookie" || exit 125

DISPLAY=":$number" XAUTHORITY="$dir/client.auth" "$@"
status=$?
exit "$status"
