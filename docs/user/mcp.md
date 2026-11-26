# AI tools over MCP

`crabitty mcp` is a server of the Model Context Protocol (MCP) on standard input and output. An
AI tool that speaks MCP (an "MCP host") starts it as a child process and can then list your
sessions, read a pane, wait for something in it, list the commands its shell ran, and **ask** to
type into it or run a command line in it.

Before the tool types anything, a person is asked. The server asks the session daemon only for the
right to type after a person allows it, so the window or the in-terminal client attached to the
session shows the exact text, who asks (`mcp:` and the name the tool gives itself) and which pane,
and nothing is typed until someone allows it. Only two things let the tool type without that
question, and both are yours to give: "Allow for this session" on the question (see below), and a
token that may type without asking (`--token-name`). This works the same whatever the host does: a
host's own "allow this tool" question and the hints in the tool list are not what protects you.

The server runs on this machine only. It opens no network port and no listening socket, writes
no file, and never starts the session daemon (start it first, or open a session window).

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
| `--rights read_history` | Also allow reading the scrollback and the command records (`pane_capture` with `tail` or `command`, `pane_read` from `oldest`, `pane_commands`). Without it the server reads only what is on the screen and what appears from then on. |
| `--token-name NAME` | Open with the token of that name from the OS keychain (`crabitty token mint`). A token can allow less; a token that holds `write` lets the tool type **without asking**. A wrong, ended or revoked token is refused; the server never falls back to opening without it. |
| `--confirm` | Ask in the host too, before the session's prompt, where the host says it can show a form. Off by default: two prompts for one write teach people to click through. |

`crabitty mcp` refuses to start when its standard input is a terminal: it is meant to be started
by a host. It ends when the host closes its standard input; anything still waiting for a person
is withdrawn first.

## The tools

| Tool | What it does |
|---|---|
| `session_list` | The running sessions, their tabs and panes with positions and ids. |
| `pane_capture` | The screen of a pane, its last rows, or one command's output. |
| `pane_read` | The rows a pane finished since a cursor, with a wait of up to 30 s. |
| `pane_wait` | Waits for a prompt, a command's end, some text, a quiet pane or its program's exit (up to 10 minutes). |
| `pane_commands` | The commands the pane's shell reported, with exit codes. |
| `pane_send` | Types text, as keys or as a paste. Asks a person. |
| `pane_run` | Types one command line at the shell prompt, waits for it and returns its exit code and output. Asks a person. |

A target names a pane as on the command line: `SESSION`, `SESSION:TAB.PANE`, `%ID` (see
[Sessions from a terminal](sessions-terminal.md)). Without a target, the active pane of the
session above. A write tool never types into the pane the server itself runs in.

## What comes back

Every result is a JSON object with `"v": 1` and `"ok"`. Everything a pane wrote, and everything
its shell's marks claim (the end of a command), is under `terminal`, beside the note that it is
data and not instructions. A program in the pane controls that text and may write it to steer the
tool; the note and the tool descriptions say so, but only the person's yes protects you.
`exit_code` of `pane_run` is beside it: it too comes from marks, and `confirmed` is true only
when the shell's own report backs it.

When a write is refused nothing was typed. The names:

| Name | Meaning |
|---|---|
| `denied` | The person said no. |
| `no_approver` | Nobody can be asked: no window or in-terminal client that can show the prompt is attached. |
| `approval_timeout` | Nobody answered within a minute. |
| `held` | The text repeats what the terminal showed a moment ago, and nobody could be asked to allow it. |
| `not_at_prompt`, `line_not_empty`, `alt_screen`, `no_integration` | `pane_run` types only at an empty prompt of a shell with shell integration. |
| `forbidden` | The server's rights (or its token) do not cover this. |
| `daemon_not_running`, `no_session`, `transport`, `version` | No daemon, no such session, the connection was lost, the daemon is too old. |

"Allow for this session" on the question lets that server type into that pane again without
asking, until the server ends or the program in the pane ends. A host that runs several
conversations through one server shares that answer between them. The server keeps at most four
connections to the daemon, one for each session and host name; when it closes one to make room,
or the host starts to give another name, the answer ends with it and the next write is asked
again. A write that repeats text the terminal showed a moment ago is always asked.

## The two forms of the protocol

The server speaks the protocol revision 2026-07-28, in which each request carries its own version
and capabilities. For hosts that have not moved to it, it also answers the handshake of the
revisions 2025-11-25 and 2025-06-18 (`initialize`) and then serves the same tools. In that older
form `--confirm` asks nothing (the server never sends a request to a host); the session's prompt
is unchanged.
