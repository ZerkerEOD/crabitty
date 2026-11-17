# Remote sessions: user guide

Hermitty can keep your shells running in a per-user **session daemon**. You can detach and
reattach later, from the GUI or from a plain terminal, on this machine or on a server you
reach over SSH. Several clients can show one session at the same time.

| Page | What it covers |
|---|---|
| [Sessions from a terminal](sessions-terminal.md) | `new`, `attach`, `ls`, `kill`, detaching, the prefix keys, copy mode, mouse |
| [Sessions in the GUI](sessions-gui.md) | Session windows, opening them (palette, links), persistent profiles, banners |
| [The session daemon](daemon.md) | How it starts, the systemd user unit, where its files live, limits, live upgrade |
| [Notifications](notifications.md) | Rules, channels, secrets, private endpoints |
| [The relay](relay.md) | Being alerted when a host goes silent: enrol, watch, what an alert means |
| [tmux](tmux.md) | Adopting tmux sessions, and what is refused |
| [The agents plugin](agents.md) | Claude Code and Codex in session panes: what it reads, hooks, permissions |
| [Security notes](security.md) | Read-only attachments, shared hosts, the access log |

Everything here is a Phase 5 feature. Where something is not built yet, or has never been
checked against the real thing, the page says so.

Command names below use the launcher `hermitty`. The launcher hands each session command to the
`hermitty-session` executable: `attach`, `new` (without `-d`) and `tmux attach` run as
`hermitty-session client …`, `sessiond --stdio` as `hermitty-session stdio`, the other commands
as `hermitty-session ctl …`. Commands with `--window` open a GUI window instead.
