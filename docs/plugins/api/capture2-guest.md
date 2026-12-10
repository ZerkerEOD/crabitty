# `capture2-guest`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/capture2-guest@1.0.0-draft.1`.

What the terminal knows about the connection of a pane (API 1.6), for
plugins that capture command output. Optional export: the SDKs provide
an empty default. Its types are its own (or those of `types`), so a
component exporting it links on hosts without it.

Delivered for every pane opened with `terminal3.open-ssh` (or from a
profile with ssh facts, `profiles2`) when it opens, for every such pane
that exists when the plugin calls `capture.set-capture` (on or off), and
again when its `marks` change.
Everything here is known to the terminal itself (it started the ssh),
not told by the host.

| SDK | Where |
|---|---|
| Rust | - |
| Go | - |

## Types

### `pane-id`

```wit
use types.{pane-id};
```

### `pane-via`

```wit
/// One pane's connection.
record pane-via {
    /// The run (`capture.run-details.run`).
    run: string,
    pane: pane-id,
    /// The ssh alias the pane connected to.
    alias: string,
    /// `wsl:<distribution>` when it connected from inside WSL.
    env: option<string>,
    /// `user@hostname:port`, at most 300 bytes.
    target: option<string>,
    /// The jump hosts, at most 300 bytes.
    jump: option<string>,
    /// The group, at most 64 bytes.
    group: option<string>,
    /// `injected` (command marks were sent), `plain` (none were sent)
    /// or `fallback-enter` (the marks did not work; entries are cut at
    /// each Enter).
    marks: string,
    /// The id of the plugin that opened the pane.
    source: string,
}
```

## Functions

### `on-pane-via`

```wit
on-pane-via: func(vias: list<pane-via>);
```

At most 256 at once. Capability: `terminal.capture` (a plugin
without it is never called).

