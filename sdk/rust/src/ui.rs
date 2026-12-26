//! Notifications, status items, prompts, panels and the file dialog (WIT
//! interface `ui`, spec 6.6), as builders.
//!
//! The host draws everything; plugins send plain text only. Strings over
//! their limits are cut, control and bidirectional-formatting characters
//! are removed, and everything carries the plugin's name. Answers arrive
//! as [`UiEvent`] through [`crate::Plugin::on_ui`].
//!
//! ```ignore
//! use crabitty_plugin_sdk::ui::{self, Button, ListPanel, Row, Tone};
//! ui::Status::new("3 failed").tone(Tone::Warning).action("reset").set("failed")?;
//! ui::set_status_icon("failed", Some(ui::StatusIcon::Alert), Some("3"))?;
//! ListPanel::new("hosts", "Hosts")
//!     .row(Row::new("web1", "web1").detail("10.0.0.1").group("prod"))
//!     .row_action(Button::new("connect", "Connect"))
//!     .show()?;
//! ```

use crate::error::{Result, r};
use crate::generated::crabitty::plugin::ui as wit;
use crate::types::WindowId;

pub use wit::{FileDialogMode, FormEvent, PromptId, RowEvent, Tone, UiEvent, Urgency};

/// Shows a desktop notification with normal urgency (title at most 64
/// characters, body 256), through the core's policy and rate limits.
/// Capability: `ui.notify`.
pub fn notify(title: &str, body: &str) -> Result<()> {
    Notification::new(title).body(body).show()
}

/// A desktop notification.
#[derive(Clone, Debug)]
#[must_use = "call .show()"]
pub struct Notification {
    title: String,
    body: String,
    urgency: Urgency,
}

impl Notification {
    /// A notification with a title.
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            body: String::new(),
            urgency: Urgency::Normal,
        }
    }
    /// The body text.
    pub fn body(mut self, body: impl Into<String>) -> Self {
        self.body = body.into();
        self
    }
    /// The urgency (default normal).
    pub fn urgency(mut self, urgency: Urgency) -> Self {
        self.urgency = urgency;
        self
    }
    /// Shows it. Capability: `ui.notify`.
    pub fn show(&self) -> Result<()> {
        r(wit::notify(&self.title, &self.body, self.urgency))
    }
}

/// A status-bar segment's content.
#[derive(Clone, Debug)]
#[must_use = "call .set(item)"]
pub struct Status(wit::Status);

impl Status {
    /// A segment showing `text` (at most 48 characters).
    pub fn new(text: impl Into<String>) -> Self {
        Self(wit::Status {
            text: text.into(),
            tooltip: None,
            action: None,
            tone: Tone::Normal,
        })
    }
    /// A tooltip (at most 256 characters).
    pub fn tooltip(mut self, t: impl Into<String>) -> Self {
        self.0.tooltip = Some(t.into());
        self
    }
    /// One of this plugin's actions (its name, optionally `name:argument`)
    /// to run on click.
    pub fn action(mut self, a: impl Into<String>) -> Self {
        self.0.action = Some(a.into());
        self
    }
    /// The visual weight.
    pub fn tone(mut self, t: Tone) -> Self {
        self.0.tone = t;
        self
    }
    /// Sets the manifest-declared item `item` in every window. At most 10
    /// updates per second per item; more are coalesced.
    /// Capability: `ui.status`.
    pub fn set(&self, item: &str) -> Result<()> {
        r(wit::set_status(item, None, Some(&self.0)))
    }
    /// Sets the item in one window. Capability: `ui.status`.
    pub fn set_in(&self, item: &str, window: WindowId) -> Result<()> {
        r(wit::set_status(item, Some(window), Some(&self.0)))
    }
}

/// Hides a status item in every window. Capability: `ui.status`.
pub fn hide_status(item: &str) -> Result<()> {
    r(wit::set_status(item, None, None))
}

/// Hides a status item in one window. Capability: `ui.status`.
pub fn hide_status_in(item: &str, window: WindowId) -> Result<()> {
    r(wit::set_status(item, Some(window), None))
}

