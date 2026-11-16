# `timers`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `hermitty:plugin/timers@1.0.0-draft.1`.

Host-driven timers: plugins never need threads of their own (ADR 0103).

| SDK | Where |
|---|---|
| Rust | `hermitty_plugin_sdk::timers` |
| Go | `host/timers` |

## Types

### `error`

```wit
use types.{error};
```

## Functions

### `start`

```wit
start: func(delay-ms: u32, repeat: bool) -> result<u64, error>;
```

Starts a timer firing `guest.on-timer(id)` after `delay-ms` (at least
100), and then every `delay-ms` if `repeat`. At most 16 per plugin.
Capability: none.

### `cancel`

```wit
cancel: func(id: u64);
```

Stops a timer. Capability: none.

