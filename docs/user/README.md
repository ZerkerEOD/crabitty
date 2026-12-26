# Remote sessions: user guide

Crabitty can keep your shells running in a per-user **session daemon**. You can detach and
reattach later, from the GUI or from a plain terminal, on this machine or on a server you
reach over SSH. Several clients can show one session at the same time.

Installing from source on Linux: [Installing](install.md). The window app on macOS: [macOS](macos.md).
Installing and using Crabitty on Windows: [Windows](windows.md).

Crabitty has two commands you type: `crabitty` for windows, sessions and the daemon, and `crab`
for everything else (plugins, the audit log's checks, themes, the terminal description). [The
helper commands: `crab`](crab.md) describes the second.

| Page | What it covers |
|---|---|
| [Sessions from a terminal](sessions-terminal.md) | `new`, `attach`, `ls`, `kill` (also `kill --all`), detaching, moving tabs and panes between sessions (`join`, `move-tab`, `move-pane`, `detach-pane`), the prefix keys, bringing here, the History screen, copy mode, mouse; reading and typing into panes from a script (`capture`, `send`, `run`, `wait`, `watch`, `commands`, `token`) |
| [Driving sessions from a program](driving-sessions.md) | For a program that starts, reads, types into and closes sessions: the commands with `--json`, every answer's keys, exit statuses, limits, and a table from the tmux commands such a program uses |
| [AI tools over MCP](mcp.md) | `crabitty mcp`: letting an AI tool read panes, search the audit log's history and ask to type into panes |
| [Sharing with another account](sharing.md) | Letting a co-worker's account on the same machine watch or type in your sessions, what they type, who is attached, taking access away |
| [Sessions in the GUI](sessions-gui.md) | Session windows, opening them (new-tab menu, palette, links), the overview and bringing a session, tab or pane here, closing a window (Detach, Close, Close all, `sessions.on_close`), detaching a pane or a tab, ending every session, right-clicks in programs that use the mouse, parking panes in the tray, persistent profiles, banners |
| [The session daemon](daemon.md) | How it starts, starting it at login, the systemd user unit, where its files live, limits, live upgrade |
| [Notifications](notifications.md) | Rules, channels, secrets, private endpoints, confirmations in the window |
| [Themes](themes.md) | The bundled themes, choosing one, following the system, background opacity, text that is hard to read, your own themes |
| [The relay](relay.md) | Being alerted when a host goes silent: enrol, watch, what an alert means |
| [tmux](tmux.md) | Adopting tmux sessions, and what is refused |
| [The agents plugin](agents.md) | Claude Code and Codex: the running and recent agents, going to one, resuming one, what it reads, hooks, permissions |
| [Repositories](repositories.md) | The folders you add with every repository under them on one screen: branch, changes, last use, agent runs; opening a shell, your editor or an agent there; the branch in the tab bar; `crabitty repos` |
| [The status bar](status-bar.md) | The bar of items in the window and the in-terminal client's status line: every item, formats, the computer's figures, commands of your own |
| [Settings and the config file](settings.md) | What a row of the settings window tells you, when a change takes effect, what the session daemon and the terminal client take and when, the notice of an older session daemon, what is in your config file, profiles, which build you run |
| [Keys](keys.md) | The help window and its key sheet, the tab bar's tooltips, changing keys in Settings or in the file, for the window and the in-terminal client |
| [Security notes](security.md) | Read-only attachments, shared hosts, the access log |

Phase 6 adds devices and network services:

| Page | What it covers |
|---|---|
| [Pairing](pairing.md) | Letting another device in: the TLS listener, the broker, invitations, QR, short codes, roles |
| [Devices](devices.md) | Listing, renaming, changing roles, revoking; rotating the daemon key and the broker route |
| [Self-hosting the services](self-hosting.md) | Running the relay, sync server and broker yourself, with no key |
| [Sync](sync.md) | Encrypted settings sync: what is synced, adding devices, conflicts, a lost device |
| [Push](push.md) | Notifications to devices through the relay |

Nothing hosted is deployed: no public relay, sync server or broker exists yet, and every Phase 6
page describes instances you run yourself.

Phase 7 adds the phone:

| Page | What it covers |
|---|---|
| [The phone app](mobile.md) | Pairing a phone, sessions and typing on it, notifications, agents, what it stores, its status |

[Restoring windows](restore.md) describes how the windows of the last run come back at the next
start: what comes back, the question at the start, the settings and the two command-line flags.

[The Plugins page](plugins.md) describes the settings window's page of installed plugins: one
card per plugin, what the line beside its switch means, and where its settings, permissions, log
and identifier are.

[The audit log's history](audit-log.md) describes the History tab: finding a command across every
pane, a pane's commands in order with their output, a command's details, the words of the search
line, and reading the log of your session daemon and of another computer over ssh; what is
recorded for a connection over ssh.

[Searching what ran](history.md) describes the history search: which computers a search reads,
the two switches and the choice of marked computers, every word of the search line, searching one
client's computers, the command `crabitty history`, and the same search for AI tools and in the
terminal client.

[The SSH Manager](ssh-manager.md) describes marking hosts and groups for the history search, and
command marks: what they are, what the host sees, which shells get them and when they are not
sent.

[Layout files](layouts.md) describes the format of a file that lists windows, tabs, panes and
the programs in them, and the `layout` commands: `layout apply` opens the windows of a file,
`layout save` writes the open windows as one, and the others list your layouts, check what a
file would do and record that you trust it.

The pages above the Phase 6 table describe Phase 5 features. Where something is not built yet,
or has never been checked against the real thing, the page says so.

Command names below use the launcher `crabitty`. The launcher hands each session command to the
`crabitty-session` executable: `attach`, `new` (without `-d`) and `tmux attach` run as
`crabitty-session client …`, `sessiond --stdio` as `crabitty-session stdio`, the other commands
as `crabitty-session ctl …`. Commands with `--window` open a GUI window instead.
