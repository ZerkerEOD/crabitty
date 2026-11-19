# `hooks-guest`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/hooks-guest@1.0.0-draft.1`.

Hook calls. Optional: the SDKs export it with a default that answers
`none`. Its types are its own.

| SDK | Where |
|---|---|
| Rust | - |
| Go | - |

## Types

### `pane-id`

```wit
use types.{pane-id};
```

### `hook-call`

```wit
/// One call of `<launcher> hook <plugin-id> [ARGS...]`. Everything in it
/// came from the program that ran the hook and is untrusted.
record hook-call {
    /// Names the call for `hooks.reply` and `hooks.release`.
    call-id: u64,
    /// The hook's name: `ARGS[0]`, one of the manifest's `[[hook]]`
    /// names.
    hook: string,
    /// The remaining arguments (at most 16, each at most 4 KiB).
    args: list<string>,
    /// Standard input of the hook program (at most 1 MiB).
    payload: list<u8>,
    /// The pane the program says it runs in (from its environment).
    pane: option<pane-id>,
    /// The daemon found the calling process below that pane's shell.
    /// Unverified calls are information only: never hold a decision for
    /// them.
    verified: bool,
}
```

### `hook-reply`

```wit
/// The answer to a call.
variant hook-reply {
    /// The bytes the hook program writes to its standard output (at
    /// most 1 MiB).
    done(list<u8>),
    /// The plugin answers later with `hooks.reply` or `hooks.release`,
    /// before the hook's declared `timeout_s`.
    pending,
    /// No decision: the program sees no output.
    none,
}
```

## Functions

### `on-hook`

```wit
on-hook: func(call: hook-call) -> hook-reply;
```

A program ran one of the plugin's hooks.

