# `views-guest`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/views-guest@1.0.0-draft.1`.

The plugin's answers for its views. Optional export: the SDKs provide
defaults (no hits, an empty page). Its types are its own, so a component
exporting it links on hosts without `views`.

Limits: what is over a limit is cut by the host. Byte limits count
UTF-8 bytes; character limits count characters. Everything here is
shown as plain text without control or bidirectional-formatting
characters.

| SDK | Where |
|---|---|
| Rust | - |
| Go | - |

## Types

### `timestamp-ms`

```wit
use types.{timestamp-ms};
```

### `tone`

```wit
/// How a hit or a block is marked.
enum tone {
    normal,
    accent,
    warning,
    error,
}
```

### `hit`

```wit
/// One search hit, or one source when the query is empty.
record hit {
    /// Opaque, 1 to 256 bytes: one pane's history.
    source: string,
    /// 1 to 256 bytes, when the hit is one block of the source.
    block: option<string>,
    /// At most 256 characters: the command line or the source's name.
    title: string,
    /// At most 256 characters: where (session, window, pane, host).
    detail: option<string>,
    /// At most 512 characters: the matching output line.
    excerpt: option<string>,
    /// At most 4, each at most 16 characters.
    badges: list<string>,
    tone: tone,
    at: option<timestamp-ms>,
}
```

### `hits`

```wit
/// One page of hits.
record hits {
    /// At most 500.
    hits: list<hit>,
    /// At most 1024 bytes, given back as `next` for the following
    /// page; `none`: there are no more.
    next: option<string>,
    /// At most 256 characters, shown under the list.
    note: option<string>,
    /// More will come: the plugin calls `views.invalidate`.
    pending: bool,
}
```

### `output-tail`

```wit
/// The part of a cut output kept after the cut.
record output-tail {
    /// Bytes not kept between the head and this tail.
    skipped: u64,
    /// The tail, with the colour state at the cut already in front.
    bytes: list<u8>,
}
```

### `output`

```wit
/// Stored output of one command.
record output {
    /// As the program wrote it (the head when `tail` is given).
    bytes: list<u8>,
    /// The pane's width then (the host clamps it to 20..500).
    cols: u16,
    /// Bytes not kept before these.
    cut-before: u64,
    /// The rest after a cut in the middle. The host shows `bytes`,
    /// then a line saying how many bytes were not stored, then the
    /// tail. `bytes` and the tail together are at most 1 MiB.
    tail: option<output-tail>,
}
```

### `body`

```wit
/// What a block shows under its command.
variant body {
    /// Stored output, replayed at its width.
    output(output),
    /// Plain lines: at most 20 000, each at most 2 000 characters.
    lines(list<string>),
    /// Why there is no output (at most 256 characters).
    missing(string),
}
```

### `block`

```wit
/// One command of a timeline.
record block {
    /// 1 to 256 bytes, unique in its source.
    id: string,
    /// At most 4 096 characters.
    command: string,
    /// At most 256 characters: folder, host.
    detail: option<string>,
    /// At most 4, each at most 16 characters.
    badges: list<string>,
    tone: tone,
    started: option<timestamp-ms>,
    ended: option<timestamp-ms>,
    exit: option<s32>,
    body: body,
}
```

### `direction`

```wit
/// Which blocks a timeline page holds, from the anchor.
enum direction {
    older,
    newer,
    around,
}
```

### `page`

```wit
/// One page of a timeline.
record page {
    /// At most 128 characters: the source as people name it.
    title: string,
    /// At most 200 blocks, at most 4 MiB of bodies together.
    blocks: list<block>,
    /// There are older blocks.
    older: bool,
    /// There are newer blocks.
    newer: bool,
    /// At most 256 characters, shown under the page.
    note: option<string>,
    /// More will come: the plugin calls `views.invalidate`.
    pending: bool,
}
```

### `field-value`

```wit
/// The value of one details field.
variant field-value {
    /// At most 1 024 characters.
    text(string),
    /// Shown in local time by the host.
    time(timestamp-ms),
    /// A duration.
    duration-ms(u64),
    /// An exit status.
    exit(s32),
}
```

### `block-details`

```wit
/// The details of one block.
record block-details {
    /// At most 128 characters.
    title: string,
    /// At most 32 fields; labels at most 64 characters.
    fields: list<tuple<string, field-value>>,
    /// At most 8 actions: an id of at most 64 bytes and a label of at
    /// most 32 characters.
    actions: list<tuple<string, string>>,
}
```

## Functions

### `search`

```wit
search: func(view: string, query: string, next: option<string>, max: u32) -> result<hits, string>;
```

Search. An empty query asks for the sources, newest first. `next`
is the `next` of the previous page; `max` is the most hits wanted.

### `timeline`

```wit
timeline: func(view: string, source: string, anchor: option<string>, direction: direction, max: u32) -> result<page, string>;
```

A page of `source`'s timeline. `anchor` `none`: the newest blocks.
`around`: blocks on both sides of the anchor, the anchor included.
A page's blocks are oldest first, whatever direction was asked.

### `details`

```wit
details: func(view: string, source: string, block: string) -> result<block-details, string>;
```

The details of one block.

### `on-view-action`

```wit
on-view-action: func(view: string, source: string, block: string, action: string) -> result<_, string>;
```

A details action was chosen. What it does is shown through the
plugin's other user interface.

### `on-view-closed`

```wit
on-view-closed: func(view: string);
```

The view's last tab closed.

