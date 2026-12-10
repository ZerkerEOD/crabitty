# `shares`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/shares@1.0.0-draft.1`.

Files one plugin publishes for another (API 1.6). A plugin that comes
with the terminal writes a file into `shared/<name>` of its own data
folder and declares `[[share]] name = "<name>"`; another plugin that
comes with the terminal declares `[[share]] plugin = "<publisher>",
name = "<name>"` and reads it here. The host reads the file; the reader
never sees the publisher's folder. Plugins that do not come with the
terminal can neither publish nor read a share.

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

### `read`

```wit
read: func(plugin: string, name: string) -> result<list<u8>, error>;
```

The file `shared/<name>` of plugin `plugin`'s data folder, as it is
(at most 256 KiB). What it holds was written by another plugin and
is untrusted: parse it as hostile input. Refusals:
`denied` when this plugin does not come with the terminal, when
its manifest has no `[[share]]` with this `plugin` and `name`, or
when the publisher does not come with the terminal or declares no
`[[share]]` with this `name`; `unsupported("unavailable")` when the
publisher is not installed or is switched off; `gone` when the file
does not exist (yet); `invalid` when the name is not one (`[a-z0-9-]`,
1 to 32 bytes), or when the file is a link, a folder or larger than
256 KiB; `other` when it could not be read. Capability: the
`[[share]]` declarations of both plugins.

