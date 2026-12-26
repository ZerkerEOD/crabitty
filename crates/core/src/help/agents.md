The agents plugin follows coding agents: Claude Code, Codex, Copilot CLI, opencode and
Antigravity's terminal command `agy`. "Agents: Open" in the command palette, or a click on its
status item, lists the ones that run now and, folded, the ones that stopped lately.

Choosing a running agent takes you to its pane; one running outside {product} shows its
transcript. Choosing a stopped one resumes it in the folder it worked in, where the plugin's
`open_in` setting says. opencode is found in panes only and cannot be resumed. Copilot CLI,
opencode and Antigravity show that they run and that they ended, never that they wait, and have
no transcript. "Agents: Start Claude Code Here", and the same for the others, starts one in the
folder of your pane. The hooks are optional and exist for Claude Code and Codex.

The plugin keeps a record of which agent ran in which folder and when, on this computer, for 90
days (`keep_runs_days`; 0 keeps none). `{bin} agents runs` prints it; paired devices cannot read
it. `also_count` names other programs to count as agents when typed at a prompt. It reads the
agents' session files and which programs run, never what they were started with, and uses no
network. Switching it off on the Plugins page of Settings stops all of this.
