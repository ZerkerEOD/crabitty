# `capture`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/capture@1.0.0-draft.1`.

Capture of command output (API 1.3): the output of every command in
every pane this host runs, cut and bounded by the host, delivered in
order through `capture-guest.on-capture-events`. The pty is never
held up for a plugin: output the host cannot keep becomes a `cut` or a
`lost` event.

| SDK | Where |
|---|---|
| Rust | - |
| Go | - |

## Types

### `error`

```wit
use types.{error};
```

### `host-kind`

```wit
/// What kind of host this is.
enum host-kind {
    /// The application window's process.
    gui,
    /// The session daemon.
    daemon,
}
```

### `run-details`

```wit
/// This process run.
record run-details {
    /// 16 hexadecimal digits, one per process run; the session
    /// daemon's survives a live upgrade. With it a pane id is
    /// unambiguous.
    run: string,
    host: host-kind,
    /// The machine's host name.
    machine: string,
    /// The local account the process runs as.
    user: string,
    /// Its user id, where the system has one.
    uid: option<u32>,
    /// The process id.
    pid: u32,
    /// The path of the running program.
    exe: string,
    /// A development build.
    dev-build: bool,
}
```

### `fullscreen-mode`

```wit
/// How output of a full-screen program (one that switched to the
/// alternate screen) is captured.
enum fullscreen-mode {
    /// A `fullscreen` event with its time and byte count, no bytes.
    marker,
    /// Its bytes, like any other output.
    keep,
}
```

### `capture-options`

```wit
/// What is captured.
record capture-options {
    /// Bytes kept from the start of each command's output.
    head-bytes: u32,
    /// Bytes kept from the end of each command's output.
    tail-bytes: u32,
    fullscreen: fullscreen-mode,
    /// Panes without shell integration are captured as slices.
    unmarked: bool,
}
```

## Functions

### `run-info`

```wit
run-info: func() -> result<run-details, error>;
```

This process run. Capability: `terminal.info`.

### `set-capture`

```wit
set-capture: func(on: bool, options: capture-options) -> result<_, error>;
```

Switches capture on or off for every pane this host runs. Switching
on when it is on changes nothing but the options; options may be
changed by calling again. Capability: `terminal.capture` (high
risk; bundled plugins only). Head and tail are each held to
4 KiB at least and 8 MiB at most.

