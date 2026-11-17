# The session daemon

One daemon runs per user per host. It owns the panes' programs and keeps them running while no
client is attached. It refuses to run as root.

## Starting it

You rarely start it yourself: `new`, `attach`, `new -d`, `resurrect`, `tmux adopt`,
`notify secret` and `relay enroll`/`watch` start it when needed. Commands that only look
(`ls`, `kill`, `rename`, `detach`, `events tail`, `sessiond --status`) do not, and exit with code
4 when it is not running.

On demand, the client starts `hermitty-session daemon --detach`, or, when a systemd user unit
named `hermitty-sessiond.service` is installed (in `~/.config/systemd/user` or a system unit
directory) and the systemd user manager is reachable, `systemctl --user start` of that unit.
**No unit file is shipped yet.** A minimal one you can write yourself:

```ini
[Unit]
Description=Hermitty session daemon

[Service]
ExecStart=/usr/bin/hermitty-session daemon --foreground
Restart=on-failure

[Install]
WantedBy=default.target
```

Run it in the foreground yourself with `hermitty-session daemon --foreground`. It stops cleanly
on `SIGTERM`, `SIGHUP` or `SIGINT` (sessions become dormant, see below). If your system ends user
processes at logout (logind `KillUserProcesses=yes`) and lingering is off, the daemon ends with
your last login; `hermitty sessiond --status` warns about it.

```sh
hermitty sessiond --status     # running at <socket>: N sessions (D dormant), C clients
hermitty sessiond --stop       # same as kill-server on this host
hermitty sessiond --verify-log # check the access log (see Security notes)
```

## Where its files live

| What | Where |
|---|---|
| Socket | `$XDG_RUNTIME_DIR/hermitty/sessiond.sock`; without a runtime directory `<state>/run-<hash>/sessiond.sock`; override with `HERMITTY_SESSIOND_SOCKET` |
| State (`<state>`) | `$XDG_STATE_HOME/hermitty`, else `~/.local/state/hermitty` |
| Session layouts | `<state>/sessiond/sessions/<id>.layout` |
| Saved scrollback (opt-in) | `<state>/sessiond/scrollback/` |
| Access log | `<state>/sessiond/access.log` (and monthly older files) |
| Event log and notification outbox | `<state>/sessiond/events.log`, `<state>/sessiond/outbox/` |
| Relay state | `<state>/sessiond/relay.json` |
| Secrets without a keyring | `<state>/secrets/` (files are 0600; see Notifications) |

Every directory is private (0700) and checked at start; the daemon refuses directories or files
that are links, foreign or open to others.

## After a restart: dormant sessions

When the daemon stops (cleanly or not), its sessions' layouts stay on disk as **dormant**
sessions for `dormant_days`. `hermitty ls --all` shows them; attaching one, or
`hermitty resurrect -t NAME`, brings it back with fresh shells in the same tabs, splits and
working directories. Commands are never run again. With `persist_scrollback = true` the old
scrollback comes back too, as plain text with colours (stored unencrypted on disk; off by
default).

## Configuration and limits

```toml
[sessiond]
size_policy = "smallest"      # smallest | active | largest
exit_when_idle = "60s"        # stop when no session and no client for this long; "0s" never
output_ring = "4MiB"          # per-pane buffer for slow clients
persist_scrollback = false
resurrect = "shells"          # shells | ask | never
dormant_days = 7
default_persistent = false
host_label = ""               # shown to clients and in notifications
host_tags = []
plugins = true

[sessiond.limits]             # take effect after a restart
sessions = 64
panes_per_session = 256
panes = 1024
tabs_per_session = 128
clients_per_session = 16
clients = 64
pending_connections = 16
image_budget = "1GiB"
event_rate = 100
```

## Upgrades

Live upgrade (a new daemon taking over running sessions) is not built yet:
`hermitty sessiond --upgrade` says so. After installing a new version, the running daemon keeps
serving clients of its own version; a client of another version gets exit code 5. To switch,
detach everything and run `hermitty kill-server` (sessions end), or stop the daemon with
`SIGTERM` (sessions become dormant and come back with fresh shells).

## Windows

The Windows daemon is a preview: it serves a named pipe, runs ConPTY panes, and has not run
outside type-checking yet. It does not refuse to run elevated.
