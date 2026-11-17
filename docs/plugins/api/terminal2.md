# `terminal2`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `hermitty:plugin/terminal2@1.0.0-draft.1`.

Terminal additions of API 1.1 (plugins spec 12.2.1, remote-sessions spec
16.2): switching the recording of a pane on and off, and the event kinds
that could not be added to `events` without changing its types (spec
6.10: new event kinds come as a new interface and a new export). Events
of these kinds arrive through `terminal2-guest.on-terminal-events`, in
batches like `guest.on-events` and with the same queue limits.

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

### `kinds`

```wit
/// The 1.1 event kinds.
flags kinds {
    /// A command started (shell integration, OSC 133 C), with its
    /// command line. Capability: `terminal.commands` (high risk).
    command-started,
    /// The size of a recorded pane changed, with the recording's time
    /// offset (for asciicast `r` events). Capability: `terminal.record`.
    recording-resized,
    /// Report every loss, of the 1.0 kinds too, as
    /// `terminal2-guest.terminal-event.lost` with its reason, instead
    /// of `events.event.lost`. Capability: none.
    detailed-loss,
    /// `capability-summary` events: every plugin's use of high-risk
    /// capabilities and its refused calls, at most every 10 seconds
    /// while there were any. Capability: `plugins.capability-log`
    /// (high risk).
    capability-use,
}
```

## Functions

### `set-recording`

```wit
set-recording: func(pane: pane-id, on: bool) -> result<_, error>;
```

Switches recording of a pane on or off, as the user's "record this
pane" does: the core records the pane's output from now on (never
input), the pane shows the recording mark and the high-risk
indicator lights while any plugin records. Every plugin subscribed
to `events.kinds.recording` then receives `recording-changed` and
the pane's `recorded` chunks. Switching on a pane that already
records (or off one that does not) succeeds and changes nothing.
Capability: `terminal.record` (high risk: indicator).

### `subscribe`

```wit
subscribe: func(kinds: kinds, panes: option<list<pane-id>>) -> result<_, error>;
```

Replaces this plugin's subscription to the 1.1 kinds (the 1.0 kinds
stay as `events.subscribe` set them). `panes`: only these panes for
the pane-scoped kinds (`command-started`, `recording-resized`;
`none` = all panes). A kind without its capability fails the whole
call with `denied`.