/// The icons a status item may show (API 1.7, WIT interface `ui2`): a
/// fixed list the terminal draws itself, tinted by the theme.
pub use crate::generated::crabitty::plugin::ui2::StatusIcon;

/// The longest short text beside a status item's icon, in characters; the
/// host cuts a longer one.
pub const STATUS_SHORT_MAX: usize = 12;

/// Shows `icon` and the `short` text beside it (a count, a word or two, at
/// most [`STATUS_SHORT_MAX`] characters) for the manifest-declared item
/// `item` in every window, where the person chose icons; `None` takes the
/// icon away again. Kept beside the item's [`Status`] and independent of
/// it: the order of the two calls does not matter, hiding the status keeps
/// the choice for the next one, and it is forgotten when the plugin stops.
/// Shares the item's limit of 10 updates per second with [`Status::set`].
/// API 1.7: a component that calls it does not load on an older host.
/// Capability: `ui.status`.
pub fn set_status_icon(item: &str, icon: Option<StatusIcon>, short: Option<&str>) -> Result<()> {
    r(crate::generated::crabitty::plugin::ui2::set_status_icon(
        item, None, icon, short,
    ))
}

/// [`set_status_icon`] for one window; a choice for one window is used
/// there before one for every window. Capability: `ui.status`.
pub fn set_status_icon_in(
    item: &str,
    window: WindowId,
    icon: Option<StatusIcon>,
    short: Option<&str>,
) -> Result<()> {
    r(crate::generated::crabitty::plugin::ui2::set_status_icon(
        item,
        Some(window),
        icon,
        short,
    ))
}

/// The icons of API 1.8 (WIT interface `ui3`): those of [`StatusIcon`] and
/// `Branch`, the branch of a repository.
pub use crate::generated::crabitty::plugin::ui3::StatusIcon as StatusIcon3;

/// [`set_status_icon`] with the icons of [`StatusIcon3`]. The two calls
/// make the same choice; the newest counts. API 1.8: a component that
/// calls it does not load on an older host, so use [`set_status_icon`]
/// when its icons are enough. Capability: `ui.status`.
pub fn set_status_icon3(item: &str, icon: Option<StatusIcon3>, short: Option<&str>) -> Result<()> {
    r(crate::generated::crabitty::plugin::ui3::set_status_icon(
        item, None, icon, short,
    ))
}

/// [`set_status_icon3`] for one window, forgotten when the window closes.
/// Capability: `ui.status`.
pub fn set_status_icon3_in(
    item: &str,
    window: WindowId,
    icon: Option<StatusIcon3>,
    short: Option<&str>,
) -> Result<()> {
    r(crate::generated::crabitty::plugin::ui3::set_status_icon(
        item,
        Some(window),
        icon,
        short,
    ))
}

/// A yes/no question in a native dialog. Answer: [`UiEvent::Confirmed`]
/// or [`UiEvent::Cancelled`].
#[derive(Clone, Debug)]
#[must_use = "call .open()"]
pub struct Confirm {
    p: wit::ConfirmPrompt,
    window: Option<WindowId>,
}

impl Confirm {
    /// A question.
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            p: wit::ConfirmPrompt {
                title: title.into(),
                detail: String::new(),
                accept_label: "OK".into(),
                destructive: false,
            },
            window: None,
        }
    }
    /// Text under the question.
    pub fn detail(mut self, d: impl Into<String>) -> Self {
        self.p.detail = d.into();
        self
    }
    /// The accept button's label (default "OK").
    pub fn accept_label(mut self, l: impl Into<String>) -> Self {
        self.p.accept_label = l.into();
        self
    }
    /// Marks the action as destructive (styled as such).
    pub fn destructive(mut self) -> Self {
        self.p.destructive = true;
        self
    }
    /// The window to ask in (default: the focused one).
    pub fn window(mut self, w: WindowId) -> Self {
        self.window = Some(w);
        self
    }
    /// Opens it. At most one prompt per plugin per window; opening another
    /// cancels the first. Capability: `ui.prompt`.
    pub fn open(&self) -> Result<PromptId> {
        r(wit::open_prompt(
            self.window,
            &wit::Prompt::Confirm(self.p.clone()),
        ))
    }
}

