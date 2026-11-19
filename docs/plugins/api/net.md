# `net`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/net@1.0.0-draft.1`.

Host-mediated HTTPS (spec 6.9). Off unless the manifest declares
`net:<pattern>` and the user granted it. The host resolves, checks the
pattern, refuses private and loopback addresses unless the pattern names
them, and applies TLS with the system roots. No sockets are ever given to a
component.

| SDK | Where |
|---|---|
| Rust | `crabitty_plugin_sdk::net` |
| Go | `host/net` |

## Types

### `error`

```wit
use types.{error};
```

### `key-value`

```wit
use types.{key-value};
```

### `request`

```wit
/// A request. `url` must be `https://` (or `http://` for an explicitly
/// declared loopback pattern).
record request {
    method: string,
    url: string,
    headers: list<key-value>,
    /// At most 8 MiB.
    body: list<u8>,
    /// At most 60000; the host's default is 15000.
    timeout-ms: option<u32>,
}
```

### `response`

```wit
/// A response. Bodies over 8 MiB fail with `invalid`.
record response {
    status: u16,
    headers: list<key-value>,
    body: list<u8>,
}
```

## Functions

### `fetch`

```wit
fetch: func(request: request) -> result<response, error>;
```

Performs one request on the plugin's worker thread (the plugin blocks; the
UI never does). Redirects are followed only to URLs that also match.
Capability: `net:<pattern>` matching the URL.

