# Layout files

A layout file describes windows, their tabs and the panes in each tab: where the windows go,
which folder each pane starts in and which program it runs.

This page describes the format of the file. Nothing opens a layout file yet: the commands that
list, apply and save layouts are not built.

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
