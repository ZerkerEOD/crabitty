# `terminal`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/terminal@1.0.0-draft.1`.

Panes, tabs and windows: what is open, reading and writing a pane, opening
new tabs and splits (spec 6.4). Raw PTY bytes are never exposed.

| SDK | Where |
|---|---|
| Rust | `crabitty_plugin_sdk::terminal` |
| Go | `host/terminal` |

## Types

### `error`

```wit
use types.{error};
```

### `pane-id`

```wit
use types.{pane-id};
```

### `tab-id`

```wit
use types.{tab-id};
```

### `window-id`

```wit
use types.{window-id};
```

### `pane-info`

```wit
/// What a plugin may know about a pane.
record pane-info {
    id: pane-id,
    tab: tab-id,
    window: window-id,
    /// The tab title as shown (program-supplied text: untrusted).
    title: string,
    /// The working directory the program reported with OSC 7, as a decoded
    /// path (the URL's host part dropped; untrusted), if any.
    cwd: option<string>,
    /// Basename of the foreground process executable, if the platform tells.
    foreground: option<string>,
    /// The profile the pane was opened with.
    profile: option<string>,
    rows: u16,
    cols: u16,
    /// The pane has keyboard focus in the focused window.
    focused: bool,
    /// Shell integration (OSC 133) is active in this pane.
    integrated: bool,
    /// The pane was opened by this plugin (`open`).
    opened-by-caller: bool,
}
```

### `send-mode`

```wit
/// How `send-text` delivers text.
enum send-mode {
    /// As a paste: bracketed when the program enabled it; the paste
    /// confirmation policy applies.
    paste,
    /// As typed text, passed literally (no shell, no key translation).
    typed,
}
```

### `placement`

```wit
/// Where `open` puts the new pane.
enum placement {
    new-tab,
    split-right,
    split-down,
    new-window,
}
```

### `open-request`

```wit
/// A pane to open.
record open-request {
    /// A profile name: a user profile, a detected `auto:` profile or one
    /// this plugin contributed (`profiles`).
    profile: option<string>,
    /// Explicit program and arguments. Never run through a shell. Only
    /// executables on the manifest's `pane.open:<names>` list. From a
    /// plugin that does not come with the terminal the program is a
    /// name, looked up on the user's `PATH`: one with `/`, `\` or `:`
    /// in it, or starting with a dot, fails the call with `invalid`.
    argv: option<list<string>>,
    /// Starting folder, an absolute path. When it is given, the pane starts
    /// there or does not open: a path that is not a folder that exists fails
    /// the call with `invalid`. In a session window whose panes run on
    /// another computer, that computer checks it. Without it: the profile's
    /// folder, or the inherited one.
    cwd: option<string>,
    placement: placement,
    /// Target window; the most recently focused one otherwise.
    window: option<window-id>,
}
```

## Functions

### `list-panes`

```wit
list-panes: func() -> result<list<pane-info>, error>;
```

Every open pane, in window, tab and split order.
Capability: `terminal.info`.

### `pane`

```wit
pane: func(id: pane-id) -> result<pane-info, error>;
```

One pane. Capability: `terminal.info`.

### `read-rows`

```wit
read-rows: func(pane: pane-id, start: u32, count: u32) -> result<list<string>, error>;
```

The text of `count` rows of a pane, starting `start` rows above the
bottom of the screen (0 = the last screen row; larger values reach into
scrollback). Wrapped rows are joined; at most 1000 rows and 1 MiB per
call. Capability: `scrollback.read` (high risk: shown with an indicator
while in use).

### `send-text`

```wit
send-text: func(pane: pane-id, text: string, mode: send-mode) -> result<_, error>;
```

Writes text to a pane's program. Capability: `pty.write` (high risk:
indicator; limited to panes this plugin opened unless the user granted
`pty.write:any`). At most 64 KiB per call.

### `open`

```wit
open: func(request: open-request) -> result<pane-id, error>;
```

Opens a tab, split or window. The program runs as the user, outside
the plugin's sandbox. Capability: `pane.open` (with `argv`:
`pane.open:<executable>` for that executable's basename).

### `focus`

```wit
focus: func(pane: pane-id) -> result<_, error>;
```

Focuses a pane (raises its window, selects its tab).
Capability: `terminal.info`.

