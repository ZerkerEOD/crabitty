# The session daemon

One daemon runs per user per host. It owns the panes' programs and keeps them running while no
client is attached. Root may run one of its own, with fewer features (see "Running as root" in
[security.md](security.md)). Commands and windows call it "the session
daemon": that is this daemon, and "the session daemon on HOST" is the
daemon of that host.

## Starting it

You rarely start it yourself. These commands start the local daemon when it is not running:
`new` (with or without `-d`), `attach`, `resurrect`, `forget` (dormant sessions outlive the
daemon), `tmux adopt`, `notify secret`, `relay enroll`, `relay watch` and `sessiond --start`.
The other commands (`ls`, `send`, `capture`, `wait`, `watch`, `stream`, `kill`, `new-tab`,
`split`, `kill-server`, `rename`, `detach`, `resize-policy`, `events tail`, `notify test`,
`relay status`, `relay unwatch`, `sessiond --status`, `sessiond --stop`) do not start it, and
exit with code 4 when it is not running. `sessiond --verify-log` never starts it either: when
the daemon is not running it checks the access log's files itself. `features` never connects to
it.

To start it by hand, without opening anything:

```sh
crabitty sessiond --start          # says how it was started, or that it was already running
crabitty sessiond --start --json   # {"v":1,"started":"unit"} for a program
```

`started` is one of `already-running`, `unit`, `transient-unit`, `agent`, `transient-agent` and
`detached` (see below; `agent` and `transient-agent` only on macOS). The
exit code is 0, or 4 when the daemon did not come up, 5 when it is older than the command, and
1 for anything else, with a sentence on standard error (with `--json`, an error object on
standard output instead).

### How it is started

Whatever starts it (a window, `crabitty new`, a program that drives sessions), the daemon is
started in this order on Linux:

1. **The installed unit.** When the systemd user unit `crabitty-sessiond.service` is installed
   (in `~/.config/systemd/user`, `/etc/xdg/systemd/user`, `/etc/systemd/user`,
   `~/.local/share/systemd/user`, `/usr/local/share/systemd/user`, `/usr/share/systemd/user`,
   `/usr/local/lib/systemd/user` or `/usr/lib/systemd/user`), with `systemctl --user start`.
2. **A temporary unit.** When the unit is not installed but the systemd user manager runs, as a
   transient unit of the same name, the same command and the same settings:
   `systemd-run --user --unit=crabitty-sessiond --collect --quiet -p ExitType=cgroup
   --setenv=CRABITTY_SESSIOND_EXIT_TYPE=cgroup -- <path>/crabitty-session daemon --foreground`.
   It disappears when the daemon stops, even after a failure, so it never blocks the next
   start. It needs systemd 250 or newer; an older systemd refuses it and the next way is used.
3. **A separate process.** Otherwise (no systemd user manager, as in most containers or with
   another init system; a refused or failed start), `crabitty-session daemon --detach`.

The first two apply only to the default socket under `$XDG_RUNTIME_DIR`, without
`CRABITTY_SESSIOND_SOCKET`. Started either way, the daemon runs in a control group of its own:
stopping or restarting whatever started it (for example a program that is itself a systemd
daemon) does not stop the daemon or the shells in it. A separate process (way 3) stays in
the control group of whatever started it.

On macOS the daemon is started through launchd, in this order:

1. **The installed agent.** When the launchd agent `io.zerkersec.Crabitty.sessiond.plist` is in
   `~/Library/LaunchAgents` or `/Library/LaunchAgents` (`just install-user-macos` puts it in the
   first), with `launchctl bootstrap gui/<uid> <file>` and `launchctl kickstart
   gui/<uid>/io.zerkersec.Crabitty.sessiond` (`user/<uid>` in place of `gui/<uid>` when you are
   not logged in at the screen, for example over SSH). launchd reads the file at login but does
   not start the daemon then (`RunAtLoad` is false), as the Linux unit is installed but not
   enabled. It is used only when your folders are the defaults of your home: no `XDG_*` folder
   variable, no `CRABITTY_CONFIG`, no `CRABITTY_SESSIOND_SOCKET`.
