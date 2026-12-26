# Driving sessions from a program

This page is for someone who writes a program that drives sessions: a program that starts
terminal sessions without a window, reads their screens, types into them and closes them, for
example an app that shows terminals on another device, a test runner or a supervisor of
long-running tools. Such programs often drive tmux today. Everything below is done with the
`crabitty` command and its `--json` answers, one command per call; nothing needs a library.

What this page says was checked in the code, and the examples are the commands of the test
`crates/session/tests/driving_sessions.rs`, which runs them in that order against a real
session daemon. That test runs on Linux and on macOS (Apple silicon). On Windows the
test `crates/session/tests/windows_service.rs` runs the same steps against a real daemon with
`cmd` and PowerShell in place of the script; what differs on Windows is said where it occurs, and
[macOS](macos.md) lists what differs there.

## Is it there, and new enough

```sh
crabitty features --json
```

prints one line, answered from a table built into the command, without connecting to anything
(`features-schema.json`):

| Key | Type | Meaning |
|---|---|---|
| `v` | integer | always 1 |
| `version` | string | the version of this command line |
| `build` | string | the commit it was built from (with `-dirty` when the source had changes), what a distribution build set, or `unknown` |
| `features` | array of strings | what works with a session daemon of the same build: `target.exact`, `target.id`, `target.bare_id`, `kill.pane`, `kill.grace`, `new.json`, `new.size`, `new.on_exit`, `new_tab`, `split`, `forget`, `ls.pane_facts`, `ls.tab_name`, `capture.styled`, `capture.history`, `send.keys`, `send.paste_large`, `stream`, `kill.all`, `join`, `move_tab`, `move_pane`, `detach_pane`, `move_pane.new_tab`, `move_pane.in_session`, `swap_pane`, `history`, `agents.runs`, `agents.list` |

`features` tells what the command line can do. Whether the daemon that runs now can do it is
what `crabitty ls --json --panes` says in `"service":{"automation":true}`. A daemon of an older
version answers `false` there, lists the panes' positions and ids only, and refuses every other
command of this page with exit status 5 and a sentence that says it is older than the command;
nothing changes before that refusal. Restarting the daemon (see [the daemon](daemon.md)) after
an upgrade gives the newer one.

## What starts the daemon

