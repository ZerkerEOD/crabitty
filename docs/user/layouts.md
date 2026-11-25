# Layout files

A layout file describes windows, their tabs and the panes in each tab: where the windows go,
which folder each pane starts in and which program it runs.

This page describes the format of the file and the commands that work on layout files without
opening a window: listing your layouts, checking what a layout would do, and trusting a file.
Applying and saving a layout are not built yet; see [Commands](#commands).

## An example

```toml
# Two windows for working on one project.
version = 1

[[window]]
session = "api"          # the window belongs to this session
if_exists = "attach"     # "attach", "fail" or "new"
profile = "default"      # for every pane of this window
cwd = "~/src/api"        # for every pane of this window
workspace = 2            # a number or a name
monitor = "DP-1"
size = [120, 40]         # columns, rows
state = "normal"         # "normal", "maximized" or "fullscreen"
focus = true

[[window.tab]]
name = "edit"
focus = true

[[window.tab.pane]]
name = "left"
run = ["just", "watch"]  # the program and its arguments, one string each
focus = true

[[window.tab.pane]]
split = "right"          # "right", "down", "left" or "up"
of = "left"              # the pane to split; without it, the pane before
ratio = 0.4              # the new pane's share, from 0.1 to 0.9
cwd = "~/src/api/docs"

[[window.tab.pane]]
split = "down"
of = "left"

[[window.tab]]
name = "logs"

[[window.tab.pane]]
run = ["journalctl", "--user", "--follow"]

[[window]]
workspace = "notes"
state = "maximized"
cwd = "notes"
```

## Where layout files live

Your own layouts are the files `NAME.toml` in the folder `layouts` of the configuration folder,
for example `~/.config/crabitty/layouts/work.toml`. `NAME` is 1 to 64 letters, digits, `.`, `_`
or `-`. Other files in that folder are ignored.

A layout file can also live anywhere else, for example in a project's folder. The only
difference in the format is how a relative folder is read; see [Folders](#folders).

## The file

A layout file is a TOML file in UTF-8.

- `version = 1` is required.
- Each window is a `[[window]]` table. A file needs at least one.
- Each tab of a window is a `[[window.tab]]` table below that window. A window without one has
  one tab.
- Each pane of a tab is a `[[window.tab.pane]]` table below that tab. A tab without one has one
  pane.

A key that is not listed on this page is an error, and so is a key that is given twice. Nothing
in the file is expanded: there are no variables and no wildcards, and a file cannot include
another file or set environment variables.

## Windows

| Key | Value | Meaning |
|---|---|---|
| `session` | a name of 1 to 64 letters, digits, `.`, `_` or `-` | The session the window belongs to. Without it the window is a plain window. |
| `if_exists` | `"attach"`, `"fail"` or `"new"` | What happens when the session exists already: attach to it, stop, or create a session under another name. Without the key it is `"attach"`. Allowed only next to `session`. |
| `profile` | a profile's name | The profile of every pane of the window that names none. |
| `cwd` | a folder | The folder of every pane of the window that names none. |
| `workspace` | a whole number from 1, or a name | The workspace the window opens on. |
| `monitor` | a name such as `"DP-1"` | The monitor the window opens on. |
| `size` | `[columns, rows]` | The window's size in character cells: 2 to 4096 columns and 1 to 4096 rows. |
| `state` | `"normal"`, `"maximized"` or `"fullscreen"` | How the window is shown. |
| `focus` | `true` or `false` | The window that has the focus at the end. At most one window can say `true`. |

A workspace or monitor name is 1 to 128 letters, digits, `_`, `.`, `:`, `+` or `-`.

## Tabs

| Key | Value | Meaning |
|---|---|---|
| `name` | a name | The tab's title. |
| `focus` | `true` or `false` | The tab that is in front in its window. At most one tab of a window can say `true`. |

## Panes

| Key | Value | Meaning |
|---|---|---|
| `name` | a name | The pane's name. No two panes of a tab can have the same name. |
| `cwd` | a folder | The folder the pane starts in. |
| `profile` | a profile's name | The pane's profile. |
| `run` | a list of strings | The program the pane runs, and its arguments. Without it the pane runs the profile's shell. |
| `focus` | `true` or `false` | The pane that has the focus in its tab. At most one pane of a tab can say `true`. |
| `split` | `"right"`, `"down"`, `"left"` or `"up"` | The side of an earlier pane on which this pane is made. |
| `of` | the name of an earlier pane of the tab | The pane that is split. Without it, it is the pane just before this one. |
| `ratio` | a number from 0.1 to 0.9 | The share of the split that this pane takes. Without it the two panes share equally. |

The first pane of a tab fills the tab and cannot have `split`, `of` or `ratio`. Every later pane
needs `split`.

The name of a tab, a pane or a profile is 1 to 64 bytes and holds no control character and no
character that changes the direction of text.

## Programs

`run` is a list with the program first and then its arguments, one string each:

```toml
run = ["make", "watch"]
```

The list is not read by a shell. A space inside a string stays inside that argument, and `$HOME`,
`*`, `|` and `&&` mean nothing. To run a shell command line, name the shell:

```toml
run = ["sh", "-c", "make && ./serve"]
```

A single string, such as `run = "make watch"`, is an error.

## Folders

`cwd` is a folder of 1 to 4096 bytes.

- A path that starts with `/` is used as it is.
- `~` is your home folder, and `~/src` is `src` in your home folder. `~` has this meaning only at
  the start.
- Any other path is relative. In one of your own layouts it starts at your home folder. In a
  layout file anywhere else it starts at the folder the file is in, so `cwd = "."` in a
  project's layout file is the project's folder.

A `..` in the path is kept as it is written.

## Limits

| What | Limit |
|---|---|
| Size of the file | 256 KiB |
| Windows in a file | 16 |
| Tabs in a window | 32 |
| Panes in a tab | 16 |
| Panes in a file | 128 |
| Panes with `run` in a file | 64 |
| Arguments in one `run` | 64 |
| Length of one argument | 4096 bytes |
| Length of a folder | 4096 bytes |
| Length of a session, tab, pane or profile name | 64 bytes |
| Length of a workspace or monitor name | 128 bytes |

A file that breaks a rule is refused as a whole. Each error names the file, the line and the
column, the window, tab and pane, and the rule. At most twenty errors are reported for a file.

## Commands

```sh
crabitty layout list
crabitty layout apply work --check
crabitty layout apply ./layout.toml --check
crabitty layout trust ./layout.toml
```

| Command | What it does |
|---|---|
| `layout list [--json]` | Lists your own layouts, each with its number of windows, panes and programs. A file with an error is listed with its first error. |
| `layout apply NAME\|PATH --check [--json]` | Reads the layout and prints what applying it would do. It opens nothing and starts nothing. |
| `layout trust PATH [--hash HEX]` | Shows what the file would do and asks whether you trust it. With `--hash` it records the trust without asking, if the file has exactly that SHA-256. |
| `layout trust --list [--json]` | Lists the files you trust: when each was trusted, its SHA-256 and its path. |
| `layout forget PATH` | Takes one file out of that list. |
| `layout forget --all` | Removes the whole list. |

`NAME` is one of your own layouts. A word with a `/` in it, or one that ends in `.toml`, is a
path: `work` is your layout `work`, and `./work` and `work.toml` are files in the current
folder.

`crabitty layout --help` prints the usage and does nothing else.

Not built yet: `layout apply` without `--check`, and `layout save`. Both answer with one
sentence and exit with code 5; they read no file and change nothing.

### What a check prints

For the file `/home/u/src/api/layout.toml` with this content:

```toml
version = 1

[[window]]
session = "api"
cwd = "."

[[window.tab]]

[[window.tab.pane]]
name = "left"
run = ["just", "watch"]

[[window.tab.pane]]
split = "right"
cwd = "docs"
```

`crabitty layout apply /home/u/src/api/layout.toml --check` prints:

```text
Layout file  /home/u/src/api/layout.toml
SHA-256      8cbfc6cf7bbb59c95abc65f9bd2178d890b0b005add21c7b6d2a0688e6858921
This file is not one of your own layouts. If you trust it, applying it will:

  open 1 window with 2 panes
  create session "api"
  start 1 program:
    1. "just" "watch"  (found: /usr/bin/just)
       in /home/u/src/api  the default profile
  open shells in:
    /home/u/src/api/docs  (1 pane)

Nothing else is run. If the file changes you are asked again.
```

Every program is listed with each of its arguments in quotes, the folder it would start in and
its profile. `found:` is the file that the program's name leads to on the `PATH` of the shell
you run the check in; a name that leads nowhere is marked `not found on PATH`. Lines for
profiles, workspaces, monitors and maximized or full-screen windows follow when the file names
any.

A check reads the file and looks program names up, and that is all. It does not test whether
the folders, profiles, workspaces or monitors exist.

Text that comes from the file or from its path is never printed raw. A control character, an
invisible character or one that changes the direction of text is printed as `\u{…}`, and a
path that holds one, or a space, a quote, a backslash or a parenthesis, is printed in quotes.

### Trusting a file

Your own layouts need no trust. Any other layout file can start programs, so it must be trusted
first, and `layout trust` is where you say so. Nothing applies a layout in this version; the
trust is recorded for the time when it does.

`crabitty layout trust PATH` prints the same text as the check and then asks:

```text
Type yes to trust this file: 
```

Only `yes` and Enter is a yes. Any other answer, and no answer, leaves the file untrusted, and
the command exits with code 7. The text and the question go to standard error.

Trust belongs to one file with one content:

- It is recorded for the real location of the file. A link to the file counts as the file it
  leads to; a copy somewhere else is another file.
- It is recorded for the SHA-256 of the content. When the file changes in any way, it is no
  longer trusted and you are asked again.

When the command does not run in a terminal it does not ask: it refuses and exits with code 7.
A script can record trust with `--hash`:

```sh
crabitty layout trust ./layout.toml --hash 8cbfc6cf7bbb59c95abc65f9bd2178d890b0b005add21c7b6d2a0688e6858921
```

`HEX` is the SHA-256 of the file as 64 hexadecimal digits, as a check prints it. If the file
has another SHA-256, nothing is recorded and the command exits with code 7. Read what the file
does before you use `--hash`: it answers the question for you.

The list of trusted files is `layout-trust` in the state folder, for example
`~/.local/state/crabitty/layout-trust`. It holds 256 files; when one more is trusted, the one
trusted longest ago is dropped. The list must belong to you and be readable by nobody else. A
list that does not pass, or that is damaged, is not used and not repaired: the commands fail
and name the reason, and `crabitty layout forget --all` removes it, after which every file must
be trusted again.

`crabitty layout trust --list` prints one line for each file, with the time in UTC:

```text
2026-11-25 17:54 UTC  8cbfc6cf7bbb59c95abc65f9bd2178d890b0b005add21c7b6d2a0688e6858921  /home/u/src/api/layout.toml
```

### JSON output

With `--json` a command prints one object on one line to standard output. It always has `ok`
and `error`. When the command fails the object is `{"ok":false,"error":"…"}` with the first
error; the message still goes to standard error, and the exit code is the same as without
`--json`.

| Command | More fields when `ok` is `true` |
|---|---|
| `layout list --json` | `layouts`: a list of objects with `name`, `path`, `windows`, `panes`, `programs` and `error`. For a file with an error, `error` is its first error and the three numbers are `null`. |
| `layout apply NAME\|PATH --check --json` | `file`: the path of the file. `sha256`: 64 hexadecimal digits. `own`: whether it is one of your own layouts. `trusted`: whether it could be applied without a question (`null` when the list of trusted files cannot be read). `windows`: one object for each window, with `name` (the session's name, or `null`), `kind` (`"session"` or `"plain"`), `placed`, `not_placed` and `note`. `programs`: the number of programs. |
| `layout trust --list --json` | `trusted`: a list of objects with `path`, `sha256` and `time` (seconds since 1970-01-01 UTC). |

A check places no window, so `placed` and `not_placed` are empty lists and `note` is `null`.

### Exit codes

| Code | Meaning |
|---|---|
| 0 | success |
| 1 | failure: the file or the list of trusted files could not be read, or no home folder is set |
| 2 | usage error, or the layout file has errors or is not a regular file |
| 3 | there is no such layout or file |
| 5 | this version cannot do it yet (`layout apply` without `--check`, `layout save`) |
| 7 | the file was not trusted: the answer was not yes, there was no terminal to ask on, or the SHA-256 given with `--hash` is not the file's |
