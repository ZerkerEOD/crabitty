# Keys

Every action of the window has a name (`new_tab`, `split_right`, `open_overview`, …) and is in
the command palette (`Ctrl+Shift+P`) under its title. A key binding ties a key to an action. The
window's keys are in the `[keybinds]` section of the configuration file; the in-terminal client's
keys after the prefix are in `[client.prefix_keys]`.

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

The example configuration (in the source, `crates/config/example-config.toml`) ends with a
`[keybinds]` section that lists every built-in binding, commented out, and then the actions that
have no key, for you to bind as you wish. Among them are `detach_pane`, `detach_tab`,
`session_end_all` ("End All Sessions…"), `send_right_click`, `close_tab`, `rename_window`,
`session_kill` and `quit`. The actions that end things have no key on purpose: a key that ends
every session is yours to choose.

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

The client's actions are listed in its key help (the prefix, then `?`), together with the
palette's actions that have no key. When the outer terminal speaks the Kitty keyboard protocol,
the window's `[keybinds]` keys also work in the client without the prefix
(`client.direct_bindings`).
