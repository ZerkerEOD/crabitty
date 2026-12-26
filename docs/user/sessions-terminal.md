# Sessions from a terminal

These commands work in any terminal, including a plain SSH login on a server where Crabitty
is installed. Nothing else needs to run first: the session daemon starts on demand.

## If you know tmux

| To | Run or press |
|---|---|
| start a session in this terminal | `crabitty new -s NAME` |
| detach | `Ctrl+B`, then `d` (in a session window: `Ctrl+Shift+X`, or "Detach Session" in the pane's menu) |
| list sessions | `crabitty ls` |
| attach in any terminal | `crabitty attach -t NAME` |
| attach as a window | `crabitty attach -t NAME --window` |
| attach to a session on another host | `crabitty attach -H HOST -t NAME` |
| let another account of this machine attach | `crabitty access allow USER` ([Sharing](sharing.md)) |
| attach to another account's session | `crabitty attach --of ACCOUNT -t NAME` |
| move a session's tabs, a tab or a pane into another session (`join-pane`, `move-window`) | `crabitty join`, `crabitty move-tab`, `crabitty move-pane` ([Moving tabs and panes](#moving-tabs-and-panes-between-sessions)) |
| make a pane a session of its own (`break-pane`) | `crabitty detach-pane` |
| end every session but keep the daemon | `crabitty kill --all` |

`crabitty --help` prints the same table.

## Start, list, attach, kill

```sh
crabitty new -s work          # create session "work" and attach to it
crabitty new -s build -d      # create it detached (no terminal needed)
crabitty new -s logs -- tail -f /var/log/syslog   # run a program instead of the shell
crabitty ls                   # list sessions
crabitty attach -t work       # attach (an exact name or a unique prefix)
crabitty attach               # attach the session attached most recently
crabitty kill -t work         # end it (asks first; -y skips the question)
crabitty kill --idle          # end every detached session where no program runs (asks once)
crabitty kill --all           # end every session; the daemon keeps running (asks once)
crabitty promote -t default-1 # make an open window a session (Linux)
```

| Command | Options |
|---|---|
| `new` (`new-session`) | `-s NAME`, `-d` detached, `-c DIR` working directory, `--profile P`, `-H HOST`, `--window`, `-r` read-only, `--nested`, `-- PROGRAM ARGS…`; with `-d` also `--json`, `--size COLSxROWS`, `--on-exit hold|close|hold-on-error` (see [Changing sessions from a script](#changing-sessions-from-a-script)) |
| `attach` (`a`, `at`, `attach-session`) | `-t NAME`, `-H HOST`, `-r` read-only, `-d` detach the other clients, `--independent` (own view), `--window`, `--nested`, `--of ACCOUNT` (a session another account of this machine shares with you; not with `-H`, `-D` or `-d`) |
| `ls` (`list-sessions`) | `-H HOST`, `--json`, `--all` or `-a` (also dormant sessions), `--of ACCOUNT` (the sessions ACCOUNT shares with you; not with `-H` or `--all`), `--users` (as root only: every account's live sessions, with a USER column; not with `-H`, `--of`, `--all` or `--panes`) |
| `access` | `allow USER [--rw] [--ro] [-t NAME]… [--yes]`, `deny USER [-t NAME]…`, `ls`; each with `--json`: who else on this machine may attach to your sessions ([Sharing](sharing.md)) |
| `kill` (`kill-session`) | `-t NAME`, `--idle` (see [Idle sessions](#idle-sessions)) or `--all` (see [Ending every session](#ending-every-session)), `-H HOST`, `-y`; `-t` may also name a tab or a pane, with `--json` and `--grace DUR` (see [Changing sessions from a script](#changing-sessions-from-a-script)) |
| `new-tab` (`new-window`) | `-t NAME`, `-c DIR`, `--title T`, `-d` not shown, `--json`, `-- PROGRAM ARGS…` |
| `split` (`split-window`) | `-t PANE`, `-h` beside or `-v` below (the default), `-c DIR`, `-d` not shown, `--json`, `-- PROGRAM ARGS…` |
| `forget` | `-t NAME`, `-y`, `--json`: removes a dormant session for good (also `kill --dormant -t NAME`) |
| `kill-server` | `-H HOST`, `-y`: ends every session and stops the daemon |
| `join` | `SRC`, `-t DST`, `-H HOST`, `-y`, `--json`: every tab of one session into another ([Moving tabs and panes](#moving-tabs-and-panes-between-sessions)) |
| `move-tab` | `-s SRC[:TAB]`, `-t DST`, `-H HOST`, `-y`, `--json`: one tab into another session |
| `move-pane` (`join-pane`) | `-s PANE`, `-t DST[:PANE]`, `-h` or `-v`, `-H HOST`, `-y`, `--json`: one pane into another session |
| `detach-pane` | `-t PANE`, `-n NAME`, `-H HOST`, `--json`: one pane into a session of its own |
| `rename` (`rename-session`) | `-t NAME NEW` |
| `promote` | `-t WINDOW` an open window that is not a session yet (without it: the window this command runs in), `--name NEW` the session's name, `--close` close the window afterwards, `--all` every open window that is not a session yet, one after the other (neither `-t` nor `--name` with it) |
| `detach` (`detach-client`) | inside a session pane: detaches the client showing it; `-s NAME` detaches every client of a session |
| `resurrect` | `-t NAME`: brings a dormant session back (see [the daemon](daemon.md)) |
| `resize-policy` | `-t NAME smallest|active|largest|fixed:COLSxROWS`, `-H HOST` |

Session names are 1 to 64 characters of letters, digits, `.`, `_` and `-`.

`kill`, `rename`, `detach -s`, `attach -d`, `resize-policy`, `kill-server` and the commands that
move tabs and panes work for you on your own machine and over SSH, and from a paired device with
the admin role. A read-write device and another account you share with are refused.

`crabitty ls --json` prints `{"v":1,"sessions":[…],"windows":[…]}`; the fields are described by
`crates/session/src/ctl/ls-schema.json`. Every session has `"kind":"session"`. `windows` holds
the open windows that are not sessions yet (see below), each with `"kind":"window"`, its
`name`, `tabs`, `panes` and `title`; it is empty when there are none and for `-H HOST`.

`crabitty ls --json --panes` adds each live session's panes under `positions`, with the
positions and ids the targets below use, and `"service":{"automation":true}`. Each pane also
says its program's process id (`pid`), its folder (`cwd`: where its program is now, or where
it started or last said it was when this system does not tell), the name of the program in its
foreground now (`program`: the shell itself at its prompt), its `title`, its tab's own name
(`tab_name`, `null` when the tab has none), whether its program
ended (`exited`, with `exit_code` or `exit_signal`), whether it is kept on screen after that
(`held`), whether a program other than the shell runs (`running`), its size (`cols`, `rows`)
and whether it is its tab's focused pane (`focused`). A fact this system does not tell is
`null`. The list comes in one request and opens nothing in the sessions: no program shows up
in their windows and nothing is added to the access log. `cwd`, `program` and `title` are
chosen by the program in the pane, and a tab's name can come from another account's client or
from tmux: all four are listed under `untrusted`. Against a session daemon of an older version, `--panes` lists the positions and ids only, with
`"service":{"automation":false}`.

`detach -a` is not built: it is refused. Use the detach key in the client, or `detach -s NAME`.

### Idle sessions

The IDLE column of `crabitty ls` shows how long a session has gone without activity: no typing
and no output in any of its panes, and no attach or detach (`12s`, `3m`, `2h`, `5d`; `-` when the
daemon does not know, for example for a session saved by an older version). The flag `running`
marks a session where a program other than the shell runs in a pane, or where the daemon cannot
tell. `ls --json` gives the same as `last_active_ms` (milliseconds since the Unix epoch, or
`null`) and `running`.

Sessions are never ended on their own: a session you leave behind stays until you end it. To
clear old ones, `crabitty kill --idle` lists every session that has nothing attached (no window,
no terminal client, no other account or device, no program connected through the commands) and
no running program, with how long each has been idle, asks once, and ends them. `-y` skips the
question; without a terminal it refuses unless you pass `-y`. `-H HOST` does the same on a
host. If a session gains a client or starts a program between the list and your answer, the
daemon keeps it and the command prints why. Dormant sessions are not touched. A program in the
background of a shell (started with `&`) does not count as running: `kill --idle` ends it with
its session.

### Ending every session

`crabitty kill --all` ends every session of the daemon and leaves the daemon running;
`kill-server` ends them too and then stops the daemon. Before anything ends, the command prints
each session with what runs in it and whether a client is attached, and asks once ("End all 3
sessions? [y/N]"). `-y` skips the question; without a terminal it refuses unless you pass `-y`.
`-H HOST` ends the sessions of a host's daemon.

On this computer `kill-server` returns when the daemon's process has ended, so a start right
after it never meets the old daemon. If the process is still there after 30 seconds, the command
fails and says so. With `-H HOST` it returns when the daemon has answered; the daemon ends a
moment later.

When the command runs inside one of the sessions, that session ends last, since its end takes the
command's own terminal away. A session that ended by itself while the command went through the
list is reported as such. An adopted tmux session is let go: tmux keeps it, and only Crabitty's
view of it ends. Saved sessions are not touched (`forget` removes those). With `--json` the
command prints the sessions it ended and those that had already ended
(`crates/session/src/ctl/kill-all-schema.json`).

The window's "End All Sessions…" does the same for this computer's daemon after its own
question, and closes every window ([Sessions in the GUI](sessions-gui.md#ending-every-session)).

Every command prints its usage with `--help` or `-h` (`crabitty ls --help`,
`crabitty devices -h`) and exits 0 without doing anything else. Words after `--` belong to the
program you start, so `crabitty new -s x -- grep --help` runs `grep --help` in the session.
`hook` passes its words to a plugin, so only `crabitty hook --help` on its own shows the usage.

### Open windows that are not sessions yet

An ordinary window of the running Crabitty has a name from the moment it opens
(`<profile>-<number>`, for example `default-1`); the window shows it where a session window
shows its session's name. `crabitty ls` lists these windows after the sessions and marks each
"open window, not a session yet". Their programs are not in a session, so they end when the
window closes. Such a window can become a session without restarting anything in it, on Linux,
macOS and Windows (on macOS and Windows this has run on the project's build machines, not yet
on a person's own computer):

- `crabitty attach -t NAME`, when no session matches `NAME` and an open window does (its name
  or a unique prefix), makes that window a session, keeps the window open, and attaches as
  usual. Run from inside that same window it is refused, because the session would show
  itself; `--nested` does it anyway.
- `crabitty attach -t NAME --window`, when no session matches `NAME` and an open window does,
  makes that window a session where it is and brings it to the front. No second window opens:
  the window is the session's window from then on. This also works from inside that window. A
  session of that name always comes first and opens in a window of its own, as usual. If the
  window cannot become a session, a banner in the window says why (the command has returned by
  then). `-r` and `--independent` do not change that window: it stays the window you type in.
  With `-H HOST`, and for a paired device, only sessions are looked for.
- `crabitty promote -t NAME` makes the window a session without attaching and prints the
  session's name. The window stays open as a window of that session; with `--close` it closes
  once the session has its programs. `--name NEW` gives the session another name than the
  window's; if that name is taken the session gets the next free one, and the name printed is
  the one it has.
- `crabitty promote` without `-t` means the window the command runs in: the running Crabitty
  finds the window whose shell started the command. In a pane that already belongs to a
  session, name a window with `-t` instead.
- `crabitty promote --all` makes every open window that is not a session yet a session, one
  after the other, each under its own name, and prints each session's name. A window that
  cannot become one is named on standard error with the reason, the others still go, and the
  command then exits 1. The panes of an ordinary window carry its name in `CRABITTY_WINDOW`;
  programs that were already running keep the environment they started with.

If the window cannot become a session, the command exits 1 and says why, and the window stays
as it was. On Windows a window can become a session only if its panes were started by the helper
program installed beside Crabitty; otherwise the command says "a pane of this window was started
without the program that keeps panes for sessions, so it cannot move to a session". The windows
of another desktop session, and of a host named with `-H`, are not listed.

### Exit codes

| Code | Meaning |
|---|---|
| 0 | success; for `attach`, you detached (or another client detached you) |
| 1 | failure |
| 2 | usage error |
| 3 | no such session |
| 4 | the daemon is not running (commands that do not start it) |
| 5 | the daemon is another version |
| 6 | the connection failed (SSH, socket, timeout) |
| 7 | refused (the commands of the next section): no right, a person said no or was not there, a limit, or the pane cannot take it now |
| 8 | timed out (the commands of the next section): `wait` saw nothing in time, or `run`'s command did not end in time (it keeps running) |

When a session ends while you are attached, `attach` exits with the code of its last pane
(128 + n when that program died by signal n).

## Driving a pane from a script

These commands read and type into a session's panes from a shell or a script: on this machine,
on a host you reach over SSH, on a paired device, or in the sessions another account of this
machine shares with you.
They do not attach: the session's size, focus and client list stay as they are.

```sh
crabitty capture -t work                 # what pane 1 of work's active tab shows
crabitty capture -t work:2.1 --tail 200  # the last 200 rows of tab 2, pane 1
crabitty send -t work --enter make test  # type "make test" and press Enter
crabitty run -t work -- cargo build      # type it at the prompt, wait, print the output
crabitty wait -t work --prompt --timeout 5m
crabitty commands -t work --json         # the commands the shell reported
crabitty watch -t work --json            # follow rows and events as JSON lines
crabitty stream --json -t work -t web    # each pane's screen as a JSON line when it changes
crabitty ls --json --panes               # every pane with its position, id and process facts
crabitty capture -t work --json --styled --history 100  # with colours and 100 rows above
crabitty send -t work --key C-c          # press Ctrl+C
crabitty send -t work --key Up Enter     # Up, then Enter
```

**Colours, modes and keys.** `capture --json` also prints the pane's `modes`: application
cursor keys, application keypad, bracketed paste, whether the cursor shows, the kitty keyboard
protocol's flags, xterm's modifyOtherKeys level, mouse reports and focus reports. `--styled`
adds each row's colours and styles as `ansi`: the row's text with SGR sequences and a reset at
the end, nothing else a terminal acts on. `--history N` (with the screen) adds up to N rows of
the scrollback just above the screen as `history`, newest last, and needs the right to read
history; while a full-screen program shows its own screen there is no history to give. The
cursor's `row` is the id of its row, as before; `screen_row` counts the same row from the top
of the screen.

`send --key NAME…` presses named keys, in tmux's spellings: `Enter`, `Escape`, `Tab`, `BTab`,
`Space`, `BSpace`, `Up`, `Down`, `Left`, `Right`, `Home`, `End`, `PPage`, `NPage`, `IC`, `DC`,
`F1` to `F12` or one character, after `C-` (Ctrl), `M-` (Alt) and `S-` (Shift). The session
daemon turns each key into what the pane's program asked for at that moment
(application cursor keys, xterm's modifyOtherKeys, the kitty keyboard protocol), as the window
would. With `--json` each key comes back with `lossy`: `true` when the program's keyboard mode
cannot tell it from the same key with fewer modifiers. Shift+Enter is the plain Enter of a
program that turned on no keyboard protocol, and says so. A key is typed as `send` types: it
needs the right to write and counts as one write.

`--styled`, `--history` and `--key` need a session daemon of this version; an
older one refuses them with exit code 5 (a plain `capture` works as before, and
`ls --json --panes` lists the positions only).

**Targets.** `-t SESSION[:TAB[.PANE]]`: tab and pane are positions from 1, in the order of the
tabs and, within a tab, of its panes from the first split's first side. `%ID` is a pane id and
`@ID` a tab id (as `ls --json --panes` and every `--json` answer print them), found in
whichever session has it; a position can name another pane if the layout changed a moment
before, an id cannot. Without `-t`, inside a
session pane, the target is that pane; elsewhere the active pane of the session used most
recently.

**Where the session is.** Without anything more, the commands work on this machine's sessions.

```sh
crabitty run -H build-server -t work -- make     # your sessions on a host, over SSH
crabitty capture --of dana -t build              # a session the account dana shares with you
crabitty send -D laptop -t work --enter ls       # your sessions on a paired device
```

- `-H HOST` works as `attach -H` does (the same check of `HOST`, the same `ssh` options and
  `remote_command`). `ssh` runs in batch mode, so it needs a key or an agent and a known host
  key. As with `attach -H`, the other side starts the daemon there if it is not running.
- `--of ACCOUNT` works as `attach --of` does: only the sessions that account's allow list gives
  you, with the role it gives you (see [Sharing sessions with other accounts](sharing.md)). A
  session it does not give you is reported as one that does not exist. Linux, macOS and Windows
  (on Windows this has run between real accounts on one of the project's build machines).
- `-D NAME [--via direct|hosted]` reaches your sessions on a paired device as `attach -D` does.
  The other side decides by this machine's role there: it types with the read-write or admin
  role, and only reads with the read-only role.
- One of the three at a time. With any of them, the pane you run the command in is never the
  default target (it is a pane of this machine): without `-t` the command takes the session
  used most recently there.
- Tokens: with `--of` no token is used (tokens are the owner's); with `-H` or `-D` a token of the
  other machine is given with `--token-stdin` (`--token-name` reads this machine's keychain,
  whose tokens belong to this machine's daemon). `token` itself works on this machine only.
- `watch --of` follows the rows only: another account is sent no events.

**Options first, then the text.** `send` and `run` take their options first. The first word that
is not an option starts the text, and every word after it belongs to the text, even one that
starts with `-`: `crabitty run -t work ls --json` runs `ls --json`, and a `--json` after the
text is typed, not read as an option. Put `--` before a text that itself starts with `-`. The
words are joined with one space each, so `crabitty send -t work echo   hi` types `echo hi`; to
keep several spaces, tabs or quotes, quote the whole text as one word in your shell.
`crabitty send -t work -` types what it reads from standard input instead (at most 64 KiB).

**Typing happens at once.** `send` and `run` type into the pane at once, as you would at the
keyboard. Nobody is asked first, whether or not anyone is attached to the session, so a program
that can run these commands as you can type anything into your panes. `run` types only at a
prompt the shell reported (shell integration), never into a running program or a full-screen one;
anywhere else it is refused (exit 7) and nothing is typed.

What still protects your panes:

- Every write is recorded in the daemon's access log before it is typed: which program, which
  pane, how many bytes and a fingerprint of the text (the text itself only with
  `sessiond.control.log_text = true`). The log is `~/.local/state/crabitty/sessiond/access.log`
  (under `$XDG_STATE_HOME` when that is set), one JSON record per line;
  `crabitty sessiond --verify-log` checks that no record was changed or removed (see [Security
  notes](security.md#the-access-log)).
- A token can narrow what a program may do: only reading, only one session, only for a while
  (see Tokens below).
- `sessiond.control.default_rights` sets what a program without a token may do. Leave out
  `write` and such programs can only read.
- The window and the in-terminal client list the programs connected to a session and can
  disconnect them (see below).

**What is printed.** Text read from a pane is the pane's output, which any program in it
controls. Printed for a person, control characters, escape sequences and invisible or
direction-changing characters are shown escaped (`\x1b`, `\u{202e}`), so a pane cannot drive
your terminal. With `--json`, terminal text is listed under `untrusted`. Exit codes, prompts and
command records come from the shell's marks, which any output can print: `run --json` says
`"confirmed": true` only where the shell's own report backs them.

**`run`'s exit code** is the command's own (0 to 255; `run -t s false` exits 1). With
`--no-pass` it exits 0 whenever the command ended. A command that does not end within
`--timeout` (default 60s) keeps running and `run` exits 8.

**Following screens.** `crabitty stream --json -t TARGET [-t TARGET...] [--styled] [--history N]
[--interval MS]` follows the screens of up to 256 panes, of one session or of several, over one
connection. It prints a line each time a pane's screen changed (`"kind": "screen"`, with the rows,
the cursor, the size and the modes as `capture --json` prints them), at most one for each pane
every `--interval` milliseconds (100 unless given, 50 to 60000), and nothing while a screen does
not change. `--styled` adds each row's colours; `--history N` adds up to N rows of scrollback to
a pane's first line. A program that falls behind in reading gets the newest screen when it reads
again, not the ones in between, and the programs in the panes never wait for it.
`"kind": "exited"` says that a pane's program ended (a pane kept on the screen after its program
ended sends nothing more); `"kind": "gone"` says that nothing more comes of a pane, with
`"reason"` `closed`, `session_ended` or `unreadable` (this connection may not read it, or no
longer). The command ends with exit code 0 once every pane is gone, or on Ctrl+C; a target that
names no pane is exit 3 before anything is followed. The session's windows list a stream with the
other programs connected to the session, and the access log records when it starts and stops
following each session, never each screen. It works on this machine's sessions only (no `-H`,
`--of` or `-D`). `[sessiond.limits.screen_watch]` sets how many programs may follow screens at
once (`connections`, 4 unless set, at most 16) and how many panes each (`panes`, 64 unless set,
at most 256).

**Tokens.** A program can open its connection with a token that allows less than it would get
without one:

```sh
crabitty token mint ci --rights read --session work --life 7d
crabitty capture -t work --token-name ci     # read from the OS keychain
crabitty token mint deploy --rights write --print   # shows the value once; keeps nothing
crabitty send -t work --token-stdin -- ls < token-file
crabitty token ls
crabitty token revoke ci
```

Rights are `read_screen`, `read_history` (`read` is both) and `write` (type into panes). A token
with `write` lets one program type even when `sessiond.control.default_rights` leaves `write` out.
A token is made at once, whatever rights it holds. A token is never given as an argument or in the
environment: `--token-name` reads the OS keychain (where `token mint` keeps it), and
`--token-stdin` reads one line of standard input. Where there is no keychain, use `--print` and
`--token-stdin`. A token is no protection against a program that runs as you: such a program
can attach to the session itself.

### Who may use these commands

Typing through `send`, `run` and `crabitty mcp` is open to exactly these:

- you, on this machine;
- you, on another machine over SSH (`-H HOST`);
- an account on your allow list with the read-write role (`--of YOU` from that account), in the
  sessions its entry names;
- root on this machine (`--of YOU` as root), in every session of yours, without a list entry;
- a paired device with the read-write or admin role.

An account on your allow list with the read-only role can use the reading commands (`capture`,
`wait`, `watch`, `commands`, and the reading tools of `crabitty mcp`) in the sessions its entry
names, and nothing else: `send` and `run` are refused (exit 7) with a sentence that says it may
only read. A paired device with the read-only role can read and cannot type. Nobody is asked before
a write, in any of these cases: the right to type is decided when the program connects. Another
account never uses a token, never disconnects a program and never sees the list of programs.
When you take an account off the list, lower it to read-only or take a session out of its entry,
its programs are disconnected at once: what they had not typed yet is not typed (a command that
was already typed keeps running).

When a command says "the session daemon disconnected this program from the
session", the daemon closed its connection for one of these reasons, which the command cannot
tell apart: someone at the session disconnected it from the list of programs, its token ended or
was revoked, programs that control sessions were turned off in the settings, or (for another
account's program) the account was taken off the list, lowered to read-only or the session was
taken out of its entry.

**AI tools.** `crabitty mcp` offers the same reading and typing to an AI tool that speaks the
Model Context Protocol. Crabitty does not ask before the AI tool types: see [AI tools over
MCP](mcp.md).

**Seeing and disconnecting these programs.** While programs control a session this way, the
in-terminal client's status line shows `[control: 2]` for two of them, or `[control rw: 2]` when
one of them may type (it holds `write`). A session window shows a mark too. These programs are
never counted as attached clients. The prefix, then `:` and `session_programs`, lists them, one
line each: how the program connected (on this computer, over SSH, from another account, from a
paired device or through the relay), the account's name or the device's name where there is
one, its process number, the name it gives itself (escaped, in
quotes after "calls itself": it is the program's own claim, not a fact), what it may do, the
token's name, when it connected and how often it typed. The prefix and then `P` opens the same
list. The last line repeats the details of the selected program. The arrow keys select; `x` and
then `y` disconnects the selected program: its connection closes. It can connect again; to keep
it out, revoke its token or stop the program. Only a client that may manage the session (attached
read-write, as yourself or from an admin device) has the `x` key. To give the list a different
key, bind `session_programs` under `[client.prefix_keys]`.

## Changing sessions from a script

A program that drives sessions (a script, an automation program, a build tool) can start
sessions, add tabs and splits, and close panes, tabs and sessions without attaching:

[Driving sessions from a program](driving-sessions.md) describes every command, answer, exit
status and limit such a program meets, with a table from the tmux commands it may use today.

```sh
crabitty new -d -s agent --json --size 220x60 --on-exit hold  # start it, print its ids
crabitty new-tab -t agent -d --title logs -- tail -f build.log # a tab after the last one
crabitty split -t agent:1.1 -h --json -- htop                 # split a pane, the new one beside
crabitty kill -t %12 -y                                      # close a pane
crabitty kill -t agent:2 -y --json                           # close a tab
crabitty kill -t %12 -y --grace 10s                          # close it, then end what is left
crabitty forget -t old -y                                    # remove a dormant session for good
crabitty features --json                                     # what this command line can do
```

**Targets** are those of the commands above: `SESSION[:TAB[.PANE]]` by position, `%ID` for a
pane and `@ID` for a tab. A `%ID` or `@ID` without a session is found in whichever session has
it, by every command (against a session daemon of an older version, `capture`,
`send`, `wait`, `watch`, `run` and `commands` look for it in the default session only). A session is `NAME` (the exact name, else a unique prefix), `=NAME` (that name only) or
`$ID`. Without `-t`, `new-tab` adds to the session it runs in, else to the one used most
recently, and `split` splits the pane it runs in, else the active pane of the session used most
recently. No such session, tab or pane: exit 3.

**`kill -t`** closes what the target names: a session name alone ends the session, as before; a
tab (`agent:2`, `@ID`) closes that tab and its panes; a pane (`agent:2.1`, `%ID`) closes that
pane. The last pane of a tab takes the tab with it, and the last tab ends the session. A parked
pane leaves the tray, and a pane kept after its program ended closes too. When you close the
last pane of a session that has parked tasks, the most recently parked one takes its place, as
when you close that pane yourself. Windows and terminal clients attached to the session see the
change as if someone there had closed it, and `events tail` reports the same events. `kill` asks
first unless you pass `-y`, and without a terminal it refuses unless you pass `-y`.

**What happens to the programs.** Without `--grace` a close hangs the pane up and nothing more:
the daemon sends `SIGHUP` and then `SIGCONT` to the process group of the
pane's program and to the terminal's foreground process group, then closes the terminal, which
hangs up the rest of the terminal session as well. A program that ignores the hang-up keeps
running. With `--grace DUR` (`500ms`, `5s`, `2m`, or a number of seconds; at most 5 minutes) the
daemon waits up to that long after the hang-up for the pane's processes to end; whatever is
still in the pane's terminal session then is ended with `SIGKILL`. A process that started a
session of its own (with `setsid`, or a program that turns itself into a background service) is
never touched. The command answers when the processes are gone or when the grace is over, and
waits for the answer the grace plus 30 seconds at most (exit 8 after that). `--grace` works on
Linux, macOS and Windows. On Windows the close closes the pane's console, and what the grace ends
is every process still in the pane's job object, which holds the pane's program and everything it
starts; a process started outside the pane is never touched.

**`new -d`** with `--json` prints the session's id and name and its first tab's and pane's ids.
`--size COLSxROWS` gives the session that size and keeps it, as `resize-policy -t NAME
fixed:COLSxROWS` right after `new -d` would: a window or a terminal client that attaches later
does not resize it. A larger one shows the session in its top-left corner with empty space to the
right and below; a smaller one shows a part of it that follows the cursor of the focused pane.
`--on-exit hold` keeps every pane of this session with its last screen when its program ends,
`close` closes it, and `hold-on-error` keeps it only when the program failed (a status other than
0, or a signal); without it the setting `shell.on_exit` decides. It applies to the panes the
session gets later too (new tabs, splits), and it is kept when the session is dormant and comes
back. `--json`, `--size` and `--on-exit` need `-d`.

**`new-tab` and `split`** show the new tab or pane: the session's active tab changes to it and
the new pane gets the focus. With `-d` every window and client keeps the tab and the focus it
had. The new pane gets the session's environment, as any new pane does. With `--json` they print
the session's, the tab's and the new pane's ids. When the program cannot start they say why, exit
with 1 and leave the session as it was. On Windows a command script (`.cmd`, `.bat`) is given its
arguments as they are, or the command refuses: a double quote, a percent sign, a line break or
another control character cannot be passed to one safely. There a program's name without an ending
is looked for in each folder of `PATH` as `.exe`, then `.cmd`, then `.bat`, whatever `PATHEXT`
says, and never in the current folder.

**`forget`** looks only at dormant sessions: a running session with the same name is not touched
and does not count. The dormant session's saved layout and screens are removed for good. With
`--json` it prints `{"v":1,"forgot":{"id":…,"name":…}}`.

**Who may.** Only you, on this machine or over SSH, and a paired device with the admin role. A
read-write device, another account you share with (root included), a program connected with a
token and `crabitty mcp` are refused (exit 7). Nobody is asked.

**`--json`** answers are one line each, an object with `"v":1`, described by the schema files
beside the commands (`kill-schema.json`, `new-schema.json`, `new-tab-schema.json`,
`split-schema.json`, `forget-schema.json` in `crates/session/src/ctl/`). A failure prints
`{"v":1,"error":{"name":…,"message":…}}` with the same exit code. A session daemon
older than the command answers none of these: they fail with exit 5 before anything changes.

## Moving tabs and panes between sessions

Four commands move what runs in one session into another session of the same daemon. No program
stops: the panes keep their programs, their screens and their ids.

```sh
crabitty join build -t work            # every tab of build into work; build goes away
crabitty move-tab -s build:2 -t work   # the second tab of build into work
crabitty move-pane -s %12 -t work      # pane 12 into work, split beside its focused pane
crabitty detach-pane -t %12 -n logs    # pane 12 out into a session of its own, named logs
```

| Command | Usage |
|---|---|
| `join` | `crabitty join SRC [-t DST] [-H HOST] [-y] [--json]` |
| `move-tab` | `crabitty move-tab -s SRC[:TAB] -t DST [-H HOST] [-y] [--json]` |
| `move-pane` (`join-pane`) | `crabitty move-pane -s PANE -t DST[:PANE] [-h \| -v] [-H HOST] [-y] [--json]` |
| `move-pane --new-tab` (`break-pane`) | `crabitty move-pane -s PANE --new-tab [-t SESSION] [-H HOST] [-y] [--json]` |
| `swap-pane` | `crabitty swap-pane [-s PANE] --left\|--right\|--up\|--down [-H HOST] [--json]` |
| `detach-pane` | `crabitty detach-pane [-t PANE] [-n NAME] [-H HOST] [--json]` |

- **`join`** adds every tab of the session `SRC` after the tabs of `DST`, with the parked panes
  too. `SRC` is then empty and goes away.
- **`move-tab`** moves one tab with all its panes. `-s build` takes the active tab of `build`,
  `-s build:2` its second tab, and `-s @ID` the tab with that id, in whichever session has it.
  The last tab of a session that has parked panes takes the whole session with it, as `join`
  does.
- **`move-pane`** moves one pane, shown or parked, and splits it beside the focused pane of
  `DST`, or beside the pane `-t DST:PANE` names: `-h` puts it to the side, `-v` below, and with
  neither it goes along the longer side. `join-pane` is the same command under tmux's name.
- **`move-pane` inside one session.** When `-t` names a pane or a tab of the pane's own session
  (`-t %7`, `-t @3`), the pane moves into that tab, beside the pane named or the tab's focused
  pane. `-t` with only the pane's own session is refused and says what to name.
- **`move-pane --new-tab`** makes the pane a tab of its own, where new tabs open: in its own
  session without `-t`, in another session with `-t SESSION`. `break-pane` is the same command
  under tmux's name.
- **`swap-pane`** changes the pane's place with its neighbour on the side you name; each takes
  the other's size. Without `-s` it is the pane the command runs in.
- **`detach-pane`** makes the pane a session of its own with one tab and prints the new
  session's name. `-n` names it; without `-n` the daemon chooses a name.

Sessions and panes are named as in [the targets above](#driving-a-pane-from-a-script): `NAME`,
`=NAME` or `$ID` for a session, `NAME:N`, `NAME:@ID` or `@ID` for a tab, `%ID`, `NAME:%ID` or
`NAME:TAB.PANE` for a pane. A part you leave out means the session or the pane the command runs
in: `join build` inside a pane of `work` brings `build` into `work`, and `detach-pane` alone takes
the pane it runs in. It never means the session used most recently: outside a session's pane, a
part left out is an error that names the option to give.

**Questions.** The daemon asks for your word before some moves, and the question comes on the
terminal; `-y` answers yes, and without a terminal the command refuses unless you pass `-y`. It
asks when a whole session moves and goes away, when the session you move into is shared with
other accounts and the one you take from is not (what moves becomes visible to them), and when
the session you take from is open in a window or a client (what moves leaves it there).

**Who may.** Only you, on this machine or over SSH (`-H HOST`), and a paired device with the admin
role. A read-only connection and another account never move anything; `--of` is refused. Nothing
of a tmux session moves, and nothing moves into one. A saved session must be started first. A
daemon of an older version cannot move tabs or panes and says so (exit code 5); update it with
`crabitty sessiond --upgrade`, which keeps your sessions running ([Live
upgrade](daemon.md#live-upgrade)).

**What the others see.** Windows and terminal clients of the session that went away are told
where it went: a window says "This session was brought into 'work'." and offers to go there, and
a terminal client leaves with "This session was brought into 'work'. To reach it: crabitty attach
-t work". The daemon raises `session.exited` with the reason `merged` for it
([Notifications](notifications.md)), and its access log records each move as `moved`.

With `--json` the move commands print the session that holds what moved, the tabs and panes that
moved and whether the source went away (`move-schema.json`); `detach-pane` prints the new
session, its tab and the pane (`detach-pane-schema.json`). See [Driving sessions from a
program](driving-sessions.md#moving-tabs-and-panes).

## Sessions on another host

Add `-H HOST` to run the command against the daemon on another machine over SSH:

```sh
crabitty ls -H build-server
crabitty attach -H build-server -t work
```

`HOST` is an `ssh_config` alias or `[user@]host`; it must be letters, digits, `.`, `_`, `-` (and
one `@`), or a bracketed IPv6 address. Crabitty runs `ssh` with agent and X11 forwarding off and
`--` before the alias, and starts `crabitty sessiond --stdio` on the other side. If the remote
command is installed elsewhere, set it per host:

```toml
[session.host."build-server"]
remote_command = "~/.local/bin/crabitty"
read_only = false
```

Password and passphrase prompts from `ssh` are shown by `attach` and `new` (in the terminal or
the window). The other commands (`ls`, `kill`, `notify`, …) run `ssh` in batch mode and cannot
ask: they need key-based authentication (or an agent) and a known host key. On Windows `ssh`
always runs in batch mode.

## Detaching and the prefix keys

Inside an attached session, keys go to the program except after the **prefix**, `Ctrl+B` by
default. Press the prefix, then a key:

| Key | Action |
|---|---|
| `d` | detach |
| `c` | new tab |
| `n` / `p` | next / previous tab |
| `1` … `9`, `0` | go to tab 1 … 9, 10 |
| `%` / `"` | split right / split down |
| arrow keys | focus the pane in that direction |
| `Ctrl`+arrow keys | resize the pane |
| `o` | next pane |
| `z` | zoom the pane |
| `x` / `&` | close the pane / the tab |
| `,` / `$` | rename the tab / the session |
| `!` | move the pane to a tab of its own |
| `b` | park the pane (into the tray) |
| `j` / `J` | show the tray / restore a parked pane beside the focused pane |
| `M` / `S` | monitor the pane for activity / silence |
| `g` | bring a job to the foreground |
| `[` | copy mode |
| `/` | search (copy mode with its search prompt) |
| `s` | session picker |
| `w` | open the session as a window (see below) |
| `P` | the programs that control the session (see [Driving a pane from a script](#driving-a-pane-from-a-script)) |
| `B` | bring a session, a tab or a pane of the same daemon into this session (see below) |
| `h` | the History screen: search the audit log (see below) |
| `:` | command palette |
| `r` | redraw |
| `?` | key help |

The key help (the prefix, then `?`) lists these keys and, in a part of its own, the palette's
actions that have no key.

Press the prefix twice to send it to the program. Change the bindings in the configuration:

```toml
[client]
prefix = "ctrl+a"            # or "none" for no prefix

[client.prefix_keys]
"v" = "split_right"
"x" = "none"                 # remove a default binding
```

### Bringing tabs and panes here, detaching, ending everything

The prefix and then `B` asks "Bring here (NAME, NAME:N or %ID):". Type a session's name to
bring all its tabs into this session, `NAME:N` for its tab `N`, or a pane's `%ID` (as
`crabitty ls --json --panes` lists it) for one pane, which is split beside the focused pane.
When the daemon wants your word first (see [Moving tabs and panes](#moving-tabs-and-panes-between-sessions)),
its sentence follows with "Bring it here? (y/n)". When this session is itself brought into
another one, the client leaves and says where it went and how to reach it.

Closing a pane (`x`) or a tab (`&`) in which a program runs asks, after the daemon's sentence on
what runs there, "Detach or close? (d/c, Esc cancels)". `d` makes it a session of its own that
keeps running, `c` closes it and ends what runs in it.

The prefix and then `!` makes the focused pane a tab of its own. From the palette (the prefix,
then `:`), `swap_pane:left` (and `right`, `up`, `down`) changes its place with the neighbour on
that side, `move_pane_to_tab` asks for the number of another tab of this session and puts the
pane into it, and `move_tab_to_window` and `move_pane_to_window` ask "Move tab to session (its
name):" or "Move pane to session (its name):" and move it into that session, where a pane
arrives as a tab of its own: a terminal has no windows, so the session stands for one. The
status line says "Moved to 'NAME'." A session daemon of an older version does not know these
moves, and the client says so.

Two actions have no key and run from the palette (the prefix, then `:`):

- `detach_pane` makes the focused pane a session of its own. The new session is named after the
  pane's program, and the status line says "Detached as 'NAME'."
- `session_end_all` ends every session of the daemon. It lists them ("This ends 3 sessions:
  build (cargo), notes, work. Type yes to end them:") and goes on only when you type the word
  `yes`. The client then leaves and says which sessions ended, which did not and why, and which
  were started meanwhile and left running.

Bringing and ending everything are refused in a session of another account and in a tmux
session; ending everything also on a read-only attachment. Give `detach_pane` or
`session_end_all` a key under `[client.prefix_keys]` if you use them often.

### The status line

The line at the bottom (`client.status`: `top`, `bottom` or `off`) shows the session, the host,
the tabs, the mode, the tray, jobs, its marks and the prefix. Its items, their order and the
figures of the computer the session runs on come from the `[status_bar]` section of the
configuration: see [The status bar](status-bar.md).

### When you change the configuration

The client follows changes to your config file while it is attached: the `[client]` settings
and `[client.prefix_keys]`, the window's `[keybinds]` it uses, `[search]`, the items and formats
of `[status_bar]`, `clipboard.osc52_write`, `colors.accent` and `colors.letterbox`. Only the
`[session]` settings `subscribe`, `lost_after` and `host` wait until you attach again. When the
changed file has a mistake, the status line says "Your config file has an error, so nothing
changed.", with the line and the problem when they are known, and the client keeps what it had.
When the file cannot be watched, it says "The terminal client cannot watch your config file;
changes to it apply when you attach again."

### Opening the session as a window

When the client runs in a Crabitty window on this machine, the prefix and then `w`
(`open_as_window`) opens the session in a session window, as `crabitty attach -t NAME --window`
would, and detaches the client. A read-only attach (`-r`) and `--independent` carry over to the
window. If the window cannot be asked for, the client stays attached and its status line says
why.

The key is offered, and listed in the key help, only where the window would appear in front of
you: the session belongs to the daemon on this machine, and the running Crabitty itself finds
the client in one of its ordinary windows. So the key is not offered over SSH (`-H HOST`, or a
client that itself runs on another machine), for a session on a paired device, for a tmux
server, inside a session window's pane, inside another terminal program or a terminal
multiplexer, or when no Crabitty window is running. Where it is not offered, pressing it says
that the session cannot be opened as a window from there.

### The History screen

The prefix and then `h` (or `history` in the palette) opens the History screen over the panes:
the audit log's search, a pane's commands in order and a command's details, as in a window's
History tab (see [Searching what ran](history.md)). The prefix and then `h` again, or `q` on an
empty search line, closes it.

A line at its top names the logs it reads: "Sessions on" the computer whose session daemon you are
attached to, "Windows on this computer" when the client runs on that same computer as the
daemon's account, and "Marked computers" with how many the SSH Manager of the computer the client
runs on has marked. When the client runs elsewhere, the windows' log is not read and the screen
says "Windows' history is kept by each computer's terminal window and is not reachable from here."

| Keys | Effect |
|---|---|
| typing | edits the search line |
| `Enter` | opens the result, the line or the details under the cursor |
| digits | run the action with that number in a command's details |
| `Esc`, `Alt+Left`, `Backspace` on an empty search line | go back |
| arrows, `PgUp` / `PgDn`, `Home` / `End` | move |
| `Alt+r` | turns **Search remote systems** on or off |
| `Alt+l` | turns **Search this computer** on or off |
| `/` | in a pane's commands, searches their text |

The status line shows the two switches ("[x] This computer  [ ] Marked computers"); a click on
one turns it. The wheel scrolls, a click selects and a double click opens. The prefix keys still
work while the screen is open, and copy mode (the prefix, then `[`) copies from it; keys you bound
in `[keybinds]` without the prefix are not passed to it. Stored output is shown as text and colours
only: nothing a log holds can change your terminal.

The screen opens only for the owner of the audit log. On another account's session, a read-only
attachment, a paired device or a tmux session it says "The audit log can only be read by its
owner." It cannot do everything the window's tab does:

- It never asks for a password. A computer that needs sign-in says "Connect to web1 once in a
  window or with ssh, then try again here."
- It cannot accept a computer's changed audit key: "Its audit key changed: accept the new key in
  the History tab of a window."
- It cannot add a computer by name: "Computers are read here when they are marked in the SSH
  Manager, or for one search with on:NAME."
- Its two switches start as this computer on and remote systems off each time: it does not read
  the audit log's settings **Search this computer by default** and **Search remote systems by
  default**.
- Its first result line uses the tab's own words, so it may say "this computer" for the sessions
  of the computer you are attached to over ssh.

## Copy mode

| Keys | Effect |
|---|---|
| `Esc`, `q`, `Ctrl+C`, `Ctrl+G` | leave |
| arrows, `h` `j` `k` `l` | move |
| `PgUp` / `PgDn`, `Ctrl+U` / `Ctrl+D` | page, half page |
| `Home` or `0`, `End` or `$` | line start / end |
| `g` / `G` | oldest row / back to the live bottom |
| `v` or `Space` | start or clear a selection |
| `y` or `Enter` | copy the selection and leave |
| `/` / `?` | search forward / backward; `n` / `N` repeat / reverse |

Search covers the rows the client holds; rows only the daemon still has are not searched yet.
It follows the `[search]` settings (`case`, `regex`, `wrap` and `max_matches`). With `wrap =
false`, a search that passes the last match says "no more matches below: TEXT" (or "above"
when it searches backward); a search that finds nothing says "not found: TEXT".

## Mouse

Click a tab in the status line to switch to it; click a tray card to restore it beside the
focused pane (middle or right click dismisses it); drag a divider to resize. When a program asked for
mouse reports, the mouse goes to it unless you hold `Shift`. The wheel scrolls back into copy mode
(on an alternate screen with alternate scroll it sends arrow keys). Dragging selects, and with
`client.copy_on_select = true` (the default) releasing copies.

A press in a pane gives it the focus and acts at once: drag in any pane to select there, without
clicking it first; where the program in that pane uses the mouse, the press goes to the program.

The pane under the pointer can also take the focus when the pointer moves:

```toml
[client]
focus_follows_mouse = true   # the default is false
```

While this is on and the tab has more than one pane, the client asks the terminal it runs in to
report every move of the pointer, which is a few bytes for each cell the pointer crosses (over
`ssh` too); that is why it is off unless you switch it on. The focus follows only a pointer that
moves: after you move the focus with a key, the pane under the pointer takes it back only when
the pointer has moved two cells. It waits while a button is held and while copy mode, a prompt
or the history screen is open.

## Inside a session pane

A pane that a session started has `CRABITTY_SESSION` and `CRABITTY_PANE` in its environment. A
shell that was already running when its window became a session does not have them: it
started before the session existed, and a running program's environment cannot be changed. The
commands do not depend on the variables: they ask the daemon, which finds the pane from the
process that asks. So `detach`, and the check below, work in both kinds of pane.

Attaching to the same session from inside one of its own panes is refused (use `--nested` to
force it); attaching another session from inside a pane works, shown nested.

On Windows the in-terminal client runs in a console window: Windows Terminal, Command Prompt or
PowerShell. There `crabitty attach` starts `crabitty.com`, the console build, which draws the
session in that same console and ends with the session's exit status. It needs Windows 10
version 1809 or later; on an older console it stops with "this console does not understand
terminal sequences; the in-terminal client needs Windows 10 version 1809 or later". Its handling
of the console (keys, resizing, giving the console back, also after the client is ended from
outside) has run on one of the project's build machines; attaching from a console window with a
person at it has not yet been tried.