`crabitty new` starts the daemon when it is not running; so do `attach`,
`resurrect` and `sessiond --start` ([the daemon](daemon.md#starting-it) has the whole list and
how it is started). `features` never connects. `ls`, `capture`, `send`, `stream`, `kill`,
`resize-policy` and the other reading commands never start it: they exit with status 4, and with
`--json` `capture`, `send` and `stream` print the error object with the name `not_running`. A
program can therefore poll with `ls` without starting anything, and its first `new` starts the
daemon.

## Targets

`-t` names what a command works on:

| Form | Names |
|---|---|
| `NAME` | the session of that exact name, else the one session whose name starts with it |
| `=NAME` | the session of that exact name only; a prefix never matches |
| `$ID` | the session with that id |
| `SESSION:TAB` | a tab by its position from 1 |
| `SESSION:TAB.PANE` | a pane by its position in the tab, from 1 |
| `@ID` | a tab by its id, in whichever session has it |
| `%ID` | a pane by its id, in whichever session has it |
| `SESSION:%ID` | that pane, only if it is in that session |

Ids come from the `--json` answers and from `ls --json --panes`, and are the daemon's own: every
command finds a `%ID` or `@ID` given alone in whichever of the sessions it may reach has it, as
tmux finds `%12` (feature `target.bare_id`). An id no session has is "not found", exit status 3.
Quote `$` from your shell when you name a session by id. A position can name another
pane when the layout changed a moment before; an id cannot. A pane id named together with a
session it is not in is "not found" (exit status 3), for `capture`, `send`, `kill`, `split` and
`stream` alike. A session name is 1 to 64 letters, digits, `.`, `_` and `-`, so `=` and `$`
never start one.

Without `-t`, inside a pane of a session, `new-tab` adds to that session and `split` splits that
pane: a program run inside a session can open a tab beside itself, as a program run inside tmux
opens a window. The panes of a session have `CRABITTY_SESSION` (`<socket>,<session id>,<number>`)
and `CRABITTY_PANE` (the pane's id) in their environment, and their children inherit them.

## From tmux to Crabitty

| tmux call | Crabitty command | Notes |
|---|---|---|
| `tmux -V` | `crabitty features --json` | and `service.automation` of `ls --json --panes` |
| `new-session -d -P -F '#{pane_id}' -s NAME -c DIR -x 220 -y 60 -- PROGRAM…`, then `set-option remain-on-exit on` | `crabitty new -d --json -s NAME --size 220x60 --on-exit hold -c DIR -- PROGRAM…` | one call; `--on-exit` holds every later tab and split too |
| `new-window -d -P -F '#{pane_id}' -t =NAME: -n TITLE -c DIR -- PROGRAM…` | `crabitty new-tab -t =NAME -d --title TITLE -c DIR --json -- PROGRAM…` | `tab_name` in `ls --json --panes` gives the name back |
| `split-window -h -d -c DIR -- PROGRAM…` | `crabitty split -t %ID -h -d --json -c DIR -- PROGRAM…` | |
| `list-panes -a -F '…'` | `crabitty ls --json --panes` | one request; the daemon's own pane facts |
| `display-message -p -t %ID '#{window_name}'` | `tab_name` of the pane's position in `crabitty ls --json --panes` | the name `new-tab --title` gave; `null` for a tab without one |
| `send-keys -t %ID -l -- TEXT` | `crabitty send -t %ID --json TEXT` | |
| `set-buffer` and `paste-buffer -p -t %ID` | `crabitty send -t %ID --json --paste -- TEXT`, or the text on standard input with `-` | one paste of up to 1 MiB, bracketed when the program asked for it |
| `send-keys -t %ID Enter C-c …` | `crabitty send -t %ID --json --key Enter C-c …` | tmux's key names |
| `capture-pane -p -e -t %ID -S -200` and `display-message` of the cursor and size | `crabitty capture -t %ID --json --styled --screen --history 200` | history and screen apart; cursor and size in the answer |
| `capture-pane -p -e -t %ID` | `crabitty capture -t %ID --json --styled` | |
| `has-session -t =NAME` | `crabitty ls --json`, the session whose `name` is NAME | or any command with `-t =NAME`: exit status 3 when there is none |
| `display-message -p -t =NAME '#{session_attached}'` | `clients` of the session in `crabitty ls --json` | programs that read or type are not counted |
| `resize-window -t %ID -x COLS -y ROWS` | `crabitty resize-policy -t =NAME fixed:COLSxROWS` | the whole session, every tab; the size follows a moment later |
| `kill-window -t %ID` | `crabitty kill -t @TAB -y --json`, or `-t %ID` for one pane | the last pane of a tab takes the tab with it |
| `kill-session -t =NAME` | `crabitty kill -t =NAME -y --json` | add `--grace 2s` to end what ignores the hang-up |
| `kill-session` for every session | `crabitty kill --all -y --json` | one call; the daemon keeps running, while `kill-server` also stops it |
| `join-pane -s %ID -t %DST` | `crabitty move-pane -s %ID -t =NAME:%DST -y --json` (or `join-pane`) | `-h` or `-v` as in tmux; the pane keeps its id |
| `move-window -s SRC:N -t DST` | `crabitty move-tab -s SRC:N -t DST -y --json` | the tab keeps its id and goes after the last tab |
| `break-pane -s %ID` | `crabitty move-pane -s %ID --new-tab --json` (or `break-pane`) | the pane becomes a tab of its own in its session; the pane keeps its id |
| `break-pane -d -s %ID -n NAME` | `crabitty detach-pane -t %ID -n NAME --json` | the pane becomes a session of its own, without a window |
| `swap-pane -s %ID -U` | `crabitty swap-pane -s %ID --up --json` | by direction (`--left`, `--right`, `--up`, `--down`), not by pane number; sizes stay |
| `list-sessions` to see whether a server runs | `crabitty ls --json` | exit status 4 when the daemon is not running |
| a capture every 250 ms | `crabitty stream --json -t %ID …` | one process for many panes; see "Following panes cheaply" |
| `tmux new-session -s NAME -c DIR -- PROGRAM` in a terminal | `crabitty new -s NAME -c DIR -- PROGRAM` | attaches in that terminal (not covered by the test) |
| `tmux new-window -c DIR -- PROGRAM` inside a pane | `crabitty new-tab --json -c DIR -- PROGRAM` inside a pane | |

### What differs

- **A tab's name is not only yours.** `new-tab --title` gives a tab a name of its own; the
  pane's program sets its pane's `title`, not this name. A client attached to the session
  that may write can rename it, a read-write account you share the session with included, and
  an adopted tmux session's names come from tmux; so `tab_name` is untrusted. A program that
  must be sure a tab is still its own keeps the ids `new-tab --json` printed as well.
- **Sizes per window.** `resize-policy fixed:` sizes the whole session. A tmux window has a size
  of its own; a Crabitty tab has the session's.
- **A paste's line ends.** tmux's `paste-buffer` turns each line feed into a carriage return
  unless told not to. `send --paste` keeps line feeds inside a bracketed paste; without bracketed
  paste each line feed is sent as a carriage return, as a typed Enter.
- **Copy mode.** The daemon has no copy mode, so there is nothing like `#{pane_in_mode}`: a
  capture always reads the live screen.
- **Environment per session.** `new` has no `-e NAME=VALUE`. A pane gets the environment of the
  daemon and the session's own variables.
- **Size of a text.** Typed text (without `--paste`) is at most 65504 bytes in one `send`
  (`send -` reads at most 64 KiB of standard input). A paste is up to 1 MiB (1 048 576 bytes),
  and `send --paste -` reads that much of standard input: tmux's buffers have no such limit. A
  paste arrives as one paste either way.

## Commands and their answers

Every `--json` answer is one line holding an object with `"v":1`. The order of keys means
nothing; keys are never renamed or removed within version 1, and new ones may be added, so a
reader ignores keys it does not know. Each answer is described by a JSON schema file in
`crates/session/src/ctl/` of the source, named after the command.

### `new -d`

```sh
crabitty new -d --json -s agent-1 --size 220x60 --on-exit hold -c DIR -- PROGRAM ARGS…
```

Options: `-s NAME` (without it the daemon picks a free name), `-c DIR`, `--size COLSxROWS`
(each 1 to 4096), `--on-exit hold|close|hold-on-error`, `-- PROGRAM ARGS…` (at most 256 words of
at most 4096 bytes each; without it the configured shell). `--json`, `--size` and `--on-exit`
need `-d`.

| Key | Type | |
|---|---|---|
| `session.id` | integer | the `$ID` of a target |
| `session.name` | string | the name given or picked |
| `tab` | integer | the first tab's id (`@ID`) |
| `pane` | integer | the first pane's id (`%ID`) |

`--size` keeps the session at that size whoever attaches later, as `resize-policy fixed:` does.
`--on-exit hold` keeps a pane with its last screen when its program ends; `close` closes it;
`hold-on-error` keeps it only when the program failed. It applies to the session's later tabs and
splits and is kept when the session is dormant and comes back. Without it the setting
`shell.on_exit` decides.

### `new-tab` and `split`

```sh
crabitty new-tab -t =agent-1 -d --title run-1 -c DIR --json -- PROGRAM ARGS…
crabitty split -t %12 -h -d --json -c DIR -- PROGRAM ARGS…
```

`new-tab` takes `-t SESSION`, `-c DIR`, `--title T` (1 to 1024 bytes without control
characters), `-d`, `--json` and `-- PROGRAM…`; the tab goes after the last one. `split` takes `-t`
a pane, `-h` (the new pane beside) or `-v` (below, the default), `-c DIR`, `-d`, `--json` and
`-- PROGRAM…`. Without `-d` the new tab or pane is shown and focused in every window and client;
with `-d` nothing changes for them. Both answer `{"v":1,"session":…,"tab":…,"pane":…}`, the ids
of the session, the tab and the new pane.

### `ls --json --panes`

```sh
crabitty ls --json --panes
```

One request, which opens nothing in the sessions: no window shows a program and the access log
gets nothing. The answer has `sessions`, `windows` (open windows that are not sessions yet;
empty without a running window instance), `service.automation` and `untrusted`. Each session:

| Key | Type | |
|---|---|---|
| `id`, `name` | integer, string | |
| `tabs`, `panes` | integer | |
| `cols`, `rows` | integer | the session's size |
| `policy` | string | `smallest`, `active`, `largest` or `fixed:COLSxROWS` |
| `clients` | integer | windows and terminal clients attached now; programs that read, type or stream are never counted |
| `created_ms`, `last_attached_ms`, `last_active_ms` | integer, or `null` for the last two when unknown | milliseconds since the Unix epoch |
| `dormant` | boolean | listed only with `--all` |
| `tmux` | boolean | an adopted tmux session |
| `kind` | string | `session` |
| `running` | boolean | a program other than the shell runs in a pane |
| `positions` | array | the live session's panes, tab by tab |

Each position:

| Key | Type | |
|---|---|---|
| `tab`, `pane` | integer | positions from 1 |
| `tab_id`, `id` | integer | the `@ID` and `%ID` |
| `pid` | integer or `null` | the process id of the pane's program; `null` once it ended, when unknown, and for another account's sessions |
| `cwd` | string or `null` | the folder the pane's program is in now; where it started or last said it was when the system does not tell |
| `program` | string or `null` | the name of the program in the pane's foreground now |
| `title` | string | the title the pane's program set |
| `tab_name` | string or `null` | the tab's own name (`new-tab --title`, or a rename in an attached client); `null` when the tab has none |
| `exited` | boolean | the pane's program ended |
| `exit_code`, `exit_signal` | integer or `null` | how it ended |
| `held` | boolean | kept with its last screen after it ended |
| `running` | boolean or `null` | a program other than the shell runs in it |
| `cols`, `rows` | integer | the pane's size |
| `focused` | boolean | the focused pane of its tab |

`cwd`, `program` and `title` are chosen by the program in the pane, and `tab_name` by whoever may
rename a tab: `untrusted` lists their paths.
A held pane has no process id, so a process that outlives its pane is never mistaken for one of
its children. To find the pane of a process, walk its parents until one is a `pid` of this list,
or read `CRABITTY_PANE` from its environment (`/proc/PID/environ` on Linux). The process facts
come from `/proc` on Linux and from the system's process information on macOS; the test checks
them on both. On Windows they come from the system too. Windows has no foreground process group,
so there `program` names the newest process started under the pane's program, console hosts
(`conhost.exe`) left out, and the pane's program itself when nothing else runs; `running` is
`true` while there is such a process. On every system `cwd` is the folder the pane's program is
in, except for PowerShell, whose `cd` does not move its process's folder: there `cwd` is the folder
its shell integration last reported, and the folder it started in before that.

### `capture --json`

```sh
crabitty capture -t %12 --json --styled --screen --history 200
```

`--screen` (the default) reads the screen shown now. `--styled` adds each row's colours and
styles; `--history N` (1 to 2000, with the screen) adds up to N rows of scrollback above it and
needs the right to read history.

| Key | Type | |
|---|---|---|
| `pane` | integer | |
| `instance` | integer | goes up when the pane's program is started again |
| `epoch` | integer | changes at every resize |
| `first_row` | integer | the id of the first row |
| `size.cols`, `size.rows` | integer | |
| `cursor.row`, `cursor.col` | integer | the id of the cursor's row, and its column |
| `cursor.screen_row` | integer | the cursor's row counted from the top of the screen |
| `alt_screen` | boolean | a full-screen program shows its own screen |
| `truncated` | boolean | a limit cut the answer |
| `next` | string | where a later read goes on |
| `rows[]` | array | `text` (string, trailing blanks removed), `wrapped` (boolean), `ansi` (with `--styled`) |
| `history[]` | array | with `--history`: rows above the screen, newest last; empty while a full-screen program shows its screen |
| `modes` | object | `app_cursor`, `app_keypad`, `bracketed_paste`, `cursor_visible` (booleans), `kitty_flags` (0 to 255), `modify_other_keys` (0 to 2), `mouse` (`off`, `x10`, `normal`, `button`, `any`), `focus_reporting` (boolean) |

`ansi` is the row's text with SGR sequences for its colours and styles and a reset at its end,
nothing else a terminal acts on. A capture and a frame of `stream` are built by the same code, so
the same screen gives the same rows in both. The test reads a red line on the screen and a green
one that scrolled off into the history.

### `send`

```sh
crabitty send -t %12 --json hello
crabitty send -t %12 --json --paste -- 'one
two'
crabitty send -t %12 --json --key Enter C-c Up Escape S-Enter BSpace Tab BTab
```

Text is typed as it is; `--paste` sends it as a paste, bracketed when the program asked for
bracketed paste and filtered as a person's paste is (control characters other than tab, carriage
return and line feed are removed). `--enter` adds a carriage return. Put `--` before a text that
starts with `-`. The answer is `{"v":1,"pane":…,"written":…}`, the bytes handed to the program.

A paste of more than 65504 bytes, up to 1 MiB, goes to the daemon as one large paste
(feature `send.paste_large`) and arrives in the program as one paste: one pair of brackets when
it asked for bracketed paste, every byte, and nothing typed by anyone else inside it, because
the daemon hands the pane the whole paste as one write; what others type lands before or
after it. It counts as one write of the budget and leaves one record in the access log with
its size. A program that reads slowly takes it at its own pace: the pane's writer passes the
paste on as the program reads, and keystrokes of an attached window wait while more than 1 MiB
is queued for the pane. Over 1 MiB, the command refuses with exit status 2 before anything is
sent. Against a session daemon without the large paste, a paste over 65504 bytes is
refused with exit status 2 and the sentence that names that limit.

```sh
crabitty send -t %12 --paste --json - < big.log
```

`--key` presses keys by tmux's names: `Enter`, `Escape`, `Tab`, `BTab`, `Space`, `BSpace`, `Up`,
`Down`, `Left`, `Right`, `Home`, `End`, `PPage` or `PageUp`, `NPage` or `PageDown`, `IC` or
`Insert`, `DC` or `Delete`, `F1` to `F12`, or one character, each after any of `C-`, `M-` and
`S-`. At most 256 keys in one call; a name it does not know is a usage error (exit status 2) and
nothing is typed. The daemon encodes each key for the pane's keyboard modes at that moment
(application cursor keys, modifyOtherKeys, the kitty keyboard protocol). The answer adds `keys`,
each with its `name` and `lossy`: `true` when the program's mode cannot tell the key from the
same key with fewer modifiers. Without a keyboard protocol, Shift+Enter is a plain carriage
return and says `"lossy":true`; with modifyOtherKeys level 2 it is `ESC [27;2;13~` and
`"lossy":false`. A pane whose program ended takes no input: exit status 1, `pane_exited`.

### `stream`

```sh
crabitty stream --json -t %12 -t %13 --styled
```

Follows up to 256 panes over one connection (`-t` once per pane; `--history N` adds rows above
the screen to a pane's first frame; `--interval MS`, 50 to 60000, 100 unless given, is the least
time between two frames of a pane). Each line has `v`, `kind`, `session`, `pane` and `untrusted`:

- `"kind":"screen"`: the pane's screen changed. `seq` (from 1 for each pane), `size`,
  `cursor.screen_row`, `cursor.col`, `alt_screen`, `rows`, `history` and `modes` as `capture`
  gives them. Nothing comes while a screen does not change.
- `"kind":"exited"`: the pane's program ended, with `exit_code` or `exit_signal`. A held pane
  sends nothing more until it is closed.
- `"kind":"gone"`: nothing more comes of the pane; `reason` is `closed`, `session_ended` or
  `unreadable`.

The command ends with status 0 once every pane is gone. A target that names no pane is exit
status 3 before anything is followed. A stream that reads too slowly is never sent a backlog:
at most 2 frames of a pane wait unacknowledged, and when it reads again it gets the newest
screen. The programs in the panes never wait for it. Windows attached to the session list a
stream with the other programs connected to it, and the access log records when it starts and
stops following a session, never each frame. It works on this machine's sessions only.

### `kill`

```sh
crabitty kill -t %13 -y --json
crabitty kill -t @7 -y --json
crabitty kill -t =agent-1 -y --json --grace 2s
```

`-t` names a pane, a tab or a session. `-y` is needed: without it and without a terminal nothing
closes and the exit status is 1. The answer:

| Key | Type | |
|---|---|---|
| `closed` | string | `pane`, `tab` or `session` |
| `session` | integer | |
| `tab` | integer or `null` | the tab closed, or the tab of the pane closed; `null` for a session, and when the tab closed with its last pane |
| `pane` | integer or `null` | the pane closed; `null` for a tab or a session |
| `session_ended` | boolean | the session ended with it |

### Moving tabs and panes

```sh
crabitty join old -t =agent-1 -y --json
crabitty move-tab -s @7 -t =agent-1 -y --json
crabitty move-pane -s %13 -t =agent-1:%12 -h -y --json
crabitty move-pane -s %13 --new-tab --json
crabitty move-pane -s %13 -t @7 --json
crabitty swap-pane -s %13 --left --json
crabitty detach-pane -t %13 -n logs --json
```

`join` moves every tab of a session, `move-tab` one tab and `move-pane` one pane into another
session of the same daemon; `detach-pane` makes one pane a session of its own. The programs keep
running, and tabs and panes keep their ids, so ids a program kept stay good. Pass `-y`: some
moves need a person's word (a whole session moving, a target shared with other accounts, a
source that a window or client shows), and without a terminal and without `-y` the command
refuses. A part of a target left out means the session or pane the command runs in, never the
session used most recently. The answer of the three moves (`move-schema.json`):

