# `sessions2`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/sessions2@1.0.0-draft.1`.

Sessions of API 1.2: starting one.

| SDK | Where |
|---|---|
| Rust | - |
| Go | - |

## Types

### `error`

```wit
use types.{error};
```

### `create-request`

```wit
/// A session to start.
record create-request {
    /// Its name: 1 to 64 of `A-Z a-z 0-9 . _ -`, not starting with a
    /// dot or a dash. A name that is in use is an error.
    name: string,
    /// The profile whose program the session runs. The plugin cannot
    /// give a program of its own.
    profile: string,
    /// The folder the program starts in: an absolute path of a folder
    /// that exists.
    cwd: option<string>,
}
```

## Functions

### `create-session`

```wit
create-session: func(request: create-request) -> result<string, error>;
```

Starts a session on this computer's session daemon without opening
a window, starting the daemon when it does not run, and answers the
session's name. Where a session cannot be started without a window
the call fails with `unsupported`. At most 8 calls per minute.
Capability: `sessions.create`.

