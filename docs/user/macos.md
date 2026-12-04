# The window app on macOS

This page is about the macOS window app: what it is, what it does so far,
and what it does not do yet. It is written for Apple silicon Macs with macOS
13 or newer. The app has been run on GitHub's macOS 15 build machines (virtual
Macs with one screen); it has not yet been tried on a person's own Mac, so
read every "works" below as "works on those machines".

## Getting it

The app is built by the project's macOS workflow and kept as a download of
that run (`Crabitty-macos-arm64-unsigned.zip`). Unzip it and move the app to
your Applications folder if you like. The app holds four programs in
`Contents/MacOS`: the launcher (what opens when you open the app), the window
app, the background session service, and the plugin tool.

### The first open: the app is not signed

The app is not signed with an Apple developer certificate and not notarised
yet. On the first open from the Finder, macOS's Gatekeeper refuses it and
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

As on Linux, every window you open keeps its programs in the background
session service, from its first frame: another terminal, a script, or a
program that drives sessions finds it with `ls --json --panes`, reads it with
`capture`, types into it with `send`, adds tabs and splits with `new-tab` and
`split`, and closes it. See [Sessions in the GUI](sessions-gui.md) and
[Driving sessions from a program](driving-sessions.md).

- The first window starts the background session service when it is not
  running (it runs on after the last window closes).
- When the service cannot be started or reached, the window opens as an
  ordinary window with a notice that says why, and its shell works as usual.
- The shell of a session window carries the session and pane variables; the
  first shell of an ordinary window carries the window variable.
- Closing a window where nothing runs ends its session without a question
  (`sessions.on_idle_close`); closing one where a program runs asks as
  `sessions.on_close` says.
- Settings and data live in the same folders as on Linux
  (`~/.config`, `~/.local/share`, `~/.local/state`, `~/.cache`).

## Keys

- Command is the shortcut key of the menu bar: Command+N a new window,
  Command+T a new tab, Command+D splits to the right, Shift+Command+D splits
  down, Command+W closes the pane, Shift+Command+W the window, Command+C and
  Command+V copy and paste, Command+A selects everything, Command+F finds,
  Command+= and Command+Minus change the text size, Control+Command+F
  fills the screen, Command+Q quits. A Command key the menu bar does not use
  reaches the program as Super.
- Option works as it does everywhere on macOS: it types the other characters
  of your keyboard layout (Option+E then E types é, Option+F types ƒ). When
  Option types nothing (Option with an arrow key, for example), the program
  receives the key with Alt. There is no setting yet to make Option send
  Escape and a letter (Meta) instead.
- Dead keys and input methods (Japanese, Chinese, Korean and the rest) go
  through the macOS text system: the text being composed shows in the
  terminal until you choose it. This is written but has not been tried with
  a real input method yet.

## Windows from last time, dropping, full screen

- With `restore.after_crash` or `restore.after_quit` set, the app keeps a
  record of its windows (in the state folder, as on Linux) and the next
  start brings them back or asks first, as the settings say; the Window menu
  has the command that brings them back by hand. Windows come back with
  their tabs, splits and folders, and zoomed or in full screen as they were,
  but at the configured size and not at the place on the screen they had.
- Files dragged onto a window are typed as their paths, quoted for the
  shell; dragged text is pasted.
- Control+Command+F or the green button fills the screen.

## What the macOS app does not have yet

Compared with the Linux app, the macOS window app does not have yet:

- a settings window (the application menu opens the configuration file in
  your editor instead), the theme chooser, and the Plugins page;
- plugins in the window (the plugins the background session service runs do
  run);
- layout files (`layout apply` and the layout file a project folder offers);
- the text a window had before it closed, shown again when it comes back;
- windows put back at their place on the screen;
- turning an ordinary window into a session (`promote`);
- notifications in Notification Centre;
- pairing, devices and the other management pages;
- a login item that starts the background session service when you log in;
- a signed and notarised app.
