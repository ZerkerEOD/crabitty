The agents plugin follows the coding agents Claude Code and Codex. "Agents: Open" in the
command palette, or a click on its status item, shows them in one list:

- Running: agents whose program runs now, with the session and tab of their pane, or the
  process number of one started in another terminal.
- Recent: agents that stopped lately, newest first, folded until you open them.

Choosing a running agent takes you to its pane, opening its session in a window when none shows
it; one running outside {product} shows its transcript to read. Choosing a stopped agent resumes
it in the folder it worked in, as a tab, a split or a window as the plugin's `open_in` setting
says; if that folder is gone, nothing starts and the list names the folder.

"Agents: Start Claude Code Here" and "Agents: Start Codex Here" start an agent in the folder of
your pane. The hooks are optional; with them Claude Code reports at once when it works, waits or
asks for permission. The plugin reads transcripts in your home folder and which of these
programs run, never what they were started with, and uses no network. Its settings are in its
card on the Plugins page of Settings.
