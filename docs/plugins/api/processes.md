# `processes`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/processes@1.0.0-draft.1`.

Running programs by name for service-tier plugins (API 1.5). A plugin
declares the program names it may ask about
(`processes.list:claude,codex`); the host answers with the processes of
the account it runs as whose program has one of those names, and
describes no other process. It never gives a process's arguments or
environment.

A process runs the program `N` when the base name of its executable is
`N` (on Linux and macOS also the name the process table keeps, or the
base name of its first argument; on Windows also `N.exe`, `N.cmd` or
`N.bat`, case aside); when it is a script runner (`node`, `nodejs`,
`bun`, `deno`, `python` followed by digits and dots) whose first
argument that is not an option, with one ending `.js`, `.mjs`, `.cjs`
or `.py` removed, has the base name `N`; on Windows when it is
`cmd.exe` running `N.cmd` or `N.bat` with `/c` or `/k`; and on Linux
and macOS when a script runner runs the file that `N`, found in a
folder of the host's `PATH`, is a link to (an `npm` install). On
Windows a program started through a PowerShell `N.ps1` script is found
only when its script is named `N`.

| SDK | Where |
|---|---|
| Rust | service plugins only: `crabitty_plugin_rpc::procs` |
| Go | `service` package: `Conn.Call` with the WIT name (no typed call yet) |

## Types

### `error`

```wit
use types.{error};
```

### `process-info`

```wit
/// One running program.
record process-info {
    /// Its process id.
    pid: u32,
    /// Its parent's process id (0 when it has none or it cannot be
    /// read).
    parent: u32,
    /// When it started, in the system's own unit: clock ticks since
    /// boot on Linux, microseconds since the Unix epoch on macOS, 100
    /// nanoseconds since 1601 on Windows (0 when the system does not
    /// tell). Compare it only with another start time from the same
    /// computer: with the process id it names one process, as an id
    /// alone does not.
    started: u64,
    /// Its working folder, when the system tells it.
    cwd: option<string>,
    /// The declared name it matched.
    name: string,
    /// Its parents, nearest first, at most 64, ending before the first
    /// process of another account. A pane's program is a descendant of
    /// the pane's shell: compare these with the process ids of panes
    /// (`sessions.pane-info2`) to find the pane it runs in.
    ancestors: list<u32>,
}
```

## Functions

### `list-running`

```wit
list-running: func(names: list<string>) -> result<list<process-info>, error>;
```

The running programs that match `names` (each one declared;
empty: every declared name), ordered by process id, at most 256 and
at most 256 KiB. A name not declared fails the call with `denied`.
At most 4 calls a second (`limited` beyond). Capability:
`processes.list:<name>,...`.

