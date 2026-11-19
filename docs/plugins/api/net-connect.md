# `net-connect`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/net-connect@1.0.0-draft.1`.

Brokered TCP connections for service-tier plugins (API 1.1; ADR 0114's
Phase 5 amendment; remote-sessions spec 14.2): the host resolves the
name, checks the grant, connects and passes the connected socket to the
plugin, which runs its own protocol (and TLS) over it. The plugin's
sandbox never lets it open sockets itself.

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

### `connect`

```wit
connect: func(host: string, port: u16) -> result<u32, error>;
```

Connects to `host` (a DNS name or an IP literal, case-insensitive)
on `port`, within 10 seconds. The host refuses loopback, link-local
and private addresses unless the grant names that address literally,
and tries every resolved address in order. The returned number names
the descriptor passed alongside the reply, exactly as `fs.open`
(WIRE.md 4.4); the plugin owns and closes the socket.
Capability: `net.connect:<host>:<port>` with exactly this host and
port (high risk; never granted to plugins that are not bundled or
trusted).