| Key | Type | |
|---|---|---|
| `moved` | string | `session` (join), `tab` or `pane` |
| `session` | object | `id` and `name` of the session that holds what moved now |
| `tabs` | array of integers | the tabs that moved, in their new order; for a pane, the tab it went into |
| `panes` | array of integers | the panes that moved, shown ones first, then parked ones |
| `source_ended` | boolean | the session they came from was left empty and went away (no program ended) |

A pane also moves inside its own session, with the same answer:

- `move-pane -s PANE --new-tab` (also spelled `break-pane`) makes the pane a tab of its own,
  where new tabs open. With `-t SESSION` it arrives in that session as a tab of its own.
- `move-pane -s PANE -t TARGET`, where the target is a pane (`%ID`) or a tab (`@ID`) of the
  pane's own session, puts it into that tab, beside the pane named or the tab's focused pane;
  `-h` or `-v` chooses the side. A target that names only the pane's own session is refused
  with what to name.
- `swap-pane [-s PANE] --left|--right|--up|--down` changes the pane's place with its neighbour
  on that side; both keep the other's size. Without `-s` it is the pane the command runs in.
  The answer (`swap-pane-schema.json`) names the session, the tab and the pane.

These three need a session daemon that knows them (`move_pane.new_tab`, `move_pane.in_session`
and `swap_pane` in `crabitty features`); an older one answers that it is older and names
`crabitty sessiond --upgrade`. A tmux session refuses them: use tmux's own commands there.

