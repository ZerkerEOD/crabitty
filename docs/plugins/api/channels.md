# `channels`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/channels@1.0.0-draft.1`.

Plugin channels (remote-sessions spec 6.12, ADR 0121): message pipes
between a plugin in a session daemon and clients of that daemon (the GUI
part of the same feature, later mobile apps). Messages are opaque bytes
whose schema the plugin defines; at most 64 KiB each. Only channel names
the daemon-side manifest declares (`[[channel]]` without `plugin`) exist;
a GUI plugin opens only those its own manifest names (`[[channel]]` with
`plugin`).

Admin peers (mobile spec 9 and 18.3): in the session daemon, before a
channel's `channels-guest` event `opened`, the host tells a service
plugin through `channels2-guest.on-channel-peer` whether that client's
connection is an admin peer of the daemon: the local desktop window, a
client over SSH and a device paired with the role admin are; a device
paired read-write or read-only is not. Gate what administers the host on
it (the bundled agents plugin answers permission requests only for
admin peers); without the call (an older host, or a plugin that does not
export it) treat the client as not admin. A plugin built before this
call answers it `failed` like any unknown function, the host ignores
that, and its channels open as before. Components do not receive it yet:
`channels2-guest` is not in a world.

| SDK | Where |
|---|---|
| Rust | - |
| Go | - |

## Types

### `error`

```wit
use types.{error};
```

## Functions

### `send`

```wit
send: func(chan: u64, data: list<u8>) -> result<_, error>;
```

Sends a message on an open channel. Credit-limited per channel (256
KiB in flight): `limited` when full. `gone` once closed.
Capability: in the daemon, a declared `[[channel]]`; in the GUI, the
channel this plugin opened.

### `close`

```wit
close: func(chan: u64);
```

Closes a channel (nothing when it is already closed).

### `open`

```wit
open: func(session: u64, plugin: string, name: string) -> result<u64, error>;
```

GUI side only: opens channel `name` of the daemon plugin `plugin` in
the attached session `session` (`sessions.list-sessions`). The
channel can be used at once; `channels-guest` reports `opened` when
the daemon accepted it and `closed` when it refused. In the session
daemon: `unsupported`. Capability: a `[[channel]]` entry with this
`name` and `plugin = "<plugin>"` in this plugin's manifest.

