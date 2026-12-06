The overview, `action:open_overview`, lists the windows of this program and every session of
the daemon with their tabs and panes, and shows a live picture of the row you choose. Each
session says where it is shown: this window, another window, other clients such as a terminal
or a phone, or nowhere, because it is detached. Type to narrow the list.

- Enter takes you to where a row is shown, or opens it in a window of its own; Shift+Enter
  brings it into this window. `[overview] enter = "here"` swaps the two.
- Delete ends a session or closes a pane, tab or window (Command+Backspace on a Mac), F2
  renames, a right-click shows what a row allows, and ? lists every key.

Bringing a whole session, one tab or one pane here stops nothing that runs. To undo it,
right-click what you brought and put it back. Only sessions of the same daemon can move; a saved
session must be started first, and nothing leaves a tmux session or another account's session.
`[overview] expand` chooses which rows are open at first.
