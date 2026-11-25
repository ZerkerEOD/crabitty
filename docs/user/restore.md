# Restoring windows

When the application ends, the windows that were open can come back at the next start: each
window with its tabs, its splits and the folder every pane was in. This page describes what
comes back, what does not, and the settings.

This works on Linux. On Windows nothing is recorded and nothing is restored.

The parts that open and place windows have automated tests for their logic only. They have not
been checked by hand on every desktop, and the page says where that matters.

## What comes back

- Every window, with its tabs in their order, the splits of each tab, the tab that was in front
  and the pane that had the keyboard.
- The folder each pane was in. If the folder no longer exists, or you may no longer enter it,
  the pane opens in your home folder and says so.
- The profile of each pane. If the profile no longer exists, the pane uses the default profile
  and says so.
- The size of the window in columns and rows, and whether it was maximised or full screen.
- The name of a window, if you gave it one and no open window has that name.
- A session window is attached to its session again. The programs in a session never stopped,
  because the session daemon kept them running.

## What does not come back

- **No program is started again.** Every pane starts the program of its profile, usually your
  shell. A pane that had been opened with a command of its own shows this line and runs the
  profile's program instead: "A command ran here before. It was not started again."
- The text that was on screen and the scrollback of plain windows.
- Panes that were parked in the tray of a plain window.
- The workspace, the monitor and the position of a window. The setting `restore.placement`
  already accepts `"full"`, but for now it does the same as `"state"`.
- Windows that were attached to a session on another host, and windows that showed a tmux
  session. They are counted in the note described below, and you open them again yourself.
- A session that no longer exists. The note names it.
- A session that is not running, unless `sessiond.resurrect = "shells"` is set, in which case
  it is started again with shells. Otherwise the note names it and gives the command that
  starts it again.

## The question at the start

With the default setting, the first window opens as usual. If windows from last time were
found, a small bar appears at the top of that window:

> Restore 3 windows from last time?
> Tabs, splits and folders come back. Programs are not started again.

The bar never takes the keyboard. You can go on typing and answer it later, or not at all.

- **Restore** opens the windows, one after the other. If you have not typed anything in the
  window that showed the question, that window closes once the others are open.
- **Not now** closes the bar. The windows are kept, and you can still bring them back: run
  "Restore windows from last time" in the command palette. The entry is only there while there
  is something to restore. The question comes back at the next start.
- **Don't ask again** sets `restore.windows = "off"` in your configuration file and deletes
  what was kept.

If windows could not all be brought back, the last restored window shows one note that says
how many came back and why the others did not. The note stays until you dismiss it.

## Settings

```toml
[restore]
windows = "ask"
placement = "full"
max_windows = 16
```

`restore.windows`:

| Value | What happens at a start |
|---|---|
| `"ask"` | The first window opens, then the question appears. This is the default. |
| `"always"` | The windows come back without a question. The first window you see is already one of them. |
| `"off"` | Nothing is recorded, and what was recorded earlier is deleted at the next start. |

With `"always"`, a start that asks for something of its own, such as a command, a folder, a
profile or a session, opens that window and shows the question instead of restoring.

`restore.placement` sets how much of a window's place is put back: `"full"` and `"state"` put
back the size and whether the window was maximised or full screen, `"off"` opens every window
at the configured size.

`restore.max_windows` is the largest number of windows one start brings back, from 1 to 64.
Windows beyond it are counted in the note and are not kept.

A change to `restore.windows` in the configuration file takes effect at once: setting it to
`"off"` stops the recording and deletes what was kept, and setting it to `"ask"` or `"always"`
starts the recording.

You can bind a key to the action `restore_windows`. It does the same as the palette entry.

## Command line

- `crabitty --restore` brings the windows back at this start, whatever `restore.windows` says.
  Together with a command, a folder, a profile or a session, the window you asked for opens
  first and the others follow.
- `crabitty --no-restore` leaves the windows from last time alone at this start: no question,
  nothing restored and nothing deleted.

If both are given, the last one counts.

## When a restore goes wrong

Before the first window of a restore opens, the application notes that it tried. If two
attempts in a row ended before they finished, for example because the application crashed
while the windows were opening, the windows are no longer restored without a question, even
with `restore.windows = "always"`. The question then has one more line: "The last two attempts
to restore these windows failed." You can still choose Restore.

## What is kept, and where

While the application runs, it keeps one small file that lists its windows, in the folder
`windows` inside the application's state folder (`$XDG_STATE_HOME/crabitty`, usually
`~/.local/state/crabitty`). The file holds the layout of each window, the folder and the
profile of each pane, and the names of sessions. It holds no screen text, no command and no
environment. Only your user can read it.

A process started with `--config`, with a setting on the command line (`-o`), with a start-up
trace or with a time to exit keeps no such file and restores nothing.

If the application is ended by a signal, or the desktop session ends, the file written last
is what the next start finds. It is written shortly after each change, so the very last change
before a sudden end can be missing.

If several application processes run at once, each keeps its own file. Windows are brought
back once: the process that reads a file first restores it, and no other process does.
