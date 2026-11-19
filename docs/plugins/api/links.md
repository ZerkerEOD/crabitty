# `links`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/links@1.0.0-draft.1`.

Links with a scheme the plugin registered. Optional: a plugin exports it
only when its manifest has `onUri:<scheme>` activation events, and the host
works with components and services that do not (added in 1.0.0-draft.1
after the first skeleton, additively).

| SDK | Where |
|---|---|
| Rust | - |
| Go | - |

## Functions

### `on-uri`

```wit
on-uri: func(uri: string) -> result<_, string>;
```

A link the user opened (an OSC 8 hyperlink or a detected URL in a
pane) whose scheme is one of the plugin's `onUri:<scheme>` events,
after the core's link confirmation. The text came from a program's
output: it is untrusted, at most 2048 bytes, without control
characters. The scheme is lowercase ASCII. An error is shown to the
user as a banner naming the plugin. Capability: none.

