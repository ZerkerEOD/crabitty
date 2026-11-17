# `terminal2-guest`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `hermitty:plugin/terminal2-guest@1.0.0-draft.1`.

Delivery of the 1.1 terminal event kinds. Optional: a plugin that does
not export it never subscribes through `terminal2.subscribe` (the SDKs
export it with an empty default). Its types are its own, so a component
exporting it links on hosts that do not implement `terminal2`.

| SDK | Where |
|---|---|
| Rust | - |
| Go | - |

## Types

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

### `timestamp-ms`

```wit
use types.{timestamp-ms};
```

### `kinds`

```wit
use events.{kinds};
```

### `command-start`

```wit
/// A command started. Everything here came from the program side and is
/// untrusted.
record command-start {
    pane: pane-id,
    tab: tab-id,
    window: window-id,
    /// The command line as the terminal showed it between OSC 133 B and
    /// C, at most 4 KiB; `none` without a B mark.
    command-line: option<string>,
    /// OSC 7 directory when it started.
    cwd: option<string>,
    /// Wall clock at C.
    started: timestamp-ms,
}
```

### `recording-resize`

```wit
/// A recorded pane changed size.
record recording-resize {
    pane: pane-id,
    /// Monotonic milliseconds since recording of this pane started, on
    /// the same clock as `events.recorded-output.offset-ms`.
    offset-ms: u64,
    rows: u16,
    cols: u16,
}
```

### `kinds2`

```wit
/// The 1.1 kinds, for losses (the same cases in the same order as
/// `terminal2.kinds`).
flags kinds2 {
    command-started,
    recording-resized,
    detailed-loss,
    capability-use,
}
```

### `loss-reason`

```wit
/// Why events were dropped.
enum loss-reason {
    /// The plugin's queue was full (it did not keep up).
    queue-full,
    /// The plugin was disabled, unloaded or restarting while the events
    /// happened (the core's command log counted them).
    plugin-inactive,
    /// The host could not produce them (a pane's recording failed, or
    /// a producer was over its own limit).
    host-limit,
}
```

### `lost-detail`

```wit
/// Dropped events, with the reason.
record lost-detail {
    /// 1.0 kinds that lost events.
    kinds: kinds,
    /// 1.1 kinds that lost events.
    kinds2: kinds2,
    count: u64,
    reason: loss-reason,
}
```

### `capability-use`

```wit
/// Uses of one capability by one plugin since the previous summary.
record capability-use {
    /// The plugin's id.
    plugin: string,
    /// The capability's name (`scrollback.read`, `fs.read`, ...),
    /// without scope.
    capability: string,
    /// Calls that used it.
    used: u32,
    /// Calls refused because it was not granted.
    denied: u32,
    /// Wall clock of the first and the last of them.
    first: timestamp-ms,
    last: timestamp-ms,
}
```

### `terminal-event`

```wit
/// One 1.1 event.
variant terminal-event {
    command-started(command-start),
    recording-resized(recording-resize),
    lost(lost-detail),
    capability-summary(list<capability-use>),
}
```

## Functions

### `on-terminal-events`

```wit
on-terminal-events: func(batch: list<terminal-event>);
```

Delivers subscribed 1.1 events, oldest first.

