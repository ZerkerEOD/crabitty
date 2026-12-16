# Settings and the config file

Every setting lives in your config file. The settings window (Settings in the command palette,
or `Ctrl+,`; on a Mac Settings… in the application menu, Command+comma) shows the same settings
as rows you can change, and writes each change to the file at once. This page describes what a
row tells you, when a change takes effect, what the session daemon does with it, and what is in
the file.

## What a row tells you

Each row has a title, a line of help, its control and, where it applies, Reset. A short line on
the row says where the value comes from:

| Words | Where the value comes from |
|---|---|
| "Default" | nothing sets it; the built-in value is in force |
| "Your config file" | your config file |
| "local.toml (this device only)" | `local.toml`, the settings of this device only (see [The config file](#the-config-file)) |
| "System file" | the config file for the whole computer |
| "Command line (-o)" | an `-o` option given when Crabitty started |
| "Until you quit" | a theme picked with "Change Theme…" in the command palette, which lasts until you quit Crabitty and is in no file |
| "Theme" | a colour of the theme |

When a change does not take effect at once in every window and session, the same line goes on,
after " · ", with when it does. These are the sentences, each with what it means:

| The row says | What happens when you change it |
|---|---|
| nothing more | it takes effect at once, in every open window and session |
| "Applies at once; the session daemon takes it for new panes." | windows follow at once; panes the session daemon starts from now on follow too, and its running panes keep what they started with |
| "Applies at once; the session daemon takes it when it restarts." | windows follow at once; the session daemon follows only once it has restarted |
| "Applies to new windows." | windows opened from now on |
| "Applies to new tabs, windows and panes." | tabs, windows and panes opened from now on, those of your sessions included; what already runs keeps what it started with |
| "Applies to new panes." | panes the session daemon starts from now on |
| "Applies to new sessions." | sessions made from now on |
| "Applies the next time a window or the terminal client connects to the session daemon." | at the next connection; one that is open keeps what it had |
| "Applies after the application restarts." | after you quit Crabitty and start it again |
| "Applies when the session daemon restarts." | once the session daemon has restarted (see [What the session daemon takes, and when](#what-the-session-daemon-takes-and-when)) |
| "Applies when the application and the session daemon restart." | once both have restarted |

### Rows of other systems are not shown

A setting that does nothing on your system has no row there, and the search does not find it:
"Backdrop material" (`window.backdrop`) is shown only on Windows, "Option keys as Meta"
(`window.option_as_meta`) only on macOS, and "Login shell" (`shell.login`) only on Linux and
macOS. Such a key in your config file still loads everywhere, so a file you bring from another
system keeps working.

### Why a setting has no effect now

When a setting cannot do anything at the moment, or something else limits it, a note under the
row's help says why. The notes are these (those that name another row are set in italics here):

- "Blur behind the window" with Window style set to Glass: *"Window style" is Glass, which always
  blurs what is behind the window, so this switch has no effect.*
- "Blur behind the window" on an opaque window: *The background is opaque, so there is nothing
  behind the window to blur. Lower "Background opacity" to see the blur.*
- "Blur behind the window" where the computer cannot blur: "Your desktop does not offer blur
  behind windows, so this setting has no effect here.", "The GTK version on this computer cannot
  ask the desktop for blur behind windows, so this setting has no effect here." or "The window
  is drawn without the graphics card here, so blur behind it is not available."
- "Blur behind the window" on Windows with a backdrop material chosen: *On Windows, blur is used
  only with the Automatic backdrop material, which then becomes Acrylic. With the material
  now chosen under "Backdrop material", this switch has no effect.*
- "Blur behind the window" on a Windows older than Windows 11 version 22H2: "Blur behind the
  window needs Windows 11 version 22H2 or later, so this setting has no effect on this version
  of Windows."
- "Backdrop material" while the background is opaque (opacity 1, Window style not Glass): *The
  background is opaque, so the material shows only behind the tab bar. Lower "Background
  opacity" to see it behind the text.*
- "Backdrop material" on a Windows older than Windows 11 version 22H2: "Backdrop materials need
  Windows 11 version 22H2 or later, so this version of Windows shows none."
- "Background opacity" at 1 with Window style set to Glass: "Glass windows are never fully
  opaque: at 1 the background is shown at 0.72." The control then shows 0.72, the value in
  force; your file keeps 1.
- "Cursor shape" and "Blinking cursor" while the program in the focused pane chose its own
  cursor: "The program in the focused pane chose its own cursor shape, which it keeps until it
  gives the choice back." and "The program in the focused pane chose its own cursor: it blinks
  only when that program asks for blinking and this setting is on."
- "Restore window text" while new windows are sessions: *New windows are sessions while
  "Keep new windows running" is on, and a session keeps its text with "Save scrollback to
  disk" instead. This setting applies only to windows that are not sessions.*
- "Placement of restored windows" (`restore.placement`): what the desktop you are on can do
  with a window's place (see [Restoring windows](restore.md)).
- "Active tab background" with Window style set to Glass: *Glass windows draw the selected tab
  as tinted glass, so this colour has no effect while "Window style" is Glass.*
- "Tab bar background" while a backdrop material shows: *The backdrop material shows through
  the tab bar, so this colour does not show. Choose None under "Backdrop material" to see it.*
- The rows of the notification rules, channels and triggers: the problems Crabitty found in
  them, for example "1 problem in your notification rules: …".
- A setting the session daemon reads, while the session daemon behind the window is from an
  older build: "The session daemon is from an older build than this window and may not apply
  this setting to your sessions until it is updated." When the session daemon could not take
  your config file, its own sentence is there too (see [When the session daemon cannot read the
  file](#when-the-session-daemon-cannot-read-the-file)).

The notes that depend on the window (the cursor, glass, the session daemon) describe the window
you opened Settings from.

### Values set elsewhere

A value set in `local.toml` or on the command line wins over your config file, so the settings
window shows it but does not change it. Its row says where to change it: "This value is set in
local.toml, the settings of this device only, which win over your config file. Change it
there." or "This value is set on the command line, which wins over Settings, so it cannot be
changed here."

Reset puts a value back to its default by taking it out of your config file. Where that cannot
change anything, Reset is off and says why: "This is the default value.", "This value comes
from the system's config file.", "This value comes from the command line.", "This value is set
in local.toml, the settings of this device only. Change it there.", "This theme was picked with Change Theme and lasts until you quit; it is in no file." or "This colour comes from the theme."

## What the session daemon takes, and when

Every window is a session of the session daemon, unless you turned "Keep new windows running"
off ([Sessions in the GUI](sessions-gui.md#when-every-window-is-a-session)). The session daemon
reads the same config file as the windows: it notices when the file is saved and takes the
change itself, so a change you save in Settings reaches the tabs, panes and windows of your
sessions too. No setting is sent from a window to the session daemon.

**At once.** The running session daemon follows these as soon as the file is saved:

- `theme` and `colors.foreground`, `colors.background`, `colors.cursor` and `colors.palette`:
  the colours that the programs in running panes are told. A colour a program set itself stays.
- `shell.on_exit`.
- `sessiond.size_policy`, for sessions made from then on.
- `sessiond.exit_when_idle`: the time it has been idle is counted again from the change.
- `sessiond.persist_scrollback` and `sessiond.dormant_days` (dormant sessions older than the new
  number of days are forgotten at once).
- `tmux.adopt`: sessions it newly names are adopted; a name you take out does not end its
  adoption. `tmux.pause_after`, for adoptions started from then on.
- `session.snapshot_history_rows`, for connections made from then on.
- `sessiond.control.enabled`, `sessiond.control.default_rights`, `sessiond.control.log_text`
  and the commands under `[sessiond.status_command]`.

**For new panes.** Panes the session daemon starts from then on (a new session, tab or split, a
restored or resurrected pane) use the new value; panes already running keep the one they
started with: the `[shell]` settings (`program`, `args`, `login`, `working_directory`, `env`,
`term`), `scrollback.lines` and `scrollback.max_memory`, `shell_integration.enabled`,
`jobs.enabled`, your profiles and `default_profile`, `profile_detection.enabled` and
`profile_detection.hidden`, and `sessiond.output_ring`.

**When the session daemon restarts.** These wait until the session daemon starts again: every
`[sessiond.limits]` setting, `sessiond.resurrect`, `sessiond.host_label`, `sessiond.host_tags`
and `tmux.path`. A live upgrade (`crabitty sessiond --upgrade`) starts a new session daemon,
which reads them when it starts, and your sessions keep running ([Live
upgrade](daemon.md#live-upgrade)). `crabitty kill-server` restarts it too, but ends every
session in it.

The settings of the relay, the broker, the listener for paired devices, notifications, settings
sync, sharing with other accounts and the daemon's plugins are taken when the file is saved, as
their own pages describe.

### When the session daemon cannot read the file

When the file has a mistake in it, the session daemon keeps the settings it had. A session window
of this computer says so in a notice, with the session daemon's own sentence:

- "The session daemon could not read your config file; it keeps the settings it had."
- "The session daemon runs as root and does not allow a setting in your config file; it keeps
  the settings it had."
- "The session daemon could not read your config file when it started; it runs with the default
  settings."

The same sentence is in the notes of the rows the session daemon reads, until the file loads
again. A session daemon from a build before this one cannot tell the windows.

## An older session daemon

The session daemon keeps running when you install a new Crabitty, so it can be from an older
build than the windows. A session window of this computer's own session daemon of your account
compares the two builds when it connects. When the session daemon is from an older build (or
from another build that cannot be put in order), a bar at the top of the window says "The
session daemon is from an older build. Update it now? Your sessions keep running." with the
buttons "Update now" and "Not now". It is shown once for each start of the session daemon, in the
first window that hears of it, not in every window.

"Update now" runs the live upgrade ([Live upgrade](daemon.md#live-upgrade)): the window says
"Updating the session daemon…" and then "Session daemon updated." When the session daemon cannot
be updated while it runs, the window gives the reason as it came, and where restarting it is the
only way, adds "To restart the daemon, run `crabitty kill-server` in a terminal, then open a new
window. This ends every session of the daemon."

Where a window cannot show the bar, a notice says instead: "The session daemon is from an older
build. To update it while your sessions keep running, run `crabitty sessiond --upgrade` in a
terminal."

When the session daemon is the newer one, the window says "This window is from an older build
than the session daemon. Restart Crabitty to use the update." When an install replaced
Crabitty's own program while it ran, each window it opens from then on says "Restart Crabitty to
use the update."

Windows on another computer over SSH, on a paired device, of another account or of a tmux
session never show these notices.

## The terminal client

The terminal client (`crabitty attach` in a terminal) follows changes to your config file while
it is attached: the `[client]` settings and its prefix keys, the window's `[keybinds]` it uses,
`[search]`, the items and formats of `[status_bar]`, `clipboard.osc52_write`, `colors.accent` and
`colors.letterbox`. Only `session.subscribe`, `session.lost_after` and `session.host` wait until
you attach again.

When the changed file has a mistake, the status line says "Your config file has an error, so
nothing changed." with the line and the problem when they are known. When the file cannot be
watched, it says "The terminal client cannot watch your config file; changes to it apply when
you attach again."

## The config file

The file is `~/.config/crabitty/config.toml` on Linux and macOS (`$XDG_CONFIG_HOME/crabitty/`
when that is set) and `%APPDATA%\crabitty\config.toml` on Windows; `--config PATH` and the
`CRABITTY_CONFIG` variable name another. "Open Config File" in the command palette opens it in
your editor, and so do the rows of Settings that send you to the file.

The file holds every setting of your system, written out as a comment beside its default value,
under the `[section]` it belongs to, with a line on what it does and when a change takes effect,
and at the end, under `[keybinds]`, every default key of your system and the actions that have
no key ([Keys](keys.md#the-windows-keys)). To use a setting, remove the `#` at the start of its
line and change the value: the `[section]` line above it is already in force. Settings you
change in the settings window are written there as lines without a `#`.

The words at the end of each setting's comment say when a change takes effect, as the rows do:
`(at once)`, `(at once; daemon: new panes)`, `(at once; daemon: restart)`, `(new windows)`,
`(new tabs, windows and panes)`, `(new panes)`, `(new sessions)`, `(next connection)`,
`(application restart)`, `(daemon restart)` and `(application and daemon restart)`. The top of
the file explains the ones it uses.

**What Crabitty adds, and what it never touches.** When Crabitty opens the file for you or saves
a setting into it, it first adds the settings and keys the file does not mention yet, as
comments; a file that does not exist is made with all of them. It never changes or removes a
line of yours, so the file loads to the same settings as before. A commented line shows the
default of the version that wrote it. A commented line you deleted comes back the next time,
because the file no longer mentions that setting; to keep a setting at a value, write it without
the `#`. Nothing is added when Crabitty starts, and the session daemon never writes the file.

Crabitty leaves the file as it is, and opens it all the same, when it:

- does not load: what it lacks is added the next time, once you have mended it;
- is larger than 1 MiB: "The settings your config file does not mention yet were not added to
  it: the file is larger than 1 MiB.";
- is a link or not a plain file: "The settings your config file does not mention yet were not
  added to it: it is a link or not a plain file, and Crabitty never writes to such a file. `crab config
  reference` prints them." The
  settings window cannot save into such a file either;
- changed while the lines were being added: "The settings your config file does not mention yet
  were not added to it: it changed while they were being added. Open it again to add them."

`crab config reference` prints the whole of such a file for your system, and `crab config
reference --system linux`, `macos` or `windows` that of another ([crab](crab.md#the-config-file-crab-config-reference)).

**Layers.** A file for the whole computer is read first (`/etc/xdg/crabitty/config.toml` on
Linux and macOS, `%PROGRAMDATA%\crabitty\config.toml` on Windows) and your file is laid over it.
`local.toml` next to your file holds settings for this device only: it is laid over your file,
has the same form, and is never synced. Options given with `-o` on the command line come last,
each a key and a value written as in the file, for example `-o font.size=13`. Tables merge key
by key; lists and single values replace. An unknown key is reported as a warning and left out; a
wrong type or a value out of range rejects the whole file, and the settings before it stay in
force.

## Scrolling

Four settings on the "Clipboard and mouse" page decide how far the mouse wheel and a touchpad
scroll. Each takes effect at once.

| Setting | Default | In the scrollback, the History tab and the overview | In a program that uses the mouse | With a touchpad |
|---|---|---|---|---|
| "Lines per scroll step" (`mouse.scroll_lines`, 1 to 100) | 3 | each notch of the wheel scrolls this many lines | no effect on how many steps the program receives | no effect |
| "Wheel steps for mouse programs" (`mouse.program_scroll_steps`, 1 to 20) | 1 | no effect | each notch sends the program this many wheel steps | no effect |
| "Touchpad scroll speed" (`mouse.touchpad_scroll_speed`, 0.1 to 10) | 1 | no effect on the wheel | no effect on the wheel | multiplies how far the touchpad scrolls, everywhere |
| "Wheel acceleration (1 is off)" (`mouse.scroll_acceleration`, 1 to 10) | 1 | a quick turn of the wheel scrolls up to this many times farther | the same, in wheel steps | no effect |

A program that uses the mouse is one such as an editor, a pager that asked for the mouse, a coding
assistant or the terminal client (`crabitty attach`). A full-screen program that does not use the
mouse, such as a pager, may ask for arrow keys instead: it then gets one arrow key for each line,
and the settings apply to those lines as they do to the scrollback. A touchpad sends a program
that uses the mouse one wheel step for every three lines your fingers move, times the touchpad
speed, whatever "Lines per scroll step" says.

With acceleration above 1, notches up to about six a second go as far as without it. Faster
notches go farther, up to the value set at about thirty a second. A pause of a quarter of a second,
or turning the wheel the other way, starts again from the ordinary distance. Sideways scrolling
is never accelerated.

Three things follow from this:

- Wheel steps above 1 make every program that uses the mouse, editors and the terminal client
  included, move that many times farther for each notch.
- Acceleration is for mouse wheels only; a touchpad is not accelerated. macOS already speeds up a
  classic mouse wheel itself, so on a Mac acceleration comes on top of that.
- Holding Shift while you turn the wheel scrolls Crabitty's own scrollback, as before, also while a
  program uses the mouse.

Terminals differ in how many wheel steps they send a program for one notch: most send one, some
send three. If such programs scroll more slowly here than in the terminal you are used to, set
"Wheel steps for mouse programs" to 3.

## Status pills

"Status pills" on the page of the tab bar (`tabs.status_pills`) decides what the session's chip
and the items after it show. It takes effect at once.

| Choice | In the file | What the pills show |
|---|---|---|
| "Icons" (the default) | `"icons"` | a small picture, and a number where there is one; words only when something needs you |
| "Icons and words" | `"words"` | each picture with its full words, such as `· connected`, `15 agents` and `Audit on` |

[The status pills](sessions-gui.md#the-status-pills) lists the pictures. Whatever you choose, the
pills do not flicker, and holding the pointer over one says everything it stands for.

## Profiles

A profile is a `[profile.NAME]` table in the file. Each key in it overrides only itself: the
shell's `program`, `args`, `login`, `working_directory`, `env` and `term`, and `theme`,
`font_family`, `font_size`, `opacity`, `cursor_shape`, `scrollback_lines` and
`shell_integration`.

- `font_family`, `font_size` and `opacity` apply to a window opened with the profile: the window
  whose first pane starts with it. A tab opened with the profile in a window that is already open
  keeps that window's font and opacity. A change of these keys reaches the profile's open
  windows at once.
- `cursor_shape` applies to each pane of the profile, in any window, while the program in it has
  not chosen a cursor of its own.
- The shell keys, `scrollback_lines` and `shell_integration` apply to each pane that starts with
  the profile; a pane already running keeps what it started with.

## Which build you run

`crabitty --version` (and `crab --version`) prints the product, the version and the build, for
example `Crabitty 0.0.0 (build 3f2a9c1d07be)`. The build is the source commit it was built from,
with `-dirty` when the source had changes, or what a distribution build set, or `unknown`. On a
Mac the About panel shows the build after the version; the About window on Linux and Windows
shows the version only. The session daemon tells windows its build, with the build's time, so
that a window can tell an older session daemon from the installed program (see [An older session
daemon](#an-older-session-daemon)).
