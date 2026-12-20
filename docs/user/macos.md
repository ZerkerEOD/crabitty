# The window app on macOS

This page is about the macOS window app: what it is, what it does so far,
and what it does not do yet. It is written for Apple silicon Macs with macOS
13 or newer. The app has been run on GitHub's macOS 15 build machines (virtual
Macs with one screen); it has not yet been tried on a person's own Mac, so
read every "works" below as "works on those machines". Of what is newest on
this page, these have run there: signing without a certificate, a window that
becomes a session, the live upgrade, the command for starting at login,
sharing between accounts, and root's reach into another account's sessions.
The helper `crab` is in the signed app; only its help has been run from it.
On one Mac mini (macOS 27, over SSH, without opening a window) the live
upgrade of an app installed in Applications has run, and the command for
starting at login against a private home folder. Signing with a Developer
ID and the daemon really starting at a login have not been run; each part
says so.

## Getting it

The app is built by the project's macOS workflow and kept as a download of
that run (`Crabitty-macos-arm64-unsigned.zip`). Unzip it and move the app to
your Applications folder if you like. The app holds five programs in
`Contents/MacOS`: the launcher (what opens when you open the app), the window
app, the session daemon, the plugin tool, and `crab`, the helper you run
inside a pane ([crab](crab.md)). The bundled plugins are in
`Contents/Resources/plugins`.

### The first open: the app is not signed with a certificate

The app is signed ad hoc with the hardened runtime, but not with an Apple
developer certificate, and it is not notarised yet. On the first open from
the Finder, macOS's Gatekeeper refuses it and
says that Apple cannot check it for malicious software (on macOS 15 the dialog
offers only Done and Move to Bin). To open it anyway:

1. Try to open the app once, and close the dialog.
2. Open System Settings, then Privacy & Security, scroll down to the line
   about the app being blocked, and choose Open Anyway.
3. Open the app again and confirm.

macOS remembers that choice for this copy of the app. A new download asks
again. From a terminal you can also remove the download mark instead:
`xattr -dr com.apple.quarantine /path/to/the.app`. Only do this for a copy
you downloaded from the project's own workflow run.

## Every window is a session

As on Linux, every window you open keeps its programs in the session
daemon, from its first frame: another terminal, a script, or a
program that drives sessions finds it with `ls --json --panes`, reads it with
`capture`, types into it with `send`, adds tabs and splits with `new-tab` and
`split`, and closes it. See [Sessions in the GUI](sessions-gui.md) and
[Driving sessions from a program](driving-sessions.md).

- The first window starts the daemon when it is not
  running (it runs on after the last window closes).
- When the daemon cannot be started or reached, the window opens as an
  ordinary window with a notice that says why, and its shell works as usual.
- The shell of a session window carries the session and pane variables; the
  first shell of an ordinary window carries the window variable.
