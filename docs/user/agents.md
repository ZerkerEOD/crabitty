# The agents plugin

The bundled agents plugin keeps track of the coding agents you run: Claude Code, Codex, Copilot
CLI, opencode and Antigravity. It knows which of them run now and where, which stopped a short
while ago, and keeps a record of which agent ran in which folder. It takes you to a running agent,
picks a stopped one up again, shows transcripts, and lets a watching client answer Claude Code's
permission requests. It comes in two parts: `io.zerkersec.agents` runs in the daemon and
`io.zerkersec.agents-ui` in the window. The window part's actions are "Agents: Open", "Agents:
Send Prompt…", "Agents: Start … Here" for each of the five agents, "Agents: Install Hooks (…)"
and "Agents: Remove Hooks (…)" for Claude Code and Codex, and "Agents: Demo".

## Which agents, and how far

| | Claude Code | Codex | Copilot CLI | opencode | Antigravity |
|---|---|---|---|---|---|
| Program | `claude` | `codex` | `copilot` | `opencode` | `agy` |
| Found in a pane | yes | yes | yes | yes | yes |
| Found in another terminal | yes | yes | yes | no | yes |
| Transcript to read | yes | yes | no | no | no |
| Shows "waiting" | yes | after a turn, with the hook | no | no | no |
| Resumed with | `claude --resume ID` | `codex resume ID` | `copilot --resume=ID` | not from here | `agy --conversation ID` |
| Hooks | yes | yes | no | no | no |

- **Copilot CLI** is found by its program. The start of its session files
  (`~/.copilot/session-state`) gives the session's id, folder and start, so a stopped one can be
  resumed. Only that folder is looked at: one set with `COPILOT_HOME` is not, and an agent that
  uses it is found by its program but cannot be resumed from here.
- **opencode** is found in panes only. It can keep one shared program running in the background
  for your whole account, whose folder says nothing about the project you work in, so an
  `opencode` outside the panes is never listed. It keeps its sessions in a database that the
  plugin does not read: there is nothing to resume from here, so a stopped `opencode` leaves the
  list. The record of runs keeps it.
- **Antigravity** is followed through its terminal command `agy` only, not through its desktop
  app or its editor. It records the newest conversation of each folder, and that conversation is
  the one resumed.

These three show that they run and that they ended, never that they wait for you: that takes a
hook, and the plugin installs none for them.

What is said here about Copilot CLI, opencode and Antigravity follows their published
documentation. It has not been tried with the programs themselves.

## The list

"Agents: Open", or a click on the plugin's item in the window's status area, opens the list. It
has two groups, and each agent appears once, however many sessions the window is attached to.

- **Running** holds an agent only for as long as its program runs. An agent in a pane of a
  session reads "Running in session work, tab 2". An agent started in another terminal, or in a
  tmux that the daemon did not adopt, reads "Running outside Crabitty, pid 4242". With no agent
  running, the group says "No agent is running. Recent agents appear below."
- **Recent** holds agents that no longer run and whose session changed lately, newest first. It is folded until you open it; its heading counts them, for example "Recent (3)".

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
  its transcript instead, for the agents that have one.
- **An agent running in another terminal**: its transcript is shown, read only, under the line
  "This agent is running in another terminal (pid N). It cannot be resumed here while it runs."
  For an agent without transcripts you get that sentence alone.
- **A stopped agent**: it is resumed with the command of the table above, in the folder it worked
  in, from the window you are in. One that cannot be resumed says why. Where it opens follows
  the setting `open_in`: a new tab, a split beside the focused pane, or a new window. When that
  folder no longer exists, nothing starts and the list says "The folder this agent worked in no
  longer exists:" with the folder. An agent that runs anywhere is never resumed a second time.

"Agents: Start Claude Code Here", and the same action for each other agent, starts a new agent in
the folder of the focused pane, which must have reported its folder. Starting and resuming from
your own window is always allowed; the `workspaces` setting below limits only starts asked for by
another device.

## The record of runs

The daemon part records each run of an agent: which agent, in which folder, when it started and
ended, its session ids, and the pane and process id it had. It never records what followed the
program's name or anything of the conversation. The record is on this computer only, in the
plugin's own folder, for 90 days unless `keep_runs_days` says otherwise. It is kept in one file
for each month, and a file goes when all of it is older than that.

