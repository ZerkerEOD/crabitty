# `fs`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `hermitty:plugin/fs@1.0.0-draft.1`.

Brokered filesystem access for service-tier plugins (ADR 0114, spec 8.3).
The host checks the path against the manifest's `fs.read:` / `fs.write:`
globs and opens the file itself; the plugin receives an open descriptor
(passed out of band over the RPC channel). Paths inside the application's
own config, data, cache and state directories are refused for every plugin.

| SDK | Where |
|---|---|
| Rust | service plugins only (no Rust service SDK yet) |
| Go | `service` package: `Conn.FS`, `Conn.Process` |

## Types

### `error`

```wit
use types.{error};
```

### `open-mode`

```wit
/// How to open.
enum open-mode {
    read,
    /// Create or truncate, then write.
    write,
    append,
}
```

## Functions

### `open`

```wit
open: func(path: string, mode: open-mode) -> result<u32, error>;
```

Opens a file. The returned number names the descriptor the host passed
alongside the reply. Symbolic links are not followed in the last
component. Capability: `fs.read:<glob>` or `fs.write:<glob>` matching the
canonical path.

### `stat`

```wit
stat: func(path: string) -> result<tuple<u64, u64, bool>, error>;
```

Metadata the plugin may read without opening (size, modified time in
milliseconds, is-directory). Capability: `fs.read:<glob>`.

### `replace`

```wit
replace: func(path: string, contents: list<u8>) -> result<_, error>;
```

Atomically replaces a file with `contents` (at most 16 MiB; temporary
file in the same directory, fsync, rename).
Capability: `fs.write:<glob>`.

