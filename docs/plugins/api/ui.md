# `ui`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/ui@1.0.0-draft.1`.

What a plugin can show without native UI code (spec 6.6): notifications,
status items, prompts, panels (text, list, form) and file dialogs. The host
draws all of it; a plugin sends plain text only (never markup). Every
string is cut to the limit given, control and bidirectional-formatting
characters are removed, and everything a plugin shows carries its name.

| SDK | Where |
|---|---|
| Rust | `crabitty_plugin_sdk::ui` |
| Go | `host/ui` |

## Types

### `error`

```wit
use types.{error};
```

### `window-id`

```wit
use types.{window-id};
```

### `tone`

```wit
/// Visual weight.
enum tone {
    normal,
    accent,
    warning,
    error,
}
```

### `urgency`

```wit
/// Desktop notification urgency.
enum urgency {
    low,
    normal,
    critical,
}
```

### `status`

```wit
/// A status-bar segment's content.
record status {
    /// At most 48 characters.
    text: string,
    /// At most 256 characters.
    tooltip: option<string>,
    /// An action reference run on click: one of this plugin's actions, with
    /// an optional `:argument`.
    action: option<string>,
    tone: tone,
}
```

### `prompt-id`

```wit
/// Identifies an open prompt.
type prompt-id = u64;
```

### `pick-item`

```wit
/// One choice of a pick prompt.
record pick-item {
    /// Returned in `ui-event::picked`; at most 256 bytes.
    id: string,
    /// At most 128 characters.
    title: string,
    /// Shown dimmed; at most 128 characters.
    detail: option<string>,
    /// Matched by the filter but not shown.
    keywords: string,
}
```

### `confirm-prompt`

```wit
/// A yes/no question.
record confirm-prompt {
    title: string,
    detail: string,
    accept-label: string,
    destructive: bool,
}
```

### `text-prompt`

```wit
/// A one-line text question.
record text-prompt {
    label: string,
    initial: string,
    /// The text is not echoed and never logged (the result is still
    /// delivered to this plugin only).
    secret: bool,
}
```

### `prompt`

```wit
/// A question for the user. Answers arrive as `guest.on-ui`.
variant prompt {
    /// Yes or no (a native dialog). Answer: `ui-event::confirmed`.
    confirm(confirm-prompt),
    /// One line of text (the palette's prompt line). Answer: `ui-event::text`.
    text(text-prompt),
    /// Choose one of at most 10000 items (the palette, fuzzy-filtered).
    /// Answer: `ui-event::picked`.
    pick(list<pick-item>),
}
```

### `button`

```wit
/// A button under a panel.
record button {
    /// Returned in `ui-event::button`; at most 64 bytes.
    id: string,
    /// At most 32 characters.
    label: string,
    tone: tone,
}
```

### `list-row`

```wit
/// A row of a list panel.
record list-row {
    /// Returned in events; at most 256 bytes; unique in the list.
    id: string,
    title: string,
    detail: option<string>,
    /// A group heading; rows of a group are shown together in list order.
    group: option<string>,
    /// Short tags shown as badges (at most 4, 16 characters each).
    badges: list<string>,
    tone: tone,
}
```

### `field-kind`

```wit
/// One field of a form panel. The kinds mirror the settings screen's
/// widgets, so the shells reuse them.
variant field-kind {
    /// One line of text; `secret` hides it.
    text(bool),
    /// Several lines of text.
    multiline,
    /// On/off.
    toggle,
    /// A whole number in `min..=max`.
    integer(tuple<s64, s64>),
    /// One of these values (value, label).
    choice(list<tuple<string, string>>),
}
```

### `field`

```wit
/// A form field.
record field {
    /// Key in `ui-event::submitted`; at most 64 bytes.
    id: string,
    label: string,
    help: option<string>,
    kind: field-kind,
    /// Current value as text (`true`/`false` for toggles).
    value: string,
    /// A validation message shown under the field.
    error: option<string>,
}
```