/// One line of text in the palette's prompt line. Answer:
/// [`UiEvent::Text`] or [`UiEvent::Cancelled`].
#[derive(Clone, Debug)]
#[must_use = "call .open()"]
pub struct TextPrompt {
    p: wit::TextPrompt,
    window: Option<WindowId>,
}

impl TextPrompt {
    /// A question with a label.
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            p: wit::TextPrompt {
                label: label.into(),
                initial: String::new(),
                secret: false,
            },
            window: None,
        }
    }
    /// Initial text.
    pub fn initial(mut self, i: impl Into<String>) -> Self {
        self.p.initial = i.into();
        self
    }
    /// Not echoed and never logged.
    pub fn secret(mut self) -> Self {
        self.p.secret = true;
        self
    }
    /// The window to ask in.
    pub fn window(mut self, w: WindowId) -> Self {
        self.window = Some(w);
        self
    }
    /// Opens it. Capability: `ui.prompt`.
    pub fn open(&self) -> Result<PromptId> {
        r(wit::open_prompt(
            self.window,
            &wit::Prompt::Text(self.p.clone()),
        ))
    }
}

/// One choice of a [`Pick`].
#[derive(Clone, Debug)]
pub struct PickItem(wit::PickItem);

impl PickItem {
    /// An item: `id` comes back in [`UiEvent::Picked`] (at most 256 bytes).
    pub fn new(id: impl Into<String>, title: impl Into<String>) -> Self {
        Self(wit::PickItem {
            id: id.into(),
            title: title.into(),
            detail: None,
            keywords: String::new(),
        })
    }
    /// Shown dimmed.
    pub fn detail(mut self, d: impl Into<String>) -> Self {
        self.0.detail = Some(d.into());
        self
    }
    /// Matched by the filter but not shown.
    pub fn keywords(mut self, k: impl Into<String>) -> Self {
        self.0.keywords = k.into();
        self
    }
}

/// Choose one of at most 10 000 items (the palette, fuzzy-filtered).
/// Answer: [`UiEvent::Picked`] or [`UiEvent::Cancelled`].
#[derive(Clone, Debug, Default)]
#[must_use = "call .open()"]
pub struct Pick {
    items: Vec<wit::PickItem>,
    window: Option<WindowId>,
}

impl Pick {
    /// An empty list.
    pub fn new() -> Self {
        Self::default()
    }
    /// Adds an item.
    pub fn item(mut self, i: PickItem) -> Self {
        self.items.push(i.0);
        self
    }
    /// Adds items.
    pub fn items(mut self, i: impl IntoIterator<Item = PickItem>) -> Self {
        self.items.extend(i.into_iter().map(|x| x.0));
        self
    }
    /// The window to ask in.
    pub fn window(mut self, w: WindowId) -> Self {
        self.window = Some(w);
        self
    }
    /// Opens it. Capability: `ui.prompt`.
    pub fn open(&self) -> Result<PromptId> {
        r(wit::open_prompt(
            self.window,
            &wit::Prompt::Pick(self.items.clone()),
        ))
    }
}

/// Closes a prompt that has not been answered (the plugin then gets
/// [`UiEvent::Cancelled`]). Capability: `ui.prompt`.
pub fn close_prompt(id: PromptId) -> Result<()> {
    r(wit::close_prompt(id))
}

/// A button under a panel, or a row action of a list panel.
#[derive(Clone, Debug)]
pub struct Button(wit::Button);

impl Button {
    /// A button: `id` comes back in events (at most 64 bytes), `label` at
    /// most 32 characters.
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self(wit::Button {
            id: id.into(),
            label: label.into(),
            tone: Tone::Normal,
        })
    }
    /// The visual weight.
    pub fn tone(mut self, t: Tone) -> Self {
        self.0.tone = t;
        self
    }
}

/// Plain text in the terminal font (up to 1 MiB): a diff, a log, a
/// report. Capability: `ui.panel`, for a panel the manifest declares.
#[derive(Clone, Debug)]
#[must_use = "call .show()"]
pub struct TextPanel {
    id: String,
    window: Option<WindowId>,
    title: String,
    text: String,
    buttons: Vec<wit::Button>,
}

