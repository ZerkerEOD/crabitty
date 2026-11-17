# `events2-guest`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `hermitty:plugin/events2-guest@1.0.0-draft.1`.

Delivery of bus events. Optional: the SDKs export it with an empty
default. Its types are its own.

| SDK | Where |
|---|---|
| Rust | - |
| Go | - |

## Types

### `timestamp-ms`

```wit
use types.{timestamp-ms};
```

### `bus-event`

```wit
/// One event. `envelope-json` is the whole spec 12.1 object; the other
/// fields repeat parts of it for filtering without parsing JSON.
record bus-event {
    /// The event's id (ULID), the deduplication key.
    id: string,
    /// Its type (`command.finished`, `plugin:<id>/<name>`, ...).
    event-type: string,
    /// Wall clock when it was raised.
    time: timestamp-ms,
    /// `daemon`, `client`, `relay` or `plugin:<id>`.
    origin: string,
    /// The envelope, at most 64 KiB. Fields listed in its `untrusted`
    /// array came from programs or plugins.
    envelope-json: string,
}
```

## Functions

### `on-bus-events`

```wit
on-bus-events: func(batch: list<bus-event>, dropped: u64);
```

Subscribed events, oldest first. `dropped`: events this plugin lost
since the previous batch because it did not keep up.

