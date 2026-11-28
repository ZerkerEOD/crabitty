# `guest`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/guest@1.0.0-draft.1`.

What every plugin exports. All calls are synchronous (ADR 0103: WIT v1 has
no `async`, `stream` or `future`) and bounded by the host's per-call
deadline (spec 4.6). SDKs provide default bodies for every function.

| SDK | Where |
|---|---|
| Rust | the `Plugin` trait and `export!` |
| Go | `plugin.Register(plugin.Handlers{...})` |

## Types

### `pane-id`

```wit
use types.{pane-id};
```

### `window-id`

```wit
use types.{window-id};
```

### `event`

```wit
use events.{event};
```

### `ui-event`

```wit
use ui.{ui-event};
```

### `activation`

```wit
/// Why the plugin is being activated.
record activation {
    /// The activation event, as written in the manifest (`onCommand:<id>`,
    /// `onStartupFinished`, ...).
    reason: string,
    /// The host's API version (`1.0.0-draft.1`).
    api-version: string,
    /// The host's application version.
    host-version: string,
    /// The capabilities granted for this activation (manifest strings).
    granted: list<string>,
    /// State saved by `save-state` before a developer-mode reload.
    restored-state: option<list<u8>>,
}
```

### `action-context`

```wit
/// Where an action was invoked from.
record action-context {
    window: option<window-id>,
    pane: option<pane-id>,
}
```

## Functions

### `activate`

```wit
activate: func(info: activation) -> result<_, string>;
```

Called once per instance before any other export. An error deactivates
the plugin and is shown on its details page.

### `deactivate`

```wit
deactivate: func();
```

Called before the instance is dropped (disable, uninstall, update,
shutdown, idle unload). Bounded by the same deadline; never relied on.

When the plugin's files change while it runs (an update), the running
instance is stopped and its windows, prompts, timers and status items go
at once. The new version starts only after the old instance has ended:
at once when the plugin starts at start-up (`onStartupFinished`, any
priority but `on-demand`), otherwise at its next activation event. The
new version's `activate` gets no `restored-state` from the old one.

### `run-action`

```wit
run-action: func(id: string, argument: option<string>, context: action-context) -> result<_, string>;
```

Runs one of the plugin's declared actions. Capability: none (the user
ran it).

### `on-events`

```wit
on-events: func(batch: list<event>);
```

Delivers subscribed events, oldest first.

### `on-timer`

```wit
on-timer: func(id: u64);
```

A timer fired.

### `on-ui`

```wit
on-ui: func(event: ui-event);
```

The user answered a prompt or used a panel.

### `save-state`

```wit
save-state: func() -> option<list<u8>>;
```

Developer mode only: state to hand to the next instance after a reload
(at most 1 MiB). `none` when there is nothing to keep.