impl TextPanel {
    /// The panel `id` of the manifest's `[[panels]]`, with a title.
    pub fn new(id: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            window: None,
            title: title.into(),
            text: String::new(),
            buttons: Vec::new(),
        }
    }
    /// The text.
    pub fn text(mut self, t: impl Into<String>) -> Self {
        self.text = t.into();
        self
    }
    /// Adds a button ([`UiEvent::Button`]).
    pub fn button(mut self, b: Button) -> Self {
        self.buttons.push(b.0);
        self
    }
    /// The window it belongs to.
    pub fn window(mut self, w: WindowId) -> Self {
        self.window = Some(w);
        self
    }
    /// Opens the panel or replaces its content.
    pub fn show(&self) -> Result<()> {
        r(wit::show_text_panel(
            &self.id,
            self.window,
            &self.title,
            &self.text,
            &self.buttons,
        ))
    }
}

/// A row of a [`ListPanel`].
#[derive(Clone, Debug)]
pub struct Row(wit::ListRow);

impl Row {
    /// A row: `id` comes back in [`UiEvent::Row`] (unique in the list).
    pub fn new(id: impl Into<String>, title: impl Into<String>) -> Self {
        Self(wit::ListRow {
            id: id.into(),
            title: title.into(),
            detail: None,
            group: None,
            badges: Vec::new(),
            tone: Tone::Normal,
        })
    }
    /// Secondary text.
    pub fn detail(mut self, d: impl Into<String>) -> Self {
        self.0.detail = Some(d.into());
        self
    }
    /// A group heading; rows of a group are shown together.
    pub fn group(mut self, g: impl Into<String>) -> Self {
        self.0.group = Some(g.into());
        self
    }
    /// A badge (at most 4, 16 characters each).
    pub fn badge(mut self, b: impl Into<String>) -> Self {
        self.0.badges.push(b.into());
        self
    }
    /// The visual weight.
    pub fn tone(mut self, t: Tone) -> Self {
        self.0.tone = t;
        self
    }
}

/// A filterable, grouped list (at most 10 000 rows) with row actions.
/// Capability: `ui.panel`.
#[derive(Clone, Debug)]
#[must_use = "call .show()"]
pub struct ListPanel {
    id: String,
    window: Option<WindowId>,
    title: String,
    rows: Vec<wit::ListRow>,
    row_actions: Vec<wit::Button>,
    buttons: Vec<wit::Button>,
}

impl ListPanel {
    /// The panel `id` of the manifest's `[[panels]]`, with a title.
    pub fn new(id: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            window: None,
            title: title.into(),
            rows: Vec::new(),
            row_actions: Vec::new(),
            buttons: Vec::new(),
        }
    }
    /// Adds a row.
    pub fn row(mut self, row: Row) -> Self {
        self.rows.push(row.0);
        self
    }
    /// Adds rows.
    pub fn rows(mut self, rows: impl IntoIterator<Item = Row>) -> Self {
        self.rows.extend(rows.into_iter().map(|r| r.0));
        self
    }
    /// Adds an action offered on every row ([`RowEvent::action`]).
    pub fn row_action(mut self, b: Button) -> Self {
        self.row_actions.push(b.0);
        self
    }
    /// Adds a button under the list.
    pub fn button(mut self, b: Button) -> Self {
        self.buttons.push(b.0);
        self
    }
    /// The window it belongs to.
    pub fn window(mut self, w: WindowId) -> Self {
        self.window = Some(w);
        self
    }
    /// Opens the panel or replaces its content.
    pub fn show(&self) -> Result<()> {
        r(wit::show_list_panel(
            &self.id,
            self.window,
            &self.title,
            &self.rows,
            &self.row_actions,
            &self.buttons,
        ))
    }
}

/// A field of a [`FormPanel`].
#[derive(Clone, Debug)]
pub struct Field(wit::Field);

