# Keys

Every action of the window has a name (`new_tab`, `split_right`, `open_overview`, …) and is in
the command palette (`Ctrl+Shift+P`) under its title. A key binding ties a key to an action. The
window's keys are in the `[keybinds]` section of the configuration file; the in-terminal client's
keys after the prefix are in `[client.prefix_keys]`. You can change both in Settings, on the
Key bindings page, or in the file.

## Help and the key sheet

"Help…" (`open_help`; `F1`, and on a Mac "Crabitty Help" in the Help menu instead; also in a
pane's right-click menu) opens the help window. Its first part, Keys, lists every action that
has a key, grouped, with the keys in force now, and the overview's keys and what the mouse does;
type in its filter to find an action or a key. The other parts are short pages on sessions and
closing, the overview, the agents plugin, the mouse, the status bar, key bindings and running
without a display. After you change a key, the list is up to date the next time the help window
comes to the front. On Windows, Escape does not close the help window while its filter has the
keyboard: use its Close button.

While a full-screen program fills the pane (one that uses the terminal's alternate screen, such
as an editor, a file manager or a process viewer), `F1` pressed alone goes to that program, which
has a use of its own for it. "Help…" in the menus and in the command palette opens the help
window from anywhere, and so does a key with a modifier that you bind to `open_help`.

Holding the pointer over the buttons of the tab bar names them, with their key where one is
bound: "New tab (Ctrl+Shift+T)", "New tab with a profile", "Close tab", "Minimise", "Maximise"
or "Restore", and "Close window". On a Mac the title bar's buttons are the system's own, and the
system gives them no tooltips.

## Changing keys in Settings

The Key bindings page has two lists: "Keys in the window", and "Keys after the prefix key in the
terminal client". Each action is a row with its keys; a key you set is marked "(yours)", a
built-in one "(default)". The filter above the lists ("Search actions and keys") finds actions
by name and by key; on a Mac it applies when you press Return.

- **Add a key** waits for the next key you press in the settings window and gives it to the
  action. Escape stops the waiting, so to bind Escape itself, write it in **Type it** (on macOS
  and Windows "Type it…"): a key written as in the file, such as `escape` or `ctrl+shift+t`, or
  in the terminal client's list one character such as `d` or `%`.
- Each key has a button of its own, such as "Ctrl+Shift+T (default) ×", that removes it.
  **Reset** gives the action its built-in keys back.
- **Reset all**, under each list, removes every key you set in that list after a question:
  "Remove every key you set for the window and go back to the default keys?", or the same for
  the keys after the prefix.
- When the key already runs another action, a question titled "Key bindings" asks whether to use
  it for this action instead ("Ctrl+Shift+D runs Split Right now. Use it for … instead?"), with
  Replace and Cancel.

Some keys are refused, with a sentence that says why:

- A key that types a character (a letter, a digit or a sign, alone or with Shift) cannot run an
  action: hold Ctrl or another modifier with it.
- Keys the system keeps for itself, such as `Alt+Tab`, are refused, and the sentence names the
  system.
- On a Mac, Option with a letter, a digit or a sign types a character, so it cannot run an
  action.
- In the terminal client's list, the prefix key cannot be bound after itself: pressed twice, it
  goes to the program.

Two ways of writing the same key, such as `ctrl+plus` and `ctrl+shift+=`, are one key on a US
keyboard layout, so a key set the one way takes the action from the other. On other layouts two
such spellings are not seen as the same key.

Every change is written to your configuration file at once and every window follows it. On a
Mac the menu bar's shortcuts follow too (see [macOS](macos.md#keys)).

Your configuration file lists every default key of your system, commented out, under
`[keybinds]` (see below). Opening it (`open_config_file`, "Open Config File") or saving a change
into it adds what it does not list yet, as comments, and never changes a line of yours; when you
have no file yet, it is made with every setting and every default key written out as comments,
so it changes nothing yet. To use a line, remove the `#` at its start: the `[keybinds]` line
above it is already in force. [Settings and the config file](settings.md#the-config-file) says
more.

## The window's keys

```toml
[keybinds]
"ctrl+shift+t" = "new_tab"
"ctrl+alt+o" = "open_overview"     # a key of your own
"ctrl+shift+space" = "none"        # removes a built-in binding
"ctrl+alt+3" = "goto_tab:3"        # an action with an argument
```

A key is written as its modifiers and the key, joined with `+`, in lower case:

- Modifiers: `ctrl` (also `control`), `shift`, `alt` and `super` (the Command key on macOS).
- Keys: a letter, digit or sign (`t`, `3`, `,`, `[`), `plus`, `minus` and `space`, and the named
  keys `escape` (`esc`), `enter` (`return`), `tab`, `backspace`, `insert`, `delete`, `left`,
  `right`, `up`, `down`, `page_up`, `page_down`, `home`, `end`, `menu`, `pause`, `print_screen`,
  `caps_lock`, `scroll_lock`, `num_lock`, `f1` to `f35`, and on the number pad `kp_0` to `kp_9`,
  `kp_add`, `kp_subtract`, `kp_multiply`, `kp_divide`, `kp_enter` and `kp_decimal`.

Your lines are added to the built-in bindings: a key you bind replaces the built-in action of that
key, and `"none"` removes a built-in binding. An action can have several keys. The file is read
again when you save it, and every window follows at once.

Your configuration file ends with a `[keybinds]` table that lists every default key binding of
your system, commented out (on macOS the menu bar's Command keys too), and then the actions that
have no key, for you to bind as you wish. Remove the `#` of a line to keep its binding or to
give its key another action. The actions without a key include `pane_to_tab`,
`move_pane_to_tab`, `move_pane_to_window`, `move_tab_to_window` and the four `swap_pane`
actions (see [Moving panes and tabs](sessions-gui.md#moving-panes-and-tabs)), `detach_pane`, `detach_tab`,
`session_end_all` ("End All Sessions…"), `send_right_click`, `close_tab`, `rename_window` and
`session_kill`, and `quit` except on macOS, where it is Command+Q. The actions that end things
have no key on purpose: a key that ends every session is yours to choose. `crab config
reference` prints the same list ([crab](crab.md#the-config-file-crab-config-reference)).

## The in-terminal client's keys

In the in-terminal client a key after the prefix (`Ctrl+B` unless `client.prefix` says otherwise)
runs an action; [Sessions from a terminal](sessions-terminal.md#detaching-and-the-prefix-keys)
lists the built-in ones. Change them under `[client.prefix_keys]`, by the key after the prefix:

```toml
[client]
prefix = "ctrl+a"            # or "none" for no prefix

[client.prefix_keys]
"v" = "split_right"
"D" = "detach_pane"          # a key for an action that has none
"x" = "none"                 # removes a built-in key
```

Your configuration file lists every built-in key after the prefix under `[client.prefix_keys]`,
commented out. The client's actions are listed in its key help (the prefix, then `?`), together
with the palette's actions that have no key. A change in the file reaches a client that is
attached at once. When the outer terminal speaks the Kitty keyboard protocol,
the window's `[keybinds]` keys also work in the client without the prefix
(`client.direct_bindings`).
