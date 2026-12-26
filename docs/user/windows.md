# Crabitty on Windows

This page is about Crabitty on Windows: how to install it, the programs it puts on your computer,
how the session daemon keeps your panes there, and what Windows does differently. It is written
for Windows 10 version 1809 or later and Windows 11, on 64-bit x86 computers.

Most of what this page describes has run only on the project's build machines (Windows Server
2022, without a person at a desktop). Where a part has not run even there, the page says so.
Nothing on this page has been tried on a person's own Windows desktop.

## Installing

The project's Windows workflow builds two packages of the same programs, kept as downloads of
that run: an installer (`crabitty-<build>-windows-x64.msi`) and a zip
(`crabitty-<build>-windows-x64.zip`). Neither needs administrator rights: both install for your
account only.

- **The installer.** Open the `.msi`. It installs into `%LOCALAPPDATA%\Programs\Crabitty`, adds
  that folder to your account's `PATH`, so that `crabitty` and `crab` work in any console you
  open afterwards, and adds a Start menu entry.
- **The zip.** Unzip it, open PowerShell in the unzipped folder and run
  `powershell -ExecutionPolicy Bypass -File .\install.ps1`. It copies the programs to the same
  folder, adds it to your `PATH` and adds the Start menu entry, as the installer does. It is the
  way to install that never needs the Windows Installer.

On Windows Server the system refuses the installer for an account without administrator rights
(Windows Installer error 1625, "This installation is forbidden by system policy") unless an
administrator allows it; use the zip there. A run on a Windows Server build machine showed that
refusal, and the installer went through for such an account on desktop Windows 11.

To update, install a newer package the same way: a newer installer replaces the older one, and
`install.ps1` run from a newer folder replaces the programs. If the daemon is running, it moves to
the new programs by a live upgrade, and your sessions keep running. Each build keeps its helper
programs and bundled plugins in a folder named after the build, beside `crabitty.exe`, so an
update never overwrites the files of a daemon that is still running.

Run `install.ps1` again from the same folder to repair the installed programs; what is running
keeps running. If a file cannot be replaced because another program holds it, nothing is changed
and the script names the file.

To remove Crabitty, remove it in Settings, Apps (for the installer), or run `uninstall.ps1` in
`%LOCALAPPDATA%\Programs\Crabitty` (for the zip). Either way, starting at login is turned off and
the daemon is stopped, which ends its sessions. Your settings and data stay where they are.

Until signing is in place, Windows may warn that the publisher is unknown when you open the
installer or a program. See the [code signing policy](../../CODE_SIGNING.md).

