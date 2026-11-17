# `events2`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `hermitty:plugin/events2@1.0.0-draft.1`.

The event bus of the session daemon and the GUI (remote-sessions spec 12
and 16.2): the same events that notification rules see, as the stable
JSON envelope of spec 12.1. A plugin subscribes with type patterns and
may raise events of its own namespace. Batches arrive through
`events2-guest.on-bus-events`.

Patterns: an event type (`command.finished`, `plugin:dev.example.x/done`)
or a prefix ending in `*` (`command.*`, `plugin:dev.example.x/*`, `*`);
1 to 128 bytes of `a-z`, `0-9`, `.`, `-`, `_`, `:`, `/`, with `*` only
as the last character.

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

### `subscribe`

```wit
subscribe: func(patterns: list<string>) -> result<_, error>;
```

Replaces this plugin's subscription (at most 32 patterns; an empty
list stops it). Every pattern must be covered by a granted
`events.read:<pattern>`: equal to it, or within a granted prefix
(`events.read:command.*` covers `command.finished`). Otherwise the
whole call fails with `denied`.
Capability: `events.read:<pattern>` (high risk when it covers
`command.*` or `output.*`: command lines and output excerpts).

### `emit`

```wit
emit: func(name: string, data-json: string) -> result<string, error>;
```

Raises the event `plugin:<this plugin's id>/<name>`. `name`: 1 to 64
bytes of `a-z`, `0-9`, `-`, `_`, `.`. `data-json`: a JSON object of
at most 4 KiB, carried as the event's `data` (every field of it is
marked untrusted). At most 10 events per second. Returns the event's
id (26-character ULID). Capability: `events.emit`.

