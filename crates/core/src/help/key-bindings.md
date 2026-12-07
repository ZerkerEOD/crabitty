Every action can run from a key. The Keys part of this window lists the keys in force now, and
`action:open_palette` lists every action with its key.

To change a key, open Settings and choose Key bindings: add a key to an action by pressing it or
by typing its name, such as `ctrl+shift+t`, remove one, or reset an action or the whole list.
Changes go to the `[keybinds]` table of your configuration file, where `"none"` turns a key off.
That table lists every default key of this system as a comment, and `action:open_config_file`
adds any it lacks. Remove the # at the start of a line to use it.

- A key that types a character needs Ctrl or another modifier to run an action.
- Keys the system keeps for itself are refused, and a sentence says why.
- On macOS the menu bar's Command shortcuts change like any other key, except Hide, Hide Others
  and Minimise. Option with a letter types a character there, so it cannot run an action.

`action:open_help` opens this window: F1 everywhere except macOS, where the Help menu holds it.
While a full-screen program such as an editor or a file manager fills the pane, F1 pressed alone
goes to that program; "Help…" in the menu still opens this window.
In the terminal client you press the prefix key, Ctrl+B unless you chose another, then a second
key; the prefix key and ? list them. They are in `[client.prefix_keys]` and on the same page.
