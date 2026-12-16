# The status bar

The status bar is one line of short items: the session's name, its tabs, the time, how busy the
computer is, the first line of a command of your own, and more. The `[status_bar]` section of the
configuration says which items it shows, in what order and in what form. A window can show it
as a bar, and the in-terminal client (`crabitty attach` in a terminal, see [Sessions from a
terminal](sessions-terminal.md)) draws it as its status line.

## Showing it in the window

The bar is off in the window until you turn it on, on the Status bar page of Settings ("Show
the status bar") or in the configuration file:

```toml
[status_bar]
show = "bottom"     # "off" (the default), "top" (under the tab bar) or "bottom"
```

The window then has one row more for the bar, under the tab bar or along its bottom edge below
the tray. The first window opens that much taller, so that its panes keep the size the
configuration gives them. The bar stays in full screen. A change in Settings or in the file
shows in every window at once.

Some items move out of the tab bar into the status bar when a list holds them:

- `session`: the session's name (a plain window's own name) leaves the tab bar. A session
  window's tab bar then follows `tabs.show` like any other window's, so with one tab it may
  hide.
- `plugins` moves every plugin's item, and `plugin:ID` one plugin's item.

The sharing pill and the mark of the programs attached to the session stay in the tab bar; while
the tab bar is hidden, the `marks` item says the same. In the window's bar, plugins' items and
these two marks are drawn as in the tab bar: as pictures with a number unless "Status pills" is
set to "Icons and words" ([The status pills](sessions-gui.md#the-status-pills)).

In the bar, a click on the session opens the same menu as a click on its name in the tab bar, a
click on a tab shows that tab, and a click on a plugin's item does what it does in the tab bar.
Hold the pointer over an item to read what it holds: the session's details, the whole title of
a cut tab, a plugin's own text, or a command's whole last output.

## Showing it in the terminal

In the in-terminal client the line is where `client.status` puts it (Settings, Attach from a
terminal, "Status line"):

```toml
[client]
status = "bottom"   # "top", "bottom" or "off"
```

With `off` there is no line, and the client asks for no figures and runs no commands. The client
follows a change of `[status_bar]` or `client.status` while it is attached.

Without a `[status_bar]` section the line is the one the client has always drawn: the session and
the host on the left, the tabs right after them, and the mode, the tray, the jobs, the marks and
the prefix on the right.

## Items

Each side is a list of item names, at most 16 a side:

```toml
[status_bar]
left = ["session", "host"]
center = ["tabs"]
right = ["mode", "tray", "jobs", "marks", "prefix"]
interval = "2s"     # how often the figures are brought up to date, "1s" to "60s"
separator = " "     # what goes between two items, at most 16 characters
```

| Item | Shows | For example |
|---|---|---|
| `session` | the session's name | `work` |
| `host` | the computer the session runs on | `@buildbox` |
| `tabs` | each tab as its number and title, with ` Z` when a pane is zoomed, `!` after a bell and `#` after output in a tab you are not looking at | `1:vim 2:cargo#` |
| `time` | your own clock | `14:07` |
| `date` | your own date | `Sat 05 Dec` |
| `cpu` | how much of the processor is in use | `cpu 12%` |
| `load` | the load average | `load 0.52` |
| `memory` | how much memory is in use | `mem 41%` |
| `disk:PATH` | the free space of the disk that holds the folder PATH; at most 4 such items in all | `/home 120 GiB` |
| `battery` | the battery's charge | `bat 80%` |
| `uptime` | how long the computer has been running | `up 3d 4h` |
| `folder` | the folder of the focused pane | `~/work/api` |
| `program` | the program in the focused pane | `vim` |
| `tray` | the parked panes | `tray 2 (1 running, 1 done)` |
| `jobs` | the shell's background jobs | `jobs 1` |
| `mode` | in the in-terminal client its mode; in the window only `SEARCH`, while the search field has the keyboard | `COPY` |
| `marks` | who else sees or drives the session, and the connection's state | `[shared: dana]`, `[control: 2]`, `read-only`, `reconnecting in 3s`, `ended`, `detached` |
| `prefix` | that the prefix key was pressed | `^B` |
| `cmd:NAME` | the first line of the command NAME (see [Commands](#commands)) | `main` |
| `text:TEXT` | words of your own, at most 64 characters | `text:prod` shows `prod` |
| `plugins`, `plugin:ID` | the items of every plugin, or of the plugin ID, as the window's tab bar shows them; the in-terminal client shows nothing for them | `2 agents waiting` |

An item that has nothing to say (an empty tray, no jobs) takes no room. A figure that is not
known shows `–`.

The in-terminal client always shows its marks and the prefix: when your lists leave them out,
they are added at the right end. In the window the middle list is centred; in the in-terminal
client it follows right after the left one.

The `folder` item shows the folder that the focused pane's program last reported (a shell that
reports its folder does so at every prompt), with your home folder written as `~` for a session
on this computer. A pane whose program never reported a folder shows nothing there.

## When the line is too narrow

Items are cut in the middle with `…`, then left out, in this order, the first one first: words of
your own, the figures, the folder and the program, the host, the date, commands, plugin items, the
time, jobs, the tray, the tabs (the selected tab last), the session, and the mode. The marks and
the prefix are cut when nothing else is left, but never left out.

## Formats

Each figure is written by a format of its own, with names in braces for the numbers:

```toml
[status_bar.format]
time = "%H:%M"
date = "%a %d %b"
cpu = "cpu {percent}%"
load = "load {1m}"
memory = "mem {percent}%"
disk = "{path} {free}"
battery = "bat {percent}%"
uptime = "up {uptime}"
```

| Format | Names |
|---|---|
| `cpu` | `{percent}` |
| `load` | `{1m}`, `{5m}`, `{15m}`: the averages over one, five and fifteen minutes |
| `memory` | `{used}`, `{free}`, `{total}` (such as `3.4 GiB`), `{percent}` in use |
| `disk` | `{path}`, `{free}`, `{used}`, `{total}`, `{percent}` in use |
| `battery` | `{percent}`, `{state}`: `charging`, `on battery` or `full` |
| `uptime` | `{uptime}`, such as `3d 4h`, `4h` or `35m` |

`time` and `date` take these codes: `%H` hours (00 to 23), `%M` minutes, `%S` seconds, `%I` hours
(01 to 12), `%p` AM or PM, `%a` and `%A` the day's name short and long, `%d` the day (01 to 31),
`%e` the day with a space in front of a single digit, `%b` and `%B` the month's name short and
long, `%m` the month (01 to 12), `%y` and `%Y` the year in two and four digits, `%j` the day of
the year, and `%%` a `%`. Names are in English. A format is at most 128 bytes; one with a code or
a name it does not know is refused when the file is read.

## Where the figures come from

The figures (`cpu`, `load`, `memory`, `disk:PATH`, `battery`, `uptime`) are those of the computer
the session runs on: its daemon measures them, but only while a client asks for them, which it
does only when one of your lists holds such an item. A plain window, which is no session, shows
the figures of the computer it runs on; all plain windows of the application read them together,
and only while one of them shows a figure. They read at most four different `disk:` folders
between them: a fifth shows `–`. The time and the date are your own, in your
computer's time zone; when the zone cannot be read, the time is shown in UTC with ` UTC` after it.

- The first processor figure comes one interval after the client attached.
- Windows has no load average: the `load` item shows `–` there.
- A battery held at a charge limit (on mains power but not charging) shows its percent without a
  state.
- A session of another account shows its computer's figures, but never its disks or the output
  of its commands.
- A daemon of an older version sends no figures: every figure shows `–`, never the figures of
  the computer the client runs on in their place. In the window, pointing at such a figure says
  "This session's daemon is older and does not send its computer's figures."

## Commands

A `cmd:NAME` item shows the first line that the command NAME writes. Commands are listed in the
configuration, at most 8, and are never synced to other devices:

```toml
[[status_bar.command]]
name = "branch"
argv = ["git", "-C", "/home/me/src", "branch", "--show-current"]
interval = "30s"    # "1s" to "24h"; "10s" unless given
timeout = "3s"      # "100ms" to "10s"; "2s" unless given

[[status_bar.command]]
name = "users"
command = "who | wc -l"
shell = true        # through sh -c, or cmd /C on Windows

[[status_bar.command]]
name = "builds"
on = "session"      # run by the session's computer, as it defines it
```

A name is 1 to 32 letters, digits, `_` and `-`. `argv` runs a program with its words and no
shell; `command` with `shell = true` runs a line through the system's shell.

A command runs with an empty standard input, at most one run of it at a time. Only the first line
it writes is shown, at most 256 bytes, without colours or control characters. A run that takes
longer than its timeout (at most 10 seconds) is stopped, and anything the command started is ended
when the run ends. An item whose command has not written a line yet shows `–`.

**Where a command runs.** Without `on`, or with `on = "here"`, the command runs on the computer
the client runs on. With `on = "session"` only its name goes to the daemon of the session's
computer, which runs a command of that name only if its own configuration defines one there, and
nothing else:

```toml
[sessiond.status_command.builds]
argv = ["/home/me/bin/build-status", "--short"]
timeout = "3s"      # at most "10s"
```

At most 8 such commands can be defined (Settings, Status bar, "Commands run here for bars"), each
with 1 to 64 words. The daemon runs one at most every 10 seconds, or at the bar's interval when
that is longer, and never for another account or for a read-only connection. A change to this
table takes effect at once. A program on a device that drives the session can name a command, but
never send one to run.

A window and the in-terminal client run no commands, of either kind, on a read-only attachment
or in another account's session. In the window, pointing at a command's item shows its whole
last output (up to 256 characters); a click on it does nothing.
