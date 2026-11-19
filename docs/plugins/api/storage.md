# `storage`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/storage@1.0.0-draft.1`.

Per-plugin storage under the plugin's own data directory (spec 6.7). WASI
filesystem access is not granted: this is the only filesystem a component
sees, besides files the user picked (`files`).

| SDK | Where |
|---|---|
| Rust | `crabitty_plugin_sdk::storage` |
| Go | `host/storage` |

## Types

### `error`

```wit
use types.{error};
```

## Functions

### `get`

```wit
get: func(key: string) -> result<option<list<u8>>, error>;
```

Value for a key. Keys are 1 to 256 bytes. Capability: none.

### `set`

```wit
set: func(key: string, value: list<u8>) -> result<_, error>;
```

Stores a value (at most 64 KiB). Writes are atomic per key.
Capability: none. Fails with `quota` when the plugin's store (default
16 MiB including files) is full.

### `delete`

```wit
delete: func(key: string) -> result<_, error>;
```

Removes a key. Capability: none.

### `keys`

```wit
keys: func(prefix: string) -> result<list<string>, error>;
```

Keys starting with `prefix`, sorted, at most 10000. Capability: none.

### `read-file`

```wit
read-file: func(path: string) -> result<list<u8>, error>;
```

Reads a file of the plugin's directory. `path` is relative, `/`
separated, without `.`, `..`, empty or hidden components; at most 8 MiB
per read. Capability: none.

### `write-file`

```wit
write-file: func(path: string, contents: list<u8>) -> result<_, error>;
```

Writes (replaces atomically) a file of the plugin's directory, creating
parent directories. Capability: none.

### `append-file`

```wit
append-file: func(path: string, contents: list<u8>) -> result<_, error>;
```

Appends to a file (log-style). Capability: none.

### `remove`

```wit
remove: func(path: string) -> result<_, error>;
```

Deletes a file or an empty directory. Capability: none.

### `list-dir`

```wit
list-dir: func(path: string) -> result<list<string>, error>;
```

Names in a directory of the plugin's directory (`""` = its root).

