# The helper commands: `crab`

Crabitty has two commands you type. `crabitty` opens windows and drives sessions and the daemon.
`crab` is a short helper for everything else: managing plugins, checking the audit log, importing
a colour scheme as a theme, printing the terminal description for another computer, and printing
every setting and default key as a config file holds them. Every command and subcommand of
`crab` answers `--help`.

`crab` is installed beside `crabitty`: in `~/.local/bin` after `just install-user` on Linux, and
in the `bin` folder of the prefix after `scripts/macos/install.sh` on macOS. On Windows it is a
console program, so a console window waits for it and shows what it prints.

`crab` does nothing for sessions or the daemon. If you type a session command such as `crab ls`,
it tells you to use `crabitty ls` instead, and exits with status 2. A word it does not know is
answered with the nearest command it does know, also with status 2.

## Getting help

```
crab --help
crab help audit
crab plugin install --help
```

`crab --help` (or `crab -h`, or `crab help`) lists every command with an example. `crab help
COMMAND` and `crab COMMAND --help` show the help of one command, with all of its words.
`crab --version` prints the same version line as `crabitty --version`.

## Plugins: `crab plugin`

```
crab plugin list
```

Installs, updates and manages plugins. The commands are `list`, `info`, `install`, `update`,
`remove`, `enable`, `disable`, `grants`, `search`, `outdated`, `registry`, `sync`, `dev`,
`check`, `verify`, `pack` and `sign`; `crab plugin --help` says what each one does and what it
needs. For example, `crab plugin info io.zerkersec.audit-log` shows what the audit log may do,
and `crab plugin disable ID` turns a plugin off in the windows that are open. Writing and
signing your own plugin is described in the plugin pages.

## The audit log: `crab audit`

```
crab audit verify
crab audit scan-recordings --pattern 'hunter[0-9]+'
```

Checks the audit log offline, without a window or the daemon running. Without a folder, both of
the audit log's data folders are read: the one that holds what your windows recorded, and the one
that holds what the daemon recorded. A folder that does not exist yet is left out. On Linux and
macOS these are:

```
~/.local/share/crabitty/plugins/io.zerkersec.audit-log/data
~/.local/share/crabitty/plugins/io.zerkersec.audit-log/data@sessiond
```

On Windows they are under `%LOCALAPPDATA%\crabitty\data\plugins\io.zerkersec.audit-log\`.
`crab audit --help` prints the two folders of your account. You can also name folders, or an
export file, after the command.

- `crab audit verify` checks that each chain of records in the log is whole and that its
  signatures are good, and prints one result for each chain. `--pubkey HEX` (or
  `--pubkey-file FILE`) names the public key every signed record must carry, and
  `--anchor SEQ:HASH` names a checkpoint you noted outside the log, which the log must still
  hold. Both belong to one log, so with either of them name exactly one folder or export file.
  `--require-signed` counts a checkpoint without a signature as a break.
- `crab audit scan-recordings` reads every recording in those folders, checks it with today's
  redaction rules, and prints the file and line numbers where it finds text that a rule matches
  and that is not hidden, with the rule's name. It never prints that text and changes nothing.
  Add `--pattern` before each of your own patterns to look for those too.

Both exit with status 0 when nothing is found, 1 when something is (a break in the log, or text
that is not hidden), and 2 on a usage or read error. `crab audit verify` also exits with status 2
when neither data folder exists yet, because there is no log to check; `crab audit
scan-recordings` then says that no recordings were found and exits with status 0.

`crab audit` runs the audit log's own program, which comes with the bundled plugins. When that
program is not installed near `crab` (an install from source on macOS carries no plugins),
`crab` says so and exits with status 2.

## Themes: `crab theme import`

```
crab theme import Dracula.itermcolors --name dracula
```

Turns a colour scheme of another terminal into a theme file in the `themes` folder beside your
settings, then prints each file written and what could not be carried over. It reads iTerm2,
base16 and base24, Windows Terminal, kitty, Alacritty and Ghostty files. `--name` gives the
theme its name (lower-case words of letters and digits joined by `-`); without it the name comes
from the scheme or the file. A theme that already has the name is replaced only with `--force`.
How to choose a theme is described in [Themes](themes.md).

## The terminal description: `crab terminfo`

```
crab terminfo | ssh HOST -- tic -x -
```

Prints the terminal description (terminfo) of `xterm-crabitty`, which tells programs what this
terminal can do. Programs on another computer need it on that computer; the line above installs
it there for your account.

## The config file: `crab config reference`

```
crab config reference
crab config reference --system macos
```

Prints the reference config file: every setting written out as a comment beside its default
value, under the `[section]` it belongs to, with a line on what it does, then every default key
binding of a system and the actions that have no key. Without `--system` it is the file of the
system you run it on; `--system` takes `linux`, `macos` or `windows`. A system's file leaves out
the settings that do nothing there. Loaded as it is, it gives the default settings.

Your own config file holds the same lines: Crabitty adds the ones it lacks, as comments, when it
opens the file for you or saves a setting into it, and never changes a line of yours (see
[Settings and the config file](settings.md#the-config-file)). Another word after `config`, or
another value of `--system`, is refused with status 2.

## The old spellings

The commands `crab` replaces keep working, so nothing is lost where `crab` is not installed:

| With `crab` | Also works |
|---|---|
| `crab plugin COMMAND` | `crabitty +plugin COMMAND` |
| `crab theme import FILE` | `crabitty +import-theme FILE` |
| `crab terminfo` | `crabitty +terminfo` |
| `crab audit verify FOLDER` | the audit log's program, run by its full path: `~/.local/lib/crabitty/plugins/io.zerkersec.audit-log/bin/audit-log verify FOLDER` after `just install-user` |
| `crab audit scan-recordings FOLDER` | the same program with `scan-recordings FOLDER` |

The audit log's program differs in one way: it needs the folders named, while `crab audit` reads
both data folders when you name none.
