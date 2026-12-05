# Restoring windows

After a crash or a restart of the computer, the windows Crabitty had open come back at the next
start by themselves. After you quit Crabitty, the next start asks you first. Each window comes
back with its tabs, its splits and the folder every pane was in. Both cases can be changed in
the settings. This page describes what comes back, what does not, and the settings.

This works on Linux and on macOS ([macOS](macos.md) says what differs there). On Windows it has
run on one of the project's build machines (windows came back at their places on its one virtual
screen), not yet on a person's desktop; the [Windows](#windows) section below says what it does
there.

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
- A full screen window comes back on the monitor it was on, if that monitor is connected.
- On Hyprland, sway, i3 and other X11 desktops, the workspace of each window. A floating window
  floats again, with its position and size on Hyprland and sway and with its size on i3. See
  "Workspaces and monitors" below for what each desktop can and cannot do.
- The name of a window, if you gave it one and no open window has that name.
- A session window is attached to its session again. The programs in a session never stopped,
  because the session daemon kept them running.

## What does not come back

- **No program is started again.** Every pane starts the program of its profile, usually your
  shell. A pane that had been opened with a command of its own shows this line and runs the
  profile's program instead: "A command ran here before. It was not started again."
- The text that was on screen and the scrollback of plain windows, unless you turn on kept text
  (see "Kept text" below).
- Panes that were parked in the tray of a plain window.
- The workspace of a window on GNOME under Wayland, on KDE and on other Wayland desktops, and the
  position of a window on any desktop other than Hyprland and sway. On GNOME under Wayland this is
  not possible at all; see "Workspaces and monitors" below.
- Windows that were attached to a session on another host, and windows that showed a tmux
  session. They are counted in the note described below, and you open them again yourself.
- A session that no longer exists. The note names it.
- A session that is not running, unless `sessiond.resurrect = "shells"` is set, in which case
  it is started again with shells. Otherwise the note names it and gives the command that
  starts it again.

## Quitting, and everything else

Crabitty tells two cases apart:

- **You quit**: you chose Quit, from a window's menu, the command palette or its key. The
  windows that were open at that moment are kept, and the next start asks about them.
- **Crabitty ended without being quit**: it crashed, it was killed, you logged out, the
  computer restarted or lost power. The windows that were open are kept, and the next start
  brings them back without a question.

Closing windows one by one is not quitting. A window you close yourself is not brought back,
and closing the last window yourself keeps nothing.

Logging out counts as Crabitty ending without being quit only if Crabitty is still open when the
session ends. If your desktop closes every window before it logs you out, Crabitty cannot tell
that from you closing the windows yourself, and nothing is kept. This has not yet been checked
by hand on any desktop.

## The question at the start

After you quit, the first window opens as usual. If windows from last time were found, a small
bar appears at the top of that window:

> Restore 3 windows from last time?
> Tabs, splits and folders come back. Programs are not started again.

