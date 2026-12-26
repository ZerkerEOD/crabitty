The Repositories plugin shows the folders you add, called locations, with every repository and
worktree under them: branch, changes, commits not pushed or behind, and when each was last used.
Open it with "Repositories" in the command palette, Ctrl+Alt+G, the right-click and new-tab
menus, a click on the branch in the tab bar, or `{bin} repos` in any terminal.

- Arrows move; Enter opens a shell, `e` your editor, `a` an agent, `r` the last agent run again,
  `o` a program of yours; `w`, `E`, `A`, Ctrl+R and `O` ask where first.
- `/` finds; `c`, `u`, `g` filter; `s` sorts; `d` shows details; Tab shows activity; `+` and `-`
  add and remove a location; `R` reads everything again; `?` lists every key and `q` leaves.

"asks first" in a row means the repository has settings of its own that may run programs, so git
was not started in it and only its branch is known: `t` reads it once, `T` trusts it. Agents come
from the Agents plugin and commands from the Audit Log; with either off, its part is left out.
Nothing is fetched unless "Fetch in the background" is on, and then only while the screen is
open. The branch in the tab bar belongs to the focused pane. Settings are in the plugin's card
on the Plugins page of Settings; switching it off there removes its key, menus and mark.
