# `sessions3`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/sessions3@1.0.0-draft.1`.

API 1.4: where a pane really runs. A window can show a session of a
background session service: its panes then run in that service, and
the service knows them by its own ids, not by the window's. This tells
a plugin those ids and how the window reaches the service, so that a
plugin's instance in the window can name the pane to the plugin's own
instance in the service. It tells ids only: nothing a pane shows or
runs.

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

### `service-link`

```wit
/// How the window reaches the service that runs a pane.
enum service-link {
    /// This computer's own service, of the account the window runs as.
    this-service,
    /// A service on another computer (over SSH, or a paired
    /// computer's).
    other-computer,
    /// The service of another account on this computer (a session
    /// that account shares).
    other-account,
}
```

### `service-pane`

```wit
/// A pane of a session, in the ids of the service that runs it.
record service-pane {
    /// The session's id in the service.
    session: u64,
    /// The pane's id in the service.
    pane: u64,
    /// How the window reaches the service.
    link: service-link,
    /// The window is attached read-only: it may not change the
    /// session.
    read-only: bool,
    /// The session mirrors a tmux session that the service adopted.
    tmux: bool,
}
```

### `place`

```wit
/// Where a pane runs.
variant place {
    /// In this process: a pane of an ordinary window.
    here,
    /// In a session of a background session service. In the service's
    /// own plugin host every pane is one, with the ids the plugin
    /// already uses and the link `this-service`.
    session(service-pane),
}
```

## Functions

### `pane-place`

```wit
pane-place: func(pane: pane-id) -> result<place, error>;
```

Where `pane` runs. `gone` when there is no such pane;
`unsupported` when the window does not know the service's ids of
the pane yet (its link is still connecting): ask again later.
Capability: `terminal.info`.

