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
```

| Command | Options |
|---|---|
| `new` (`new-session`) | `-s NAME`, `-d` detached, `-c DIR` working directory, `--profile P`, `-H HOST`, `--window`, `-r` read-only, `--nested`, `-- PROGRAM ARGS…` |
| `attach` (`a`, `at`, `attach-session`) | `-t NAME`, `-H HOST`, `-r` read-only, `-d` detach the other clients, `--independent` (own view), `--window`, `--nested` |
| `ls` (`list-sessions`) | `-H HOST`, `--json`, `--all` or `-a` (also dormant sessions) |
| `kill` (`kill-session`) | `-t NAME`, `-H HOST`, `-y` |
| `kill-server` | `-H HOST`, `-y`: ends every session and stops the daemon |
| `rename` (`rename-session`) | `-t NAME NEW` |
| `detach` (`detach-client`) | inside a session pane: detaches the client showing it; `-s NAME` detaches every client of a session |
| `resurrect` | `-t NAME`: brings a dormant session back (see [the daemon](daemon.md)) |
| `resize-policy` | `-t NAME smallest|active|largest|fixed:COLSxROWS`, `-H HOST` |

Session names are 1 to 64 characters of letters, digits, `.`, `_` and `-`.

`crabitty ls --json` prints `{"v":1,"sessions":[…]}`; the fields are described by
`crates/session/src/ctl/ls-schema.json`.

`detach -a` is not built: it is refused. Use the detach key in the client, or `detach -s NAME`.

Every command prints its usage with `--help` or `-h` (`crabitty ls --help`,
`crabitty devices -h`) and exits 0 without doing anything else. Words after `--` belong to the
program you start, so `crabitty new -s x -- grep --help` runs `grep --help` in the session.
`hook` passes its words to a plugin, so only `crabitty hook --help` on its own shows the usage.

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

When a session ends while you are attached, `attach` exits with the code of its last pane
(128 + n when that program died by signal n).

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
| `b` | park the pane (into the tray) |
| `j` / `J` | show the tray / restore a parked pane |
| `M` / `S` | monitor the pane for activity / silence |
| `g` | bring a job to the foreground |
| `[` | copy mode |
| `/` | search (copy mode with its search prompt) |
| `s` | session picker |
| `:` | command palette |
| `r` | redraw |
| `?` | key help |

Press the prefix twice to send it to the program. Change the bindings in the configuration:

```toml
[client]
prefix = "ctrl+a"            # or "none" for no prefix

[client.prefix_keys]
"v" = "split_right"
"x" = "none"                 # remove a default binding
```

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

## Mouse

Click a tab in the status line to switch to it; click a tray card to restore it (middle or right
click dismisses it); drag a divider to resize; click a pane to focus it. When a program asked for
mouse reports, the mouse goes to it unless you hold `Shift`. The wheel scrolls back into copy mode
(on an alternate screen with alternate scroll it sends arrow keys). Dragging selects, and with
`client.copy_on_select = true` (the default) releasing copies.

## Inside a session pane

A pane knows it runs in a session through `CRABITTY_SESSION` and `CRABITTY_PANE`. Attaching to
the same session from inside one of its own panes is refused (use `--nested` to force it);
attaching another session from inside a pane works, shown nested.

The in-terminal client is not available on Windows yet; use `--window` there.
