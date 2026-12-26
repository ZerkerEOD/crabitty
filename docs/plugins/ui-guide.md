# UI guide

Plugins have no drawing surface. They describe what to show; the terminal draws it with its own
widgets, in plain text (no markup, no HTML), names the plugin on everything, and marks untrusted
plugins with their badge. Control and bidirectional-formatting characters are removed and long
strings are cut ("Shortened by ..." is said where something was cut). Answers come back
asynchronously, as UI events (`on_ui` / `OnUI`).

| Element | Interface function | Capability | Answer |
|---|---|---|---|
| Notification | `ui.notify` | `ui.notify` | none |
| Status item | `ui.set-status` | `ui.status` + a `[[status]]` declaration | a click runs its action |
| Its icon (API 1.7) | `ui2.set-status-icon`, (API 1.8) `ui3.set-status-icon` | the same | none |
| Confirm (yes/no) | `ui.open-prompt(confirm)` | `ui.prompt` | `confirmed(id, yes)` or `cancelled(id)` |
| Text question | `ui.open-prompt(text)` | `ui.prompt` | `text(id, value)` or `cancelled(id)` |
| Pick from a list | `ui.open-prompt(pick)` | `ui.prompt` | `picked(id, item-id)` or `cancelled(id)` |
| Text panel | `ui.show-text-panel` | `ui.panel` + a `[[panels]]` declaration | `button(panel, id)`, `panel-closed(panel)` |
| List panel | `ui.show-list-panel` | same | `row(panel, row, action)`, `button`, `panel-closed` |
| Form panel | `ui.show-form-panel` | same | `submitted(panel, button, values)`, `panel-closed` |
| File dialog | `ui.choose-file` | `ui.file-dialog` | `file-chosen(id, handle)` or `cancelled(id)` |
| View in a tab (API 1.3) | `views.open-view` | `ui.view` + a `[[views]]` declaration | the terminal asks `views-guest.search`, `timeline`, `details`; `on-view-action`, `on-view-closed` |

A view is drawn by the terminal itself, in the window's terminal style: search, then one source's
timeline of commands with their stored output, then one command's details, with Back. Output bytes
a plugin gives are replayed in a terminal with nothing connected, so only their text and colours
show (no title, clipboard, links, bell or answers to queries). The terminal asks; the plugin
answers each call within its call deadline, and is started for it when it is not running. A
plugin that does not export `views-guest` gets a sentence saying so in its view instead of
answers. `views.invalidate` is limited to 4 calls a second per view; more are joined into one, so
the last change always arrives.

A search page selects its first hit, and Enter opens the selected one. From API 1.6 a plugin
that also exports `views2-guest` says which hit a first page selects instead
(`selected-at-first`), so a page can start with a line about the search (what it reads, for
example) and still select its first result; that line stays above it, one Up away. A page whose
results are still to come (they are appended when a source has loaded) may name the place after
its last hit: the first hit is selected until a hit arrives there, and that hit is selected then
unless the person moved the selection meanwhile.

On Linux a view opens as a tab of the window the call names (or the window used last), after the
window's own tabs, marked with a magnifier and titled with the view's `title`. Opening a view that
is already open selects its tab and starts it again where the call says. A window shows at most 8
views; a ninth is refused with a banner and its `on-view-closed` is called. The tab belongs to the
window: it is never saved, restored, moved to another window or shown to a session, and no plugin
can read it or write to it. When the person closes it (or the window), `on-view-closed` is called;
`close-view` closes it without that call. Times are shown in the person's local time. An error you
return is shown under the view as you wrote it, on its own: write one full sentence that says
what failed. On Windows a view is not shown yet: opening one shows a banner saying the view is
not available on this platform yet. In the session daemon the view calls answer `unsupported`.

How your answers look:

