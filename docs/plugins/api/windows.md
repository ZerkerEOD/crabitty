# `windows`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/windows@1.0.0-draft.1`.

Windows of API 1.2: what windows this process has, where the desktop
lets a window be put, opening and placing windows, bringing back the
windows of the last run, and the user's saved layouts.

Every function works on the windows of this process only. No function
closes or hides a window, ends a session, or reads a file the plugin
names: a layout is named, never given as a path or as text. Each
function has its own rate limit, counted per plugin; a call over the
limit fails with `limited` and changes nothing.

In the session daemon there are no windows: every function answers
`unsupported`.

| SDK | Where |
|---|---|
| Rust | - |
| Go | - |

## Types

### `error`

```wit
use types.{error};
```

### `pane-id`

```wit
use types.{pane-id};
```

### `window-id`

```wit
use types.{window-id};
```

### `window-kind`

```wit
/// What a window shows.
enum window-kind {
    /// Tabs and panes of this process.
    plain,
    /// A session of the session daemon.
    session,
}
```

### `window-state`

```wit
/// Normal, maximised or full screen.
enum window-state {
    normal,
    maximized,
    fullscreen,
}
```

### `window-info`

```wit
/// One window. It carries no title and no folder: those need
/// `terminal.info` and come from `terminal.pane`.
record window-info {
    id: window-id,
    kind: window-kind,
    /// The window's name: the one it got when it opened or the user
    /// gave it; a session window has its session's name.
    name: string,
    /// How many tabs it has.
    tabs: u32,
    /// Its panes, in tab order.
    panes: list<pane-id>,
    /// Its size in character cells.
    columns: u32,
    rows: u32,
    state: window-state,
    /// The connector name of the monitor it is on (`DP-1`), when the
    /// toolkit tells.
    monitor: option<string>,
    /// The workspace it is on, when the desktop tells.
    workspace: option<string>,
    /// It has the keyboard focus.
    focused: bool,
}
```

### `placement`

```wit
/// Where a window should be. Every field is optional: what is `none`
/// is left as it is.
record placement {
    /// A workspace by name or number: 1 to 128 of `A-Z a-z 0-9 _ . : +
    /// -`.
    workspace: option<string>,
    /// A monitor by connector name, with the same characters.
    monitor: option<string>,
    state: option<window-state>,
    /// The size in character cells: at least 2 columns and 1 row, at
    /// most 1000 columns and 500 rows.
    columns: option<u32>,
    rows: option<u32>,
    /// Whether the window floats (on a tiling desktop).
    floating: option<bool>,
    /// The position of a floating window in the desktop's own
    /// coordinates, each between -100000 and 100000.
    position: option<tuple<s32, s32>>,
}
```

### `parts`

```wit
/// The parts of a placement.
flags parts {
    workspace,
    monitor,
    state,
    size,
    floating,
    position,
}
```

### `place-support`

```wit
/// What this desktop lets the application do with a window.
record place-support {
    /// The desktop's name as the application found it (`Hyprland`,
    /// `GNOME`), or empty when it does not know.
    desktop: string,
    /// The parts `list-windows` can tell.
    read: parts,
    /// The parts a new window can get before it is shown.
    set-before-show: parts,
    /// The parts a window that is on screen can get.
    set-after-show: parts,
    /// One sentence for the user about what is missing and why; empty
    /// when nothing is.
    note: string,
}
```

### `launch`

```wit
/// What a new window starts.
variant launch {
    /// A profile by name.
    profile(string),
    /// A program and its arguments, never run through a shell. Needs
    /// `pane.open:<program>` for the program's base name, and takes a
    /// name or a path exactly as `terminal.open` does.
    argv(list<string>),
}
```

### `open-window-request`

```wit
/// A window to open.
record open-window-request {
    /// Show this session of the local session daemon (by name, 1 to
    /// 64 of `A-Z a-z 0-9 . _ -`, not starting with a dot or a dash)
    /// instead of starting a program. Never a session on another
    /// computer and never a tmux session.
    session: option<string>,
    /// What the window starts; `none` starts the default profile. Not
    /// together with `session`.
    launch: option<launch>,
    /// The folder the program starts in: an absolute path of a folder
    /// that exists.
    cwd: option<string>,
    /// Where the window should be.
    want: option<placement>,
}
```

### `opened`

```wit
/// A window that opened.
record opened {
    window: window-id,
    /// Its first pane.
    pane: pane-id,
    /// The parts of `want` the window really got. A part the desktop
    /// did not confirm is not in it.
    placed: parts,
}
```

### `layout-info`

```wit
/// A saved layout: its name and how much it holds. Nothing of its
/// content.
record layout-info {
    name: string,
    windows: u32,
    panes: u32,
    /// How many programs it starts.
    programs: u32,
}
```

## Functions

### `list-windows`

```wit
list-windows: func() -> result<list<window-info>, error>;
```

The windows of this process. At most 10 calls per second.
Capability: `windows.read`.

### `can-place`

```wit
can-place: func() -> result<place-support, error>;
```

What this desktop lets the application do. At most 10 calls per
second. Capability: `windows.read`.

### `open-window`

```wit
open-window: func(request: open-window-request) -> result<opened, error>;
```

Opens a window and answers its id, its first pane and what of
`want` it got. A plugin may open 8 windows at once and then one
more every 5 seconds, and at most 16 of the windows it opened may
be open at the same time. Capability: `windows.manage`; with
`launch.argv` also `pane.open:<program>`.

### `place`

```wit
place: func(window: window-id, want: placement) -> result<parts, error>;
```

Moves or resizes a window of this process and answers the parts
that were done; a part the desktop did not confirm is not in the
answer, and `can-place` tells which parts a window on screen can
get. It cannot close, hide or focus a window. At most 32 calls in
10 seconds. Capability: `windows.manage`.

### `restore-pending`

```wit
restore-pending: func() -> result<u32, error>;
```

How many windows of the last run can be brought back; 0 when there
are none or when they are back already. At most 10 calls per
second. Capability: `windows.read`.

### `restore`

```wit
restore: func() -> result<u32, error>;
```

Brings back the windows of the last run, as the user's "restore
windows" does, and answers how many it started to open. It starts
no program that was not running in a session. At most one call in
10 seconds. Capability: `windows.manage`.

### `list-layouts`

```wit
list-layouts: func() -> result<list<layout-info>, error>;
```

The user's saved layouts. Files that cannot be read as a layout are
left out. At most 10 calls per second. Capability: `windows.read`.

### `apply-layout`

```wit
apply-layout: func(name: string) -> result<u32, error>;
```

Opens one of the user's saved layouts by name (1 to 64 of `A-Z a-z
0-9 . _ -`, not starting with a dot or a dash; never a path) and
answers how many windows it opened.
When the layout starts programs and the plugin is not bundled, the
user is asked first, with the layout's name and the number of
programs; without a yes nothing is started and the call fails with
`cancelled`. A bundled plugin's call opens the layout without asking.
At most one call in 10 seconds. Capability: `windows.manage`.

### `save-layout`

```wit
save-layout: func(name: string, overwrite: bool) -> result<_, error>;
```

Saves the open windows as a layout of this name (the same rule as
`apply-layout`). The file never says which programs to start.
Without `overwrite`, a layout that exists already is an error. At
most one call in 10 seconds. Capability: `windows.manage`.

