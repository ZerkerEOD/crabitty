# `own-program`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/own-program@1.0.0-draft.1`.

The plugin's own program in a pane, for service-tier plugins that come
with the terminal (API 1.8). A plugin whose face is a full-screen
terminal program ships one executable: the host runs it as the service,
inside the plugin's sandbox, and this call starts the same executable
in a pane, where it runs as the user, outside the sandbox, like
anything started from a shell there. The arguments tell the two apart
(the service is started without any).

| SDK | Where |
|---|---|
| Rust | service plugins only: `crabitty_plugin_rpc::own`, `PluginConn::open_own_program` |
| Go | `service` package: `Conn.OpenOwnProgram` |

## Types

### `error`

```wit
use types.{error};
```

### `pane-id`

```wit
use types.{pane-id};
```

### `window-id`

```wit
use types.{window-id};
```

### `placement`

```wit
use terminal.{placement};
```

## Functions

### `open`

```wit
open: func(args: list<string>, cwd: option<string>, placement: placement, window: option<window-id>) -> result<pane-id, error>;
```

Opens a pane running this plugin's own program with `args` (at most
255, each at most 4096 bytes, without NUL). The plugin never names a
program or a path: the host finds the executable from the
manifest's `[entry]`, the one the service itself runs from. `cwd`,
`placement`, `window`, the answer and its errors are those of
`terminal.open`: a `cwd` that is not an absolute path of an
existing folder is `invalid` and nothing starts.

The program is a file of this computer. When the window asked for
(or, without one, the window last focused) shows a session of
another computer, of another account or of tmux, the pane opens in a
new window of this computer instead.

`denied` for a plugin that does not come with the terminal;
`unsupported` in the session daemon. Capability:
`pane.open:<name>`, the executable's file name.

