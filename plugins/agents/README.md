# Agents plugin (daemon side)

Remote-sessions spec section 17; ADR 0121. A bundled service plugin that runs in the session
daemon (`hosts = ["daemon"]`) and lets a user see and steer coding-agent sessions (Claude Code,
Codex) running in the daemon's panes. Its GUI part is `plugins/agents-ui`; both speak the `agents`
channel, schema 1 (`src/schema.rs`, compiled by both crates). The user can disable it like any
plugin.

## What it does

| Spec | Where |
|---|---|
| 17.2 discovery: hooks, process scan every 5 s, files newest first | `service.rs` (`on_hook`, `scan_live`, `scan_files`), `live.rs`, `registry.rs` |
| 17.3 transcripts: appended bytes of watched ones every 500 ms (others only their head, once), lines ≤ 1 MiB, entries ≤ 64 KiB, ring of 2 000 | `transcript.rs`, `claude.rs`, `codex.rs`, `service.rs` (`poll_one`, `peek`) |
| 17.4 status hooks and bus events `waiting`, `finished`, `permission`, `permission-decided` | `hook.rs`, `service.rs` |
| 17.4 permission broker | `broker.rs` (rules), `service.rs` (`decide`, timer, watchers) |
| 17.4 hook installation as a reviewed diff | `install.rs`, `json.rs`, `service.rs` (`preview`, `apply`) |
| 17.5 prompts (typed text then Enter, read-write only), starting agents from another device within `workspaces` | `service.rs` (`prompt`, `spawn`) |
| 17.7 channel schema | `schema.rs` |
| demo mode (scripted data, inert) | `demo.rs` |

Rules of the permission broker (each has a test in `src/broker.rs` and `tests/service.rs`, and
end to end in `tests/exit_agents.rs`): a request is held only from a verified pane and only while a
read-write client watches that agent session; the first read-write answer wins; read-only answers
are dropped (by the host on an `observe` channel, and again by the plugin); the timeout
(`permission_timeout`, default 120 s, 1 to 600) or the last read-write watcher leaving ends it with
no decision; nothing ever allows without a person's answer. Every outcome is logged and raised as
`plugin:io.zerkersec.agents/permission-decided`.

All agent-produced text (transcripts, tool names, paths, permission prompts, hook payloads) is
untrusted: `sanitize.rs` removes control and bidirectional-formatting characters and caps every
string before it is stored, sent or logged; nothing is rendered as markup; paths are checked before
they reach the broker (which checks the grant again); prompts are sent as typed text, never through
a shell; the hook command is written only with a launcher path that needs no shell quoting.

## Unverified (as of 2026-11-17; no network, the owner's agent data not read)

Checked on this machine without reading private data: `claude --help`, `codex --help` and the
subcommands' help, and strings of the installed programs (Claude Code 2.1.319, `/opt/claude-code`;
`codex-cli` 0.163.0). No agent session was run.

Verified that way (installed versions only; the public documentation was not reachable):
- Claude Code's `PermissionRequest` hook event exists; its output is
  `hookSpecificOutput.decision.behavior` = `allow` (optional `updatedInput`) or `deny` (optional
  `message`, `interrupt`), with `hookEventName` = `PermissionRequest`.
- Hook input fields: `session_id`, `transcript_path`, `cwd`, `permission_mode`, `hook_event_name`;
  per event `tool_name`/`tool_input`/`permission_suggestions` (PermissionRequest), `message`/
  `title`/`notification_type` (Notification), `prompt` (UserPromptSubmit),
  `last_assistant_message` (Stop), `reason` (SessionEnd), `source` (SessionStart).
- A command hook has `type`, `command` and an optional positive `timeout` in seconds;
  `PermissionRequest` entries are matcher groups.
- Transcripts are `<session id>.jsonl` under the configuration directory's `projects`.
- Codex's notification type `agent-turn-complete` with `thread-id`, `turn-id`, `cwd`,
  `input-messages`, `last-assistant-message`; rollout record types `session_meta`,
  `response_item`, `event_msg`, `turn_context`, `compacted`; the `rollout-` prefix.

Still Unverified (each isolated in one place, with hand-written fixtures in `tests/fixtures/`):
1. Claude Code's default hook timeout (the program holds both 60 000 and 600 000 ms constants);
   irrelevant here because the installation always writes `timeout`.
2. That `"matcher": "*"` matches every tool for `PermissionRequest` (`install.rs`).
3. Claude Code transcript record shapes (`claude.rs`, `tests/fixtures/claude/`).
4. The project directory naming (`/` and other non-alphanumerics become `-`), used only to pair a
   pane found by the process scan with its newest transcript (`registry::claude_project_dir`).
5. Codex's `notify` setting: the key, and that the JSON is appended as the last argument
   (`hook::parse_codex`, `install::plan_codex`).
6. Codex rollout layout and record shapes (`codex.rs`, `registry::codex_id_from_name`). The
   installed Codex also writes compressed rollouts (`.jsonl.zst`) and has a `migrate-rollouts`
   command to a "paginated thread history": newer Codex sessions may not be plain JSON-lines files;
   those are not read.
7. Whether `claude` offers a JSON session listing (spec 17.5): not used; `process.spawn:claude`
   is not declared.
8. Codex has a hooks engine of its own in 0.163.0 (strings `codex_hooks`); not used: Codex
   permission requests are not brokered, only its turn-complete notification is read.

## Running agents and recent ones

