# Layout files

A layout file describes windows, their tabs and the panes in each tab: where the windows go,
which folder each pane starts in and which program it runs. Use one to open the same set of
windows for a piece of work with one command, or to keep the windows you have open now for
later.

This page describes the format of the file and the `layout` commands: applying a layout, which
opens its windows; saving the open windows as a layout; listing your layouts; checking what a
layout would do; and trusting a file. See [Commands](#commands). You can also save and apply
layouts from the command palette; see [From the window](#from-the-window).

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

## Three windows with two shells each

This layout opens three windows. Each window has two panes side by side, each pane is a shell,
and each shell runs one command first:

```toml
# Three windows for one project. Each has two shells side by side, and
# each shell runs one command first.
version = 1

[[window]]
cwd = "~/src/shop"
size = [160, 45]
focus = true

[[window.tab]]
name = "code"

[[window.tab.pane]]
run = ["bash", "-c", "git status; exec bash"]

[[window.tab.pane]]
split = "right"
run = ["bash", "-c", "ls; exec bash"]

[[window]]
cwd = "~/src/shop/server"

[[window.tab]]
name = "server"

[[window.tab.pane]]
run = ["bash", "-c", "make run; exec bash"]

[[window.tab.pane]]
split = "right"
run = ["bash", "-c", "tail -f log/server.log; exec bash"]

[[window]]
cwd = "~/src/shop/web"

[[window.tab]]
name = "web"

[[window.tab.pane]]
run = ["bash", "-c", "npm run dev; exec bash"]

[[window.tab.pane]]
split = "right"
run = ["bash", "-c", "npm test; exec bash"]
```

Save it as `shop.toml` in your layouts folder (see the next section) and open its windows with:

```sh
crabitty layout apply shop
```

A pane with `run = ["make", "run"]` runs that program and nothing else. Here each pane names a
shell instead, gives it a command line, and ends that line with `exec bash`, so that a shell is
left in the pane when the command is over. The `cwd` of a window is the folder of both its
panes.

## Where layout files live

Your own layouts are the files `NAME.toml` in the folder `layouts` of the configuration folder,
for example `~/.config/crabitty/layouts/work.toml`. `NAME` is 1 to 64 letters, digits, `.`, `_`
or `-`. Other files in that folder are ignored.

A layout file can also live anywhere else, for example in a project's folder. The only
difference in the format is how a relative folder is read; see [Folders](#folders).

## A layout file in a project

A project can carry its own layout: the file `.crabitty/layout.toml` in the project's folder, for
example `~/src/api/.crabitty/layout.toml`. When you open a new window inside the project, or
change into the project in a window's shell, a bar at the top of the window offers to open it:

> **Open the layout file ~/src/api/.crabitty/layout.toml?** It can open windows and start
> programs. Nothing from it has run, and a file you have not trusted shows every program first.
> [Open] [Not now] [Don't offer here]

Nothing opens by itself, and nothing from the file is run or shown before you choose Open. The
bar takes no keyboard focus, so you can keep typing while it shows.

**Where it is looked for.** When a window opens, Crabitty looks for `.crabitty/layout.toml` in the
folder the window's first pane starts in, then in each folder above it, and offers the nearest one.
It looks again, from the new folder, each time the shell in one of the window's panes changes into
another folder: a window you opened in your home folder offers the project's layout once you `cd`
into the project. For that the shell has to report its folder. The shell integration that comes
with Crabitty does this at every prompt for bash, zsh, fish, nushell and PowerShell; with another
shell, or with the integration turned off, only the look when the window opens takes place. It only
looks inside your home folder: never in the home folder itself, never above it, and not at all from
a folder outside your home folder. It looks at most 32 folders up. A file is only offered when both
it and its `.crabitty` folder belong to you and neither is a symbolic link. The first look runs
after the window has appeared, and no look holds the window up: if a folder does not answer within
2 seconds (for example a slow network folder), there is simply no bar.

**Which windows.** The bar can appear in:

- the first window when you start Crabitty without a command, a session or a layout file of its
  own (`--working-directory` and `--profile` are fine). Its first pane starts in your home folder
  unless `--working-directory` or `working_directory` in `[shell]` says otherwise, and the home
  folder itself is never looked at;
- a window you open with New Window, unless its profile opens a session;
- a window another launch of `crabitty` asks the running program for, without a command or a
  session.

A window that is a session only because new windows are kept running counts as an ordinary
window here. The folder of its first pane is the one the session daemon tells, and a
shell that reports its folder brings the bar as it does in an ordinary window.

It never appears in a window that was restored, opened by a layout or a plugin, moved out of
another window or handed over, in a session you asked for, or in a window started with a command,
whatever folder its shells change into. When the question about restoring the windows from last time shows,
or a restore is under way, no layout is offered; the restore question comes first. Each file is
offered once while Crabitty runs: a second window in the same project, or a second change into it,
does not ask again until the next start. A layout file you opened in another way, for example with
"Layouts: Apply layout…" in the command palette or with `crabitty layout apply`, is not offered
after that either.

**The three buttons.**

- **Open** opens the layout as `crabitty layout apply` would, in new windows. The window that
  showed the bar stays as it is.
- **Not now** closes the bar. The next start may offer the file again.
- **Don't offer here** closes the bar and remembers not to offer this file again. The answers are
  kept in `project-layouts-declined` in the state folder, for example
  `~/.local/state/crabitty/project-layouts-declined`, which only your account can read. It holds
  256 files, without their paths in plain text; the oldest answer is dropped first. To be offered
  every file again, delete that file.

**Before an untrusted file opens.** A layout file in a project can start programs, and a project
you cloned is someone else's work. So the first time you choose Open, and again after the file
changes in any way, a dialog shows what the file will do before anything runs: the same text as
`crabitty layout apply --check` prints (see [What a check prints](#what-a-check-prints)), with
every program it starts, the folder and the profile of each, the sessions it creates and the
workspaces it uses. Read it, then choose **Trust and Open** to trust the file and open it, or
**Cancel** to do nothing. Cancel is the default, and Enter never trusts the file. Trust is kept
as described in [Trusting a file](#trusting-a-file): for this file at this place with this
content. If the file changes between the dialog and the moment its windows open, nothing opens
and the window says so.

A file that has an error opens no dialog: the window says that the file has a fault, and
`crabitty layout apply --check PATH` shows the errors.

In a project's layout file a relative folder starts at the `.crabitty` folder, so the project's
own folder is `cwd = ".."`.

**Turning it off.** In the settings window, turn off "Offer project layouts" on the Window page,
or set it in the configuration file:

```toml
[layouts]
offer_project = false
```

With it off, no folder is looked at.

On Windows the bar leaves a project file alone when the file, or the `.crabitty` folder that
holds it, is a symbolic link or a junction. It does not look at who owns the file there, so it
can offer a file from a folder that another account may write to. Before anything starts, the
dialog still lists every program the file would run, unless you have trusted that very file
already. The bar's rules have run on one of the project's build machines; the bar itself has
not yet been seen on a real Windows desktop.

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
| `workspace` | a whole number from 1, or a name | The workspace the window is put on, where the desktop lets an application do that. See [Workspaces and monitors](#workspaces-and-monitors). |
| `monitor` | a name such as `"DP-1"` | The monitor the window is put on, where the desktop lets an application do that. See [Workspaces and monitors](#workspaces-and-monitors). |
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

## From the window

The bundled Layouts plugin puts these entries in the command palette. "Save layout…" and "Apply
layout…" are also in the menu of the button that opens a new tab.

| Entry | What it does |
|---|---|
| Layouts: Save layout… | Asks for a name, then saves the open windows as your layout of that name. If you already have a layout with that name, it asks before it replaces it. |
| Layouts: Apply layout… | Lists your layouts, each with its number of windows and panes and the programs it starts, and opens the one you choose. |
| Layouts: Restore windows from last time | Brings back the windows from last time, as described in [Restoring windows](restore.md). The entry is only listed while there is something to bring back. |

A name has at most 64 letters, digits, dots, dashes and underscores, and does not start with a
dot or a dash. If you type a name that cannot be used, the prompt says why and keeps what you
typed.

A layout saved this way starts no program, like `layout save` without `--with-commands`.
Applying a layout that starts programs from these entries asks no question, because the layout is
one of your own and the Layouts plugin comes with Crabitty. A plugin that you installed yourself
asks you first.

The result shows for a few seconds at the right end of the tab bar: for example "Saved layout
work". Hold the pointer over it to read the whole sentence. Saving, applying and restoring can
each be done once every 10 seconds; sooner, the tab bar asks you to try again in a few seconds.

To open one layout with a key, bind the action `io.zerkersec.layouts.apply` with the layout's
name as its argument, for example `io.zerkersec.layouts.apply:work`.

### Keeping a layout named last

The plugin can keep a layout named `last` up to date. It is off until you turn it on:

```toml
[plugin."io.zerkersec.layouts"]
keep_last = true
last_wait_seconds = 5
```

When it is on, the plugin saves the open windows as your layout `last` whenever a window opens or
closes, or its size, tabs, splits, workspace or monitor change, once the windows have stayed the
same for `last_wait_seconds` seconds (1 to 600, 5 by default). It saves at most once every 10
seconds. Each save replaces the layout `last`, without asking. Nothing is saved while no window
is open. If a save fails, a desktop notification says why, once until a save works again; the
next change tries again.

To open those windows again later, apply the layout `last`, from the palette or with
`crabitty layout apply last`.

### With the plugin turned off

The plugin only adds these entries and the layout `last`. If you disable the plugin, the windows
are still recorded and restored as described in [Restoring windows](restore.md), the question at
the start still appears, the palette entry "Restore Windows from Last Time" is still there, and
every `layout` command works as before.

## Commands

```sh
crabitty layout list
crabitty layout apply work
crabitty layout apply ./layout.toml --check
crabitty layout trust ./layout.toml
crabitty layout save work
```

| Command | What it does |
|---|---|
| `layout list [--json]` | Lists your own layouts, each with its number of windows, panes and programs. A file with an error is listed with its first error. |
| `layout apply NAME\|PATH [--json]` | Opens the windows of the layout and starts the programs it names. See [Applying a layout](#applying-a-layout). |
| `layout apply NAME\|PATH --check [--json]` | Reads the layout and prints what applying it would do. It opens nothing and starts nothing. |
| `layout save NAME [--force] [--with-commands] [--window WINDOW] [--stdout]` | Writes the open windows as your layout `NAME`. See [Saving the open windows](#saving-the-open-windows). |
| `layout trust PATH [--hash HEX]` | Shows what the file would do and asks whether you trust it. With `--hash` it records the trust without asking, if the file has exactly that SHA-256. |
| `layout trust --list [--json]` | Lists the files you trust: when each was trusted, its SHA-256 and its path. |
| `layout forget PATH` | Takes one file out of that list. |
| `layout forget --all` | Removes the whole list. |

`NAME` is one of your own layouts. A word with a `/` in it, or one that ends in `.toml`, is a
path: `work` is your layout `work`, and `./work` and `work.toml` are files in the current
folder.

`crabitty layout --help` prints the usage and does nothing else.

### Applying a layout

```sh
crabitty layout apply shop
crabitty layout apply ./layout.toml
```

`layout apply` opens the windows of the layout, one after the other in the order of the file.
Each pane starts in its folder, with its profile, and runs its program if the file gives it
one. When Crabitty is running, the windows open in it and the command ends when they are open.
When it is not running, the command starts it: the windows open, the answer is printed, and
the command stays until the last window is closed, as `crabitty` itself does.

Before anything opens, the file is checked as a whole:

- A file with an error opens nothing. The errors are printed, and the exit code is 2.
- Every folder a pane names must exist, and so must every profile. If one does not, nothing
  opens, each missing one is named, and the exit code is 2.
- A file that is not one of your own layouts must be trusted. If it is not, the command shows
  what the file would do and asks, exactly as [`layout trust`](#trusting-a-file) does. Only
  `yes` goes on. Any other answer, and no terminal to ask on, opens nothing and exits with
  code 7.
- The file is read again by the Crabitty that opens the windows. If it changed since the
  command read it, nothing opens and the exit code is 7; apply it again.

A file that does not pass starts no program.

When all windows are open the command prints one sentence, and one line for each window that
has something to report:

```text
Opened 3 windows from /home/u/.config/crabitty/layouts/shop.toml.
Window 1: Applied from the layout: size.
```

A window that could not be opened does not stop the windows after it. The answer then says how
many opened, names the window that did not, goes to standard error, and the exit code is 1.

What is applied to a window:

- `size` is applied to a window that is not maximised or full screen. `state` is applied.
- `workspace` and `monitor` are applied where the desktop lets an application place its
  windows. A window line says `Not applied: workspace, monitor.` when the desktop did not
  confirm that the window was put there. See [Workspaces and monitors](#workspaces-and-monitors).
- `focus = true` on a window brings that window to the front at the end, as far as the desktop
  lets a program do that.

A window with `session`:

- If no session has that name, the session is created and its window opens. The session starts
  with every tab and pane of that window, each with its folder, its profile and its program.
- If the session exists, `if_exists` decides. With `"attach"` the session's window opens and
  nothing else of that window is applied. With `"new"` a session is created under the next free
  name: `api-2`, then `api-3`, and so on. With `"fail"` nothing of the whole layout opens, and
  the exit code is 7.
- If the sessions that exist cannot be listed, nothing of the layout opens, and the exit code
  is 1.

The folders and profiles are looked at once more when each window is built. A pane whose folder
or profile has gone in the meantime starts the default shell in your home folder, says so in
the pane, and does not start its program.

Only a few layouts are applied at a time. If you apply several at once, one of them can answer
that other layouts are still being applied; apply it again a moment later.

### Workspaces and monitors

A plain window, and the window of a session that the layout creates, are put on the workspace
and the monitor the file names, where the desktop lets an application place its windows. A
layout uses the same way to place a window as a start that brings windows back.
[Restoring windows](restore.md#workspaces-and-monitors) describes what each desktop allows.

- On Hyprland, sway and i3, a window with a `workspace` is moved to that workspace, and its
  `monitor` is then not applied. A window with a `monitor` and no `workspace` is moved to that
  monitor.
- On other X11 desktops, a window with a `workspace` is moved to that desktop when the
  workspace is a plain number from 1 to the number of desktops (`1` is the first desktop).
  `monitor` is not applied there.
- The window is moved after it has appeared. You can therefore see it on the workspace you are
  on for a moment before it goes to its own. The workspace you are looking at is not switched.
- A full screen window is asked to go full screen on the monitor the file names. This is asked
  on every desktop.
- A monitor that is not connected is not asked for. The window opens where the desktop puts it,
  a full screen window goes full screen there, and `monitor` is listed as not applied.
- On GNOME under Wayland an application cannot choose the workspace of its windows, and for
  KDE placing a window is not built yet. On these desktops a window opens where the desktop
  puts it, and its line lists `workspace` and `monitor` as not applied.
- The window of a session that exists already is left where it is.

The desktop is asked only with `restore.placement = "full"`, which is the default. With `"state"`
or `"off"` the application does not talk to the desktop, and `workspace` and `monitor` are not
applied. The same holds for a Crabitty that was started with `--config`, with a setting on the
command line (`-o`), with a start-up trace or with a time to exit. Whether windows are
recorded (`restore.after_crash`, `restore.after_quit`) makes no difference to a layout.

The answer says that `workspace` or `monitor` was applied only when the desktop confirmed it:

```text
Window 2: Applied from the layout: workspace. Not applied: monitor.
```

When a window is on screen, the next window waits up to 2.5 seconds for the desktop to say
what it did with it. One `layout apply` waits at most 10 seconds for the desktop in all;
after that its windows open without waiting. A window the desktop has said nothing about when
the answer is written is listed with `workspace` and `monitor` as not applied, even if the
desktop moves it a moment later.

### Saving the open windows

```sh
crabitty layout save work
crabitty layout save work --force
crabitty layout save work --with-commands
crabitty layout save work --window default-2
crabitty layout save work --stdout
```

`layout save NAME` asks the running Crabitty for its open windows and writes them as your
layout `NAME`: the file `NAME.toml` in your layouts folder, readable by you only. It prints
one sentence:

```text
Saved 3 windows as your layout work, in the file /home/u/.config/crabitty/layouts/work.toml.
```

What is written for each window: its size, its state when it is maximised or full screen,
whether it has the focus, its tabs with their names, the splits of each tab with their shares,
and for each pane its folder and its profile. A window of a session is written with `session`.

A window is also written with the `monitor` it is on, and on Hyprland, sway, i3 and other X11
desktops with its `workspace`: by its number when the workspace has one, else by its name (on
X11 the desktop counted from 1). Each is written only when the desktop has told Crabitty where
the window is. The workspace is known only while Crabitty follows its windows on one of these
desktops, as described under
[Restoring windows](restore.md#workspaces-and-monitors). A Crabitty
that was started with `--config`, with a setting on the command line (`-o`), with a start-up
trace or with a time to exit writes neither. A name that a layout file cannot hold is left out.

| Option | Meaning |
|---|---|
| `--force` | Replaces a layout that has this name. Without it, a name that is taken is left as it is and the exit code is 7. |
| `--with-commands` | Also writes `run` for each pane that was started with a program: by a layout, or by `crabitty -e`. Without this option a saved layout starts no program. |
| `--window WINDOW` | Writes only the window with this name. `crabitty ls` lists the names of the open windows. |
| `--stdout` | Prints the layout to standard output and writes no file. The sentence goes to standard error. |

With `--with-commands`, a pane whose shell is running a program when you save gets a comment,
for example `# was running: "vim" "notes.md"`. A comment starts nothing: the program was typed
into a shell, and the layout cannot know how to start it again. Change the comment into a `run`
line yourself if you want that.

Read a layout that you saved with `--with-commands` before you apply it. It is one of your own
layouts, so applying it asks no question, and it starts every program in it.

A layout cannot describe a window of a session on another machine or a window of a tmux
session, and it holds at most 16 windows. Windows that are left out are counted in the
sentence. If Crabitty is not running there are no windows to save, and the exit code is 4.

### On Windows

Layout files are read, listed, checked and trusted on Windows as everywhere else, and `layout
apply` and `layout save` work there as described above; their rules have run on one of the
project's build machines, not yet with real windows on a desktop. A window gets its size and state as the file says, on the monitor the file names
when that monitor is there (monitors are named after their device, such as `DISPLAY1`, as
`layout save` writes them). Windows does not let an application put a window on a virtual
desktop, so `workspace` is always reported as not applied there. `layout apply` does not put a
window back at its position on the screen; a restore of the windows from last time does
([Restoring windows](restore.md#windows)).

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
profiles, workspaces, monitors and maximised or full screen windows follow when the file names
any.

A check reads the file and looks program names up, and that is all. It does not test whether
the folders, profiles, workspaces or monitors exist.

Text that comes from the file or from its path is never printed raw. A control character, an
invisible character or one that changes the direction of text is printed as `\u{…}`, and a
path that holds one, or a space, a quote, a backslash or a parenthesis, is printed in quotes.

### Trusting a file

Your own layouts need no trust. Any other layout file can start programs, so it must be trusted
before it is applied. `layout trust` is where you say so ahead of time; `layout apply` asks the
same question when it meets a file that is not trusted.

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

`crabitty layout trust --list` prints one line for each file, with the time it was trusted in
your local time (with "UTC" after it when the machine's time zone cannot be read; `--json` gives
the time as a number, which does not depend on a zone):

```text
2026-11-25 17:54  8cbfc6cf7bbb59c95abc65f9bd2178d890b0b005add21c7b6d2a0688e6858921  /home/u/src/api/layout.toml
```

### JSON output

With `--json` a command prints one object on one line to standard output. It always has `ok`
and `error`. When the command fails the object is `{"ok":false,"error":"…"}` with the first
error; the message still goes to standard error, and the exit code is the same as without
`--json`.

| Command | More fields when `ok` is `true` |
|---|---|
| `layout list --json` | `layouts`: a list of objects with `name`, `path`, `windows`, `panes`, `programs` and `error`. For a file with an error, `error` is its first error and the three numbers are `null`. |
| `layout apply NAME\|PATH --json` | `windows`: one object for each window of the file, with `name` (the session's name, or `null`), `kind` (`"session"` or `"plain"`), `placed` (what of `workspace`, `monitor`, `state` and `size` the file gave and was applied), `not_placed` (what it gave and was not applied) and `note` (a sentence about this window, or `null`). `programs`: the number of programs in the windows that opened. |
| `layout apply NAME\|PATH --check --json` | `file`: the path of the file. `sha256`: 64 hexadecimal digits. `own`: whether it is one of your own layouts. `trusted`: whether it could be applied without a question (`null` when the list of trusted files cannot be read). `windows`: one object for each window, with `name` (the session's name, or `null`), `kind` (`"session"` or `"plain"`), `placed`, `not_placed` and `note`. `programs`: the number of programs. |
| `layout trust --list --json` | `trusted`: a list of objects with `path`, `sha256` and `time` (seconds since 1970-01-01 UTC). |

A check places no window, so `placed` and `not_placed` are empty lists and `note` is `null`.

When `layout apply --json` fails after the file was read, the object still has `windows` and
`programs`, so that a script sees which windows opened. `layout save` has no `--json`.

### Exit codes

| Code | Meaning |
|---|---|
| 0 | success |
| 1 | failure: the file or the list of trusted files could not be read, no home folder is set, a window of the layout could not be opened, the sessions could not be listed, or the running Crabitty could not be asked |
| 2 | usage error, the layout file has errors or is not a regular file, or it names a folder or a profile that does not exist |
| 3 | there is no such layout or file; for `layout save`, there is no open window, or none with the name given |
| 4 | `layout save`: Crabitty is not running |
| 5 | the Crabitty that is running is another version than the command; close its windows and start it again |
| 7 | refused: the file was not trusted (the answer was not yes, there was no terminal to ask on, or the SHA-256 given with `--hash` is not the file's), the file changed after it was read, a session exists and the layout says `if_exists = "fail"`, or `layout save` would replace a layout and `--force` was not given |

When `layout apply` starts Crabitty itself and at least one window opened, the command becomes
that Crabitty: it ends when the last window is closed, with Crabitty's own exit code.