impl Field {
    fn new(id: String, label: String, kind: wit::FieldKind, value: String) -> Self {
        Self(wit::Field {
            id,
            label,
            help: None,
            kind,
            value,
            error: None,
        })
    }
    /// One line of text. `id` is the key in [`FormEvent::values`].
    pub fn text(id: impl Into<String>, label: impl Into<String>, value: impl Into<String>) -> Self {
        Self::new(
            id.into(),
            label.into(),
            wit::FieldKind::Text(false),
            value.into(),
        )
    }
    /// One line of hidden text.
    pub fn secret(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self::new(
            id.into(),
            label.into(),
            wit::FieldKind::Text(true),
            String::new(),
        )
    }
    /// Several lines of text.
    pub fn multiline(
        id: impl Into<String>,
        label: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        Self::new(
            id.into(),
            label.into(),
            wit::FieldKind::Multiline,
            value.into(),
        )
    }
    /// On/off (`true`/`false` in the submitted values).
    pub fn toggle(id: impl Into<String>, label: impl Into<String>, on: bool) -> Self {
        Self::new(
            id.into(),
            label.into(),
            wit::FieldKind::Toggle,
            on.to_string(),
        )
    }
    /// A whole number in `min..=max`.
    pub fn integer(
        id: impl Into<String>,
        label: impl Into<String>,
        value: i64,
        min: i64,
        max: i64,
    ) -> Self {
        Self::new(
            id.into(),
            label.into(),
            wit::FieldKind::Integer((min, max)),
            value.to_string(),
        )
    }
    /// One of `choices` (value, label); `value` is the selected value.
    pub fn choice<V: Into<String>, L: Into<String>>(
        id: impl Into<String>,
        label: impl Into<String>,
        value: impl Into<String>,
        choices: impl IntoIterator<Item = (V, L)>,
    ) -> Self {
        let c = choices
            .into_iter()
            .map(|(v, l)| (v.into(), l.into()))
            .collect();
        Self::new(
            id.into(),
            label.into(),
            wit::FieldKind::Choice(c),
            value.into(),
        )
    }
    /// Help text under the field.
    pub fn help(mut self, h: impl Into<String>) -> Self {
        self.0.help = Some(h.into());
        self
    }
    /// A validation message under the field.
    pub fn error(mut self, e: impl Into<String>) -> Self {
        self.0.error = Some(e.into());
        self
    }
}

/// A form (at most 64 fields); a button submits it as
/// [`UiEvent::Submitted`]. Capability: `ui.panel`.
#[derive(Clone, Debug)]
#[must_use = "call .show()"]
pub struct FormPanel {
    id: String,
    window: Option<WindowId>,
    title: String,
    fields: Vec<wit::Field>,
    buttons: Vec<wit::Button>,
}

impl FormPanel {
    /// The panel `id` of the manifest's `[[panels]]`, with a title.
    pub fn new(id: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            window: None,
            title: title.into(),
            fields: Vec::new(),
            buttons: Vec::new(),
        }
    }
    /// Adds a field.
    pub fn field(mut self, f: Field) -> Self {
        self.fields.push(f.0);
        self
    }
    /// Adds a button (each one submits the form).
    pub fn button(mut self, b: Button) -> Self {
        self.buttons.push(b.0);
        self
    }
    /// The window it belongs to.
    pub fn window(mut self, w: WindowId) -> Self {
        self.window = Some(w);
        self
    }
    /// Opens the panel or replaces its content.
    pub fn show(&self) -> Result<()> {
        r(wit::show_form_panel(
            &self.id,
            self.window,
            &self.title,
            &self.fields,
            &self.buttons,
        ))
    }
}

impl FormEvent {
    /// A submitted field's value.
    pub fn value(&self, id: &str) -> Option<&str> {
        self.values
            .iter()
            .find(|(k, _)| k == id)
            .map(|(_, v)| v.as_str())
    }
}

/// Closes a panel. Capability: `ui.panel`.
pub fn close_panel(id: &str) -> Result<()> {
    r(wit::close_panel(id))
}

/// Asks the user for a file with the platform's dialog. The answer
/// ([`UiEvent::FileChosen`]) grants access to that one file through
/// [`crate::files`] for this session. `suggested_name` is a file name
/// without directories. Capability: `ui.file-dialog`.
pub fn choose_file(
    mode: FileDialogMode,
    title: &str,
    suggested_name: Option<&str>,
) -> Result<PromptId> {
    r(wit::choose_file(mode, title, suggested_name))
}
