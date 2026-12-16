# `ui2`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/ui2@1.0.0-draft.1`.

Icons for status items (API 1.7). The terminal shows a plugin's status
item as a pill in the tab strip; where the person chose icons (the
default), a pill shows an icon and a short text beside it in place of
the item's words. A plugin names its icon from a fixed list: the
terminal draws every icon itself, sharp at any size and tinted by the
theme, so a plugin never supplies a picture. The status value of
`ui.set-status` keeps its full words: they are shown where the person
chose words, in the terminal client that draws in another terminal's
cells, and as the pill's tooltip when the plugin set none. A plugin
that never calls this keeps a pill of words.

| SDK | Where |
|---|---|
| Rust | `crabitty_plugin_sdk::ui::set_status_icon`, `ui::StatusIcon` |
| Go | service plugins: `service` package `Conn.SetStatusIcon` (components: not yet) |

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
/// The icons a plugin may name. Each is meant for one kind of state;
/// pick the one that matches what the item tells.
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
}
```

## Functions

### `set-status-icon`

```wit
set-status-icon: func(item: string, window: option<window-id>, icon: option<status-icon>, short: option<string>) -> result<_, error>;
```

Sets the icon (and the short text beside it) of the status item
`item` the manifest declares, for one window or (`window` = `none`)
every window. `short` is a count or a word or two: one line, at
most 12 characters, cut there by the host; control and
bidirectional-formatting characters are removed, and an empty text
is no text. `icon` = `none` takes the icon away again (`short` is
then ignored) and the pill shows its words.

The choice is kept per item and window beside the status value and
independently of it: the order of this call and `ui.set-status`
does not matter. A choice for one window applies to the status
value set for that window; a choice for every window applies to
each status value of the item that has no choice of its own. The
pill is shown only while the item has a status value;
`ui.set-status` with `none` hides it and keeps the choice for the
next value. The choice is forgotten when the plugin stops.

The same rules as `ui.set-status`: an item the manifest does not
declare is refused with `invalid`, and this call and `ui.set-status`
share the limit of 10 updates per second per item (extra updates
are coalesced: the newest of each is shown). A host older than API
1.7 does not have this function: a component that calls it does not
load there, and a service gets an unknown-function answer (status
1, `failed`) and should go on with its words alone.
Capability: `ui.status` (granted with the manifest declaration).

