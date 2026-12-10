# `terminal3-guest`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/terminal3-guest@1.0.0-draft.1`.

Delivery of what happens to the ssh panes this plugin opened
(API 1.6). Optional: the SDKs provide an empty default. Its types are
those of `types` only, so a component exporting it links on hosts
without `terminal3`.

| SDK | Where |
|---|---|
| Rust | - |
| Go | - |

## Types

### `pane-id`

```wit
use types.{pane-id};
```

## Functions

### `on-ssh-marks-failed`

```wit
on-ssh-marks-failed: func(pane: pane-id, alias: string);
```

A pane this plugin opened with `terminal3.open-ssh` and marks (or
one opened from a profile it contributed with them, `profiles2`)
ended within seconds with an error and without a single command
mark: the host most likely could not take them. Offer to connect
again without marks. The alias is the one the plugin gave.