2. **A launchd job of its own.** Otherwise, the same command as a launchd job made for the
   socket in use: its property list is written beside the socket, its label is
   `io.zerkersec.Crabitty.sessiond.<key>`, and it gets your folder variables and the
   `CRABITTY_*` variables, so the daemon uses the same folders as whatever started it. The job
   stays loaded, not running, after the daemon stops, until you log out; the next start
   replaces it.
3. **A separate process**, as on Linux, when launchd refused or the daemon did not answer, and
   always for a socket named by `CRABITTY_SESSIOND_SOCKET`.

Started through launchd, the daemon is launchd's process: it does not stop with whatever
started it and is in none of its process groups. To have it running from login on, see
[Starting at login](#starting-at-login).

A window of this computer gives the daemon its whole environment when it connects, and the
panes it asks for (a new session, a new tab or split from the window) get that environment, as
an ordinary window's shells do: the `PATH` additions, `EDITOR` and your desktop's own variables
of the window's login come along. The daemon keeps its own socket variable, the session and
pane variables and the toolkit variables named below, and never takes an ordinary window's
`CRABITTY_WINDOW`. A daemon that runs as root takes no window's environment.

A daemon started as a unit (ways 1 and 2) has the environment of your systemd user manager,
not that of the window or command that started it. Panes that no window asked for (`crabitty
new` from a terminal, a program that drives sessions, panes brought back after a restart)
inherit that environment.
Most desktops give the user manager `DISPLAY`, `WAYLAND_DISPLAY` and the session bus address at
login. Where yours does not, programs in panes cannot open windows or reach the session bus;
have your desktop's start-up run `systemctl --user import-environment DISPLAY WAYLAND_DISPLAY
XAUTHORITY` (or `dbus-update-activation-environment --systemd --all`).

At start the daemon removes `GSK_*`, `GDK_DISABLE` and `GDK_DEBUG` from its environment: the
window sets them for its own drawing, and programs in panes should not inherit them. To give
them to your panes anyway, set them in `[shell] env`.

### When you log out

The user manager stops the daemon when your last login ends, unless lingering is on
(`loginctl enable-linger`). Its sessions become dormant sessions (see below) and come back with
fresh shells. A separate process (way 3) stops at logout only when your system ends user
processes then (logind `KillUserProcesses=yes`); `crabitty sessiond --status` warns about it.

To have the daemon running from login on, see [Starting at login](#starting-at-login). A
temporary unit cannot be enabled.

### Starting at login

One command, the same on Linux, macOS and Windows, makes the system start the daemon when you
log in:

```sh
crabitty sessiond --at-login on       # start it at every login from now on
crabitty sessiond --at-login off      # stop doing that
crabitty sessiond --at-login status   # what the system does now
```

The setting `[sessiond] start_at_login` ("Start at login" in the settings window) holds the same
choice: `on` and `off` record it there, and saving the setting in the settings window runs the
command in the background. Editing the configuration file by hand does not run it; `status` says
when the system and the setting differ, and which command sets the system up again.

- **Linux:** the systemd user unit is enabled in your user manager. When no unit is installed,
  the command first writes one into `~/.config/systemd/user/`. Without a systemd user manager it
  is refused; start the daemon from your desktop's start-up programs with `crabitty sessiond
  --start` instead.
- **macOS:** an agent file in `~/Library/LaunchAgents` with `RunAtLoad` set, which launchd reads
  at your next login; the daemon is not started now. An agent file installed for every account in
  `/Library/LaunchAgents` is the administrator's: there the command refuses and says so. If the
  agent is switched off in System Settings, General, Login Items, `status` says so and `on`
  switches it on again.
- **Windows:** a value under your account's `Run` key that runs `crabitty.exe sessiond --start`
  when you sign in. It is refused when that command line would be longer than the 260 characters
  Windows runs. If the entry is switched off in Task Manager or in Settings, Apps, Startup,
  `status` says so and `on` switches it on again.

Root, and on Windows the SYSTEM account, do not log in to a desktop: the command is refused for
them with one sentence, and root's daemon is never started at login. The command exits with 0 when
done, 7 when it was refused before anything changed, and 1 for other failures. On the project's
build machines the command has written, reported and removed its entry on all three systems; the
daemon starting at a real login has not been tried, because those machines have no login.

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

1. Copy it to `~/.local/share/systemd/user/crabitty-sessiond.service` (or
   `~/.config/systemd/user/`). The install script does this for you (see
   [Installing](install.md)).
2. `ExecStart` names where a default install (prefix `/usr`) puts `crabitty-session`:
   `/usr/lib/crabitty/`, where the launcher looks for it. If yours is elsewhere, change
   `ExecStart` to that path. The launcher looks next to `crabitty`, else in
   `<prefix>/lib/crabitty/` (for example `~/.local/bin/crabitty-session` for a user install
   beside the launcher). A package that installs the session executable elsewhere edits
   `ExecStart` the same way.
3. Run `systemctl --user daemon-reload`.

From then on the client starts the unit when it needs the daemon. `crabitty sessiond --at-login
on` also starts it at login. Turn lingering on with
`loginctl enable-linger` to keep the daemon and its sessions running after your last login
ends; without it they end then (the sessions become dormant). Lingering also keeps sharing with
another account working while you are logged out ([Sharing](sharing.md)).

Keep `ExitType=cgroup` and the `CRABITTY_SESSIOND_EXIT_TYPE=cgroup` line: without them a live
upgrade is refused (see [Upgrades](#upgrades)). Stopping the unit ends the sessions; the daemon
saves their layouts as dormant sessions first.

### Running it by hand

Run it in the foreground with `crabitty-session daemon --foreground`. It stops cleanly on
`SIGTERM`, `SIGHUP` or `SIGINT` (sessions become dormant, see below). Started by hand with
`crabitty-session daemon --detach`, it writes to the terminal until it has its socket (so an
error such as another daemon already running is shown) and nothing after that.

```sh
crabitty sessiond --start      # start it if it is not running, and say how
crabitty sessiond --status     # running at <socket>: N sessions (D dormant), C clients
crabitty sessiond --stop       # same as kill-server on this host (asks; -y skips the question);
                               # returns when the daemon's process has ended
crabitty sessiond --verify-log # check the access log, with or without the daemon (see Security notes)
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
| Secrets without a keyring | `<state>/secrets/` (files are 0600; see Notifications; never on macOS) |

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
it looks at). A session, a tab or a pane brought into another session is recorded as `moved`,
with what moved and the session it came from.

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
output_ring = "4MiB"          # per-pane buffer for slow clients; for new panes
persist_scrollback = false
resurrect = "shells"          # shells | ask | never; after a restart of the daemon
dormant_days = 7
default_persistent = true     # new windows are sessions; false keeps them ordinary
host_label = ""               # shown to clients and in notifications; after a restart
host_tags = []                # after a restart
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

