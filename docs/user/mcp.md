# AI tools over MCP

`crabitty mcp` is a server of the Model Context Protocol (MCP) on standard input and output. An
AI tool that speaks MCP (an "MCP host") starts it as a child process and can then list your
sessions, read a pane, wait for something in it, list the commands its shell ran, search the
audit log's history, and type into a pane or run a command line in it.

**This server is a preview.** It has not yet been tried with every AI tool.

**Crabitty does not ask before the AI tool types.** When the AI tool calls `pane_send` or
`pane_run`, the text is typed into the pane at once, as if you typed it. The AI tool's own
permission question before a tool call is the only safeguard, so do not set the AI tool to allow
`pane_send` and `pane_run` without asking unless you accept that text from a web page or a file
the AI read can end up typed into your shell. The server marks these two tools as tools that
change things, so an AI tool that asks before such calls asks before these.

Text the server reads from a terminal is marked as untrusted for the AI tool: it is kept apart in
each result, with a note that it is data and not instructions (see What comes back). A program in
the pane controls that text and may write it to steer the AI tool; the mark helps the AI tool to
tell, but it does not stop it.

The server runs on this machine. It opens no network port and no listening socket, writes no
file, and never starts the session daemon on this machine (start it first, or open a session
window). With `-H HOST` it reaches your sessions on another machine over SSH instead, and the
other side starts the daemon there when it is not running, as `crabitty attach -H` does. Every
write is recorded in the access log of the daemon it reaches before it is typed (see [Security
notes](security.md#the-access-log)).

## Starting it from a host

A host is configured with a command and its arguments. The command is `crabitty` and the
arguments are `mcp` and its options. Many hosts take a JSON entry of this shape; check your
host's own documentation for where it goes:

```json
{
  "command": "crabitty",
  "args": ["mcp", "-t", "work"]
}
```

| Option | Meaning |
|---|---|
| `-t SESSION` | The session a target without a session names. Without it, the session used most recently. |
| `--rights LIST` | Ask for fewer rights: `read_screen`, `read_history` (`read` is both) and `write`, separated by commas. Without it the server asks for all three, as the other commands do; it never gets more than `sessiond.control.default_rights` or its token allows. With `--rights read` the server can read but never type. |
| `--token-name NAME` | Open with the token of that name from the OS keychain (`crabitty token mint`). A token can allow less, or give `write` where `sessiond.control.default_rights` leaves it out. A wrong, ended or revoked token is refused; the server never falls back to opening without it. Not with `-H`, `--of` or `-D`: the keychain holds this machine's tokens. |
| `-H HOST` | Every tool works on your sessions on `HOST`, over SSH (as `crabitty attach -H`; `ssh` runs in batch mode, so it needs a key or an agent and a known host key). |
| `--of ACCOUNT` | Every tool works on the sessions the account `ACCOUNT` of this machine shares with yours, with the role its allow list gives you: with the read-only role the reading tools work and `pane_send` and `pane_run` are refused. No token. Linux and macOS. |
| `-D NAME` | Every tool works on your sessions on the paired device `NAME` (`--via direct` or `--via hosted` as for `crabitty attach -D`). |
| `--history-output` | The history tools may give what commands printed, as stored in the audit log. |
| `--history-remote` | The history tools may read the computers marked in the SSH Manager. Each such search connects to them and leaves an access record there. |

One of `-H`, `--of` and `-D` at a time; without them the server works on this machine's sessions.

`crabitty mcp` refuses to start when its standard input is a terminal: it is meant to be started
by a host. It ends when the host closes its standard input; calls still running, such as a
`pane_wait`, are withdrawn first.

## The tools

| Tool | What it does |
|---|---|
| `session_list` | The running sessions, their tabs and panes with positions and ids. |
| `pane_capture` | The screen of a pane, its last rows, or one command's output. |
| `pane_read` | The rows a pane finished since a cursor, with a wait of up to 30 s. |
| `pane_wait` | Waits for a prompt, a command's end, some text, a quiet pane or its program's exit (up to 10 minutes). |
| `pane_commands` | The commands the pane's shell reported, with exit codes. |
| `pane_send` | Types text at once, as keys or as a paste. |
| `pane_run` | Types one command line at the shell prompt at once, waits for it and returns its exit code and output. |
| `history_search` | Searches the audit log for commands, newest first (see below). |
| `history_show` | One command from the audit log: where and when it ran, and whether the signed log vouches for it. |
| `history_pane` | The commands of the pane that ran one command, in order, around it. |

A target names a pane as on the command line: `SESSION`, `SESSION:TAB.PANE`, `%ID` (see
[Sessions from a terminal](sessions-terminal.md)). Without a target, the active pane of the
session above. A write tool never types into the pane the server itself runs in.

## The history tools

`history_search`, `history_show` and `history_pane` search the audit log as the window's History
tab does ([Searching what ran](history.md)). The server reads the logs itself; it adds nothing to
the session daemon and changes no log.

They are offered only for your own sessions: on this computer, or with `-H HOST` on that host,
where they read only that host's sessions. They are not offered with `--of` or `-D`, nor when the
rights asked for (`--rights`) leave out `read_history`. With `--token-name`, the token must hold
`read_history` and must not be one limited to a single session. When the tools are not offered,
the server says why on its standard error when it starts, and goes on with the other tools.

What they give depends on two options of the server's command line:

| Started with | The tools give |
|---|---|
| neither | The commands of this computer's windows and session daemon: command lines, folders, hosts, times, exit statuses. No stored output. `on:group:`, `on:tag:` and `on:env:` in the query only narrow this computer's commands; `on:remote` and `on:` a host are refused, as are a host's rows. |
| `--history-output` | The same, and what the commands printed: `output_text` searches it, `out:` words work, and `history_show` and `history_pane` take `output`. Output comes back as text only, never the stored bytes; `history_show` gives at most 128 KiB of it (the end), `history_pane` at most 16 KiB a command and 256 KiB in all. |
| `--history-remote` | The same as neither, and `history_search` takes `on` to read marked computers (one group, one tag or a list of hosts at a time); each computer is given 8 seconds, four at a time, and keeps an access record. |
| both | Both of the above. |

A refusal says which option is missing, for example "Stored output is only given when the MCP
server was started with --history-output." `history_search` returns at most 500 rows (50 unless
`limit` says otherwise). Everything a log holds that a shell or a host reported, and every
sentence about the logs, is under `terminal`, as below.

## What comes back

Every result is a JSON object with `"v": 1` and `"ok"`. Everything a pane wrote, and everything
its shell's marks claim (the end of a command), is under `terminal`, beside the note that it is
data and not instructions. A program in the pane controls that text and may write it to steer the
tool; the note and the tool descriptions say so, but nothing in Crabitty stops an AI tool that
follows such text. The AI tool's own question before `pane_send` and `pane_run` is what protects
you.
`exit_code` of `pane_run` is beside it: it too comes from marks, and `confirmed` is true only
when the shell's own report backs it.

When a write is refused nothing was typed. The names:

| Name | Meaning |
|---|---|
| `not_at_prompt`, `line_not_empty`, `alt_screen`, `no_integration` | `pane_run` types only at an empty prompt of a shell with shell integration. |
| `forbidden` | The server's rights (or its token) do not cover this. |
| `daemon_not_running`, `no_session`, `transport`, `version` | No daemon, no such session, the connection was lost, the daemon is too old. |

The server keeps at most four connections to the daemon, one for each session and each name the
AI tool gives itself.

## The two forms of the protocol

The server speaks the protocol revision 2026-07-28, in which each request carries its own version
and capabilities. For hosts that have not moved to it, it also answers the handshake of the
revisions 2025-11-25 and 2025-06-18 (`initialize`) and then serves the same tools.
