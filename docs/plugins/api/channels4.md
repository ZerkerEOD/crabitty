# `channels4`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/channels4@1.0.0-draft.1`.

Channels to a host that never ask for anything (API 1.6): a contact
that either works without a password, a passphrase or a question about
the host's key, or fails at once, and why a channel to a host closed as
a kind. The channel is used like one from `channels3.open-host`:
`channels.send`, `channels.close`, and the events of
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

### `reach-kind`

```wit
/// Why a channel to a host closed or could not be opened.
enum reach-kind {
    /// The host did not answer, refused the connection, its name is
    /// not known, or the time ran out.
    offline,
    /// The host wants a password or another sign-in that the terminal
    /// does not give without asking.
    needs-sign-in,
    /// The host's key is not known yet.
    host-key-unknown,
    /// The host's key is not the one known for it.
    host-key-changed,
    /// The terminal's program is not installed on the host.
    no-program,
    /// The terminal on the host is too old for the channel.
    too-old,
    /// The session daemon there does not run the plugin that serves
    /// the channel.
    no-plugin,
    /// The session daemon there refused the channel.
    refused,
    /// Anything else.
    other,
}
```

## Functions

### `open-host-quiet`

```wit
open-host-quiet: func(host: string, plugin: string, name: string, timeout-ms: u32) -> result<u64, error>;
```

Opens channel `name` of the daemon plugin `plugin` on the host with
this ssh alias, as `channels3.open-host` does, but without any
question: no password, passphrase or host key window is shown, and
a host that does not answer within `timeout-ms` (held to 1000 to
30000) is given up. A connection to the host that is already open
may be used. The channel can be used at once; `channels-guest`
reports `opened` when the daemon accepted it and `closed` when it
did not (why: `close-kind`). It counts against the 16 channels of
`channels.open` and `channels3.open-host` together (`limited`
beyond); an alias that is not one is `invalid`. In the session
daemon: `unsupported`. Capability: a `[[channel]]` entry with this
`name` and `plugin = "<plugin>"` in this plugin's manifest; only for
plugins that come with the terminal (`denied` for any other).

### `close-kind`

```wit
close-kind: func(chan: u64) -> option<reach-kind>;
```

Why a channel this plugin opened to a host closed or could not be
opened, as a kind, when the host knows one. Kept until the plugin
asks or the instance ends: at most 16 are kept; asking forgets it.
Call it when `channels-guest` reports `closed`. Capability: the
channel is one this plugin opened; another plugin's channel answers
`none`.

