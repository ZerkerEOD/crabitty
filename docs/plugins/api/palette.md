# `palette`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `hermitty:plugin/palette@1.0.0-draft.1`.

Dynamic palette entries (for example one per SSH host). Static actions,
key bindings, menu entries and status items are declared in the manifest
and exist before the plugin activates (spec 5).

| SDK | Where |
|---|---|
| Rust | `hermitty_plugin_sdk::palette` |
| Go | `host/palette` |

## Types

### `error`

```wit
use types.{error};
```

### `entry`

```wit
/// One entry: runs one of this plugin's declared actions with an argument.
record entry {
    /// A declared action id of this plugin.
    action: string,
    /// Its argument (1 to 200 bytes, no control characters).
    argument: option<string>,
    /// At most 128 characters.
    title: string,
    /// Matched but not shown.
    keywords: string,
}
```

## Functions

### `set-entries`

```wit
set-entries: func(entries: list<entry>) -> result<_, error>;
```

Replaces this plugin's dynamic entries (at most 1000). Cached in the
manifest index so they are listed before the plugin activates next time.
Capability: none.

