# `events`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `hermitty:plugin/events@1.0.0-draft.1`.

Events from the terminal (spec 6.5). A plugin subscribes to kinds; each kind
needs a capability. Events arrive in batches through `guest.on-events`, on
the plugin's worker thread, never on the UI thread. A plugin that does not
keep up loses events; the loss is reported as `event::lost`, never silent.

| SDK | Where |
|---|---|
| Rust | `hermitty_plugin_sdk::events` |
| Go | `host/events` |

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

### `timestamp-ms`

```wit
use types.{timestamp-ms};
```

### `pane-info`

```wit
use terminal.{pane-info};
```

### `kinds`

```wit
/// Event kinds to subscribe to.
flags kinds {
    /// Pane opened and closed. Capability: `terminal.info`.
    panes,
    /// Focus, title and working-directory changes. Capability: `terminal.info`.
    pane-state,
    /// Commands finished (shell integration, OSC 133).
    /// Capability: `terminal.commands` (high risk: includes the command line).
    commands,
    /// Completed output lines of panes. Capability: `scrollback.read`
    /// (high risk). Lines only; never partial lines or raw bytes.
    output,
    /// The bell rang in a pane. Capability: `terminal.info`.
    bell,
    /// This plugin's settings changed. Capability: none.
    settings,
    /// The theme or light/dark appearance changed. Capability: none.
    appearance,
    /// Raw output of panes the user switched recording on for (per pane,
    /// or per profile), with timing, for session recordings. Never
    /// keyboard input. Capability: `terminal.record` (high risk:
    /// indicator; the pane shows a recording mark).
    recording,
}
```

### `command`

```wit
/// A finished command (the core's `CommandRecord`). Everything here came
/// from the program side and is untrusted.
record command {
    pane: pane-id,
    tab: tab-id,
    window: window-id,
    /// The command line as the terminal showed it between OSC 133 B and C,
    /// at most 4 KiB; `none` without a B mark.
    command-line: option<string>,
    /// OSC 7 directory when it started.
    cwd: option<string>,
    /// OSC 133 D exit status.
    exit-code: option<s32>,
    /// Wall clock at C (output start), if seen.
    started: option<timestamp-ms>,
    /// Wall clock at D.
    finished: timestamp-ms,
    /// Monotonic C-to-D duration in milliseconds, if C was seen.
    duration-ms: option<u64>,
}
```

### `output-lines`

```wit
/// Completed lines of one pane, oldest first.
record output-lines {
    pane: pane-id,
    /// Each at most 4 KiB (longer lines are cut and end with U+2026).
    lines: list<string>,
}
```

### `recorded-output`

```wit
/// Raw output of a recorded pane.
record recorded-output {
    pane: pane-id,
    /// Monotonic milliseconds since recording of this pane started.
    offset-ms: u64,
    /// Bytes as the program wrote them (untrusted; at most 64 KiB).
    data: list<u8>,
}
```

### `lost-events`

```wit
/// Dropped events.
record lost-events {
    kinds: kinds,
    count: u64,
}
```

### `event`

```wit
/// One event.
variant event {
    pane-opened(pane-info),
    pane-closed(pane-id),
    pane-focused(pane-id),
    title-changed(tuple<pane-id, string>),
    cwd-changed(tuple<pane-id, string>),
    command-finished(command),
    output(output-lines),
    bell(pane-id),
    settings-changed,
    /// `true` when the effective appearance is dark.
    appearance-changed(bool),
    /// Events of the given kinds were dropped (queue full, plugin too slow,
    /// or the core recorded commands while this plugin was disabled).
    lost(lost-events),
    recorded(recorded-output),
    /// Recording of a pane started (`true`) or stopped (`false`), by the
    /// user or because the pane closed: (pane, rows, cols, on).
    recording-changed(tuple<pane-id, u16, u16, bool>),
}
```

## Functions

### `subscribe`

```wit
subscribe: func(kinds: kinds, panes: option<list<pane-id>>) -> result<_, error>;
```

Replaces this plugin's subscription. `panes`: only these panes for the
pane-scoped kinds (`none` = all panes). Kinds without the capability
fail the whole call with `denied`.

