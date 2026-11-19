# `fs`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/fs@1.0.0-draft.1`.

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
file in the same directory, fsync, rename). A missing parent directory
is created (mode 0700) when it is exactly the directory of a granted
glob and its own parent exists. Capability: `fs.write:<glob>`.

### `list-dir`

```wit
list-dir: func(path: string) -> result<list<string>, error>;
```

The names in a directory, sorted (at most 4096; no `.` or `..`).
Only names matching the last component of an `fs.read` glob whose
directory is `path` are listed, so a plugin learns only names it may
read. Symbolic links are not followed in `path`.
Capability: `fs.read:<dir>/<pattern>`.

### `replace-if`

```wit
replace-if: func(path: string, contents: list<u8>, expected-sha256: string) -> result<bool, error>;
```

`replace`, but only when the file's current contents have the SHA-256
`expected-sha256` (64 lower-case hex digits; empty: the file must not
exist). Returns false, writing nothing, when they differ. The check and
the rename happen in the host back to back (not atomic against another
writer between them, a window of microseconds instead of the plugin's
read-plan-write). Capability: `fs.write:<glob>` (and `fs.read` is not
needed: the host reads the file only to hash it).

