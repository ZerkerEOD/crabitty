# Installing on Linux from source

`just install-user` builds the release binaries and installs a working copy into `~/.local`:
launcher, helpers, bundled plugins, desktop entry, icon, the session service's systemd user
unit and the terminfo entry. Nothing runs as root and nothing outside the prefix is touched,
except the terminfo entry (below).

```sh
just install-user                       # into ~/.local
PREFIX=/opt/hermitty just install-user  # another prefix (must be writable)
DESTDIR=/tmp/pkg PREFIX=/usr just install-user   # stage a package
just uninstall-user                     # same PREFIX and DESTDIR as the install
```

Both recipes run `scripts/install-linux.sh`; it takes its names from the brand constants
(`crates/brand/src/lib.rs`). `NO_BUILD=1` skips the build and `BIN_DIR` names where the built
binaries are (default: the cargo target directory's `release`).

## What goes where

| Path (under `<prefix>`, default `~/.local`) | What |
|---|---|
| `bin/hermitty` | The launcher. Put `<prefix>/bin` on `PATH` to run it from a shell. |
| `lib/hermitty/hermitty-gui`, `hermitty-session`, `hermitty-plugin` | Helpers the launcher starts; not run by hand. |
| `lib/hermitty/plugins/<id>/` | The bundled plugins (SSH manager, agents, audit log, notification channels, e-mail). |
| `share/applications/io.zerkersec.Hermitty.desktop` | Desktop entry. `Exec=` names the installed launcher by its full path. |
| `share/metainfo/io.zerkersec.Hermitty.metainfo.xml` | AppStream description for software centres. |
| `share/icons/hicolor/scalable/apps/io.zerkersec.Hermitty.svg` | Icon, and `symbolic/apps/…-symbolic.svg` for panels. |
| `share/systemd/user/hermitty-sessiond.service` | The background session service's user unit, installed but **not enabled** (for another prefix: `lib/systemd/user/`). |
| `~/.terminfo/x/xterm-hermitty` | The terminfo entry, compiled with `tic` (for another prefix or with `DESTDIR`: `<prefix>/share/terminfo`). |

Your settings, sessions and data live elsewhere (`~/.config/hermitty`,
`~/.local/share/hermitty`, `~/.local/state/hermitty`) and neither recipe touches them.

## After installing

- The launcher entry appears in the application menu; the window uses the app id
  `io.zerkersec.Hermitty` on Wayland and as its X11 `WM_CLASS`, so the dock shows the icon and
  groups the windows.
- The session service starts on demand. To start it at login instead:
  `systemctl --user enable --now hermitty-sessiond.service` (and `loginctl enable-linger` to
  keep sessions after you log out). See [The session daemon](daemon.md).
- Without `tic` (ncurses) the terminfo entry is skipped and shells get `TERM=xterm-256color`.

## Bundled plugins

Every helper looks for bundled plugins in `<its own directory>/plugins`, then
`<prefix>/lib/hermitty/plugins`, then `<prefix>/share/hermitty/plugins`, and uses the first that
exists. The install script lays them out in `<prefix>/lib/hermitty/plugins/<id>/` (manifest
plus executable or component), replacing that directory on every install. A copy installed by
hand with the plugin executables loose in `lib/hermitty/` (no `plugins/` directory) has no
bundled plugins: run `just install-user` over it, or `just uninstall-user` first to clear the
loose files.

## Removing

`just uninstall-user` removes the launcher, `lib/hermitty/` with everything in it, the desktop
entry, metainfo, icons, the user unit and the compiled terminfo entry. If you enabled the unit,
it reminds you to `systemctl --user disable` it. A terminfo entry you installed yourself into
`~/.terminfo` is removed as well.
