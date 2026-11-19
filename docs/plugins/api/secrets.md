# `secrets`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/secrets@1.0.0-draft.1`.

Secrets in the OS keychain (Secret Service on Linux, Credential Manager on
Windows), scoped to this plugin: names are stored under the plugin's id and
one plugin can never read another's (spec 6.8).

| SDK | Where |
|---|---|
| Rust | `crabitty_plugin_sdk::secrets` |
| Go | `host/secrets` |

## Types

### `error`

```wit
use types.{error};
```

## Functions

### `get`

```wit
get: func(name: string) -> result<option<string>, error>;
```

Capability: `secrets`. Names are 1 to 128 bytes; values at most 8 KiB.

### `set`

```wit
set: func(name: string, value: string) -> result<_, error>;
```

Capability: `secrets`.

### `delete`

```wit
delete: func(name: string) -> result<_, error>;
```

Capability: `secrets`.

