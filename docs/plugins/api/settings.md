# `settings`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/settings@1.0.0-draft.1`.

This plugin's settings (declared in the manifest's `[settings]`; stored in
the user's config file under `[plugin."<id>"]`; edited on the settings
screen). Values arrive as TOML text of the declared type.

| SDK | Where |
|---|---|
| Rust | `crabitty_plugin_sdk::settings` |
| Go | `host/settings` |

## Types

### `error`

```wit
use types.{error};
```

### `key-value`

```wit
use types.{key-value};
```

## Functions

### `get-all`

```wit
get-all: func() -> result<list<key-value>, error>;
```

Every declared setting with its effective value (default or user's).
Capability: none.

