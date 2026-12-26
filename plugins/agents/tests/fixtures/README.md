Fixtures of the agents plugin. **Every file here is written by hand** from the
formats as publicly described; none was produced by a real agent, and none is
copied from anyone's sessions (remote-sessions spec 17.2, 17.3: the layouts are
Unverified as of 2026-11-17; see the plugin's README for what was checked).

- `claude/session.jsonl`: a Claude Code session file (user and assistant
  records with text, thinking, tool_use and tool_result blocks, a summary, a
  system record, a record type the parser does not know, one malformed line).
- `claude/hostile.jsonl`: terminal escape sequences, bidirectional overrides,
  markup and an oversized text in otherwise valid records.
- `codex/rollout.jsonl`: a Codex rollout (session_meta, response_item messages,
  function calls and outputs, reasoning, event_msg and turn_context records).
- `copilot/events.jsonl`, `copilot/hostile.jsonl`: the head of a Copilot CLI
  session file, after the types GitHub publishes in its Copilot SDK (read
  2026-12-26). No real file was seen.
- `antigravity/last_conversations.json`: Antigravity's map of folders to their
  newest conversation, after Google's documentation of the file (read
  2026-12-26), with entries that must be left out. No real file was seen.
- `runs/hostile.jsonl`: the plugin's own record of runs as someone else might
  have written into it; only the run `good` is one.
- `hooks/*.json`: Claude Code hook payloads per event (field names as checked
  against the installed CLI 2.1.319), and a Codex `notify` payload.

When a real file disagrees with a fixture, the fixture is what changes, and the
parser follows the real format.
