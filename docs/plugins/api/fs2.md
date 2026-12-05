# `fs2`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/fs2@1.0.0-draft.1`.

Folder listings with times for service-tier plugins (API 1.5). The
same rules as `fs.list-dir`, with each entry's kind, size and
modification time, newest first, so that the newest files of a folder
take one call.

| SDK | Where |
|---|---|
| Rust | service plugins only: `crabitty_plugin_rpc::procs` |
| Go | `service` package: `Conn.Call` with the WIT name (no typed call yet) |

## Types

### `error`

```wit
use types.{error};
```

### `dir-entry`

```wit
/// One entry of a folder.
record dir-entry {
    /// The entry's name (never `.` or `..`).
    name: string,
    /// Whether it is a folder. A symbolic link is listed as itself:
    /// never a folder, with the link's own size and time.
    is-folder: bool,
    /// Its size in bytes.
    size: u64,
    /// When it was last changed, in milliseconds since the Unix epoch
    /// (0 when the system does not tell).
    modified-ms: u64,
}
```

## Functions

### `list-dir-timed`

```wit
list-dir-timed: func(path: string) -> result<list<dir-entry>, error>;
```

The entries of a folder, sorted by modification time, newest first
(by name among equal times), and only then cut to at most 4096: the
4096 newest. Only entries whose name matches the last component of
an `fs.read` glob whose folder is `path` are listed, as for
`fs.list-dir`; symbolic links are not followed in `path`. Of a
folder with more than 262144 entries, the first 262144 the system
gives are looked at. Capability: `fs.read:<dir>/<pattern>`.

