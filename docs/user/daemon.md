# The session daemon

One daemon runs per user per host. It owns the panes' programs and keeps them running while no
client is attached. Root may run one of its own, with fewer features (see "Running as root" in
[security.md](security.md)). Commands and windows call it "the background
session service": that is this daemon, and "the background session service on HOST" is the
daemon of that host.

## Starting it

You rarely start it yourself. These commands start the local daemon when it is not running:
`new` (with or without `-d`), `attach`, `resurrect`, `tmux adopt`, `notify secret`,
`relay enroll`, `relay watch` and `sessiond --verify-log`. The other commands (`ls`, `kill`,
`kill-server`, `rename`, `detach`, `resize-policy`, `events tail`, `notify test`,
`relay status`, `relay unwatch`, `sessiond --status`, `sessiond --stop`) do not start it, and exit
with code 4 when it is not running.

On demand, the client starts `crabitty-session daemon --detach`. On Linux it starts the systemd
user unit `crabitty-sessiond.service` instead (`systemctl --user start`) when all of these hold:
the unit file is installed (in `~/.config/systemd/user`, `/etc/systemd/user`,
`~/.local/share/systemd/user`, `/usr/local/lib/systemd/user` or `/usr/lib/systemd/user`), the
systemd user manager runs, the socket is the default one under `$XDG_RUNTIME_DIR`, and
`CRABITTY_SESSIOND_SOCKET` is not set.

### The systemd user unit

The unit ships as `packaging/systemd/crabitty-sessiond.service` (a package puts it in
`/usr/lib/systemd/user/`). It needs systemd 250 or newer (for `ExitType=`). Its content:

```ini
[Unit]
Description=Crabitty session daemon
Documentation=man:systemd.service(5)

[Service]
Type=exec
ExecStart=/usr/lib/crabitty/crabitty-session daemon --foreground
ExitType=cgroup
Environment=CRABITTY_SESSIOND_EXIT_TYPE=cgroup
Restart=no

[Install]
WantedBy=default.target
```

To install it yourself:

1. Copy it to `~/.config/systemd/user/crabitty-sessiond.service`.
2. `ExecStart` names where a default install (prefix `/usr`) puts `crabitty-session`:
   `/usr/lib/crabitty/`, where the launcher looks for it. If yours is elsewhere, change
   `ExecStart` to that path. The launcher looks next to `crabitty`, else in
   `<prefix>/lib/crabitty/` (for example `~/.local/bin/crabitty-session` for a user install
   beside the launcher). A package that installs the session executable elsewhere edits
   `ExecStart` the same way.
3. Run `systemctl --user daemon-reload`.

From then on the client starts the unit when it needs the daemon. `systemctl --user enable
--now crabitty-sessiond.service` also starts it at login. If your system ends user processes at
logout (logind `KillUserProcesses=yes`), turn lingering on with `loginctl enable-linger`, or the
daemon and its sessions end with your last login; `crabitty sessiond --status` warns about it.
Lingering also keeps sharing with another account working while you are logged out
([Sharing](sharing.md)).

