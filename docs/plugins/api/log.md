# `log`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/log@1.0.0-draft.1`.

The plugin's own log, shown in the plugin details page and written to the
plugin's log file (capped, rotated). Rate-limited to 100 lines per second.

| SDK | Where |
|---|---|
| Rust | `crabitty_plugin_sdk::log` |
| Go | `host/log` |

## Types

### `log-level`

```wit
use types.{log-level};
```

## Functions

### `write`

```wit
write: func(level: log-level, message: string);
```

Capability: none. Lines over 4 KiB are cut.