After Crabitty ended without being quit, the bar appears only when you set
`restore.after_crash = "ask"`, when restoring those windows failed twice before (see "When a
restore goes wrong" below), or when you started Crabitty with a command, a folder, a profile or a
session of its own. It then says why it asks:

> Crabitty did not quit normally last time. Restore its 3 windows?
> Tabs, splits and folders come back. Programs are not started again.

The bar never takes the keyboard. You can go on typing and answer it later, or not at all.

- **Restore** opens the windows, one after the other. If you have not typed anything in the
  window that showed the question, that window closes once the others are open.
- **Not now** closes the bar. The windows are kept, and you can still bring them back: run
  "Restore Windows from Last Time" in the command palette. The entry is only there while there
  is something to restore. The question comes back at the next start.
- The third button deletes the windows it asked about, and turns the question off for each
  case whose setting is `"ask"`. **Never after quitting** sets `restore.after_quit = "off"` in
  your configuration file; **Never after a crash** sets `restore.after_crash = "off"`. If the
  bar asks about windows of both cases at once (two Crabitty processes that ended in different
  ways) and both settings are `"ask"`, the button is **Don't ask again** and sets both to
  `"off"`, which also stops keeping a list of your windows. A setting of `"restore"` is never
  changed by this button. When the bar asks only about windows whose setting is `"restore"`
  (because the last two attempts to restore them failed, or because you started with a command,
  a folder, a profile or a session), the button is **Discard these windows**: it deletes them
  and changes no setting.

If windows of both cases are found at one start, the windows that come back by themselves open
first, and then one bar asks about the others.

If windows could not all be brought back, the last restored window shows one note that says
how many came back and why the others did not. The note stays until you dismiss it.

The bundled Layouts plugin also lists "Layouts: Restore windows from last time" in the palette
while there is something to bring back. The question and the entry "Restore Windows from Last
Time" do not need the plugin: they work the same with it disabled. See
[Layout files](layouts.md#from-the-window) for the plugin's other entries.

## Workspaces and monitors

With `restore.placement = "full"`, which is the default, a window can also come back in its
place on the desktop. How much of that is possible depends on the desktop: every desktop has
its own way to move a window, and some give an application no way at all.

### Hyprland

This needs Hyprland 0.56 or newer.

- A window is put back on the workspace it was on. That can be a numbered workspace, a named
  one or a special one.
- A floating window floats again, at the position and with the size in pixels it had.
- A tiled window gets its workspace only. Where it sits there is decided by Hyprland's layout.
- A maximised or full screen window gets its workspace and is maximised or full screen again.
  Hyprland tells every application that all of its windows are maximised. Crabitty therefore
  asks Hyprland itself whether a window is maximised, and asks Hyprland, not the toolkit, to
  maximise it again. With `restore.placement = "state"` Crabitty does not talk to Hyprland, so
  a window that was maximised comes back not maximised. A full screen window comes back full
  screen with either value.
- When several windows come back, the maximised ones are maximised once the last window has
  opened, because Hyprland ends a window's maximised state when another window opens on its
  workspace. Hyprland keeps one maximised window per workspace. If two windows on one
  workspace were maximised, the one that comes back later is maximised and the other is not.
  That is not counted as a window that did not get its place. When the keyboard focus was on
  another window of the same workspace, the window that has just been maximised gets the focus,
  because Hyprland would otherwise leave no window with the focus. Crabitty never changes the
  workspace you are looking at for this.

A window opens on its own workspace straight away. Before it appears, Crabitty gives it a
temporary title (the program's name and a random string) and adds a rule to Hyprland that sends
the window with that title to its workspace. As soon as the window is there, the rule is
switched off and the window's own title replaces the temporary one. If the rule cannot be added
in time, the window is moved after it appears instead, so you may see it for a moment on the
workspace you are on. The workspace you are looking at does not change.

While Crabitty runs, it follows its windows: when you move a window to another
workspace, or make it float or tile again, that is what the next start brings back. Hyprland
does not report when a floating window is dragged or resized, so Crabitty reads its new position
and size the next time the focus moves to another window. A change made just before Crabitty
ends, with no change of focus after it, is not kept.

Windows that were already open when Crabitty began to talk to Hyprland (for example when you
change `restore.placement` to `"full"` while it runs) are told apart by their titles. Two such
windows with the same title are followed once one of them has been told apart or has closed.

To do this, Crabitty talks to Hyprland through Hyprland's own two sockets in your
runtime folder. It asks which windows are its own, and it moves only those. Before it maximises
windows at the end of a restore, it also asks which window has the keyboard focus. It does
this only with `restore.placement = "full"`, and then only while windows are recorded or while a
[layout](layouts.md#workspaces-and-monitors) that names a workspace or a monitor is being
applied.

If Hyprland is older than 0.56, or does not answer, or answers with something Crabitty
does not understand, the windows come back without their workspace and Crabitty leaves
Hyprland alone until its next start. The settings window says which of these is the case.

This part has automated tests that run against a stand-in for Hyprland. It has not yet been
checked by hand on a running Hyprland.

### sway

- A window is put back on the workspace it was on, by the workspace's name.
- A floating window floats again, at the position and with the size in pixels it had.
- A tiled window gets its workspace only. Where it sits there is decided by sway's layout.
- A maximised or full screen window gets its workspace and is maximised or full screen again.

The window is moved after it has appeared. You can therefore see it on the workspace you are
on for a moment before it goes to its own. Crabitty asks sway for no change of the
workspace you are looking at and of the focus; sway's manual does not say outright that moving
a window leaves both alone.

A workspace whose name sway reads as a word of its own (`next`, `prev`, `next_on_output`,
`prev_on_output`, `back_and_forth`, `current`, `number`), or whose name starts with `-` or
`__`, is not asked for: such a window opens where sway puts it, and is counted as not put back.

While Crabitty runs, it follows its windows: when you move a window to another
workspace, or make it float or tile again, that is what the next start brings back. Windows
that were already open when Crabitty began to talk to sway are told apart by their titles, as
on Hyprland.

To do this, Crabitty talks to sway through the socket named by `SWAYSOCK`, and only
when that socket is directly in your runtime folder and belongs to you. It asks which windows
are its own, and it moves only those. It adds no rule to sway's configuration and never asks
sway to reload it. It does this only with `restore.placement = "full"`, and then only while
windows are recorded or while a [layout](layouts.md#workspaces-and-monitors) that names a
workspace or a monitor is being applied.

If sway does not answer, or answers with something Crabitty does not understand, the
windows come back without their workspace and Crabitty leaves sway alone until its
next start. The settings window says so.

This part has automated tests that run against a stand-in for sway. It has not yet been
checked by hand on a running sway.

### GNOME on Wayland

On GNOME under Wayland an application cannot choose the workspace or the position of its
windows. The desktop decides both, and it offers applications no way to ask. So on GNOME the
windows come back with their size, and maximised or full screen, on the workspace you are on.
No setting changes this.

### i3

- A window is put back on the workspace it was on, by the workspace's name.
- A floating window floats again, with the size in pixels it had. Its position is not put
  back: i3's manual does not say from which corner its position command counts, so the
  application does not ask. i3 decides where the window sits.
- A tiled window gets its workspace only. Where it sits there is decided by i3's layout.
- A maximised or full screen window gets its workspace and is maximised or full screen again.

The window is moved after it has appeared, so you can see it on the workspace you are on for
a moment before it goes to its own. Crabitty asks i3 for no change of the workspace you
are looking at and of the focus.

Crabitty finds its own windows in i3 and moves only those. It talks to i3 through the socket
named by `I3SOCK`, and only when that socket is directly in your runtime folder or in its folder
`i3`, and belongs to you. Without `I3SOCK`, i3 is treated as any other X11 desktop (below). The
same names as on sway are not asked for, and the window is then counted as not put back. While
Crabitty runs, it follows its windows as it does on sway.

If i3 does not answer, or answers with something Crabitty does not understand, the
windows come back without their workspace and Crabitty leaves i3 alone until its next
start. The settings window says so.

This part has automated tests that run against a stand-in for i3. It has not yet been checked
by hand on a running i3.

### Other desktops that use X11

On an X11 desktop whose window manager follows the Extended Window Manager Hints (most do), a
window is put back on the desktop (workspace) it was on. Nothing else is put back by the
window manager: not the position, and not whether the window floats. The size, and maximised
or full screen, come back as on every desktop.

- The desktops are counted from 1, as most pagers show them. A record or a layout that names
  workspace `3` means the third desktop.
- A workspace that is not a plain number from 1 to the number of desktops the window manager
  has now is not asked for, and the window is counted as not put back.
- A window that is on all desktops is left there.
- The window is moved after it has appeared, so you can see it on the desktop you are on for a
  moment. If the window manager has not put it on its desktop a quarter of a second later, it
  is counted as not put back.

If the window manager does not offer desktops to applications, the windows come back on the
desktop you are on, and the settings window says so. While Crabitty runs, it reads
again which desktop a window is on when you switch to that window.

Crabitty asks only through the toolkit, about its own windows. This part has automated
tests that run without an X server. It has not yet been checked by hand on a running X11
desktop.

### Other desktops

For KDE, putting a window back on its workspace is not built yet. The windows come back with
their size, and maximised or full screen, on the workspace you are on.

### Windows

On Windows a window comes back on the monitor it was on, with the top left corner of its frame
where it was, kept inside the monitor's work area (the screen without the taskbar), and at its
size in rows and columns. A window that was maximised or full screen is maximised or full screen
again. No virtual desktop can be chosen: Windows does not let an application put a window on a
virtual desktop, so every window comes back on the desktop you are on.

### Monitors

The monitor a window is on is recorded on every desktop, by the name of its connector, for
example `DP-1`.

- A full screen window comes back full screen on that monitor.
- If the monitor is no longer connected, the window opens where the desktop puts it. A window
  that was full screen is then maximised, and a floating window on Hyprland, sway or i3 keeps
  its size but not its position.
- On Hyprland, sway and i3, a window whose workspace is not known goes to the monitor it was
  on.

### When a window cannot be put back

- Windows that were recorded under another desktop keep their size and state. Their workspace
  and position are ignored, because they mean nothing on this desktop.
- If the desktop did not put a window back where it was, the note at the end of the restore
  says so, for example: "One window could not be put back where it was."

The settings window shows, under `restore.placement`, what the desktop you are on can do.

## Settings

```toml
[restore]
after_crash = "restore"
after_quit = "ask"
placement = "full"
max_windows = 16
```

`restore.after_crash` decides what happens after Crabitty ended without being quit: a crash, a
kill, a logout, a restart or a power cut. `restore.after_quit` decides what happens after you
quit. The settings window shows them as "After a crash or restart" and "After you quit". Each
takes one of three values:

| Value | In the settings window | What happens at the next start |
|---|---|---|
| `"restore"` | Restore windows | The windows come back without a question. The first window you see is already one of them. This is the default of `restore.after_crash`. |
| `"ask"` | Ask first | The first window opens, then the question appears. This is the default of `restore.after_quit`. |
| `"off"` | Do nothing | Nothing comes back, and the windows kept from that case are deleted. |

With `"restore"`, a start that asks for something of its own, such as a command, a folder, a
profile or a session, opens that window and shows the question instead of restoring.

With both set to `"off"`, Crabitty keeps no list of its windows at all. With one of them
`"off"`, the list is still kept, so that the other case still works.

`restore.placement` sets how much of a window's place is put back:

| Value | What comes back |
|---|---|
| `"full"` | The size, whether the window was maximised or full screen, the monitor of a full screen window, and where the desktop allows it the workspace and the position. This is the default. |
| `"state"` | The size and whether the window was maximised or full screen. Crabitty does not talk to the desktop about workspaces. On Hyprland, a window that was maximised comes back not maximised with this value. |
| `"off"` | Nothing. Every window opens at the configured size. |

A change to `restore.placement` in the configuration file takes effect at once.

`restore.max_windows` is the largest number of windows one start brings back, from 1 to 64.
Windows beyond it are counted in the note and are not kept.

A change to `restore.after_crash` or `restore.after_quit` in the configuration file takes
effect at once. Setting both to `"off"` stops the recording and deletes what was kept; setting
one of them back to `"restore"` or `"ask"` starts the recording. When you set only one to
`"off"`, the windows kept from that case are deleted at the next start, or the next time you
ask for the windows from last time. If the question is on screen when you change a key, it is
asked again under the new setting, or goes away when nothing is left to ask about.

`restore.windows` is not a key. A configuration file that has it gets a warning that names
`restore.after_crash` and `restore.after_quit`, and the line is ignored.

You can bind a key to the action `restore_windows`. It does the same as the palette entry.

## Command line

- `crabitty --restore` brings the windows back at this start, whatever `restore.after_crash`
  and `restore.after_quit` say.
  Together with a command, a folder, a profile or a session, the window you asked for opens
  first and the others follow.
- `crabitty --no-restore` leaves the windows from last time alone at this start: no question,
  nothing restored and nothing deleted.

If both are given, the last one counts.

## When a restore goes wrong

Before the first window of a restore opens, Crabitty notes that it tried. If two
attempts in a row ended before they finished, for example because Crabitty crashed
while the windows were opening, the windows are no longer restored without a question, even
with `restore.after_crash = "restore"`. The question then has one more line: "The last two
attempts to restore these windows failed." You can still choose Restore. The third button
deletes them and leaves `restore.after_crash = "restore"` as it is.

## What is kept, and where

While Crabitty runs, it keeps one small file that lists its windows, in the folder
`windows` inside Crabitty's state folder (`$XDG_STATE_HOME/crabitty`, usually
`~/.local/state/crabitty`). The file holds the layout of each window, the folder and the
profile of each pane, and the names of sessions. It also holds the monitor each window is on
and, where the desktop tells, its workspace and whether it floats, with the position and the size
of a floating window, and whether you quit. It holds no screen text, no command and no
environment. Only your user can read it.

On Windows the file is in the `windows` folder inside `%LOCALAPPDATA%\crabitty\state`, the
profile's local application data. It is not used when that folder, or one above it, is a link
or a junction. Crabitty does not check on Windows who owns these files: they are as private as your profile's
local application data.

A process started with `--config`, with a setting on the command line (`-o`), with a start-up
trace or with a time to exit keeps no such file and restores nothing.

When you quit, the file is written once more at once, with a note that you quit. If Crabitty
is ended by a signal, loses its display, or the desktop session ends while it is open, nothing
more is written: the file written last is what the next start finds, and it counts as an end
without a quit. It is written shortly after each change, so the very last change before a
sudden end can be missing.

If several Crabitty processes run at once, each keeps its own file. Windows are brought
back once: the process that reads a file first restores it, and no other process does.

## Kept text

Plain windows, and windows that are sessions only because new windows are kept running, can
also come back with the text their panes showed: the screen and the scrollback, shown above the
new prompt. This is off by default, because the text is written to
disk and is not encrypted. The text of your terminals can include passwords, keys and other
secrets that were shown on screen. Turn it on only if you accept that this text is stored on
your disk.

To turn it on, set this in your configuration file, or turn on "Restore window text" in the settings
window:

```toml
[restore]
persist_scrollback = true
```

Text is kept only for windows that Crabitty records. With both `restore.after_crash` and
`restore.after_quit` set to `"off"` no windows are recorded, so no text is kept either.

What is written, and where:

- One file per pane of such a window, in the folder `windows-text` inside Crabitty's state
  folder (usually `~/.local/state/crabitty/windows-text`). The folder and the files can be read
  only by your user. The window record described above still holds no screen text.
- Each file holds the pane's screen and at most 10,000 lines of its scrollback. All the files
  together are kept under 128 MiB and 1024 files; when there are more, the oldest go first.
- A pane is saved at most once a minute, and only when something new was shown in it. When you
  quit Crabitty, the panes that changed are saved once more. If Crabitty crashes or is killed,
  up to the last minute of output can be missing.
- The text is not encrypted. A backup of your state folder holds it too.

How it looks after a restore: each pane shows its old lines with their colours, then a dim line
such as "--- restored scrollback, saved 3 min ago ---", then the new prompt. The old lines are
only text. Links in them do not work, and nothing in them can change the window's title, set
the clipboard or send anything to the program. A pane of a program that used the whole screen,
such as an editor, shows that program's last screen without the scrollback.

When the files are removed:

- when you close a pane or a window yourself;
- when a window is restored: its panes' files are read once and removed;
- when the windows from last time are deleted without being restored, for example with the
  third button of the question at the start, or because the setting for their case is `"off"`;
- when you turn `persist_scrollback` off, in the settings window or in the configuration file:
  every file is removed at once;
- at a start, every file that no window record names; with the setting off, every file.

A file that cannot be read, is damaged or is not private is skipped without a message and
removed.

Session windows do not use this setting: their text is kept by the daemon when
`sessiond.persist_scrollback` is on ("Save scrollback to disk" in the settings window).

Kept text works on Windows too. The code that stores and reads it has run in tests on a build
machine; a Windows window bringing its text back has not been run.