Keep `ExitType=cgroup` and the `CRABITTY_SESSIOND_EXIT_TYPE=cgroup` line: without them a live
upgrade is refused (see [Upgrades](#upgrades)). Stopping the unit ends the sessions; the daemon
saves their layouts as dormant sessions first.

### Running it by hand

Run it in the foreground with `crabitty-session daemon --foreground`. It stops cleanly on
`SIGTERM`, `SIGHUP` or `SIGINT` (sessions become dormant, see below).

```sh
crabitty sessiond --status     # running at <socket>: N sessions (D dormant), C clients
crabitty sessiond --stop       # same as kill-server on this host (asks; -y skips the question)
crabitty sessiond --verify-log # check the access log (see Security notes)
crabitty sessiond --upgrade    # hand the sessions to a newly installed daemon (see Upgrades)
```

## Where its files live

| What | Where |
|---|---|
| Socket | `$XDG_RUNTIME_DIR/crabitty/sessiond.sock`; without a runtime directory `<state>/run-<hash>/sessiond.sock`; override with `CRABITTY_SESSIOND_SOCKET` |
| State (`<state>`) | `$XDG_STATE_HOME/crabitty`, else `~/.local/state/crabitty` |
| Session layouts | `<state>/sessiond/sessions/<id>.layout` |
| Saved scrollback (opt-in) | `<state>/sessiond/scrollback/` |
| Access log | `<state>/sessiond/access.log` (and monthly older files) |
| Shared socket (only while you share with another account) | `/tmp/crabitty-share-<uid>/s` ([Sharing](sharing.md)) |
| Event log and notification outbox | `<state>/sessiond/events.log`, `<state>/sessiond/outbox/` |
| Relay state | `<state>/sessiond/relay.json` |
| Secrets without a keyring | `<state>/secrets/` (files are 0600; see Notifications) |

Every directory is private (0700) and checked at start; the daemon refuses directories or files
that are links, foreign or open to others. The shared socket is the one exception: its folder
under `/tmp` is reachable by other accounts on purpose, and the daemon makes it only while
`[sharing]` lists an account it can find, checks that the folder is its own before using it, and
removes it when the list becomes empty or the daemon stops. Another account's connections are
let in or closed by the account the system reports for them; see [Sharing](sharing.md).

The access log ([Security notes](security.md#the-access-log)) writes these values for sharing:
`share_allow` (the list gained an account, a role or sessions; at start, the whole list, marked
`at start:`), `share_deny` (it lost one; the old user id, what changed and how many connections
closed), `share_socket` (the shared socket was opened, removed, or could not be made, and why),
`share_refused` (connections from accounts that are not listed, at most one record a minute),
`attach`, `detach` and `refused` with the transport `shared` for another account's
connections, and `peek` when another account's overview shows the screen of one of your panes
(the session, and the account and pane in the detail; at most one record a minute for each pane
it looks at).

## After a restart: dormant sessions

When the daemon stops (cleanly or not), its sessions' layouts stay on disk as **dormant**
sessions for `dormant_days`. `crabitty ls --all` shows them; attaching one, or
`crabitty resurrect -t NAME`, brings it back with fresh shells in the same tabs, splits and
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

`image_budget` is the memory all decoded inline images of the daemon may use together, from
`"16MiB"` to `"4GiB"` (default `"1GiB"`). No single pane may hold more, so a pane frees images
before it reaches the budget; an image that does not fit is shown as failed.

The daemon's plugins follow the `[plugins]` and `[plugin."<id>"]` settings while it runs: when
the file is saved, a plugin switched off stops, a plugin switched on again starts the next time it
is needed, and changed settings reach the plugins at once. `plugins.enabled = false` stops all of
the daemon's plugins; switched back on, they start the next time one is needed. A file that does
not load changes nothing.

## Upgrades

After installing a new version, the running daemon keeps serving. A client whose protocol it
does not speak is refused with exit code 5.

### Live upgrade (Linux)

```sh
crabitty sessiond --upgrade
```

The running daemon starts the executable now installed at its own path (the path it was started
from; the command takes no path) and hands every session over to it. On success it prints
`the session daemon was handed over to process <pid>`.

- **Carried over:** sessions, tabs and splits, and every pane with its running program, its
  screen and scrollback, and input not yet written to it.
- **Not carried over:** attached clients see the connection drop, then reconnect and fetch their
  panes afresh. The output kept for slow clients (`output_ring`) starts empty.
- **Restarted:** adopted tmux sessions are adopted again by name (tmux keeps them), plugins start
  afresh, and the relay agent restarts without sending a goodbye.

If anything fails before the new daemon takes over, the command exits 1 with the reason and the
old daemon keeps serving. It is refused when:

- the platform is not Linux: `live upgrade is supported on Linux only`;
- the daemon runs as a systemd service without `ExitType=cgroup` and
  `Environment=CRABITTY_SESSIOND_EXIT_TYPE=cgroup` (the message names both; restart the service
  instead, or use the shipped unit);
- the new executable is not trusted. It must be a regular executable file owned by you or root
  and not writable by other users, and every directory from `/` down to it must be a real
  directory owned by you or root and not writable by other users (a sticky directory such as
  `/tmp` is accepted when the entry in it is yours or root's). Install it where only you or root
  can write. The message names the path, for example
  `/opt/x: writable by other users; the executable could be replaced`;
- another upgrade is running, or the daemon is stopping.

With no daemon running it exits 1 with `no running daemon accepts upgrades (…)`.

### Without a live upgrade

Detach everything and run `crabitty kill-server` (sessions end), or stop the daemon with
`SIGTERM` (sessions become dormant and come back with fresh shells).

## Windows

The Windows daemon is a preview: it serves a named pipe, runs ConPTY panes, and has not run
outside type-checking yet. It does not refuse to run elevated.
