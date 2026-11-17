# `channels`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `hermitty:plugin/channels@1.0.0-draft.1`.

Plugin channels (remote-sessions spec 6.12, ADR 0121): message pipes
between a plugin in a session daemon and clients of that daemon (the GUI
part of the same feature, later mobile apps). Messages are opaque bytes
whose schema the plugin defines; at most 64 KiB each. Only channel names
the daemon-side manifest declares (`[[channel]]` without `plugin`) exist;
a GUI plugin opens only those its own manifest names (`[[channel]]` with
`plugin`).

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

