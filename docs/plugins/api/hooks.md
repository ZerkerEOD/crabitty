# `hooks`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `hermitty:plugin/hooks@1.0.0-draft.1`.

Replies to hook calls (remote-sessions spec 16.3). Programs such as
coding agents run `<launcher> hook <plugin-id> [ARGS...]` with a payload
on standard input; the daemon passes it to `hooks-guest.on-hook` of the
plugin, which answers at once or later through `reply`. Hooks always fail
open: a missing, late or failed answer means "no decision" to the caller.
Only hooks the manifest declares (`[[hook]]`) are delivered, and only in
the session daemon.

| SDK | Where |
|---|---|
| Rust | - |
| Go | - |

## Types

### `error`

```wit
use types.{error};
```

## Functions

### `reply`

```wit
reply: func(call-id: u64, reply: list<u8>) -> result<_, error>;
```

Answers a call that `on-hook` left `pending`: `reply` is written to the
hook program's standard output (at most 1 MiB). `gone` after the
hook's timeout or once answered. Capability: a declared `[[hook]]`.

### `release`

```wit
release: func(call-id: u64);
```

Ends a `pending` call with no decision (the program sees no output).
Capability: a declared `[[hook]]`.

