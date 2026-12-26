The agents plugin follows coding agents: Claude Code, Codex, Copilot CLI, opencode and
Antigravity's terminal command `agy`. "Agents: Open" in the command palette, or a click on its
status item, shows them in one list:

- Running: agents whose program runs now, with the session and tab of their pane, or the
  process number of one started in another terminal. opencode is found in panes only.
- Recent: agents that stopped lately, newest first, folded until you open them.

Choosing a running agent takes you to its pane, opening its session in a window when none shows
it; one running outside {product} shows its transcript to read. Choosing a stopped agent resumes
it in the folder it worked in, as a tab, a split or a window as the plugin's `open_in` setting
says; if that folder is gone, nothing starts and the list names the folder. opencode cannot be
resumed from here, and only Claude Code and Codex have transcripts to read.

"Agents: Start Claude Code Here", and the same for the other agents, starts one in the folder of
your pane. The hooks are optional and exist for Claude Code and Codex; with them Claude Code
reports at once when it works, waits or asks for permission. Copilot CLI, opencode and
Antigravity never show as waiting.

The plugin also keeps a record of which agent ran in which folder and when, for 90 days unless
its setting `keep_runs_days` says otherwise. `{bin} agents runs` prints it. `also_count` names
other programs to record as agents.

The plugin reads the agents' session files in your home folder and which of these programs run,
never what they were started with, and uses no network. Its settings are in its card on the
Plugins page of Settings. Switching the plugin off there stops all of this: no agent is looked
for and no run is recorded.
