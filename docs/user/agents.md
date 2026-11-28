# The agents plugin

The bundled agents plugin follows Claude Code and Codex running in session panes: their status,
their transcripts and, for Claude Code, their permission requests, which you can answer from any
read-write client. It has two parts: `io.zerkersec.agents` in the daemon and
`io.zerkersec.agents-ui` in the GUI (actions "Agents: Open", "Agents: Send Prompt…", "Agents:
Start Claude Code Here", "Agents: Start Codex Here", "Agents: Install Hooks (…)", "Agents: Remove
Hooks (…)", "Agents: Demo").

## What it reads and writes

| Access | Files |
|---|---|
| reads | `~/.claude/projects/*/*.jsonl` (Claude Code transcripts), `~/.codex/sessions/…/rollout-*.jsonl` (Codex), `~/.claude/settings.json`, `~/.codex/config.toml` |
| writes | only `~/.claude/settings.json` and `~/.codex/config.toml`, and only when you install or remove hooks |
| other | process information of panes, writing to panes (sending a prompt), opening panes running `claude` or `codex`, raising events |

It has no network access. Everything the agents write (transcripts, tool names, paths) is
cleaned of control characters before it is shown, stored or logged.

Settings, under `[plugin."io.zerkersec.agents"]`: `permission_timeout` (seconds, 1 to 600,
default 120), `workspaces` (absolute globs; `~` is not expanded), `launcher`, `demo`. In the
settings window they are in the plugin's card on the Plugins page, under "Settings".

## Installing the hooks

"Agents: Install Hooks (Claude Code)" shows the exact change to `~/.claude/settings.json` first
and writes it only if the file is still the one you reviewed. It adds one hook group each for
SessionStart, UserPromptSubmit, Notification, Stop, SessionEnd and PermissionRequest, each
running `crabitty hook io.zerkersec.agents claude` (status hooks with a 10 s timeout, the
permission hook with `permission_timeout` + 10 s). For Codex it adds a `notify` entry to
`~/.codex/config.toml`, never replacing one that is not the plugin's. Disabling the plugin does
not remove the hooks: use "Agents: Remove Hooks".

## Permissions

A Claude Code permission request is held for an answer only when it comes from a session pane
the daemon verified and a read-write client watches that agent. The first read-write answer
wins; read-only clients see the request but their answers are ignored. With no watcher, or after
`permission_timeout`, the hook returns no decision and Claude Code asks in its own terminal as
usual. Nothing ever answers "allow" for you. Codex's permission requests are not held: Codex asks
in its own terminal.

## Unverified

Checked only against the help output of Claude Code 2.1.319 and codex-cli 0.163.0, not against
their documentation for every version: Claude Code's default hook timeout and that
`"matcher": "*"` covers every tool for PermissionRequest; the shapes of Claude Code transcript
records and its project directory naming; Codex's `notify` argument convention and its rollout
layout (compressed `.jsonl.zst` rollouts are not read).
