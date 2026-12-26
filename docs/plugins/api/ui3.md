# `ui3`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/ui3@1.0.0-draft.1`.

Icons for status items, with `branch` (API 1.8). The same call as in
`ui2` with one icon more: the list of `ui2` never changes, so a longer
one is a list of its own. A choice made here and one made through `ui2`
are the same choice; the newest counts. Use `ui2` when its icons are
enough: it is served by older terminals too.

| SDK | Where |
|---|---|
| Rust | `crabitty_plugin_sdk::ui::set_status_icon3`, `ui::StatusIcon3` |
| Go | service plugins: `service` package `Conn.SetStatusIcon3` (components: not yet) |

## Types

### `error`

```wit
use types.{error};
```

### `window-id`

```wit
use types.{window-id};
```

### `status-icon`

```wit
/// The icons a plugin may name: those of `ui2` in the same order, then
/// `branch`. Each is meant for one kind of state; pick the one that
/// matches what the item tells.
enum status-icon {
    /// A check mark: something finished, or all is well.
    check,
    /// A cross: something failed or is switched off.
    cross,
    /// A robot's head: agents or automatic helpers.
    robot,
    /// A shield: protection or a record kept safe.
    shield,
    /// A recording dot: something records right now.
    record,
    /// A plug: a connection or a link to another program.
    plug,
    /// Two people: sharing, or others who take part.
    people,
    /// A padlock: something locked or private.
    lock,
    /// An attention triangle: something needs the person.
    alert,
    /// A bell: notifications waiting.
    bell,
    /// A magnifier: a search or a watch on something.
    search,
    /// A line with a fork: the branch of a repository.
    branch,
}
```

## Functions

### `set-status-icon`

```wit
set-status-icon: func(item: string, window: option<window-id>, icon: option<status-icon>, short: option<string>) -> result<_, error>;
```

Sets the icon (and the short text beside it) of the status item
`item` the manifest declares, for one window or (`window` = `none`)
every window, by the rules of `ui2.set-status-icon`: `short` is one
line of at most 12 characters, cut there by the host; `icon` =
`none` takes the icon away again; the choice is kept per item and
window beside the status value; an item the manifest does not
declare is refused with `invalid`; the call shares the limit of 10
updates per second per item with `ui.set-status` and
`ui2.set-status-icon`. A choice for one window is forgotten when
the window closes. A host older than API 1.8 does not have this
function: a component that calls it does not load there, and a
service gets an unknown-function answer (status 1, `failed`) and
may name an icon of `ui2` instead.
Capability: `ui.status` (granted with the manifest declaration).

