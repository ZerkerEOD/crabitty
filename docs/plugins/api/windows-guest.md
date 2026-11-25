# `windows-guest`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/windows-guest@1.0.0-draft.1`.

The plugin's handler for window events. Events arrive only with the
capability `windows.read`, one call per event, at most 20 per second;
several changes of one window in that time arrive as one `changed`.

| SDK | Where |
|---|---|
| Rust | - |
| Go | - |

## Types

### `window-id`

```wit
use types.{window-id};
```

### `window-event`

```wit
/// Something happened to a window of this process.
variant window-event {
    /// A window opened.
    opened(window-id),
    /// A window closed.
    closed(window-id),
    /// Something `window-info` tells changed.
    changed(window-id),
    /// A window got the keyboard focus.
    focused(window-id),
    /// Windows of the last run can be brought back (how many). Sent
    /// once after the application started.
    restore-available(u32),
}
```

## Functions

### `on-window-event`

```wit
on-window-event: func(event: window-event);
```

One window event.

