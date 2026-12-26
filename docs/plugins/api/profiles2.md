# `profiles2`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/profiles2@1.0.0-draft.1`.

Profiles with ssh facts (API 1.6): `profiles` plus, beside a profile,
the connection the host builds the program for, so a tab opened from
the new-tab menu is the same kind of pane as one from
`terminal3.open-ssh`.

| SDK | Where |
|---|---|
| Rust | - |
| Go | - |

## Types

### `error`

```wit
use types.{error};
```

### `key-value`

```wit
use types.{key-value};
```

### `ssh-launch`

```wit
use terminal3.{ssh-launch};
```

### `profile2`

```wit
/// One contributed profile.
record profile2 {
    /// 1 to 64 characters, no `/`, no control characters.
    name: string,
    /// Program and arguments, never run through a shell. Ignored when
    /// `ssh` is given (the host builds them). Otherwise the
    /// executable's basename must be on the manifest's
    /// `pane.open:<names>` list, and it is held to the rules of
    /// `profiles.set-profiles`.
    argv: list<string>,
    /// Starting directory; inherited otherwise.
    cwd: option<string>,
    /// Extra environment, by the rules of `profiles.set-profiles`.
    env: list<key-value>,
    /// Keywords for the palette (tags, groups).
    keywords: string,
    /// A theme name for tabs of this profile.
    theme: option<string>,
    /// The connection, checked as `terminal3.open-ssh` checks it.
    ssh: option<ssh-launch>,
}
```

## Functions

### `set-profiles`

```wit
set-profiles: func(profiles: list<profile2>) -> result<_, error>;
```

Replaces every profile this plugin contributes (at most 1000), as
`profiles.set-profiles` does. Capability: `profiles`, and for each
profile `pane.open:<executable>` for its argv, or `pane.open:ssh`
(and `pane.open:wsl` with a WSL distribution) for its ssh facts.

