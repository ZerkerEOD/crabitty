# `channels3`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/channels3@1.0.0-draft.1`.

Plugin channels to a host without an attached session (API 1.3): to the
local session daemon or to a host by its ssh alias, on a connection
that attaches no session. The channel is used like one from
`channels.open`: `channels.send`, `channels.close`, and the events of
`channels-guest.on-channel`.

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

### `open-host`

```wit
open-host: func(host: option<string>, plugin: string, name: string) -> result<u64, error>;
```

Opens channel `name` of the daemon plugin `plugin` on the local
session daemon (`host` `none`) or on the host with this ssh alias.
It never starts a session daemon on the other side. The channel can
be used at once; `channels-guest` reports `opened` when the daemon
accepted it and `closed` when it refused or could not be reached.
In the session daemon: `unsupported`. Capability: a `[[channel]]`
entry with this `name` and `plugin = "<plugin>"` in this plugin's
manifest, as for `channels.open`.

