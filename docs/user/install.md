# Installing on Linux from source

This page is about Linux. For macOS see [macOS](macos.md), and for Windows, with its installer,
see [Windows](windows.md).

`just install-user` builds the release binaries and installs a working copy into `~/.local`:
launcher, the `crab` helper, the programs the launcher starts, bundled plugins, desktop entry, icon, the session daemon's systemd user
unit and the terminfo entry. Nothing needs root and nothing outside the prefix is touched,
except the terminfo entry (below).

```sh
just install-user                       # into ~/.local
PREFIX=/opt/crabitty just install-user  # another prefix (must be writable)
DESTDIR=/tmp/pkg PREFIX=/usr just install-user   # stage a package
just uninstall-user                     # same PREFIX and DESTDIR as the install
```

Both recipes run `scripts/install-linux.sh`; it takes its names from the brand constants
(`crates/brand/src/lib.rs`). `NO_BUILD=1` skips the build and `BIN_DIR` names where the built
binaries are (default: the cargo target directory's `release`).

## What goes where

| Path (under `<prefix>`, default `~/.local`) | What |
|---|---|
| `bin/crabitty` | The launcher. Put `<prefix>/bin` on `PATH` to run it from a shell. |
| `bin/crab` | The helper commands: plugins, the audit log's checks, themes, the terminal description ([crab](crab.md)). |
| `lib/crabitty/crabitty-gui`, `crabitty-session`, `crabitty-plugin` | Helpers the launcher starts; not run by hand. |
| `lib/crabitty/plugins/<id>/` | The bundled plugins (SSH manager, agents, audit log, repositories, layouts, notification channels). |
| `share/applications/io.zerkersec.Crabitty.desktop` | Desktop entry. `Exec=` names the installed launcher by its full path. |
| `share/metainfo/io.zerkersec.Crabitty.metainfo.xml` | AppStream description for software centres. |
| `share/icons/hicolor/512x512/apps/io.zerkersec.Crabitty.svg` | Icon for 64 pixels and up. Also `16x16`, `22x22`, `24x24`, `32x32` and `48x48/apps/` (each with its `@2` directory) with a simpler drawing for small sizes, and `symbolic/apps/…-symbolic.svg` for panels. |
| `share/systemd/user/crabitty-sessiond.service` | The daemon's systemd user unit, installed but **not enabled**. For a prefix that ends in `/.local` (yours, or another home's when staging with `DESTDIR`) it goes here, where systemd looks for a home's units; for any other prefix it goes to `lib/systemd/user/`. `SYSTEMD_USER_DIR` names another folder. |
| `~/.terminfo/x/xterm-crabitty` | The terminfo entry, compiled with `tic` (for another prefix or with `DESTDIR`: `<prefix>/share/terminfo`). |

Your settings, sessions and data live elsewhere (`~/.config/crabitty`,
`~/.local/share/crabitty`, `~/.local/state/crabitty`) and neither recipe touches them.

## After installing

- The launcher entry appears in the application menu; the window uses the app id
  `io.zerkersec.Crabitty` on Wayland and as its X11 `WM_CLASS`, so the dock shows the icon and
  groups the windows.
- The daemon starts on demand, through the installed unit, so it runs in a control group of
  its own and not in that of the window or command that started it. Without the unit file
  (another install, or one you removed) it starts as a temporary systemd unit, and without a
  systemd user manager as a separate process. `crabitty sessiond --start` starts it by hand
  and says which way was used.
- To start it at login as well: `crabitty sessiond --at-login on` (or "Start at login" in the
  settings). It enables the installed unit in your user manager. When your last login ends, the user manager stops it and its sessions become dormant, unless
  lingering is on (`loginctl enable-linger`). See [The session daemon](daemon.md).
- Without `tic` (ncurses) the terminfo entry is skipped and shells get `TERM=xterm-256color`.

## Updating

Run `just install-user` again. Each program is put in place by a rename, so a program that is
running keeps the file it started with, and one that starts meanwhile never finds a half-written
file.

When a session daemon of your account is running, it goes on running the program it was
started with. The script then says "A session daemon is running for this account; it goes on
running the program it was started with until it is updated." and asks "Update it now? Your
sessions keep running. [y/N]". Answering `y` runs `crabitty sessiond --upgrade` ([Live
upgrade](daemon.md#live-upgrade)) and then says "The session daemon was updated; your sessions
kept running." or, with the reason before it, "The session daemon was not updated and goes on
serving your sessions." Any other answer prints the command to run later. The script never
stops the daemon or ends a session.

`UPGRADE_DAEMON=1 just install-user` updates the running daemon without asking, and
`UPGRADE_DAEMON=0` never does (it only prints the command). Without `UPGRADE_DAEMON`, the
script asks only when it runs in a terminal. With `DESTDIR` set (staging a package) it neither
asks nor updates anything.

Crabitty itself, when it was running during the install, keeps running the old program: each
window it opens from then on says "Restart Crabitty to use the update." Quit it and start it
again. If you keep the old daemon running, a session window offers to update it ([Settings and
the config file](settings.md#an-older-session-daemon)).

## Bundled plugins

Every helper looks for bundled plugins in `<its own directory>/plugins`, then
`<prefix>/lib/crabitty/plugins`, then `<prefix>/share/crabitty/plugins`, and uses the first that
exists. The install script lays them out in `<prefix>/lib/crabitty/plugins/<id>/` (manifest
plus executable or component), replacing that directory on every install. A copy installed by
hand with the plugin executables loose in `lib/crabitty/` (no `plugins/` directory) has no
bundled plugins: run `just install-user` over it, or `just uninstall-user` first to clear the
loose files.

## Removing

`just uninstall-user` removes the launcher, `lib/crabitty/` with everything in it, the desktop
entry, metainfo, icons, the user unit and the compiled terminfo entry. If you enabled the unit,
it reminds you to `systemctl --user disable` it. A terminfo entry you installed yourself into
`~/.terminfo` is removed as well.