`detach-pane` answers `session` (`id`, `name`), `tab` and `pane` (`detach-pane-schema.json`).
A session that went away raises `session.exited` with `data.reason` `merged`.

`kill --all -y --json` ends every session and answers `ended` and `already_ended`, each a list
of `id` and `name` (`kill-all-schema.json`). A refusal stops it with its exit status; the
sessions before it have ended.

### `forget` and `resurrect`

```sh
crabitty forget -t old -y --json
crabitty resurrect -t =keep
```

`forget` removes a dormant session for good and answers `{"v":1,"forgot":{"id":…,"name":…}}`;
it never touches a live session of the same name. `resurrect` brings a dormant session back.

### `resize-policy`

```sh
crabitty resize-policy -t =agent-1 fixed:100x30
```

Sets the session's size and keeps it, whoever attaches. It prints nothing and exits with status 0
once the session's policy changed (`policy` in `ls --json` says `fixed:100x30` at once); the
session and its panes take the new size a moment later, because the daemon gathers resizes for
50 ms. Wait for `cols` and `rows` in `ls --json` when the size matters.

### Agent runs

```sh
crabitty agents runs --under . --since 7d --json
crabitty agents list --json
```

`agents runs` prints which coding agents ran on this computer, the latest change first;
`agents list` prints the agents that are known and the command line that starts each. Both ask
the [agents plugin](agents.md) through the session daemon. They need the plugin on and the daemon
running, and never start the daemon of this computer.

