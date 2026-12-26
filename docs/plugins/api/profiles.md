# `profiles`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/profiles@1.0.0-draft.1`.

Profiles this plugin contributes (the SSH manager's hosts). They appear in
the new-tab menu and the palette and resolve like user profiles
(daily-driver spec 20, `ProfileProvider`). Names are shown as
`<plugin title>: <name>` and addressed as `<plugin-id>/<name>`.

| SDK | Where |
|---|---|
| Rust | `crabitty_plugin_sdk::profiles` |
| Go | `host/profiles` |

## Types

### `error`

```wit
use types.{error};
```

### `key-value`

```wit
use types.{key-value};
```

### `profile`

```wit
/// One contributed profile.
record profile {
    /// 1 to 64 characters, no `/`, no control characters.
    name: string,
    /// Program and arguments, never run through a shell. The executable's
    /// basename must be on the manifest's `pane.open:<names>` list, and
    /// from a plugin that does not come with the terminal it is a name
    /// without a folder, as for `terminal.open`.
    argv: list<string>,
    /// Starting directory; inherited otherwise.
    cwd: option<string>,
    /// Extra environment (names `[A-Z0-9_]`, at most 32 entries). A
    /// plugin that does not come with the terminal may not set `PATH`,
    /// `PATHEXT` or a name starting with `LD_` or `DYLD_` (`invalid`):
    /// they decide which file the program's name starts.
    env: list<key-value>,
    /// Keywords for the palette (tags, groups).
    keywords: string,
    /// A theme name for tabs of this profile.
    theme: option<string>,
}
```

## Functions

### `set-profiles`

```wit
set-profiles: func(profiles: list<profile>) -> result<_, error>;
```

Replaces every profile this plugin contributes (at most 1000). The host
keeps the last list in the manifest index cache, so the profiles exist
before the plugin activates in a later session.
Capability: `profiles` and `pane.open:<executable>` for each argv.

