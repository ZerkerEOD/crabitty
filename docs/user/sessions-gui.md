# Sessions in the GUI

A session can be shown in a GUI window instead of a terminal. A **session window** shows one
session: its tabs, splits and tray belong to the daemon, so every change you make (split, close,
zoom, rename, park) is made in the session and every other client sees it. Local tabs and
session tabs never mix in one window.

## Opening a session window

- From any terminal: `crabitty attach -t work --window`, or `crabitty new -s work --window`.
  Add `-H HOST` for a session on another machine.
- From the command palette:
  - "Sessions: Attach…" lists the local daemon's sessions. Pick one to open it in a new window,
    or pick "New session…".
  - "Sessions: New…" asks for a name (leave it empty to let the daemon choose) and opens a new
    session of the local daemon.
  - "Sessions on Host…" asks for an SSH alias, then lists that host's sessions the same way.

  `open_palette:sessions`, `open_palette:session_new` and `open_palette:session_hosts` open them
  directly from a key binding.
- From a link: Ctrl+click a `crabitty://session/<alias>` link (the modifier is
  `links.modifier`). Crabitty always asks first, whatever `links.confirm` says: "List the
  sessions on the SSH host “<alias>”? This connects to that host with ssh." On yes it lists that
  host's sessions; opening one is a further pick. A link whose alias is not a valid SSH alias is
  refused.
- From the SSH manager plugin: "SSH: Attach Sessions on…" on a host opens a tab that runs
  `crabitty attach -H <alias> --window`.

Session-window actions: "Detach This Window from Its Session" (`session_detach`), "Kill This
Session…" (`session_kill`, asks first) and "Follow or Unfollow the Session's View"
(`session_follow`: with an independent view you look around without moving the others). In a
session window, "Sessions: Attach…" also offers these, and "Size policy: smallest", "active" and
"largest" for the session.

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

When the local daemon has sessions with no client attached, the first window after the
application starts shows "Reattach N detached sessions: Command Palette → Sessions: Attach…"
("1 detached session" for one). Turn it off with `session.reattach_banner = false`.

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
named after the profile and the first free number: `work-1`, `work-2`, … (`session-1` without a
profile).

## Read-only attachments

`attach -r --window`, or `read_only = true` for a host in `[session.host."<alias>"]`, attaches
read-only: you see everything, but typing, pasting, resizing panes, layout changes and plugin
writes are refused.

Clipboard writes from programs (OSC 52) go to the client that typed last; reads always ask you
first.
