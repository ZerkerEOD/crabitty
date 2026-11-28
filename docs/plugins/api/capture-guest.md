# `capture-guest`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/capture-guest@1.0.0-draft.1`.

Delivery of captured output. Optional export: the SDKs provide an empty
default. Its types are its own (or those of `types`), so a component
exporting it links on hosts without `capture`.

The host delivers events in order per pane, in batches, only while the
plugin's event queue has room. A `data` event carries at most 64 KiB;
a batch holds at most 256 events and 1 MiB. Everything here came from
the program side and is untrusted, the bytes above all.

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

### `command-begin`

```wit
/// A command started (the shell's "command starts" mark).
record command-begin {
    /// Names this command in the later events; unique in the run.
    capture: u64,
    /// The run (`capture.run-details.run`).
    run: string,
    pane: pane-id,
    tab: tab-id,
    window: window-id,
    /// Counts the commands of the pane.
    cmd: u64,
    /// The session the pane belongs to, when it is a session pane.
    session: option<u64>,
    session-name: option<string>,
    /// The titles as known when the command started.
    window-title: option<string>,
    tab-title: option<string>,
    /// The command line.
    command: option<string>,
    /// The folder the shell reported.
    cwd: option<string>,
    /// The host the shell reported.
    host: option<string>,
    /// The pane's profile.
    profile: option<string>,
    /// The local account that owns the pane.
    user: option<string>,
    started: timestamp-ms,
    cols: u16,
    rows: u16,
}
```

### `end-state`

```wit
/// Why a command's capture ended.
enum end-state {
    /// The shell's "command ends" mark.
    finished,
    /// A new command started without an end mark.
    superseded,
    /// The pane's program exited.
    pane-exited,
}
```

### `command-end`

```wit
/// A command ended.
record command-end {
    capture: u64,
    pane: pane-id,
    state: end-state,
    exit: option<s32>,
    finished: timestamp-ms,
    /// Every byte the command wrote, kept or not.
    total-bytes: u64,
    /// Which clients sent input to the pane since the command before
    /// this one started, until this one ended (session daemon only).
    typed-by: list<string>,
}
```

### `output-data`

```wit
/// Output bytes of a command or a slice.
record output-data {
    capture: u64,
    pane: pane-id,
    /// Milliseconds since the begin.
    ms: u32,
    /// At most 64 KiB, as the program wrote them.
    bytes: list<u8>,
}
```

### `output-cut`

```wit
/// Bytes were not kept here (between head and tail, or because
/// delivery fell behind).
record output-cut {
    capture: u64,
    pane: pane-id,
    /// How many bytes were not kept.
    skipped: u64,
    /// At most 256 bytes: the colour state to apply before what
    /// follows.
    sgr: list<u8>,
}
```

### `fullscreen-span`

```wit
/// A full-screen program ran and was kept as a marker.
record fullscreen-span {
    capture: u64,
    pane: pane-id,
    /// How long it ran.
    ms: u64,
    /// How many bytes it wrote.
    bytes: u64,
}
```

### `pane-resize`

```wit
/// The pane's size changed during a command or a slice.
record pane-resize {
    capture: u64,
    pane: pane-id,
    cols: u16,
    rows: u16,
}
```

### `elevation`

```wit
/// The command was seen running with other rights.
record elevation {
    capture: u64,
    pane: pane-id,
    /// `root`, `user:<name>`, `requested` (the line starts with a
    /// program that changes the user and nothing was seen) or
    /// `root-shell` (the pane's own shell is root).
    how: string,
    /// The program that changed the user (`sudo`, `doas`, `su`),
    /// when known.
    by: option<string>,
}
```

### `slice-begin`

```wit
/// A slice of a pane without shell integration opened; `data` and
/// `cut` events follow until its `slice-end`.
record slice-begin {
    capture: u64,
    pane: pane-id,
    /// The run (`capture.run-details.run`).
    run: string,
    started: timestamp-ms,
    cols: u16,
    rows: u16,
}
```

### `slice-finish`

```wit
/// A slice closed.
record slice-finish {
    capture: u64,
    pane: pane-id,
    finished: timestamp-ms,
    /// Every byte of the slice, kept or not.
    total-bytes: u64,
}
```

### `lost-output`

```wit
/// Output the host could not keep at all (its memory cap was
/// reached): a gap.
record lost-output {
    pane: pane-id,
    /// The command or slice it belonged to, when known.
    capture: option<u64>,
    bytes: u64,
}
```

### `capture-event`

```wit
/// One capture event.
variant capture-event {
    begin(command-begin),
    data(output-data),
    cut(output-cut),
    fullscreen(fullscreen-span),
    resize(pane-resize),
    end(command-end),
    elevated(elevation),
    slice(slice-begin),
    slice-end(slice-finish),
    lost(lost-output),
}
```

## Functions

### `on-capture-events`

```wit
on-capture-events: func(events: list<capture-event>);
```

Captured events, in order per pane.

