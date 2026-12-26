The Repositories plugin shows the folders you add, called locations, with every repository and
worktree under them: branch, changes, commits not pushed or behind, and when each was last used.
Open it with "Repositories" in the command palette, with Ctrl+Alt+G, from the right-click and
new-tab menus, with a click on the branch in the tab bar, or with `{bin} repos` in any terminal.
"Repositories: Activity" opens its second page. `?` on the screen lists every key:

- Arrows or `h` `j` `k` `l` move, open and close; Enter opens a shell, `e` your editor, `a` an
  agent, `r` the last agent run again, `o` a program of yours. `w`, `E`, `A`, Ctrl+R and `O` ask
  where first: a tab, a split, a window, or here.
- `/` finds; `c`, `u` and `g` show only what has changes, is not pushed or has agents; `s` sorts,
  `v` switches between tree and flat list, `d` shows details, `p` pins, `x` hides, `y` copies the
  path.
- `+` adds a location, `-` removes one, `R` reads everything again. Tab changes the page; Escape
  goes one step back and `q` leaves.

"asks first" in a row means that the repository has settings of its own that may run programs, so
git was not started in it and only its branch is known. `t` reads it once, `T` trusts it until its
settings change.

Agents and their runs come from the Agents plugin, commands from the Audit Log. Either can be
off: its part is then left out, and nothing is recorded here in its place. Nothing is fetched
unless "Fetch in the background" is on, and then only while the screen is open. Pull requests
and the last CI run are asked of GitHub through your own `gh` when details are shown.

The branch in the tab bar belongs to the focused pane. It turns amber with changed files and red
with conflicts. The locations, the editor, where things open, fetching, GitHub and this mark are
settings in the plugin's card on the Plugins page of Settings. Switching the plugin off there
takes away its key, its menu entries and the mark, and `{bin} repos` then says that it is off.
