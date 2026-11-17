# Sessions in the GUI

A session can be shown in a GUI window instead of a terminal. A **session window** shows one
session: its tabs, splits and tray belong to the daemon, so every change you make (split, close,
zoom, rename, park) is made in the session and every other client sees it. Local tabs and
session tabs never mix in one window.

## Opening a session window

- From any terminal: `hermitty attach -t work --window`, or `hermitty new -s work --window`.
  Add `-H HOST` for a session on another machine.
- From the command palette: bind keys to `open_palette:sessions` (attach a session),
  `open_palette:session_hosts` (list the sessions of an SSH host) and
  `open_palette:session_new`. These modes have no entry in the palette's own list yet.
- From the SSH manager plugin: "SSH: Attach Sessions on…" on a host opens a tab that runs
  `hermitty attach -H <alias> --window`.

Session-window actions: "Detach This Window from Its Session" (`session_detach`), "Kill This
Session…" (`session_kill`, asks first) and "Follow or Unfollow the Session's View"
(`session_follow`: with an independent view you look around without moving the others).

## What the window tells you

A chip shows `<session> @ <host>` and the connection state (connected, reconnecting, connecting,
ssh prompt, detached, ended, disconnected, plus `read-only` or `independent`). Banners explain
changes:

| Banner | Meaning |
|---|---|
| Connecting to the session… | first connection |
| Waiting for an answer to the SSH prompt | `ssh` asked for a password or a host key |
| Connection lost; reconnecting in N s | the transport dropped; the session lives on. If it says input may be lost, keys typed just before the drop are not resent |
| Disconnected: … | the window gave up; the reason follows |
| The session ended (exit code N). Close the window. | the last pane exited |
| Detached by another client. The session lives on. | someone ran `attach -d` or `detach -s` |

When detached sessions exist on this machine, new windows can show "Reattach N detached
session(s)…" (turn it off with `session.reattach_banner = false`).

When the window is smaller than the session, the session is clipped at the top left; when it is
larger, the rest is filled (letterbox). The session size follows `[sessiond] size_policy`
(`smallest` by default: the smallest attached client decides).

## Persistent profiles

Mark a profile `persistent` and every new window of it becomes a session window on the local
daemon, so closing the window only detaches it:

```toml
[profile.work]
program = "/bin/zsh"
persistent = true
```

`[sessiond] default_persistent = true` makes it the default for every profile. The session is
named after the profile (with a number added when the name is taken).

## Read-only attachments

`attach -r --window`, or `read_only = true` for a host in `[session.host."<alias>"]`, attaches
read-only: you see everything, but typing, pasting, resizing panes, layout changes and plugin
writes are refused.

Clipboard writes from programs (OSC 52) go to the client that typed last; reads always ask you
first.