- A hit is two rows: its `title` in bold (in the colour of its `tone`) with its badges in
  brackets, then a dim row with the `detail`, the time and the `excerpt`. With an empty query,
  return one hit per source (a pane's history), so the person can pick one.
- A block of a timeline is a header row (the start time, dim; the `command` in bold in the
  colour of its `tone`; then, dim, the exit status when it is not 0, the duration, the badges in
  brackets and the `detail`), then its body: the stored output replayed at its own width, plain
  lines, or the sentence of a missing body, dim. Blocks are given oldest first.
- Details are the `title` in bold, then one "label: value" row a field (times in local time,
  durations, an exit status as its number), then the actions numbered 1 to 8.

## Notifications

Title up to 64 characters, body up to 256. They go through the user's notification settings and a
rate limit; the body names the plugin. Urgency `low`, `normal`, `critical`. Do not notify for things
the user just did; notify for things that happened while they looked elsewhere.

```rust
ui::Notification::new("Build").body("finished: 2 failures").urgency(Urgency::Normal).show()?;
```
```go
ui.Notify("Build", "finished: 2 failures", ui.NormalUrgency)
```

## Status items

A segment in the window's status strip, declared in the manifest and empty until the plugin sets
it. Text up to 48 characters (longer text is cut at the end). The strip shows up to about 180
pixels of it, and less when the strip is short of room: the text is then cut in the middle with
"…", the first word first, so that what follows it stays whole, and the tooltip shows all of it;
only when not even a few characters fit is the item left out. It also has
an optional tooltip (256), an optional action run on click (one of the plugin's own action names,
optionally `name:argument`; the host and the test kit show it as the full id
`<plugin id>.<name>`) and a tone (`normal`, `accent`, `warning`, `error`). A click runs the action
with the window that was clicked and that window's focused pane as its context. Set it for every
window (`window` none) or one window; there is no "focused pane of window W" query, only the one
focused pane of the focused window (`terminal.info`).
Updates are coalesced to 10 per second per item (the latest wins), so updating on every event is
fine. Hide it with no status (Rust `ui::hide_status`, Go `ui.HideStatus`). Segments give way, lowest
priority first, when the strip is full.

```rust
ui::Status::new(format!("{n} failed")).tone(Tone::Warning).action("reset").set("failed")?;
```
```go
ui.SetStatus("failed", nil, ui.Status{Text: fmt.Sprintf("%d failed", n), Tone: ui.Warning, Action: "reset"})
```

The status action runs like any other action of the plugin: `run-action` receives its name and
argument. Declare `argument = "optional"` or `"required"` on an action you run with an argument.

### Icons (API 1.7)

The terminal shows each status item as a pill in the tab strip. By default a pill shows an icon
and a short text in place of its words; the person can bring the words back (the setting "Icons
and words"). A plugin names the icon of its item with `ui2.set-status-icon(item, window, icon,
short)`:

- `icon` is one of the list below; `none` takes the icon away again, and the pill shows its words.
- `short` is what stands beside the icon: a count or a word or two, at most 12 characters. The
  host makes it one line, removes control and bidirectional-formatting characters, and cuts a
  longer text to 12 characters with "…". An empty text is no text: the icon stands alone.
- The choice is kept per item and window beside the status value and independently of it. Call
  the two in either order. A choice for one window applies to the value set for that window; a
  choice for every window applies to each value of the item without a choice of its own. The pill
  shows only while the item has a status value: hiding it keeps the icon for the next value. The
  choice is forgotten when the plugin stops.
- The same rules as `ui.set-status`: an undeclared item is refused with `invalid`, and the two
  calls together count against the item's 10 updates a second (the newest of each is shown).
- Keep the full words in the status `text`. They are shown where the person chose words, in the
  terminal client that draws inside another terminal, and as the tooltip when you set none. Put
  what the short text leaves out (how many of how many, why) into the tooltip.

| Icon | Meant for |
|---|---|
| `check` | something finished, or all is well |
| `cross` | something failed or is switched off |
| `robot` | agents or automatic helpers |
| `shield` | protection, or a record kept safe |
| `record` | something records right now |
| `plug` | a connection, or a link to another program |
| `people` | sharing, or others who take part |
| `lock` | something locked or private |
| `alert` | something needs the person |
| `bell` | notifications waiting |
| `search` | a search, or a watch on something |
| `branch` | the branch of a repository (API 1.8, only through `ui3.set-status-icon`) |

`ui3.set-status-icon` (API 1.8) is the same call with a longer list: the icons above and `branch`.
The two calls make the same choice, and the newest counts. A value or an icon set for one window is
forgotten when that window closes.

Show an icon when all is well, with a count where there is one; add the short words when the state
needs the person ("not signed"). The tone of the status value still colours the pill. The robot
in a warning or error pill also carries a small dot in the error colour on its corner: set the
warning tone while a helper waits for the person.

```rust
ui::Status::new(format!("{n} failed")).tone(Tone::Warning).action("reset").set("failed")?;
ui::set_status_icon("failed", Some(ui::StatusIcon::Alert), Some(&n.to_string()))?;
```
```go
// A service plugin (the Go component SDK has no icons yet).
icon, short := service.IconAlert, strconv.Itoa(n)
_ = conn.SetStatusIcon("failed", nil, &icon, &short)
```

A component that calls `ui2` loads only on a terminal that serves API 1.7, and one that calls `ui3`
only on one that serves API 1.8. A service plugin on an
older terminal gets the answer "unknown function" (Rust `plugin_rpc::status::is_unknown_function`,
Go `*service.CallFailed`): ignore it and go on with the words.

#### Why no picture of your own

A plugin cannot send an icon of its own, only name one from the list. The terminal draws every icon
itself as a shape, sharp at the 12 to 14 pixels of the strip and tinted by the person's theme, so
every pill matches the others and stays readable in every theme, light or dark. A picture sent by a
plugin would be blurry at that size, keep its own colours whatever the theme, and could imitate the
terminal's own marks or another plugin's. If none of the icons fits, leave the icon out: the pill
then shows your words.

## Prompts

At most one prompt per plugin per window; opening another cancels the first. `open-prompt` returns a
prompt id at once; the answer arrives later as a UI event with that id. A prompt can be closed
unanswered with `close-prompt` (the plugin then receives `cancelled`).

- **Confirm**: a native dialog. Title, detail, the accept button's label, `destructive` styling.
  Cancel is the default button; a label reading "Cancel", "No" or "Deny" for accept becomes "OK".
- **Text**: the palette's prompt line with a label and initial text; `secret` hides the input
  (never logged, delivered only to this plugin). Keys are ignored for the first 400 ms, so a prompt
  that opens while the user types does not steal their keystrokes.
- **Pick**: the palette shows up to 10 000 items, fuzzy-filtered by title and keywords; the answer
  is the chosen item's `id`.

```rust
let id = ui::Pick::new()
    .item(ui::PickItem::new("web1", "web1").detail("10.0.0.1"))
    .item(ui::PickItem::new("db1", "db1").keywords("postgres"))
    .open()?;
// later, in on_ui: UiEvent::Picked((id, item)) => ...
```
```go
id, err := ui.Pick{Items: []ui.PickItem{{ID: "web1", Title: "web1", Detail: "10.0.0.1"}}}.Open()
// later, in OnUI: case ui.Picked: e.Prompt == id, e.Item == "web1"
```

Keep the prompt id if you need to match the answer; the host never reuses one in a session.

## Panels

A panel is a separate window, built from a description: **text** (terminal font, up to 1 MiB,
20 000 lines), **list** (up to 10 000 rows, filterable, grouped, with row actions and badges) or
**form** (up to 64 fields: text, secret, multi-line, toggle, integer in a range, choice). Every panel
has up to 8 buttons under it. Panels must be declared (`[[panels]]`); showing a panel that is open
replaces its content (whole content, no diffs). Closing it with `close-panel` sends nothing; the
user closing it sends `panel-closed`; `close-panel` on a panel that is not open returns `gone`.

List rows: an `id` (unique, returned in events), a title (128), detail (256), a group heading
(rows of a group shown together, in first-appearance order), up to 4 badges (16 characters), a
tone. Row actions (up to 8) are offered on every row; activation by Enter or double-click sends
`row(panel, row, "")`.

Form fields: an `id` (key in the submitted values), label, help, the widget, the current value as
text (`"true"`/`"false"` for toggles, digits for integers, the value of a choice) and an optional
validation message shown under the field. Every button submits the form with all values; validate,
and show the form again with `error` set on the bad fields.

```rust
ui::FormPanel::new("add", "Add host")
    .field(ui::Field::text("name", "Name", "").help("An alias, like web1"))
    .field(ui::Field::integer("port", "Port", 22, 1, 65535))
    .field(ui::Field::choice("env", "Environment", "prod", [("prod", "Production"), ("lab", "Lab")]))
    .button(ui::Button::new("save", "Save").tone(Tone::Accent))
    .show()?;
// on_ui: UiEvent::Submitted(f) => f.value("name"), f.value("port"), ...
```
```go
ui.FormPanel{ID: "add", Title: "Add host", Fields: []ui.Field{
	{ID: "name", Label: "Name", Help: "An alias, like web1"},
	{ID: "port", Label: "Port", Kind: ui.IntegerKind(1, 65535), Value: "22"},
	{ID: "env", Label: "Environment", Kind: ui.ChoiceKind(ui.Choice{Value: "prod", Label: "Production"}, ui.Choice{Value: "lab", Label: "Lab"}), Value: "prod"},
}, Buttons: []ui.Button{{ID: "save", Label: "Save", Tone: ui.Accent}}}.Show()
// OnUI: case ui.FormSubmitted: v, _ := e.Value("name")
```

## The file dialog

`choose-file(mode, title, suggested-name)` opens the platform's open or save dialog. The answer
`file-chosen(id, handle)` gives access to that one file through `files.read` and `files.write`
(whole-file, at most 64 MiB, atomic replace), for this session only. There is no other way for a
component to reach the user's files.

## Palette entries and profiles

`palette.set-entries` replaces the plugin's dynamic palette entries (up to 1000), each running one of
its actions with an argument (titles up to 128 characters). `profiles.set-profiles` replaces its
profiles in the new-tab menu. Both are remembered across sessions, so they are there before the
plugin activates next time.

## Rules of thumb

- Everything a pane reports (titles, directories, command lines, output) is written by programs and
  may be hostile. Show it as text; never build commands from it without validation.
- Never block waiting for an answer: return from the call, and continue in `on_ui`.
- Calls are rate-limited (UI and log calls 200 per second; notifications by the user's policy).
  `limited` means "later", not "never".
