# `sessions`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/sessions@1.0.0-draft.1`.

Sessions of the session daemon (remote-sessions spec 5 and 16.2). In the
daemon these are its sessions; in the GUI the sessions it is attached
to. Session ids are process-unique handles like pane ids.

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

### `timestamp-ms`

```wit
use types.{timestamp-ms};
```

### `pane-info`

```wit
use terminal.{pane-info};
```

### `session-info`

```wit
/// A session.
record session-info {
    id: u64,
    /// The session's name (user-chosen or generated; untrusted).
    name: string,
    /// The host's label (`[sessiond] host_label` or its host name).
    host: string,
    /// Wall clock when the session was created or resurrected.
    created: timestamp-ms,
    /// Its panes, in tab order, parked panes last.
    panes: list<pane-id>,
    /// Clients attached now.
    clients: u32,
}
```

### `pane-details`

```wit
/// `terminal.pane-info` plus where the pane lives.
record pane-details {
    info: pane-info,
    /// The session the pane belongs to; `none` for a local pane of the
    /// GUI.
    session: option<u64>,
    /// The host's label for a session pane; `none` for a local pane.
    host: option<string>,
    /// The process id of the pane's program on its host; `none` without
    /// `terminal.processes` or when unknown.
    pid: option<u32>,
}
```

### `launch`

```wit
/// What to run in a new pane.
variant launch {
    /// A profile of the session's host.
    profile(string),
    /// Program and arguments, never run through a shell. The
    /// executable's basename must be on `pane.open:<names>`.
    argv(list<string>),
}
```

## Functions

### `list-sessions`

```wit
list-sessions: func() -> result<list<session-info>, error>;
```

Every session. Capability: `terminal.info`.

### `pane-info2`

```wit
pane-info2: func(pane: pane-id) -> result<pane-details, error>;
```

One pane with its session, host and process. Capability:
`terminal.info`; the `pid` only with `terminal.processes` (high
risk).

### `open-in-session`

```wit
open-in-session: func(session: u64, launch: launch, cwd: option<string>) -> result<pane-id, error>;
```

Opens a new tab running `launch` in a session, in `cwd` (absolute)
or the profile's directory. Capability: `pane.open` (with `argv`:
`pane.open:<executable>`).