```sh
crabitty agents runs                              # the latest runs
crabitty agents runs --under ~/work --since 7d    # below one folder, in the last week
crabitty agents list                              # the known agents and how each is started
```

- The start is the moment the command was typed, when shell integration marks it; else what the
  agent's hook or session file says; else what the list of running programs says. On macOS and
  Windows that list tells the real start. On Linux it does not, so the start is the time the
  plugin first saw the program, which may have started earlier. Such a start is shown with `~`.
- Only a run that has ended has a command line to resume it, and only while no other agent runs,
  or may be running, that session.
- A run that was going when the daemon stopped, and is gone when it starts again, has no known
  end. Its length is shown with `+`.
- `also_count` names other programs to record. They are found only by the command typed in a
  pane with shell integration, so one started through an alias or `npx` is missed, and they are
  recorded under their own name.
- With `-H HOST` the record of another computer is read over ssh. Paired devices and accounts you
  share a session with cannot read it.

[Driving sessions from a program](driving-sessions.md#agent-runs) describes the options, the
`--json` answer and the exit statuses.

**Switching the plugin off stops all tracking.** Nothing looks for agents, nothing is recorded,
and `crabitty agents runs` says that the plugin is off. What was recorded before stays in the
plugin's folder until the plugin runs again and removes what is too old. To remove it all, set
`keep_runs_days` to 0 while the plugin is on.

## What it reads and writes

| Access | What |
|---|---|
| reads | `~/.claude/projects/*/*.jsonl` (Claude Code transcripts), `~/.codex/sessions/…/rollout-*.jsonl` (Codex), `~/.claude/settings.json`, `~/.codex/config.toml`, `~/.copilot/session-state/*/events.jsonl` (Copilot CLI, the first lines), `~/.gemini/antigravity-cli/cache/last_conversations.json` (Antigravity); of a transcript that nobody looks at, only its first lines, once |
| writes | the record of runs in its own folder; `~/.claude/settings.json` and `~/.codex/config.toml` only when you install or remove hooks |
| other | your own `claude`, `codex`, `copilot`, `opencode` and `agy` programs (their process id, when they started and their folder; never what they were started with), the commands typed in panes (only the first word is used, to see an agent start), writing to panes (sending a prompt), opening tabs, splits or windows that run one of the five, raising events |

To see which agents run, the daemon part holds a permission that the Plugins page shows as "See
which of these programs are running, in which folders", followed by the five names, with the note
"Only programs with these names, and never what they were started with." It sees only programs of
your own account.

The plugin has no network access. Everything the agents write is cleaned of control characters
before it is shown, stored or logged.

## Settings

The settings are in the plugin's card on the Plugins page of the settings window, under
"Settings", or under `[plugin."io.zerkersec.agents"]` and `[plugin."io.zerkersec.agents-ui"]`
in the configuration file. A change applies at once.

- `recent_hours` (default 24, 0 to 8760): a stopped agent is listed under Recent while its
  session changed within this many hours; 0 hides the group.
- `recent_max` (default 20, 1 to 200): how many stopped agents Recent lists at most.
- `keep_runs_days` (default 90, 0 to 3650): how many days the record of runs is kept, by whole
  months. 0 removes what is there and keeps nothing.
- `also_count` (empty): names of other programs to show and record as agents, such as `aider`, at
  most 16, each up to 32 letters, digits, dots, dashes and underscores.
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

The hooks exist for Claude Code and Codex. The plugin works without them. With them, Claude Code
tells it at once when it starts, works, waits, asks for permission and ends, and what the hooks
say wins over what the plugin works out by itself. "Agents: Install Hooks (Claude Code)" shows the exact change to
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

Checked against the help output and the documentation of Claude Code 2.1.319 and codex-cli
0.163.0, not against every version: Claude Code's default hook timeout, and that `"matcher": "*"`
covers every tool for PermissionRequest; the shape of Claude Code's transcript records; Codex's
`notify` argument convention and the layout of its rollouts (compressed `.jsonl.zst` rollouts are
not read).