| Option of `agents runs` | Meaning |
|---|---|
| `--under DIR` | only runs in `DIR` or a folder below it; a relative `DIR` is taken from the folder the command runs in |
| `--since WHEN` | only runs that changed since then: `30m`, `2h`, `3d` or a date such as `2026-12-01` |
| `--since-ms N` | the same as an exact time, in milliseconds since 1970; not together with `--since` |
| `--limit N` | at most N runs, 1 to 5000; 200 unless given |
| `-H HOST` | ask `HOST` over ssh, without ever asking for a password; `DIR` is then a whole path there |

With `--json` each line is one object (`agents-schema.json`) with `"v":1` first and a `type`:

| `type` | Keys |
|---|---|
| `status` (first) | `state`: `on`, `off` (switched off in the configuration, nothing was contacted), `no-daemon` or `not-reachable`; `message`: a sentence, `null` when `on`; `keep_days`: how long runs are kept; `as_of_ms`: the plugin's clock |
| `run` | `id`, `agent` (`claude`, `codex`, `copilot`, `opencode`, `agy` or a program of the plugin's `also_count`), `title`, `cwd`, `started_ms`, `start_from` (`command`, `hook`, `file` or `seen`: how the start is known), `ended_ms` (`null` while it runs), `end_known` (`false`: `ended_ms` is the last time it was known to run), `state` (`working`, `waiting` or `ended`), `session_ids`, `resume` (the command line that resumes it; `null` while it runs, while its session is or may be in use, and when it cannot be resumed), `in_pane`, `changed_ms`, `untrusted` |
| `agent` | `name`, `title`, `start` (the command line that starts it) |
| `end` (last) | `count`; `more`: `true` when more runs match than `--limit` let through; `left_out`: entries that were not valid |

5000 is the most the plugin gives for one question. When it gives that many, `more` is `true`,
because there may be older ones: narrow the question with `--under` to see them.

A program that shows the runs and wants to stay up to date asks again with `--since-ms` and the
`as_of_ms` of its last answer. It gets every run that changed since, a run that ended among them,
and replaces the ones it has by `id`.

Times are milliseconds since 1970, UTC. A usage error or a refusal is the error object alone.

The exit statuses are 0 when at least one was found, 1 when none was, 2 for a usage error, 4 when
the plugin is off or the daemon is not running (`state` says which), 6 when the plugin or `HOST`
could not be reached, and 7 when refused: `--of` and `-D` always are, because shared accounts and
paired devices cannot read this record.

## Exit statuses and the error object

| Status | Meaning | `name` in the error object | Seen in the test |
|---|---|---|---|
| 0 | done | | yes |
| 1 | failed, or a close without `-y` and without a terminal | `failed`, `pane_exited`, … | yes |
| 2 | usage: a bad option, key name or target | `usage`, `invalid`, `too_large` | yes |
| 3 | no such session, tab or pane | `not_found` | yes |
| 4 | the daemon is not running | `not_running` | yes |
| 5 | the daemon is older than the command | `version`, `unsupported` | no: from the code only |
| 6 | the connection failed | `transport` | no: from the code only |
| 7 | refused: no right, or a limit | `forbidden`, `limit`, `limited`, … | yes (`limit`) |
| 8 | timed out | `timeout` | no: from the code only |

With `--json` a failure prints `{"v":1,"error":{"name":…,"message":…}}` on standard output and
exits with the same status; `message` is a sentence for a person. Without `--json` the sentence
goes to standard error. `ls` and `resize-policy` have no error object: they write the sentence to
standard error, so read their exit status.

A program that drives sessions goes by the exit code and the JSON, never by the text of a
message: sentences are written for people and change between versions (for example, the process
that keeps sessions was once called "the background session service" and is now "the session
daemon"), while exit codes, `name` values and JSON keys stay the same within version 1.

## Untrusted text

Text that a program in a pane chooses (screen text, titles, folders, program names) is listed by
its path in the answer's `untrusted` array, for example `rows` and `history` in a capture or
`sessions[].positions[].cwd`. In the JSON, control characters, invisible and direction-changing
characters are written as `\u` escapes, so the line is harmless on a terminal and a JSON reader
gets the value back whole. Show such text to a person only after you made it harmless for your
own display.

## Who may do what

- Starting sessions, `new-tab`, `split`, `kill`, `forget`, `resize-policy`, and moving tabs and
  panes (`join`, `move-tab`, `move-pane`, `detach-pane`): you, on this machine
  or over SSH, and a paired device with the admin role. Programs connected with a token, other
  accounts and `crabitty mcp` are refused (exit status 7). Nobody is asked, except before the
  moves that need a person's word (`-y` gives it).
- Reading and typing (`capture`, `send`, `stream`): see [Sessions from a
  terminal](sessions-terminal.md#who-may-use-these-commands). `sessiond.control.default_rights`
  sets what a program without a token may do, `sessiond.control.enabled = false` refuses all of
  them. Nobody is asked before a program types; every write is recorded in the access log first.

## Limits and budgets

All of these are per connection unless said otherwise. Each run of a command is one connection,
so a program that runs one command per call starts afresh with each.

| What | Number | Setting |
|---|---|---|
| writes of `send` (text, paste or keys: one write each) | 2 a second on average, 20 at once | none |
| captures | 10 a second | none |
| `ls --json --panes` requests | 2 a second | none |
| programs that read or type in one session at once | 8 (at most 32) | `sessiond.limits.control_per_session` |
| such programs in all sessions | 16 (at most 64) | `sessiond.limits.control` |
| streams at once | 4 (at most 16) | `sessiond.limits.screen_watch.connections` |
| panes one stream follows | 64 (at most 256) | `sessiond.limits.screen_watch.panes` |
| frames of a pane sent and not acknowledged | 2 | none |
| interval between two frames of a pane | 100 ms unless given, 50 to 60000 | `stream --interval` |
| rows in one capture or frame | 2000, screen and history together | none |
| text in one capture or frame | 960 KiB, `text` and `ansi` together | none |
| text of one `send` | 65504 bytes | none |
| one paste (`send --paste`) | 1 MiB (1 048 576 bytes), one write of the budget | none |
| keys in one `send --key` | 256 | none |
| `ls --json --panes` answer | 1 MiB; over it, folders and program names go first | none |
| `--grace` | 5 minutes | none |

A limit past which a new program or stream would go is refused with exit status 7 and the
name `limit`; nothing already connected is ended. The `[sessiond.limits]` settings take effect
after the daemon restarts.

## What a close does to the programs

Without `--grace`, closing a pane hangs it up: the daemon sends `SIGHUP` and then `SIGCONT` to
the process group of the pane's program, and the same to the terminal's foreground process group
when that is another one, then closes the terminal. A program that ignores the hang-up keeps
running. With `--grace DUR` (`500ms`, `5s`, `2m` or a number of seconds; at most 5 minutes) the
daemon waits up to that long for the pane's processes to end and then sends `SIGKILL` to every
process group still in the pane's terminal session. A process that started a session of its own
(`setsid`, a program that turns itself into a background service) is never touched. The answer
comes when the processes are gone or the grace is over; the command waits for it the grace plus
30 seconds, and at least 60 seconds, then exits with status 8. On Windows closing a pane closes
its console, which ends the programs attached to it; the pane's program and every process it
starts run in a job object of the pane, and with `--grace` the daemon ends every process still
in that job when the grace is over. A process started outside the pane is never touched.

## Logging out and restarting

When the daemon stops (at logout without lingering, `SIGTERM`, a restart), its sessions become
dormant: `ls --json` no longer lists them, `ls --json --all` lists them with `"dormant":true`.
`resurrect -t NAME`, or attaching, brings one back with fresh shells in the same tabs and splits.
It keeps its session id, and its tabs and panes keep their ids, so `$ID`, `@ID` and `%ID` name the
same things again; the programs in the panes are new shells, not the programs that ran before.
The session's `--on-exit` comes back with it. `forget -t NAME -y` removes one for good. A program
that kept ids should look its sessions up again by name after a restart. See [the
daemon](daemon.md#after-a-restart-dormant-sessions) for how long dormant sessions are kept.

## Following panes cheaply

Each `capture` is a process, a connection and a control attachment: windows attached to the
session list it while it runs and the access log records it opening and closing. Polling every
pane with `capture` four times a second therefore costs a process and two log records each time.
Instead:

- run one `stream --json` for every pane you follow, and add or drop panes by starting a new
  stream when the set changes;
- run `ls --json --panes` every few seconds to see new panes, ended programs and process ids;
- run `capture` only when a stream is not available.

## Against an older daemon

Check `service.automation` in `ls --json --panes`. When it is `false`, `capture` without
`--styled` and `--history`, `send` without `--key`, `ls`, `new -d` without `--json`, `--size` and
`--on-exit`, and `kill -t NAME` of a whole session work as before; everything else on this page
exits with status 5 before changing anything. Such a daemon cannot be asked which session has
an id, so `capture`, `send`, `wait`, `watch`, `run` and `commands` look for a `%ID` or `@ID` given
alone in the default session only (the session this command runs in, else the one attached
most recently, else the newest): name the session as well (`'$7:%12'`). `positions` then have no
`tab_name`.
