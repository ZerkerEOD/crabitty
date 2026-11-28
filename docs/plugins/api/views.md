# `views`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/views@1.0.0-draft.1`.

Views of API 1.3: a tab of a terminal window that the host draws with
its terminal renderer from what the plugin answers (search, one source's
timeline of commands, one command's details). The host asks; the plugin
answers each call within the call deadline. Bytes a plugin gives are
replayed in a terminal with nothing connected and only their text and
colours are shown. A view is declared in the manifest (`[[views]]`);
only declared views can be opened. In the session daemon every function
answers `unsupported`.

| SDK | Where |
|---|---|
| Rust | - |
| Go | - |

## Types

### `error`

```wit
use types.{error};
```

### `window-id`

```wit
use types.{window-id};
```

### `view-start`

```wit
/// Where a view starts.
variant view-start {
    /// Start in search with this query (may be empty).
    search(string),
    /// Start in a source's timeline, at a block when given.
    timeline(tuple<string, option<string>>),
}
```

## Functions

### `open-view`

```wit
open-view: func(view: string, window: option<window-id>, start: view-start) -> result<_, error>;
```

Opens the declared view as a tab (of the focused window when
`window` is `none`), or brings its tab to the front.
Capability: `ui.view`.

### `close-view`

```wit
close-view: func(view: string) -> result<_, error>;
```

Closes the view's tabs. Capability: `ui.view`.

### `invalidate`

```wit
invalidate: func(view: string, source: option<string>) -> result<_, error>;
```

What the view shows changed: its open tabs ask again (`source`
`none`: everything, otherwise only that source). At most 4 calls
per second per view; extra calls are joined into one.
Capability: `ui.view`.

