# `types`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/types@1.0.0-draft.1`.

Shared types.

| SDK | Where |
|---|---|
| Rust | `crabitty_plugin_sdk::Error`, `types` |
| Go | `host/types` |

## Types

### `pane-id`

```wit
/// A pane. Process-unique, never reused while the process runs.
type pane-id = u64;
```

### `tab-id`

```wit
/// A tab. Process-unique.
type tab-id = u64;
```

### `window-id`

```wit
/// A window. Process-unique.
type window-id = u64;
```

### `timestamp-ms`

```wit
/// Wall-clock time, milliseconds since the Unix epoch. For display and logs
/// only; it can jump.
type timestamp-ms = u64;
```

### `error`

```wit
/// Why a host call failed.
variant error {
    /// The capability this call needs is not granted (its name).
    denied(string),
    /// An argument is malformed or over a limit (what was wrong).
    invalid(string),
    /// The pane, tab, window, prompt or panel no longer exists.
    gone,
    /// A rate limit was hit; the call may be retried later.
    limited,
    /// A storage quota is full.
    quota,
    /// The user declined.
    cancelled,
    /// Not available on this platform, build or trust level (why).
    unsupported(string),
    /// Anything else (a message for the plugin's log, never shown as-is).
    other(string),
}
```

### `key-value`

```wit
/// A string pair.
record key-value {
    key: string,
    value: string,
}
```

### `log-level`

```wit
/// Log severity.
enum log-level {
    trace,
    debug,
    info,
    warn,
    error,
}
```

