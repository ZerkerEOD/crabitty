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
The local session daemon is only connected to: one that does not
run is not started. A host is reached as listing its sessions
reaches it (ssh, with any password or passphrase asked in a
window); its session daemon may be started for it and ends again by
its own idle rule. One connection per host carries every channel
opened to it and closes with the last one. The channel can be used
at once; `channels-guest` reports `opened` when the daemon accepted
it and `closed` when it refused, could not be reached or the
connection was lost (why: `close-detail`). At most 16 channels
opened with `open` and `open-host` together (`limited` beyond); an
alias that is not one is `invalid`. In the session daemon:
`unsupported`. Capability: a `[[channel]]` entry with this `name`
and `plugin = "<plugin>"` in this plugin's manifest, as for
`channels.open`. A host by ssh alias is only for plugins that come
with the terminal (`denied` for any other): it makes the terminal
connect out.

### `close-detail`

```wit
close-detail: func(chan: u64) -> option<string>;
```

Why a channel opened with `open-host` closed or could not be opened,
as one sentence for people, when the host has one (for example
that the session service there is not running, or what the daemon
said when it refused). Kept until the plugin asks or the instance
ends: at most 16 are kept, each at most 256 characters; asking
forgets it. Call it when `channels-guest` reports `closed`.
Capability: the channel is one this plugin opened; another
plugin's channel answers `none`.

