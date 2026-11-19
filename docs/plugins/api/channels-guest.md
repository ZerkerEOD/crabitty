# `channels-guest`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/channels-guest@1.0.0-draft.1`.

Channel events. Optional: the SDKs export it with an empty default. Its
types are its own.

| SDK | Where |
|---|---|
| Rust | - |
| Go | - |

## Types

### `client-role`

```wit
/// The client's role on its session.
enum client-role {
    /// May send input and channel messages.
    read-write,
    /// Observes; its channel messages are dropped by the core.
    read-only,
}
```

### `channel-opened`

```wit
/// A channel was opened: in the daemon, by a client; in the GUI, the
/// daemon accepted one this plugin opened.
record channel-opened {
    chan: u64,
    /// The client's id on its daemon (stable while it is attached).
    client: u64,
    role: client-role,
    /// The declared channel name.
    name: string,
}
```

### `close-reason`

```wit
/// Why a channel closed.
enum close-reason {
    /// The other side closed it.
    normal,
    /// The daemon refused to open it (no such plugin or channel, a
    /// read-only client on a channel that is not `observe`, limits).
    refused,
    /// The plugin's instance stopped.
    plugin-gone,
    /// A limit was exceeded (credit, size, channel count).
    limit,
    /// The client detached or its connection was lost.
    detached,
}
```

### `channel-event`

```wit
/// One channel event.
variant channel-event {
    opened(channel-opened),
    /// A message (untrusted: the other side wrote it).
    data(tuple<u64, list<u8>>),
    closed(tuple<u64, close-reason>),
}
```

## Functions

### `on-channel`

```wit
on-channel: func(event: channel-event);
```

Delivers one channel event.

