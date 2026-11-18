# `channels2-guest`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `hermitty:plugin/channels2-guest@1.0.0-draft.1`.

Who is on the other end of a channel (mobile spec 18.3). Service plugins
in the session daemon only (the service RPC carries it as
`channels2-guest.on-channel-peer`); not in a world yet, so components do
not export it. Optional: a plugin without it sees every client as not
admin.

| SDK | Where |
|---|---|
| Rust | - |
| Go | - |

## Types

### `channel-peer`

```wit
/// The peer of a channel a client opened.
record channel-peer {
    /// The channel, as the following `channels-guest` event `opened`
    /// names it.
    chan: u64,
    /// The client's connection is an admin peer of the daemon (the
    /// local desktop window, SSH, a device paired as admin).
    admin: bool,
}
```

## Functions

### `on-channel-peer`

```wit
on-channel-peer: func(peer: channel-peer);
```

Called before the channel's `opened`, once per channel.