Commands that the status bars of this computer's sessions may run here are defined under
`[sessiond.status_command.NAME]`; only a name defined there ever runs (see [The status
bar](status-bar.md#commands)). The daemon measures the figures a status bar shows (processor,
memory, disks, battery) only while a client asks for them.

The daemon reads the same config file as the windows and follows it while it runs: when the file
is saved, it takes the change itself. Most settings take effect at once, the `[shell]`,
scrollback and profile settings for the panes it starts from then on, and `[sessiond.limits]`,
`resurrect`, `host_label`, `host_tags` and `tmux.path` only when it starts again. A live upgrade
(below) starts it again without ending a session. [Settings and the config
file](settings.md#what-the-session-daemon-takes-and-when) lists every setting with when it takes
effect. When the saved file has a mistake, the daemon keeps the settings it had and tells the
session windows of this computer so ("The session daemon could not read your config file; it
keeps the settings it had."). While it runs, it also forgets the dormant sessions older than
`dormant_days` once a day and each time it takes a saved change.

`image_budget` is the memory all decoded inline images of the daemon may use together, from
`"16MiB"` to `"4GiB"` (default `"1GiB"`). No single pane may hold more, so a pane frees images
before it reaches the budget; an image that does not fit is shown as failed.

The daemon's plugins follow the `[plugins]` and `[plugin."<id>"]` settings while it runs: when
the file is saved, a plugin switched off stops, a plugin switched on again starts the next time it
is needed, and changed settings reach the plugins at once. `plugins.enabled = false` stops all of
the daemon's plugins; switched back on, they start the next time one is needed. A file that does
not load changes nothing.

## Upgrades

After installing a new version, the running daemon keeps serving with the program it was started
with. A client whose protocol it does not speak is refused with exit code 5.

Three things offer to move it to the installed program for you, each by a live upgrade:

- On Linux and macOS, the install scripts (`just install-user`, `just install-user-macos`), when
  a daemon of your account is running ([Installing](install.md#updating)).
- On Windows, the installer ([Windows](windows.md)).
- A session window of this computer, when its daemon is from an older build: "The session daemon
  is from an older build. Update it now? Your sessions keep running.", with "Update now" and
  "Not now" ([Settings and the config file](settings.md#an-older-session-daemon)).

### Live upgrade

```sh
crabitty sessiond --upgrade
```

On Linux, macOS and Windows, `crabitty sessiond --upgrade` hands the running daemon's sessions and
running programs to the newly installed version; if anything fails on the way, the running daemon
keeps serving. On Linux and macOS the running daemon starts the executable now installed at its
own path (the path it was started from; the command takes no path). On Windows the command, run
from the newly installed version, starts that version's daemon, and the running daemon hands over
only to the process the command named. On success it prints
`the session daemon was handed over to process <pid>`. On macOS and Windows this has run on the
project's build machines (on macOS also for a daemon that launchd started, on Windows also as
part of the installer's update), not yet on a person's own computer.

- **Carried over:** sessions, tabs and splits, and every pane with its running program, its
  screen and scrollback, and input not yet written to it.
- **Not carried over:** attached clients see the connection drop, then reconnect and fetch their
  panes afresh. The output kept for slow clients (`output_ring`) starts empty.
- **Restarted:** adopted tmux sessions are adopted again by name (tmux keeps them), plugins start
  afresh, and the relay agent restarts without sending a goodbye.

What differs by system:

- On Linux, a program that was already running before the upgrade and ends afterwards is shown
  with its exit code only on Linux 6.15 or newer; on an older kernel it is shown as ended without
  one, because the system tells a program's exit code only to its parent there. macOS reports it.
- On macOS, after a live upgrade launchd no longer lists the daemon as its job; the daemon keeps
  running. An application installed in Applications by another administrator account can be
  upgraded live, because the daemon trusts the same accounts it trusted when it started.
- On Windows, each pane's helper process stays at the version that started the pane until the
  pane ends ([Windows](windows.md)). If the new daemon stops in the moment between taking its
  first pane and taking the daemon's pipe, the panes it had already taken are lost, and so is a
  pane whose helper refuses the new daemon after another pane was taken.

If anything fails before the new daemon takes over, the command exits 1 with the reason and the
old daemon keeps serving. It is refused when:

- the daemon runs as a systemd service without `ExitType=cgroup` and
  `Environment=CRABITTY_SESSIOND_EXIT_TYPE=cgroup` (the message names both; restart the daemon
  instead, or use the shipped unit);
- on Linux and macOS, the new executable is not trusted. It must be a regular executable file owned by you or root
  and not writable by other users, and every directory from `/` down to it must be a real
  directory owned by you or root and not writable by other users (a sticky directory such as
  `/tmp` is accepted when the entry in it is yours or root's). Install it where only you or root
  can write. The message names the path, for example
  `/opt/x: writable by other users; the executable could be replaced`. On macOS the owner of
  the executable and the folders the administrators' group could write when the daemon started
  are trusted as well, and nothing else;
- on Windows, the command does not run as the same account at the same integrity level as the
  daemon (an ordinary prompt cannot upgrade an elevated window's daemon, nor the other way round);
- another upgrade is running, a window is becoming a session, or the daemon is stopping.

With no daemon running it exits 1 with `no running daemon accepts upgrades (…)`.

### Without a live upgrade

Detach everything and run `crabitty kill-server` (sessions end), or stop the daemon with
`SIGTERM` (sessions become dormant and come back with fresh shells). `crabitty kill --all` ends
every session and leaves the daemon running.

## Windows

On Windows the daemon serves a named pipe of your account instead of a socket, and each pane is
kept by a small helper program, so that panes can move to the daemon and survive a live upgrade.
A window run as administrator has a daemon of its own, separate from your ordinary one. Its
settings and data are in your profile's application data folders. [Windows](windows.md) describes
it, and what has and has not been run there.