On a build machine the installer has been run from an administrator's account: installing,
updating while a session runs (the session's program kept running), starting at login and
removing. An account without administrator rights has also installed, updated and removed it
there (on desktop Windows 11), and has run the zip's two scripts (on Windows Server).

## The programs

The install folder holds:

| Program | What it is |
|---|---|
| `crabitty.exe` | The window program. Opening Crabitty from the Start menu runs it. |
| `crabitty.com` | The console version of the same launcher. |
| `crab.exe` | The helper commands: plugins, the audit log's checks, themes ([crab](crab.md)). It is a console program, so a console window waits for it and shows what it prints. |
| `<build>\crabitty-session.exe` | The session daemon and the commands that talk to it. |
| `<build>\crabitty-pane-host.exe` | The helper program that keeps one pane (see below). |
| `<build>\crabitty-plugin.exe` | The plugin tool `crab plugin` runs. |
| `<build>\plugins\` | The bundled plugins. |

Typing `crabitty` in a console runs `crabitty.com`, because Windows looks for `.com` before
`.exe`: commands print their output in that console, and the console waits for them. Starting a
window from a console opens it apart from that console, which returns at once.

Settings are in `%APPDATA%\crabitty\config.toml`. Data, state and caches are in
`%LOCALAPPDATA%\crabitty`, in the folders `data`, `state` and `cache`. The settings window shows
only what does something on Windows: "Backdrop material" (`window.backdrop`) is here, and "Login
shell" and "Option keys as Meta" are not ([Settings and the config file](settings.md)).

Times are shown in the computer's own time zone, with daylight saving time, as on Linux and
macOS: the times of layout files in the `layout` commands, the list of programs that control a
session, the audit log's pages, when a plugin was given a permission, when a token ends, the
in-terminal client's list of programs, the status bar's clock, and the `time_window` conditions
of notification rules with `tz = "local"`.

## Sessions and the daemon

Windows has the same sessions as Linux and macOS: the session daemon keeps your panes' programs
running while no window shows them, and you reattach from a window or a console
([Sessions in the GUI](sessions-gui.md), [Sessions from a terminal](sessions-terminal.md)). It
serves a named pipe of your account instead of a socket. The pipe's name holds your account's
security identifier, and another account on the machine could make a pipe of that name first.
Your daemon then does not start and says that the name is taken; your windows and commands
never talk to such a pipe, because they check who serves it.

- **One helper process per pane.** On Windows a console lives only as long as the process that
  made it. So each pane is kept by a small helper program, `crabitty-pane-host.exe`, and that is
  what lets a pane move from a window to the daemon and survive a live upgrade of the daemon.
- **Upgrades.** A live upgrade (`crabitty sessiond --upgrade`, which the installer runs for you)
  carries every pane, but the helper process that keeps each pane's console stays at the version
  that started that pane until the pane ends. Panes started after the upgrade use the new
  version.
- **When the helper is missing.** If the helper program is missing from the install folder,
  panes still work but cannot be handed over: a window whose panes were not started by the helper
  cannot become a session, and says so.
- **A window that becomes a session.** "Make This Window a Session", "Detach This Window" and
  `crabitty promote` work as on Linux. Keys you type while the window is becoming a session are
  held by the window and reach the program once, in the order you typed them, as soon as the
  session shows the pane; if the move fails, they go to the window's own pane instead. If the
  daemon stops while a window is handing its panes over, the window notices and keeps its panes;
  if it cannot watch the daemon, it waits a minute before it does so.
- **Elevated windows.** A window run as administrator has a session daemon of its own, separate
  from your ordinary one, and that daemon shares nothing with other accounts. The daemon
  does not run as SYSTEM: started from that account, it says so and stops.
- **Starting at login.** `crabitty sessiond --at-login on` adds a value under your account's
  `Run` key that starts the daemon when you sign in; `off` removes it. It is refused when the
  command line would be longer than the 260 characters Windows runs; install Crabitty in a folder
  with a shorter path then. If you switched the entry off in Task Manager or in Settings, Apps,
  Startup, `crabitty sessiond --at-login status` says so ([The session daemon](daemon.md#starting-at-login)).
- **The in-terminal client.** `crabitty attach` in a console window (Windows Terminal, Command
  Prompt or PowerShell) shows the session in that console and returns the session's exit status.
  In a classic console window whose buffer is taller than the window, changing only the window's
  height is not noticed until the next redraw; Windows Terminal is not affected.
- **Sharing.** Another account on the same computer can be let into your sessions as on Linux
  ([Sharing sessions](sharing.md)). An administrator reaches other accounts' sessions only from
  an elevated prompt.

On a build machine these have run: panes kept by their helper, a live upgrade that keeps every
program, the in-terminal client's handling of its console (keys, resizing, giving the console
back), starting at login, and sharing between three accounts and an administrator. An elevated
window's own daemon and the daemon's refusal to run as SYSTEM have not yet been run.

## Windows, layouts and plugins

The Windows window has what the Linux window has: the windows from last time come back on their
monitor, at their place and size ([Restoring windows](restore.md#windows)); layout files are
applied and saved, and a project's layout file is offered in a bar ([Layouts](layouts.md));
plugins' windows and views open as they do on Linux ([The Plugins page](plugins.md)). On a build
machine with one virtual screen, windows came back at their places, the strip's tooltip showed,
and the rules of the project bar and of plugin windows' places ran; none of it has been seen on
a real desktop.

Tabs and panes move between windows as on Linux
([Moving panes and tabs](sessions-gui.md#moving-panes-and-tabs)). A tab dragged off its row is
followed by a small label with its title, and the pointer shows the move shape; it goes into the
window you drop it on, or opens as a new window where you let go outside every window. Escape
ends the drag and leaves the tab where it was.

## What Windows does differently, and why

- **No virtual desktops, no snapping.** Windows does not let an application put a window on a
  virtual desktop or snap it into a layout. So restoring, layout files and plugins never choose
  a workspace for a window, and never tile one; a layout file's workspace is reported as not
  applied.
- **Typed keys in recordings.** On Linux and macOS the terminal's echo of keys a program reads
  with echo on is left out of recordings and stored command output. Windows does not mark which
  output is echo, so on Windows those keys stay in recordings
  ([The audit log's history](audit-log.md#keys-a-program-echoes)).
- **Helper processes.** Each pane has a helper process, and after a live upgrade the helper of a
  pane that was already running stays at the old version until the pane ends, because the pane's
  console belongs to it.
- **Files are as private as your profile.** Crabitty does not check who owns its record of open
  windows or a project's layout file on Windows; it refuses links and junctions instead, and its
  files are as private as your profile's folders.
- **Who is attached, from an older daemon.** With a daemon of an older version, `crabitty access
  ls` cannot report accounts named only by a security identifier.

## What has not been tried

No part of this page has been tried on a person's own Windows desktop. In particular, only a
person at a Windows desktop can show:

- that signing in really starts the daemon, and how Windows marks the start-up entry when you
  switch it off in Task Manager;
- that mouse reports and Ctrl+Break reach a session shown in a console;
- that a window started from a console comes to the front;
- what Windows says about the unsigned installer.
