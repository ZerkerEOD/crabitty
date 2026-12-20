A pane or a tab can move without stopping what runs in it: the program carries on, and only its
place changes. The menu of a pane and the menu of a tab hold these moves.

- `action:pane_to_tab` makes the pane a tab of its own, where new tabs open.
- `action:move_pane_to_tab` puts it into another tab of this window, beside that tab's pane.
- `action:swap_pane:left` changes places with the pane on its left; the same action with right,
  up or down takes the pane on that side. These four are in the command palette.
- `action:move_pane_to_window` and `action:move_tab_to_window` give it to another open window,
  which comes to the front with it selected.

With one other tab or window, the menu item names it and moves at once. A window's only tab takes
the whole window along, parked panes too, and the emptied window closes. In the overview, "Bring
Here as a Tab" brings a pane of a session into this window as a tab.

Both windows show sessions of the same session daemon, or neither is a session: make an ordinary
window a session first to move between it and a session window. A plugin's page and a tmux session
stay put, and an older session daemon moves panes once `{bin} sessiond --upgrade` updated it.
