# `clipboard`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `hermitty:plugin/clipboard@1.0.0-draft.1`.

The clipboard (spec 6.8).

| SDK | Where |
|---|---|
| Rust | `hermitty_plugin_sdk::clipboard` |
| Go | `host/clipboard` |

## Types

### `error`

```wit
use types.{error};
```

## Functions

### `write-text`

```wit
write-text: func(text: string) -> result<_, error>;
```

Puts text on the clipboard (at most 1 MiB). Capability: `clipboard.write`.

### `read-text`

```wit
read-text: func() -> result<string, error>;
```

Reads the clipboard. Capability: `clipboard.read` (asks the user at first
use in each session).