- Closing a session window asks Detach, Close or Close all, whether
  something runs or not, unless an answer was kept with "Do not ask again"
  (`sessions.on_close`, `sessions.on_idle_close`; see [Closing a
  window](sessions-gui.md#closing-a-window)). The question lists your other
  sessions once it has them: it waits up to two seconds for the list before
  it opens.
- An ordinary window can become a session without restarting anything in it
  ("Make This Window a Session", "Detach This Window", `crabitty promote`),
  as on Linux.
- Settings and data live in the same folders as on Linux
  (`~/.config`, `~/.local/share`, `~/.local/state`, `~/.cache`).
- Starting the app again while it runs (from a terminal or the Finder)
  opens a window of the running app, and `layout save`, `layout apply` and
  the other commands that need the running app reach it. macOS has no
  runtime folder (`XDG_RUNTIME_DIR`), so the app's socket for this, like
  the daemon's, is in a folder of its own under the
  state folder (`~/.local/state`), as on a Linux system without one.

## Keys

- Command is the shortcut key of the menu bar: Command+N a new window,
  Command+T a new tab, Command+D splits to the right, Shift+Command+D splits
  down, Command+W closes the pane, Shift+Command+W the window, Command+C and
  Command+V copy and paste, Command+A selects everything, Command+F finds,
  Command+= and Command+Minus change the text size, Control+Command+F
  fills the screen, Command+Q quits. A Command key the menu bar does not use
  reaches the program as Super.
- The menu bar's shortcuts follow your key bindings ([Keys](keys.md)): change
  or remove one in Settings or in `[keybinds]`, and the menu shows the new key
  once the configuration is read again. A key bound to `"none"` leaves its menu
  item without a shortcut, and the key goes to the terminal. Hide, Hide Others
  and Minimise keep their keys.
- The Help menu holds "Crabitty Help", which opens the help window (F1 on
  Linux and Windows).
- The window's title-bar buttons are the system's own, and the system gives
  them no tooltips.
- Option works as it does everywhere on macOS: it types the other characters
  of your keyboard layout (Option+E then E types é, Option+F types ƒ). When
  Option types nothing (Option with an arrow key, for example), the program
  receives the key with Alt.
- To make Option send Escape and the key instead (Meta, as Alt does on
  other systems), set `window.option_as_meta` to `"left"`, `"right"` or
  `"both"`, in the configuration file or on the Window page of the
  settings. A key pressed with such an Option key never starts an accent
  and never types a character of the layout; the other Option key keeps
  doing that.
- Control+click counts as a right-click. In the overview, Command+Backspace
  ends the session or closes what the selected row names.
- Dead keys and input methods (Japanese, Chinese, Korean and the rest) go
  through the macOS text system: the text being composed shows in the
  terminal until you choose it. This is written but has not been tried with
  a real input method yet.

## Settings, themes and the look of the window

- Settings… in the application menu (Command+comma) opens the settings
  window: the pages on the left, a search field on top, and each setting
  with where its value comes from, its control and Reset. A change is
  written to your configuration file at once and every window follows.
  Key bindings have a page of their own ([Keys](keys.md)); profiles and the
  environment are edited in the file (the row opens it). Only the settings
  that do something on macOS are shown: "Option keys as Meta" is here, and
  "Backdrop material", which only Windows uses, is not ([Settings and the
  config file](settings.md)).
- Choose Theme… (in the application menu and on the theme's row of the
  settings) opens the theme chooser: every theme with its colours, sample
  output in the selected theme, a line when some of its colours are hard to
  read on its background, and the switch that follows the system's dark and
  light mode. It also sets the window style, the background opacity and the
  minimum contrast.
- `window.style = "glass"`, or `window.opacity` below 1, makes the window
  see-through; with glass, or with `window.blur`, what is behind it is
  blurred by the system. The title bar stays the system's. More Opaque and
  More Transparent in the command palette change the opacity a step at a
  time.

## Windows from last time, layouts, dropping, full screen

- With `restore.after_crash` or `restore.after_quit` set, the app keeps a
  record of its windows (in the state folder, as on Linux) and the next
  start brings them back or asks first in a bar at the top of the window,
  as the settings say; the Window menu has the command that brings them
  back by hand. Windows come back with their tabs, splits and folders, at
  their size, zoomed or in full screen as they were, and, with
  `restore.placement = "full"`, at their place on the screen when that
  screen is still there. When the app restores without asking, its first
  window is the first window of last time.
- With `restore.persist_scrollback`, an ordinary window that comes back
  shows the text it had above the new prompt, as on Linux; while new
  windows are kept running it comes back as a session, with that text
  above the session's first prompt. The text is written at most once a
  minute, so the last minute before a crash may be missing.
- Layout files work as on Linux: `layout apply` and `layout save` reach the
  running app, and a window that opens in a project folder with a layout
  file offers it in a bar ([Layouts](layouts.md)). A layout file names a
  screen as `display-` and the screen's number, as `layout save` writes it;
  a workspace (a Space) cannot be chosen by an application on macOS and is
  reported as not applied.
- Files dragged onto a window are typed as their paths, quoted for the
  shell; dragged text is pasted.
- Control+Command+F or the green button fills the screen.

## Plugins, pages and notifications

- Plugins run in the window app too, as on Linux, unless running plugins is
  turned off (`plugins.enabled`). The plugins that come with the app are in
  the app itself. Plugins… in the application menu opens the Plugins
  window: one card per plugin with its switch, what it is doing, Restart
  when it stopped, its settings, its permissions (with Revoke), the last
  lines of its log and its folder, and Install from File… for a plugin
  package. A plugin that asks to be installed shows what it may do first;
  the Install button waits a moment before it can be pressed.
- A plugin's own windows (lists, forms and text) open as windows of the
  app, with the plugin's name and where it comes from at the top. In a
  list, click a row to select it and click it again to open it. When a
  plugin asks for a file, the system's open or save panel slides down from
  the front window and shows the plugin's name; the app's other windows
  and its menus stay usable while it is open.
- Plugins allowed to manage windows can open a window, give a window its
  size, its screen, its position and whether it is zoomed or in full
  screen, bring back the windows from last time, and open and save your
  layouts, as on Linux; the bundled Layouts plugin does this from the
  command palette. macOS does not let an application choose a Space, so a
  plugin that asks for a workspace is told it was not done. Full screen
  takes a moment, as with the green button. This has run on the build
  machines, which have one screen; placing a window on a second screen has
  not been tried.
- The audit log's history opens as a tab of the window, as on Linux;
  Record This Pane and the record list are in the command palette.
- Pair a Device…, Pair with a Host…, Devices…, Services… and Settings
  Sync… are in the Shell menu and open a window each.
- Move Pane to New Tab, Move Pane to Tab…, Move Pane to Window… and Move
  Tab to Window… are in the Shell menu as well as in the right-click menus;
  an item that cannot run now is greyed, and holding the pointer over it
  says why. A tab dragged off its row follows the pointer as a small
  picture with its title, and goes into the window you drop it on or
  becomes a window of its own (see
  [Moving panes and tabs](sessions-gui.md#moving-panes-and-tabs)). The
  drag itself has not been tried on a person's Mac: the build machine
  cannot move the real pointer, so its tests begin with the mouse events
  and then call what the system's drag would call.
- Import Theme… opens the system's open panel as a sheet of the window it
  was chosen in; Install from File… in the Plugins window does the same
  there.
- Notifications go to Notification Centre. The first one makes macOS ask
  whether the app may show notifications; you can change the answer in
  System Settings, Notifications. This has only run on the build
  machines, where macOS refused notifications from the app, which is not
  signed, and nothing was shown; whether a signed app is allowed them has
  not been tried. When the app is not started from its bundle, the Dock
  icon bounces instead.
- Errors that the app would otherwise only write to its standard error,
  which nobody sees when it is started from the Finder, show as the
  window's notice; when the app cannot open its first window it says why
  in an alert.

## The daemon on macOS

- **Live upgrade.** `crabitty sessiond --upgrade` hands the running daemon's
  sessions and running programs to the newly installed version, as on Linux
  ([The session daemon](daemon.md#live-upgrade)). After a live upgrade launchd
  no longer lists the daemon as its job; the daemon keeps running. An
  application installed in Applications by another administrator account can
  be upgraded live, because the daemon trusts the same accounts it trusted
  when it started. A program that was already running before the upgrade is
  shown with its exit code when it ends, because macOS reports the exit of a
  process that is not the daemon's child. This has run on the build
  machines, also for a daemon that launchd started.
- **Updating from source.** `just install-user-macos` (`scripts/macos/install.sh`)
  offers the same live upgrade when a daemon of your account is running, as
  the Linux install script does ([Updating](install.md#updating)): it asks
  "Update it now? Your sessions keep running. [y/N]" in a terminal, and
  `UPGRADE_DAEMON=1` or `UPGRADE_DAEMON=0` answers for it. A session window
  of an older daemon offers the update too ([An older session
  daemon](settings.md#an-older-session-daemon)).
- **Starting at login.** `crabitty sessiond --at-login on` writes the daemon's
  agent into `~/Library/LaunchAgents` with `RunAtLoad` set, so launchd starts
  the daemon at your next login ([Starting at login](daemon.md#starting-at-login)).
  On the build machines the command wrote and removed the agent in a private
  home folder; the daemon starting at a real login has not been tried.
- **Root.** Root can run a daemon of its own on macOS. Its folders are under
  `/private/var/root`, its system config file is
  `/private/etc/xdg/crabitty/config.toml`, and it is always started directly,
  never as a login item. Panes of root's daemon get `HOME=/private/var/root`.
  Root reaches other accounts' sessions as on Linux, but finds another
  account's daemon only in its default folders under that account's home
  ([Sharing](sharing.md#root)). Both have run on the build machines: a daemon
  of root's own, and root listing another account's sessions, typing into one
  and reading its screen.

## What the macOS app does not have yet

- An app signed with an Apple developer certificate and notarised. Until then
  Gatekeeper asks on the first open, as described above.

What stays different from Linux, and why:

- A workspace (a Space) cannot be chosen: macOS does not let an application
  put a window on a Space, so layouts and plugins never choose one.
- An install from source carries no bundled plugins (the app bundle has
  them), so `crab audit` there finds no audit log program.
