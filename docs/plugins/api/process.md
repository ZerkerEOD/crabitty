# `process`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/process@1.0.0-draft.1`.

Brokered process spawning for service-tier plugins (ADR 0114: the host
spawns, never the plugin). Only executables on the manifest's
`process.spawn:<names>` list, resolved by the host (never through PATH
lookups the plugin controls), with argv checked against the host's schema
for that executable (for `ssh`: no option that names a program or makes
ssh run or load one, such as `ProxyCommand` or `LocalCommand`; a file
named with `-F` or `-i` only within `fs.read`, one named with `-E` only
within `fs.write`; `--` before the host alias). The program runs in the
user's home folder; when that is not there, it is not started.

| SDK | Where |
|---|---|
| Rust | service plugins only (no Rust service SDK yet) |
| Go | `service` package: `Conn.FS`, `Conn.Process` |

## Types

### `error`

```wit
use types.{error};
```

### `key-value`

```wit
use types.{key-value};
```

### `command`

```wit
/// A spawn request.
record command {
    /// The basename on the allow-list (`ssh`, `ssh-keygen`, `ssh-add`).
    program: string,
    args: list<string>,
    /// Extra environment; `SSH_ASKPASS`, `SSH_ASKPASS_REQUIRE` and the
    /// agent socket are set by the host (ADR 0105).
    env: list<key-value>,
    /// Standard input (at most 1 MiB).
    stdin: list<u8>,
    /// Wall-clock limit, at most 600000 ms.
    timeout-ms: u32,
}
```

### `output`

```wit
/// The result of a finished process.
record output {
    /// Exit code; `none` when killed by a signal or the timeout.
    code: option<s32>,
    /// At most 4 MiB each; more is dropped.
    stdout: list<u8>,
    stderr: list<u8>,
    timed-out: bool,
}
```

## Functions

### `run`

```wit
run: func(command: command) -> result<output, error>;
```

Runs a program to completion with no terminal attached. Interactive
programs (ssh sessions) run in panes instead (`terminal.open`).
Capability: `process.spawn:<program>`.

### `has-askpass`

```wit
has-askpass: func() -> bool;
```

Whether programs this plugin runs can ask the user for a passphrase
or a confirmation through the host's askpass prompt (ADR 0105): true
when the host has its askpass helper and can show the prompt. Without
it ssh-keygen cannot be given a passphrase, so a plugin should not
offer one. Capability: none.

