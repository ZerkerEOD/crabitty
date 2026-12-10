# `views2-guest`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/views2-guest@1.0.0-draft.1`.

Where the selection of a view's search page starts (API 1.6). Optional:
without it the host selects a page's first hit, as in API 1.3. It has
no types, so a component exporting it links on hosts without it.

| SDK | Where |
|---|---|
| Rust | - |
| Go | - |

## Functions

### `selected-at-first`

```wit
selected-at-first: func(view: string, query: string) -> option<u32>;
```

The hit to select when the first page that `views-guest.search`
answered for `view` and `query` is shown: an index into that page's
hits. The host asks right after that answer, before it asks the
plugin anything else, and only for a first page (`next` was
`none`). `none`, or an index past the page: the first hit. The hits
above it stay on the page and are reached with Up, so a page can
start with a line about the search and still select its first
result.