An agent is listed as running only while its program runs. Every 5 s the plugin asks the host
for the account's `claude` and `codex` programs (`processes.list:claude,codex`: process id,
start time, working folder and parents; never arguments). A program whose parent chain holds a
pane's program runs in that pane (the row names the session and the tab); any other runs outside
the daemon's panes (another terminal, tmux outside the daemon: the row says so, with its pid,
read-only). A program below another of the same agent is its helper (npm's Codex) and is not
listed again.

A program is tied to the transcript whose recorded folder (`cwd`, never the project folder's
name) is its working folder and whose last write came after it started (macOS and Windows tell
the start as a time; on Linux the time the plugin first saw the program stands in, which is
later). When two programs of one folder could own the same transcript, nothing is guessed: each
shows "transcript not known", a tie made earlier is kept (two agents never swap), and a stopped
transcript of that folder that may be the running one's is marked `may_run` and not resumed.
Hooks stay the exact source: a pane a verified hook bound keeps its agent while that agent's
program runs there (and for 10 s after its last hook).

Agents that no longer run are listed (`recent_hours`, default 24, 0 for none; at most
`recent_max`, default 20) from the transcript folders, read newest first (`fs2.list-dir-timed`):
of a transcript nobody watches only its head (64 KiB) is read, once, for its session id and
folder, and its time is the file's own. Older rows leave the list.

Without the process list (an older host) agents are found by the panes' foreground programs, as
before, with Windows's `.exe`, `.cmd` and `.bat` names understood. On Windows the working folder
of a 32-bit program or of another account's cannot be read: it is listed as running with its pid
and no transcript.

## Reading panes and their commands

The manifest also holds `terminal.commands` (the `commands` event kind, with each finished
command's line, folder and exit code, and `command-started`) and `scrollback.read` (`read-rows`).
As a bundled plugin it gets them with the others, without a new question; the plugins page lists
them with their risk like every other capability. The plugin's code does not use them yet: they
will let it see which command an agent ran in a pane and read what the command printed.

A plugin that reads a pane and types into it can be steered by what it reads: text on a screen
can ask whoever reads it to type it. The session daemon guards against text that comes straight
back:

- for one minute after the daemon hands the plugin a row, a command line, a folder, a pane title
  or a line of output, it remembers that text. It keeps at most 512 such lines per session, only
  lines of 16 bytes or more that contain a space, and the same memory holds the text it gave to
  programs that control the session. Text no plugin or program received is not remembered;
- a write of the plugin (`pty.write`) that contains one of those lines is held, not written. The
  daemon logs it as held and asks the person at the session who was active most recently, with
  the same question programs get: the exact bytes, the plugin's name from this manifest and the
  pane the text came from, without "Allow for this session". Only "Allow once" writes it. With
  nobody to ask, a denial, no answer within a minute, or during the pause after three denials in
  a row (30 seconds, doubling up to 10 minutes, counted per plugin), nothing is written and the
  call returns an error;
- a write that repeats nothing goes through as before;
- every read and every write is in the daemon's access log (`plugin_read`, summed per pane and
  minute; `plugin_write`, written before the bytes reach the pane).

The guard cannot be turned off for this plugin. It catches only text sent back exactly as it was
read: a reworded, split or older line passes, and then only the `pty.write` grant stands.

## Corrections to spec 17.8

- The broker's globs have no `**` (`plugin-host/src/service_fs.rs`: `*` within one component), so
  `fs.read:~/.claude/projects/**` and `~/.codex/sessions/**` would grant nothing. The manifest
  grants the trees level by level: `~/.claude/projects/*`, `~/.claude/projects/*/*.jsonl`,
  `~/.codex/sessions/*`, `.../*/*`, `.../*/*/*`, `.../*/*/*/rollout-*.jsonl`.
- `process.spawn:claude` is left out (no argument rules for `claude` in the broker; item 7 above).
- The plugin's `[[hook]] claude` declares `timeout_s = 600` (the maximum), so the host never ends a
  held request before the plugin's own `permission_timeout` does.

## Limits of this package

- Hook installation: the launcher's path comes from the `launcher` setting (default: the bare
  launcher name, found through `PATH` by the agent); a service plugin cannot learn the launcher's
  path itself. Removal is offered by the "Remove hooks" actions; it is not offered automatically
  when the plugin is disabled (the host does not tell a plugin it is being disabled).
- `workspaces` globs are absolute paths, `/...` or a Windows drive path (`~` is not expanded: the
  sandboxed plugin does not know the home folder's path). They limit only a start asked over the
  channel from another device; the window starts and resumes agents itself (`terminal.open`).
- The GUI-side channel path depends on GUIC's wiring of `RemoteRequest::OpenRemoteChannel`
  (wave 3); `plugins/agents-ui/tests/component.rs` plays the GUI glue's part.

## Tests

- `src/*` unit tests; `tests/parsers.rs` (fixtures), `tests/service.rs` (every rule over a scripted
  host), `tests/fuzz_replay.rs`.
- `tests/exit_agents.rs`: spec 23.5 item 8 in the real headless plugin host with the real
  supervisor, sandbox launcher and broker; `long_permission_hold_is_not_cut` (125 s hold) is
  ignored by default: `cargo test -p crabitty-plugin-agents --test exit_agents -- --ignored
  long_permission_hold` after `cargo build --workspace --bins`.
- Fuzz: `fuzz/` (`claude_transcript`, `codex_rollout`, `hook_json`).
