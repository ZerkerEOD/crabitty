# `terminal3`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/terminal3@1.0.0-draft.1`.

Panes that connect with ssh to a host by its alias (API 1.6). The
terminal builds the program and its arguments itself, so it knows what
a pane is connected to without trusting what the host says.

| SDK | Where |
|---|---|
| Rust | - |
| Go | - |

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

### `ssh-marks`

```wit
/// What the connection sends to the host's shell so that each command
/// typed there is told apart.
enum ssh-marks {
    /// Nothing: a plain login.
    plain,
    /// Command marks for a POSIX login shell (bash, zsh, fish); any
    /// other shell gets a plain login.
    posix,
    /// Command marks for a Windows server's PowerShell.
    powershell,
}
```

### `ssh-launch`

```wit
/// One connection.
record ssh-launch {
    /// The ssh alias (at most 255 bytes, `[user@]host` of letters,
    /// digits, `.`, `_`, `-`, or a bracketed IPv6 address).
    alias: string,
    /// Connect from inside this WSL distribution (Windows only).
    wsl-distro: option<string>,
    /// What is sent to the host.
    marks: ssh-marks,
    /// Where the alias leads, as `user@hostname:port` (what
    /// `ssh -G` printed), at most 300 bytes.
    target: option<string>,
    /// The jump hosts, at most 300 bytes.
    jump: option<string>,
    /// The group the host belongs to in the plugin, at most 64 bytes.
    group: option<string>,
}
```

### `ssh-open`

```wit
/// A pane to open.
record ssh-open {
    launch: ssh-launch,
    placement: placement,
    /// Target window; the most recently focused one otherwise.
    window: option<window-id>,
}
```

## Functions

### `open-ssh`

```wit
open-ssh: func(request: ssh-open) -> result<pane-id, error>;
```

Opens a tab, split or window that connects to `launch.alias` with
ssh. The terminal builds the program and its arguments; a plugin
never passes them. The texts are cleaned of control characters.
Marks other than `plain` are honoured only for plugins that come
with the terminal (any other plugin gets a plain login). Refusals:
`invalid` for an alias that is not one, a WSL distribution name that
is not one, or a text over its bound; `denied` without the
capability. Capability: `pane.open:ssh`, and `pane.open:wsl` with a
WSL distribution.