### `file-dialog-mode`

```wit
/// What a file dialog is for.
enum file-dialog-mode {
    open,
    save,
}
```

### `row-event`

```wit
/// A list row was activated.
record row-event {
    panel: string,
    row: string,
    action: string,
}
```

### `form-event`

```wit
/// A form was submitted.
record form-event {
    panel: string,
    button: string,
    values: list<tuple<string, string>>,
}
```

### `ui-event`

```wit
/// Something the user did in this plugin's UI (delivered through
/// `guest.on-ui`).
variant ui-event {
    confirmed(tuple<prompt-id, bool>),
    text(tuple<prompt-id, string>),
    picked(tuple<prompt-id, string>),
    /// A prompt or file dialog was dismissed without an answer.
    cancelled(prompt-id),
    /// (panel, button id).
    button(tuple<string, string>),
    /// (panel, row id, row-action id; empty for activation by Enter or
    /// double-click).
    row(row-event),
    /// (panel, button id, field values).
    submitted(form-event),
    /// The user closed a panel.
    panel-closed(string),
    /// A file dialog answered; the handle names the file in `files`.
    file-chosen(tuple<prompt-id, u64>),
}
```

## Functions

### `notify`

```wit
notify: func(title: string, body: string, urgency: urgency) -> result<_, error>;
```

Shows a desktop notification through the core's notification policy and
rate limits. Title at most 64 characters, body 256.
Capability: `ui.notify`.

### `set-status`

```wit
set-status: func(item: string, window: option<window-id>, status: option<status>) -> result<_, error>;
```

Sets (or with `none` hides) a status item the manifest declares, for one
window or (`window` = `none`) every window. At most 10 updates per
second per item; extra updates are coalesced.
Capability: `ui.status` (granted with the manifest declaration).

### `open-prompt`

```wit
open-prompt: func(window: option<window-id>, prompt: prompt) -> result<prompt-id, error>;
```

Opens a prompt in a window (the focused one by default). At most one open
prompt per plugin per window; opening another cancels the first.
Capability: `ui.prompt`.

### `close-prompt`

```wit
close-prompt: func(id: prompt-id) -> result<_, error>;
```

Closes a prompt that has not been answered (delivers `cancelled`).
Capability: `ui.prompt`.

### `show-text-panel`

```wit
show-text-panel: func(panel: string, window: option<window-id>, title: string, text: string, buttons: list<button>) -> result<_, error>;
```

Opens or replaces a panel the manifest declares (a separate native
window per platform, built from one model; spec 6.6) with plain text,
shown in the terminal font (up to 1 MiB; a diff, a log, a report).
Capability: `ui.panel` (granted with the manifest declaration).

### `show-list-panel`

```wit
show-list-panel: func(panel: string, window: option<window-id>, title: string, rows: list<list-row>, row-actions: list<button>, buttons: list<button>) -> result<_, error>;
```

Opens or replaces a list panel (at most 10000 rows; filterable, with
row actions sent as `ui-event::row`). Capability: `ui.panel`.

### `show-form-panel`

```wit
show-form-panel: func(panel: string, window: option<window-id>, title: string, fields: list<field>, buttons: list<button>) -> result<_, error>;
```

Opens or replaces a form panel (at most 64 fields). Submitting sends
`ui-event::submitted` with every field's value. Capability: `ui.panel`.

### `close-panel`

```wit
close-panel: func(panel: string) -> result<_, error>;
```

Closes a panel. Capability: `ui.panel`.

### `choose-file`

```wit
choose-file: func(mode: file-dialog-mode, title: string, suggested-name: option<string>) -> result<prompt-id, error>;
```

Asks the user for a file with the platform's file dialog. The answer
(`ui-event::file-chosen`) grants this plugin access to that one file
through `files`, for this session only. `suggested-name` is a file name
without directories. Capability: `ui.file-dialog`.

