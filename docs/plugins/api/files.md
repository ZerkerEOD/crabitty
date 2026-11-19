# `files`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/files@1.0.0-draft.1`.

Files the user chose in a file dialog (`ui.choose-file`). A handle is valid
for this session only and only for this plugin.

| SDK | Where |
|---|---|
| Rust | `crabitty_plugin_sdk::files` |
| Go | `host/files` |

## Types

### `error`

```wit
use types.{error};
```

## Functions

### `read`

```wit
read: func(handle: u64) -> result<list<u8>, error>;
```

Reads the whole file (at most 64 MiB). Capability: `ui.file-dialog`.

### `write`

```wit
write: func(handle: u64, contents: list<u8>) -> result<_, error>;
```

Replaces the file atomically. Capability: `ui.file-dialog`.

