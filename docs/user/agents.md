# The agents plugin

The bundled agents plugin keeps track of the coding agents you run, Claude Code and Codex: which
of them run now and where, and which stopped a short while ago. It takes you to a running agent,
picks a stopped one up again, shows transcripts, and lets a watching client answer Claude Code's
permission requests. It comes in two parts: `io.zerkersec.agents` runs in the daemon and
`io.zerkersec.agents-ui` in the window. The window part's actions are "Agents: Open", "Agents:
Send Prompt…", "Agents: Start Claude Code Here", "Agents: Start Codex Here", "Agents: Install
Hooks (…)", "Agents: Remove Hooks (…)" and "Agents: Demo".

## The list

"Agents: Open", or a click on the plugin's item in the window's status area, opens the list. It
has two groups, and each agent appears once, however many sessions the window is attached to.

- **Running** holds an agent only for as long as its program runs. An agent in a pane of a
  session reads "Running in session work, tab 2". An agent started in another terminal, or in a
  tmux that the daemon did not adopt, reads "Running outside Crabitty, pid 4242". With no agent
  running, the group says "No agent is running. Recent agents appear below."
- **Recent** holds agents that no longer run and whose transcript changed lately, newest
  first. It is folded until you open it; its heading counts them, for example "Recent (3)".

The plugin's item in the status area is a robot and the number of running agents. While running
agents wait for you the robot turns amber with a red dot on its corner, and holding the pointer
over it says how many, for example "2 of 15 agents waiting". With "Status pills" set to "Icons
and words" the item reads "15 agents", or "2 agents waiting" while agents wait.

To tell which transcript belongs to which running agent, the plugin compares the folder the agent
works in with the folder each transcript records, and the time the agent started. When two agents
work in the same folder and their transcripts cannot be told apart, the row says "transcript not
known" instead of guessing, and the stopped transcripts of that folder are not offered for
resuming while those agents run.

## Choosing an agent

Enter, a click, or "Open" on a row:

- **An agent running in a pane**: its window comes forward with that tab and pane in focus. When
  no window shows its session, the session opens in a new window first. "Show Transcript" shows
  its transcript instead.
- **An agent running in another terminal**: its transcript is shown, read only, under the line
  "This agent is running in another terminal (pid N). It cannot be resumed here while it runs."
- **A stopped agent**: it is resumed with `claude --resume <session id>` or `codex resume
  <session id>`, in the folder its transcript records, from the window you are in. Where it
  opens follows the setting `open_in`: a new tab, a split beside the focused pane, or a new
  window. When that folder no longer exists, nothing starts and the list says "The folder this
  agent worked in no longer exists:" with the folder. An agent that runs anywhere is never
  resumed a second time.

"Agents: Start Claude Code Here" and "Agents: Start Codex Here" start a new agent in the folder of
the focused pane, which must have reported its folder. Starting and resuming from your own window
is always allowed; the `workspaces` setting below limits only starts asked for by another device.

## What it reads and writes

| Access | What |
|---|---|
| reads | `~/.claude/projects/*/*.jsonl` (Claude Code transcripts), `~/.codex/sessions/…/rollout-*.jsonl` (Codex), `~/.claude/settings.json`, `~/.codex/config.toml`; of a transcript that nobody looks at, only its first lines, once |
| writes | only `~/.claude/settings.json` and `~/.codex/config.toml`, and only when you install or remove hooks |
| other | your own `claude` and `codex` programs (their process id, when they started and their folder; never what they were started with), writing to panes (sending a prompt), opening tabs, splits or windows that run `claude` or `codex`, raising events |

To see which agents run, the daemon part holds a permission that the Plugins page shows as "See
which of these programs are running, in which folders: claude, codex", with the note "Only
programs with these names, and never what they were started with." It sees only programs of your
own account.

The plugin has no network access. Everything the agents write is cleaned of control characters
before it is shown, stored or logged.

## Settings

The settings are in the plugin's card on the Plugins page of the settings window, under
"Settings", or under `[plugin."io.zerkersec.agents"]` and `[plugin."io.zerkersec.agents-ui"]`
in the configuration file.

- `recent_hours` (default 24, 0 to 8760): a stopped agent is listed under Recent while its
  transcript changed within this many hours; 0 hides the group.
- `recent_max` (default 20, 1 to 200): how many stopped agents Recent lists at most.
- `open_in` (window part; `tab`, `split` or `window`, default `tab`): where a resumed or newly
  started agent opens.
- `workspaces`: absolute folder patterns, such as `/home/you/work/*` or `C:\Users\you\work\*`
  (`*` stands for one folder name; `~` is not expanded), in which a phone or another computer
  watching the daemon may start an agent. An empty list refuses every such start. It never
  limits your own window.
- `permission_timeout` (seconds, 1 to 600, default 120), `launcher` (the program the installed
  hooks run; empty means `crabitty` found on the agent's `PATH`) and `demo` (scripted agents
  for trying the list).

## Installing the hooks

The plugin works without hooks. With them, Claude Code tells it at once when it starts, works,
waits, asks for permission and ends, and what the hooks say wins over what the plugin works out
by itself. "Agents: Install Hooks (Claude Code)" shows the exact change to
`~/.claude/settings.json` first, and writes it only if the file is still the one you looked at.
It adds one hook group each for SessionStart, UserPromptSubmit, Notification, Stop, SessionEnd and
PermissionRequest, each running `crabitty hook io.zerkersec.agents claude`: the status hooks with a
10 s timeout, the permission hook with `permission_timeout` plus 10 s. On Windows a launcher path
with spaces is written in double quotes. For Codex it adds a `notify` entry to
`~/.codex/config.toml`, and never replaces one that is not the plugin's. Turning the plugin off
does not remove the hooks: use "Agents: Remove Hooks".

## Permissions

The daemon holds a Claude Code permission request for an answer only when the request comes from
a session pane it verified (the hook's process must descend from that pane's shell, on Linux,
macOS and Windows alike) and a read-write client is watching that agent. The first read-write
answer wins; read-only clients see the request, and their answers are ignored. With no watcher,
or after `permission_timeout`, the hook gives no decision and Claude Code asks in its own terminal
as usual. Nothing ever answers "allow" for you. Codex's permission requests are not held: Codex
asks in its own terminal.

## Windows

On Windows the folder of an agent that runs as a 32-bit program cannot be read, so such an agent
is listed as running with its process id but without a transcript.

## Unverified

Checked against the help output and the documentation of Claude Code 2.1.335 and codex-cli
0.163.0, not against every version: Claude Code's default hook timeout, and that `"matcher": "*"`
covers every tool for PermissionRequest; the shape of Claude Code's transcript records; Codex's
`notify` argument convention and the layout of its rollouts (compressed `.jsonl.zst` rollouts are
not read).
