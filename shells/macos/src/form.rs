//! Windows of standard controls built from a model: the management pages
//! (pairing, devices, services, sync), plugin panels, the consent dialogs
//! and the Plugins window. Pure code, tested on every system: what each
//! window shows, as a tree of [`Node`]s, and what a person's action in it
//! means. `mac::form` makes the AppKit controls from the tree (a column of
//! controls in a scrolling window) and reports [`Event`]s by node id.
//!
//! Every text shown here comes from a model that bounded and sanitised it
//! already (the page models, `clamp_panel`, the plugin UI models); this
//! module adds no markup and shows nothing as markup: AppKit labels show
//! plain strings.

use std::collections::HashSet;

use crabitty_core::pairing_ui::{self, Item, ItemId, PageView};
use crabitty_core::plugin_ui::{Attribution, filter_rows, group_rows};
use crabitty_core::plugins::{FieldKind, PanelContent, PanelModel, PanelRow, UiEvent};
use crabitty_core::settings::{SettingRow, ValueSource, Widget};
use crabitty_plugin_api::Risk;
use crabitty_plugin_ui::page::{PermissionRow, PluginCard};
use crabitty_plugin_ui::{ConsentGroup, FirstUse, InstallConsent, wording};

/// How a label looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Style {
    /// Ordinary text.
    Plain,
    /// A window's heading (large, bold).
    Title,
    /// A section heading (bold).
    Heading,
    /// Quiet text (the secondary label colour).
    Dim,
    /// Small quiet text under a line.
    Small,
    /// An error or a refusal (the system's red).
    Error,
    /// A warning (the system's orange).
    Warning,
    /// Text to compare character by character, in a fixed-width font.
    Mono,
}

/// How a button looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tone {
    /// An ordinary button.
    Normal,
    /// The expected next step (the accent colour).
    Suggested,
    /// Something that cannot be undone (the system's red).
    Destructive,
}

/// One element of a window, top to bottom.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Node {
    /// Text, wrapped to the window's width.
    Label {
        /// The text.
        text: String,
        /// How it looks.
        style: Style,
        /// The person can select and copy it.
        selectable: bool,
    },
    /// A push button.
    Button {
        /// Its id in [`Event::Pressed`].
        id: String,
        /// Its title.
        title: String,
        /// It can be pressed.
        enabled: bool,
        /// How it looks.
        tone: Tone,
        /// Return presses it.
        default: bool,
    },
    /// A check box with its title.
    Check {
        /// Its id in [`Event::Toggled`].
        id: String,
        /// Its title.
        title: String,
        /// Ticked.
        on: bool,
    },
    /// An on/off switch without a title (the line beside it says what it
    /// turns on).
    Switch {
        /// Its id in [`Event::Toggled`].
        id: String,
        /// On.
        on: bool,
    },
    /// A text field.
    Field {
        /// Its id in [`Event::Edited`] and [`Event::Committed`].
        id: String,
        /// The caption above it, if any.
        label: Option<String>,
        /// Its text.
        text: String,
        /// Dots instead of the text.
        secret: bool,
        /// Several lines.
        multiline: bool,
    },
    /// A search field (a list's filter).
    Search {
        /// Its id in [`Event::Edited`].
        id: String,
        /// Its text.
        text: String,
    },
    /// One of a few options (a pop-up button).
    Choice {
        /// Its id in [`Event::Chose`].
        id: String,
        /// The caption beside it, if any.
        label: Option<String>,
        /// The options.
        options: Vec<String>,
        /// The selected option.
        selected: usize,
    },
    /// Read-only text in a fixed-width font in a scrolling box.
    TextBlock(String),
    /// One row of a list: pressing it selects it, pressing the selected
    /// row opens it ([`Event::Pressed`] with its id either way).
    ListRow {
        /// Its id.
        id: String,
        /// What the row shows.
        text: String,
        /// The row is selected.
        selected: bool,
    },
    /// A QR symbol: dark squares on light, `side` pixels square.
    Qr {
        /// The side in points (whole modules).
        side: u32,
        /// The dark squares `[x, y, w, h]`.
        rects: Vec<[u32; 4]>,
    },
    /// Controls side by side, from the leading edge.
    Row(Vec<Node>),
    /// A bordered group, its controls stacked.
    Card(Vec<Node>),
    /// A section that opens and closes ([`Event::Toggled`] with its id).
    Section {
        /// Its id.
        id: String,
        /// Its title beside the disclosure triangle.
        title: String,
        /// Open.
        open: bool,
        /// What it holds when open.
        children: Vec<Node>,
    },
    /// A thin line.
    Separator,
}

/// What a person did in a window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Event {
    /// A button or a list row was pressed.
    Pressed(String),
    /// A check box, switch or section was turned on or off.
    Toggled(String, bool),
    /// A field's text changed (every key).
    Edited(String, String),
    /// A field's text was committed (Return, or the field lost the focus).
    Committed(String, String),
    /// An option was chosen.
    Chose(String, usize),
    /// The window was closed by the person.
    Closed,
}

fn label(text: impl Into<String>, style: Style) -> Node {
    Node::Label {
        text: text.into(),
        style,
        selectable: false,
    }
}

fn button(id: impl Into<String>, title: impl Into<String>, enabled: bool, tone: Tone) -> Node {
    Node::Button {
        id: id.into(),
        title: title.into(),
        enabled,
        tone,
        default: false,
    }
}

// ------------------------------------------------------------------ pages

/// The QR drawing's target side in points (whole modules, at least 3 points
/// each), as the GTK page draws it.
pub(crate) const QR_POINTS: u32 = 360;

fn page_tone(t: pairing_ui::Tone) -> Tone {
    match t {
        pairing_ui::Tone::Normal => Tone::Normal,
        pairing_ui::Tone::Suggested => Tone::Suggested,
        pairing_ui::Tone::Destructive => Tone::Destructive,
    }
}

fn page_item(item: &Item) -> Vec<Node> {
    match item {
        Item::Heading(t) => vec![label(t, Style::Heading)],
        Item::Text(t) => vec![label(t, Style::Plain)],
        Item::Mono(t) => vec![Node::Label {
            text: t.clone(),
            style: Style::Mono,
            selectable: true,
        }],
        Item::Error(t) => vec![label(t, Style::Error)],
        Item::Reveal {
            id,
            label: l,
            value,
        } => vec![
            label(l, Style::Plain),
            Node::Label {
                text: value.expose().to_owned(),
                style: Style::Mono,
                selectable: true,
            },
            Node::Row(vec![button(
                format!("copy-{}", id.0),
                "Copy",
                true,
                Tone::Normal,
            )]),
        ],
        Item::Qr(q) => {
            let module = q.module_px(QR_POINTS).max(3);
            let side = u32::try_from(q.side()).unwrap_or(0).saturating_mul(module);
            vec![Node::Qr {
                side,
                rects: q.dark_rects(module),
            }]
        }
        Item::Field {
            id,
            label: l,
            value,
            secret,
        } => vec![Node::Field {
            id: format!("field-{}", id.0),
            label: Some(l.clone()),
            text: value.expose().to_owned(),
            secret: *secret,
            multiline: false,
        }],
        Item::Choice {
            id,
            label: l,
            options,
            selected,
        } => vec![Node::Choice {
            id: format!("choice-{}", id.0),
            label: Some(l.clone()),
            options: options.clone(),
            selected: *selected,
        }],
        Item::Buttons(bs) => vec![Node::Row(
            bs.iter()
                .map(|b| {
                    button(
                        format!("button-{}", b.id.0),
                        &b.label,
                        b.enabled,
                        page_tone(b.tone),
                    )
                })
                .collect(),
        )],
        Item::Row {
            title,
            detail,
            controls,
        } => {
            let mut inner = vec![label(title, Style::Heading), label(detail, Style::Plain)];
            inner.extend(controls.iter().flat_map(page_item));
            vec![Node::Card(inner)]
        }
    }
}

/// What a page window shows for `view`.
pub(crate) fn page_nodes(view: &PageView) -> Vec<Node> {
    view.items.iter().flat_map(page_item).collect()
}

/// What an event of a page window asks of the page model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PageAction {
    /// A button: `Page::activate`.
    Activate(ItemId),
    /// A secret's copy button: the shell puts it on the pasteboard.
    Copy(ItemId),
    /// A field's text: `Page::edit`.
    Edit(ItemId, String),
    /// A choice: `Page::choose`.
    Choose(ItemId, usize),
}

fn item_id(id: &str, prefix: &str) -> Option<ItemId> {
    id.strip_prefix(prefix)?.parse().ok().map(ItemId)
}

/// The page action of `event`, if it is one.
pub(crate) fn page_action(event: &Event) -> Option<PageAction> {
    match event {
        Event::Pressed(id) => item_id(id, "button-")
            .map(PageAction::Activate)
            .or_else(|| item_id(id, "copy-").map(PageAction::Copy)),
        Event::Edited(id, text) => item_id(id, "field-").map(|i| PageAction::Edit(i, text.clone())),
        Event::Chose(id, n) => item_id(id, "choice-").map(|i| PageAction::Choose(i, *n)),
        _ => None,
    }
}

/// The secret a copy button of `view` copies.
pub(crate) fn reveal_value(view: &PageView, id: ItemId) -> Option<String> {
    fn find(items: &[Item], id: ItemId) -> Option<String> {
        items.iter().find_map(|i| match i {
            Item::Reveal { id: x, value, .. } if *x == id => Some(value.expose().to_owned()),
            Item::Row { controls, .. } => find(controls, id),
            _ => None,
        })
    }
    find(&view.items, id)
}

// ----------------------------------------------------------------- panels

/// The most list rows a panel window shows at once (our choice: each row
/// is a control of its own; the search field narrows the rest).
pub(crate) const LIST_ROWS_SHOWN: usize = 500;

/// A row as one line of text: "title — detail  [badge]".
pub(crate) fn row_text(r: &PanelRow) -> String {
    let mut s = r.title.clone();
    if let Some(d) = &r.detail {
        s.push_str(" \u{2014} ");
        s.push_str(d);
    }
    for b in &r.badges {
        s.push_str(&format!("  [{b}]"));
    }
    s
}

fn panel_tone(t: crabitty_core::plugins::Tone) -> Tone {
    use crabitty_core::plugins::Tone as T;
    match t {
        T::Accent => Tone::Suggested,
        T::Error => Tone::Destructive,
        T::Normal | T::Warning => Tone::Normal,
    }
}

/// The attribution above a panel or dialog: the plugin's name, its trust
/// caption beneath (a warning for an untrusted plugin).
pub(crate) fn attribution_nodes(who: &Attribution) -> Vec<Node> {
    vec![
        label(&who.name, Style::Heading),
        label(
            who.caption,
            if who.untrusted {
                Style::Warning
            } else {
                Style::Small
            },
        ),
    ]
}

/// What a panel window shows: `model` already passed through
/// `clamp_panel`; `note` says what was cut; `query` and `selected` are the
/// window's own state for a list.
pub(crate) fn panel_nodes(
    model: &PanelModel,
    who: &Attribution,
    note: Option<&str>,
    query: &str,
    selected: Option<usize>,
) -> Vec<Node> {
    let mut out = attribution_nodes(who);
    out.push(Node::Separator);
    match &model.content {
        PanelContent::Text(t) => out.push(Node::TextBlock(t.clone())),
        PanelContent::List { rows, row_actions } => {
            out.push(Node::Search {
                id: "search".into(),
                text: query.to_owned(),
            });
            let shown = filter_rows(rows, query);
            if rows.is_empty() {
                out.push(label("The list is empty.", Style::Dim));
            } else if shown.is_empty() {
                out.push(label("No rows match the search.", Style::Dim));
            }
            let groups = group_rows(rows, &shown);
            let any = groups.iter().any(|(g, _)| g.is_some());
            let mut count = 0;
            for (group, idx) in groups {
                if count >= LIST_ROWS_SHOWN {
                    break;
                }
                if let Some(h) = group.or_else(|| any.then(|| "Other".to_owned())) {
                    out.push(label(h, Style::Heading));
                }
                for i in idx {
                    if count >= LIST_ROWS_SHOWN {
                        break;
                    }
                    count += 1;
                    out.push(Node::ListRow {
                        id: format!("row:{i}"),
                        text: row_text(&rows[i]),
                        selected: selected == Some(i),
                    });
                }
            }
            if shown.len() > LIST_ROWS_SHOWN {
                out.push(label(
                    format!(
                        "{} more rows are not shown. Type in the search field to find them.",
                        shown.len() - LIST_ROWS_SHOWN
                    ),
                    Style::Dim,
                ));
            }
            if !row_actions.is_empty() {
                let on = selected.is_some_and(|i| shown.contains(&i));
                out.push(Node::Row(
                    row_actions
                        .iter()
                        .map(|(id, title, tone)| {
                            button(format!("action:{id}"), title, on, panel_tone(*tone))
                        })
                        .collect(),
                ));
            }
        }
        PanelContent::Form(fields) => {
            for f in fields {
                match &f.kind {
                    FieldKind::Text(secret) => out.push(Node::Field {
                        id: format!("field:{}", f.id),
                        label: Some(f.label.clone()),
                        text: f.value.clone(),
                        secret: *secret,
                        multiline: false,
                    }),
                    FieldKind::Multiline => out.push(Node::Field {
                        id: format!("field:{}", f.id),
                        label: Some(f.label.clone()),
                        text: f.value.clone(),
                        secret: false,
                        multiline: true,
                    }),
                    FieldKind::Integer(..) => out.push(Node::Field {
                        id: format!("field:{}", f.id),
                        label: Some(f.label.clone()),
                        text: f.value.clone(),
                        secret: false,
                        multiline: false,
                    }),
                    FieldKind::Toggle => out.push(Node::Check {
                        id: format!("field:{}", f.id),
                        title: f.label.clone(),
                        on: f.value == "true",
                    }),
                    FieldKind::Choice(options) => out.push(Node::Choice {
                        id: format!("field:{}", f.id),
                        label: Some(f.label.clone()),
                        options: options.iter().map(|(_, l)| l.clone()).collect(),
                        selected: options.iter().position(|(v, _)| *v == f.value).unwrap_or(0),
                    }),
                }
                if let Some(h) = &f.help {
                    out.push(label(h, Style::Small));
                }
                if let Some(e) = &f.error {
                    out.push(label(e, Style::Error));
                }
            }
        }
    }
    if let Some(n) = note {
        out.push(label(n, Style::Dim));
    }
    if !model.buttons.is_empty() {
        out.push(Node::Row(
            model
                .buttons
                .iter()
                .map(|(id, title, tone)| {
                    button(format!("button:{id}"), title, true, panel_tone(*tone))
                })
                .collect(),
        ));
    }
    out
}

/// A form field's value as the window holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FieldValue {
    /// A text field's text.
    Text(String),
    /// A check box.
    On(bool),
    /// A pop-up's selected index.
    Index(usize),
}

/// What a panel event means for the plugin, and for the window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PanelAction {
    /// Send this to the plugin.
    Send(UiEvent),
    /// The search text changed: show the list again.
    Search(String),
    /// A row was selected: show the list again.
    Select(usize),
}

/// The panel action of `event`. `selected` is the selected row, `values`
/// reads a form field's value by field id (a form's buttons submit all
/// values).
pub(crate) fn panel_action(
    model: &PanelModel,
    event: &Event,
    selected: Option<usize>,
    values: &dyn Fn(&str) -> Option<FieldValue>,
) -> Option<PanelAction> {
    let panel = model.panel.clone();
    match event {
        Event::Edited(id, text) if id == "search" => Some(PanelAction::Search(text.clone())),
        Event::Pressed(id) => {
            if let Some(i) = id
                .strip_prefix("row:")
                .and_then(|n| n.parse::<usize>().ok())
            {
                let PanelContent::List { rows, .. } = &model.content else {
                    return None;
                };
                let row = rows.get(i)?;
                // A second press of the selected row opens it.
                return Some(if selected == Some(i) {
                    PanelAction::Send(UiEvent::Row {
                        panel,
                        row: row.id.clone(),
                        action: String::new(),
                    })
                } else {
                    PanelAction::Select(i)
                });
            }
            if let Some(action) = id.strip_prefix("action:") {
                let PanelContent::List { rows, .. } = &model.content else {
                    return None;
                };
                let row = rows.get(selected?)?;
                return Some(PanelAction::Send(UiEvent::Row {
                    panel,
                    row: row.id.clone(),
                    action: action.to_owned(),
                }));
            }
            let button = id.strip_prefix("button:")?.to_owned();
            match &model.content {
                PanelContent::Form(fields) => {
                    let values = fields
                        .iter()
                        .map(|f| {
                            let v = values(&f.id);
                            let text = match (&f.kind, v) {
                                (_, Some(FieldValue::Text(t))) => t,
                                (_, Some(FieldValue::On(on))) => on.to_string(),
                                (FieldKind::Choice(opts), Some(FieldValue::Index(n))) => opts
                                    .get(n)
                                    .map_or_else(|| f.value.clone(), |(v, _)| v.clone()),
                                _ => f.value.clone(),
                            };
                            (f.id.clone(), text)
                        })
                        .collect();
                    Some(PanelAction::Send(UiEvent::Submitted {
                        panel,
                        button,
                        values,
                    }))
                }
                _ => Some(PanelAction::Send(UiEvent::Button { panel, button })),
            }
        }
        Event::Closed => Some(PanelAction::Send(UiEvent::PanelClosed(panel))),
        _ => None,
    }
}

/// The window title of a plugin's file dialog: the plugin's attribution,
/// then its own title (sanitised, at most 80 characters).
pub(crate) fn file_dialog_title(who: &str, title: &str) -> String {
    let title = crabitty_core::plugin_ui::sanitize_line(title, 80);
    if title.is_empty() {
        who.to_owned()
    } else {
        format!("{who}: {title}")
    }
}

// ---------------------------------------------------------------- consent

/// The accept button's id in the consent dialogs.
pub(crate) const ACCEPT: &str = "accept";
/// The cancel button's id in the consent dialogs.
pub(crate) const CANCEL: &str = "cancel";

fn consent_buttons(cancel: &str, accept: &str) -> Node {
    Node::Row(vec![
        Node::Button {
            id: CANCEL.into(),
            title: cancel.into(),
            enabled: true,
            tone: Tone::Normal,
            // Return cancels.
            default: true,
        },
        // Armed after the delay (`ARM_DELAY`) unless the install is
        // blocked.
        button(ACCEPT, accept, false, Tone::Normal),
    ])
}

/// The install (or update) consent: what the plugin asks for, grouped,
/// an unticked check box for each capability confirmed one by one.
pub(crate) fn consent_nodes(c: &InstallConsent) -> Vec<Node> {
    let mut out = vec![label(&c.heading, Style::Title)];
    let mut identity = c.identity.clone();
    if c.badge.is_some() {
        identity = format!("\u{26a0} {identity}");
    }
    out.push(label(
        identity,
        if c.badge.is_some() {
            Style::Warning
        } else {
            Style::Small
        },
    ));
    if let Some(d) = &c.description {
        out.push(label(d, Style::Dim));
    }
    if let Some(w) = &c.warning {
        out.push(label(w, Style::Warning));
    }
    for (group, rows) in &c.groups {
        let mut card = Vec::new();
        for (i, r) in rows.iter().enumerate() {
            let text = format!("{} ({})", r.text, wording::risk_label(r.risk));
            card.push(if *group == ConsentGroup::Individual {
                Node::Check {
                    id: format!("check:{i}"),
                    title: text,
                    on: false,
                }
            } else {
                label(
                    format!("\u{2022} {text}"),
                    if *group == ConsentGroup::Never {
                        Style::Dim
                    } else {
                        Style::Plain
                    },
                )
            });
            let small = match &r.warning {
                Some(w) => format!("{} \u{b7} {w}", r.code),
                None => r.code.clone(),
            };
            card.push(label(
                small,
                if r.risk == Risk::High {
                    Style::Warning
                } else {
                    Style::Small
                },
            ));
        }
        out.push(label(group.title(), Style::Heading));
        out.push(Node::Card(card));
    }
    if let Some(b) = &c.blocked {
        out.push(label(b, Style::Error));
    }
    out.push(Node::Separator);
    out.push(consent_buttons("Cancel", &c.accept));
    out
}

/// The ticked individual capabilities of a consent, by row, from the
/// window's check boxes.
pub(crate) fn consent_ticks(c: &InstallConsent, ticked: &dyn Fn(&str) -> bool) -> Vec<bool> {
    c.groups
        .iter()
        .filter(|(g, _)| *g == ConsentGroup::Individual)
        .flat_map(|(_, rows)| (0..rows.len()).map(|i| ticked(&format!("check:{i}"))))
        .collect()
}

/// The first-use question.
pub(crate) fn first_use_nodes(q: &FirstUse) -> Vec<Node> {
    let mut heading = q.heading.clone();
    if let Some(b) = &q.badge {
        heading.push_str(&format!("  \u{26a0} {b}"));
    }
    vec![
        label(heading, Style::Title),
        label(&q.body, Style::Plain),
        Node::Separator,
        consent_buttons(&q.deny, &q.allow),
    ]
}

// --------------------------------------------------------------- settings

/// A setting value as text (fields, labels).
pub(crate) fn value_text(v: &crabitty_config::edit::Value) -> String {
    use crabitty_config::edit::Value;
    match v {
        Value::String(s) => s.clone(),
        Value::Integer(i) => i.to_string(),
        Value::Float(f) => f.to_string(),
        Value::Boolean(b) => b.to_string(),
        Value::Array(a) => a.iter().map(value_text).collect::<Vec<_>>().join(", "),
        other => format!("{other:?}"),
    }
}

/// One setting as controls: its title, its control, its help.
pub(crate) fn setting_nodes(row: &SettingRow) -> Vec<Node> {
    let id = format!("setting:{}", row.path);
    let current = row.current.as_ref().map(value_text).unwrap_or_default();
    // A value the command line or local.toml sets wins over what this card
    // writes: shown, not edited (the note says where to change it).
    let locked = row.source == ValueSource::CommandLine
        || (row.in_local_file && row.source == ValueSource::User);
    let control = match (&row.widget, row.editable && !locked) {
        (Widget::Toggle, true) => Node::Check {
            id,
            title: row.title.clone(),
            on: matches!(
                row.current,
                Some(crabitty_config::edit::Value::Boolean(true))
            ),
        },
        (Widget::Choice(values), true) => Node::Choice {
            id,
            label: Some(row.title.clone()),
            options: row.choice_labels(),
            selected: values.iter().position(|v| *v == current).unwrap_or(0),
        },
        (
            Widget::Number { .. } | Widget::Text | Widget::TextList | Widget::OrderedList { .. },
            true,
        ) => Node::Field {
            id,
            label: Some(row.title.clone()),
            text: current,
            secret: false,
            multiline: false,
        },
        _ => label(
            format!(
                "{}: {}",
                row.title,
                if current.is_empty() {
                    "not set"
                } else {
                    &current
                }
            ),
            Style::Plain,
        ),
    };
    let mut out = vec![control];
    if !row.help.is_empty() {
        out.push(label(&row.help, Style::Small));
    }
    // The hint line every settings window shows (where the value comes
    // from, when a change applies), and why it has no effect now.
    out.push(label(
        crabitty_core::settings::view::hint(row),
        Style::Small,
    ));
    if let Some(n) = row.note.as_deref().filter(|n| !n.is_empty()) {
        out.push(label(n, Style::Plain));
    }
    out
}

/// The edit a settings event asks for, if it is one of `row`.
pub(crate) fn setting_edit(row: &SettingRow, event: &Event) -> Option<crabitty_config::edit::Edit> {
    use crabitty_config::edit::Value;
    let id = format!("setting:{}", row.path);
    match (event, &row.widget) {
        (Event::Toggled(x, on), Widget::Toggle) if *x == id => Some(row.set(Value::Boolean(*on))),
        (Event::Chose(x, n), Widget::Choice(values)) if *x == id => {
            values.get(*n).map(|v| row.set(Value::String(v.clone())))
        }
        (Event::Committed(x, text), Widget::Number { integer, .. }) if *x == id => {
            let t = text.trim();
            let v = if *integer {
                Value::Integer(t.parse().ok()?)
            } else {
                Value::Float(t.parse().ok()?)
            };
            Some(row.set(v))
        }
        (Event::Committed(x, text), Widget::TextList | Widget::OrderedList { .. }) if *x == id => {
            Some(
                row.set(Value::Array(
                    text.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|s| Value::String(s.to_owned()))
                        .collect(),
                )),
            )
        }
        (Event::Committed(x, text), Widget::Text) if *x == id => {
            Some(row.set(row.kind.value_from_text(text)))
        }
        _ => None,
    }
}

// ---------------------------------------------------------------- plugins

/// The heading of the Plugins window.
pub(crate) const PLUGINS_TITLE: &str = "Plugins";

/// What the Plugins window needs to draw itself.
pub(crate) struct PluginsInput<'a> {
    /// The cards; `None`: the plugin host is not running.
    pub cards: Option<&'a [PluginCard]>,
    /// `plugins.enabled`.
    pub enabled: bool,
    /// The open sections, by section id.
    pub open: &'a HashSet<String>,
    /// A member's settings rows.
    pub settings: &'a dyn Fn(&str) -> Vec<SettingRow>,
    /// A member's folder can be shown.
    pub has_folder: &'a dyn Fn(&str) -> bool,
    /// The line under the install button (what the last install or change
    /// did), if any.
    pub status: Option<&'a str>,
}

/// The ids of a card's sections.
pub(crate) fn section_id(kind: &str, plugin: &str) -> String {
    format!("section:{kind}:{plugin}")
}

/// Every member's permissions, by member id. A permission two members hold
/// in the same way is listed once (under the first), unless it can be
/// revoked: a consent is each member's own.
pub(crate) fn permission_rows(c: &PluginCard) -> Vec<(String, PermissionRow)> {
    let mut out: Vec<(String, PermissionRow)> = Vec::new();
    for e in c.all() {
        for p in &e.permissions {
            let listed = !p.revocable
                && out.iter().any(|(_, q)| {
                    !q.revocable
                        && q.sentence == p.sentence
                        && q.caption == p.caption
                        && q.when == p.when
                });
            if !listed {
                out.push((e.id.clone(), p.clone()));
            }
        }
    }
    out
}

/// The log of the members that run in the window's plugin host.
pub(crate) fn window_log(c: &PluginCard) -> Vec<String> {
    c.all()
        .filter(|e| !e.background_only)
        .flat_map(|e| e.log.iter().cloned())
        .collect()
}

fn part_line(c: &PluginCard, part: &crabitty_plugin_ui::page::PluginEntry) -> String {
    if part.name != c.primary.name {
        format!("{}: {}", part.name, part.activity)
    } else if part.background_only && part.activity == crabitty_core::plugin_ui::RUNS_IN_SERVICE {
        "A part of it runs in the session daemon.".to_owned()
    } else {
        part.activity.clone()
    }
}

fn card_nodes(c: &PluginCard, input: &PluginsInput<'_>) -> Node {
    let e = &c.primary;
    let mut out = Vec::new();
    let mut head = vec![
        label(&e.name, Style::Heading),
        label(&e.activity, Style::Dim),
    ];
    if c.all().any(|m| m.restartable) {
        head.push(button(
            format!("restart:{}", e.id),
            "Restart",
            true,
            Tone::Normal,
        ));
    }
    head.push(Node::Switch {
        id: format!("enable:{}", e.id),
        on: e.enabled,
    });
    out.push(Node::Row(head));
    let trust = match &e.badge {
        Some(_) => label(format!("\u{26a0} {}", e.trust_line), Style::Warning),
        None => label(&e.trust_line, Style::Small),
    };
    out.push(trust);
    for part in &c.parts {
        out.push(label(part_line(c, part), Style::Dim));
    }
    let mut background: Vec<&String> = Vec::new();
    for line in c.all().filter_map(|m| m.background_line.as_ref()) {
        if !background.contains(&line) {
            background.push(line);
        }
    }
    for line in background {
        out.push(label(line, Style::Dim));
    }
    if c.all().any(|m| m.high_risk_active) {
        out.push(label(
            "Using a high-risk capability now (the red indicator in the tab bar).",
            Style::Error,
        ));
    }
    for p in c.all().flat_map(|m| m.problems.iter()) {
        out.push(label(p, Style::Error));
    }
    // Settings of every member; those of a member that runs only in the
    // session daemon under a caption.
    let mut settings = Vec::new();
    let mut count = 0;
    for m in c.all() {
        let rows = (input.settings)(&m.id);
        if rows.is_empty() {
            continue;
        }
        count += rows.len();
        if m.background_only {
            settings.push(label("These apply to the session daemon.", Style::Dim));
        }
        for r in &rows {
            settings.extend(setting_nodes(r));
        }
    }
    if count > 0 {
        let id = section_id("settings", &e.id);
        out.push(Node::Section {
            open: input.open.contains(&id),
            id,
            title: format!("Settings ({count})"),
            children: settings,
        });
    }
    let rows = permission_rows(c);
    let mut perms = Vec::new();
    if rows.is_empty() {
        perms.push(label("Needs no permissions.", Style::Dim));
    }
    for (i, (member, p)) in rows.iter().enumerate() {
        perms.push(label(
            &p.sentence,
            if p.risk == Some(Risk::High) {
                Style::Warning
            } else {
                Style::Plain
            },
        ));
        let how = match &p.when {
            Some(when) => format!("{} \u{b7} {when}", p.caption),
            None => p.caption.clone(),
        };
        perms.push(label(how, Style::Small));
        if p.revocable && p.capability.is_some() {
            perms.push(Node::Row(vec![button(
                format!("revoke:{member}:{i}"),
                "Revoke",
                true,
                Tone::Normal,
            )]));
        }
    }
    let id = section_id("permissions", &e.id);
    out.push(Node::Section {
        open: input.open.contains(&id),
        id,
        title: "Permissions".into(),
        children: perms,
    });
    if c.all().any(|m| !m.background_only) {
        let id = section_id("log", &e.id);
        let open = input.open.contains(&id);
        let lines = if open { window_log(c) } else { Vec::new() };
        let title = if open {
            format!("Log ({} lines)", lines.len())
        } else {
            "Log".into()
        };
        let text = if lines.is_empty() {
            "Nothing logged this session.".to_owned()
        } else {
            lines.join("\n")
        };
        out.push(Node::Section {
            id,
            title,
            open,
            children: vec![Node::TextBlock(text)],
        });
    }
    let mut about = Vec::new();
    for m in c.all() {
        about.push(Node::Label {
            text: m.id.clone(),
            style: Style::Mono,
            selectable: true,
        });
        if (input.has_folder)(&m.id) {
            about.push(Node::Row(vec![button(
                format!("folder:{}", m.id),
                "Open Plugin Folder",
                true,
                Tone::Normal,
            )]));
        }
    }
    let id = section_id("about", &e.id);
    out.push(Node::Section {
        open: input.open.contains(&id),
        id,
        title: "About".into(),
        children: about,
    });
    Node::Card(out)
}

/// What the Plugins window shows: whether plugins run, the installed
/// plugins in cards, and Install from File.
pub(crate) fn plugins_nodes(input: &PluginsInput<'_>) -> Vec<Node> {
    let mut out = vec![
        label(PLUGINS_TITLE, Style::Title),
        Node::Check {
            id: "plugins.enabled".into(),
            title: "Run plugins".into(),
            on: input.enabled,
        },
        label("Installed plugins", Style::Heading),
    ];
    let Some(cards) = input.cards else {
        out.push(label(
            "Plugins are not running: they start after the first window is shown, \
             unless running plugins is turned off.",
            Style::Dim,
        ));
        return out;
    };
    out.push(Node::Row(vec![button(
        "install",
        "Install from File\u{2026}",
        true,
        Tone::Normal,
    )]));
    if let Some(s) = input.status {
        out.push(label(s, Style::Error));
    }
    if cards.is_empty() {
        out.push(label("No plugins are installed.", Style::Dim));
    }
    for c in cards {
        out.push(card_nodes(c, input));
    }
    out
}

/// What an event of the Plugins window asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PluginsAction {
    /// Turn running plugins on or off (`plugins.enabled`).
    RunPlugins(bool),
    /// Turn the members of a card on or off.
    Enable(String, bool),
    /// Restart the stopped members of a card.
    Restart(String),
    /// Revoke a member's permission (member, index into the card's
    /// permission rows).
    Revoke(String, usize),
    /// Show a member's folder.
    Folder(String),
    /// Install a package from a file.
    Install,
    /// Open or close a section.
    Section(String, bool),
    /// A setting changed.
    Setting,
}

/// The Plugins window's action for `event`.
pub(crate) fn plugins_action(event: &Event) -> Option<PluginsAction> {
    match event {
        Event::Toggled(id, on) if id == "plugins.enabled" => Some(PluginsAction::RunPlugins(*on)),
        Event::Toggled(id, on) if id.starts_with("section:") => {
            Some(PluginsAction::Section(id.clone(), *on))
        }
        Event::Toggled(id, on) => id
            .strip_prefix("enable:")
            .map(|p| PluginsAction::Enable(p.to_owned(), *on))
            .or_else(|| id.starts_with("setting:").then_some(PluginsAction::Setting)),
        Event::Pressed(id) if id == "install" => Some(PluginsAction::Install),
        Event::Pressed(id) => {
            if let Some(p) = id.strip_prefix("restart:") {
                return Some(PluginsAction::Restart(p.to_owned()));
            }
            if let Some(p) = id.strip_prefix("folder:") {
                return Some(PluginsAction::Folder(p.to_owned()));
            }
            let rest = id.strip_prefix("revoke:")?;
            let (member, i) = rest.rsplit_once(':')?;
            Some(PluginsAction::Revoke(member.to_owned(), i.parse().ok()?))
        }
        Event::Chose(id, _) | Event::Committed(id, _) if id.starts_with("setting:") => {
            Some(PluginsAction::Setting)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_core::pairing_ui::{Button, SecretString};
    use crabitty_core::plugins::{FormField, Tone as PTone};

    fn view(items: Vec<Item>) -> PageView {
        PageView {
            title: "Devices".into(),
            items,
            confirm: None,
        }
    }

    #[test]
    fn page_items_become_controls_with_ids_the_page_reads_back() {
        let v = view(vec![
            Item::Heading("Paired".into()),
            Item::Field {
                id: ItemId(3),
                label: "Name".into(),
                value: SecretString::new("box".into()),
                secret: false,
            },
            Item::Buttons(vec![
                Button::new(ItemId(7), "Pair", pairing_ui::Tone::Suggested),
                Button::new(ItemId(8), "Remove", pairing_ui::Tone::Destructive).enabled(false),
            ]),
            Item::Reveal {
                id: ItemId(9),
                label: "Code".into(),
                value: SecretString::new("ABCD-1234".into()),
            },
            Item::Row {
                title: "phone".into(),
                detail: "seen just now".into(),
                controls: vec![Item::Choice {
                    id: ItemId(1001),
                    label: "Role".into(),
                    options: vec!["viewer".into(), "owner".into()],
                    selected: 1,
                }],
            },
        ]);
        let nodes = page_nodes(&v);
        assert_eq!(nodes[0], label("Paired", Style::Heading));
        assert!(
            matches!(&nodes[1], Node::Field { id, text, .. } if id == "field-3" && text == "box")
        );
        let Node::Row(buttons) = &nodes[2] else {
            panic!("a row of buttons")
        };
        assert!(
            matches!(&buttons[0], Node::Button { id, tone: Tone::Suggested, enabled: true, .. } if id == "button-7")
        );
        assert!(matches!(
            &buttons[1],
            Node::Button {
                enabled: false,
                tone: Tone::Destructive,
                ..
            }
        ));
        assert!(
            matches!(&nodes[4], Node::Label { style: Style::Mono, selectable: true, text } if text == "ABCD-1234")
        );
        assert!(matches!(nodes.last(), Some(Node::Card(inner)) if inner.len() == 3));
        assert_eq!(
            page_action(&Event::Pressed("button-7".into())),
            Some(PageAction::Activate(ItemId(7)))
        );
        assert_eq!(
            page_action(&Event::Pressed("copy-9".into())),
            Some(PageAction::Copy(ItemId(9)))
        );
        assert_eq!(
            page_action(&Event::Edited("field-3".into(), "x".into())),
            Some(PageAction::Edit(ItemId(3), "x".into()))
        );
        assert_eq!(
            page_action(&Event::Chose("choice-1001".into(), 0)),
            Some(PageAction::Choose(ItemId(1001), 0))
        );
        assert_eq!(page_action(&Event::Pressed("button-x".into())), None);
        assert_eq!(reveal_value(&v, ItemId(9)).as_deref(), Some("ABCD-1234"));
        assert_eq!(reveal_value(&v, ItemId(3)), None);
    }

    fn who(untrusted: bool) -> Attribution {
        Attribution {
            name: "Hosts".into(),
            caption: if untrusted {
                "Unsigned plugin"
            } else {
                "Bundled plugin"
            },
            untrusted,
        }
    }

    fn row(id: &str, group: Option<&str>) -> PanelRow {
        PanelRow {
            id: id.into(),
            title: id.into(),
            detail: (id == "a").then(|| "10.0.0.1".into()),
            group: group.map(Into::into),
            badges: if id == "a" {
                vec!["prod".into()]
            } else {
                Vec::new()
            },
            tone: PTone::Normal,
        }
    }

    fn list_model() -> PanelModel {
        PanelModel {
            plugin: "dev.example.hosts".into(),
            panel: "main".into(),
            title: "Hosts".into(),
            window: None,
            content: PanelContent::List {
                rows: vec![row("a", Some("g")), row("b", None), row("c", Some("g"))],
                row_actions: vec![("ssh".into(), "Connect".into(), PTone::Accent)],
            },
            buttons: vec![("add".into(), "Add".into(), PTone::Normal)],
        }
    }

    #[test]
    fn a_list_panel_groups_rows_and_a_second_press_opens_a_row() {
        let m = list_model();
        let nodes = panel_nodes(&m, &who(true), Some("1 rows not shown"), "", None);
        assert!(matches!(
            &nodes[1],
            Node::Label {
                style: Style::Warning,
                ..
            }
        ));
        let rows: Vec<&str> = nodes
            .iter()
            .filter_map(|n| match n {
                Node::ListRow { text, .. } => Some(text.as_str()),
                Node::Label {
                    text,
                    style: Style::Heading,
                    ..
                } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            rows,
            [
                "Hosts",
                "g",
                "a \u{2014} 10.0.0.1  [prod]",
                "c",
                "Other",
                "b"
            ]
        );
        // The row action waits for a selected row.
        let actions = nodes
            .iter()
            .find(|n| {
                matches!(n, Node::Row(b)
                    if matches!(&b[0], Node::Button { id, .. } if id == "action:ssh"))
            })
            .cloned();
        assert!(
            matches!(actions, Some(Node::Row(b)) if matches!(&b[0], Node::Button { enabled: false, .. }))
        );
        let none = |_: &str| None;
        assert_eq!(
            panel_action(&m, &Event::Pressed("row:2".into()), None, &none),
            Some(PanelAction::Select(2))
        );
        assert_eq!(
            panel_action(&m, &Event::Pressed("row:2".into()), Some(2), &none),
            Some(PanelAction::Send(UiEvent::Row {
                panel: "main".into(),
                row: "c".into(),
                action: String::new()
            }))
        );
        assert_eq!(
            panel_action(&m, &Event::Pressed("action:ssh".into()), Some(0), &none),
            Some(PanelAction::Send(UiEvent::Row {
                panel: "main".into(),
                row: "a".into(),
                action: "ssh".into()
            }))
        );
        assert_eq!(
            panel_action(&m, &Event::Pressed("action:ssh".into()), None, &none),
            None
        );
        assert_eq!(
            panel_action(&m, &Event::Pressed("button:add".into()), None, &none),
            Some(PanelAction::Send(UiEvent::Button {
                panel: "main".into(),
                button: "add".into()
            }))
        );
        assert_eq!(
            panel_action(&m, &Event::Closed, None, &none),
            Some(PanelAction::Send(UiEvent::PanelClosed("main".into())))
        );
        let filtered = panel_nodes(&m, &who(false), None, "zzz", None);
        assert!(filtered.contains(&label("No rows match the search.", Style::Dim)));
    }

    #[test]
    fn a_form_submits_every_value() {
        let field = |id: &str, kind: FieldKind, value: &str| FormField {
            id: id.into(),
            label: id.into(),
            help: Some("help".into()),
            kind,
            value: value.into(),
            error: (id == "port").then(|| "Too large".into()),
        };
        let m = PanelModel {
            content: PanelContent::Form(vec![
                field("name", FieldKind::Text(false), "a"),
                field("on", FieldKind::Toggle, "false"),
                field(
                    "mode",
                    FieldKind::Choice(vec![("x".into(), "X".into()), ("y".into(), "Y".into())]),
                    "x",
                ),
                field("port", FieldKind::Integer(1, 9), "3"),
            ]),
            ..list_model()
        };
        let nodes = panel_nodes(&m, &who(false), None, "", None);
        assert!(nodes.contains(&label("Too large", Style::Error)));
        let values = |id: &str| match id {
            "name" => Some(FieldValue::Text("b".into())),
            "on" => Some(FieldValue::On(true)),
            "mode" => Some(FieldValue::Index(1)),
            _ => None,
        };
        assert_eq!(
            panel_action(&m, &Event::Pressed("button:add".into()), None, &values),
            Some(PanelAction::Send(UiEvent::Submitted {
                panel: "main".into(),
                button: "add".into(),
                values: vec![
                    ("name".into(), "b".into()),
                    ("on".into(), "true".into()),
                    ("mode".into(), "y".into()),
                    ("port".into(), "3".into()),
                ]
            }))
        );
        assert_eq!(
            file_dialog_title("Hosts (bundled plugin)", ""),
            "Hosts (bundled plugin)"
        );
        assert_eq!(
            file_dialog_title("Hosts (bundled plugin)", "Export\nnow"),
            "Hosts (bundled plugin): Export now"
        );
    }

    #[test]
    fn many_rows_are_cut_with_a_line_that_says_so() {
        let rows: Vec<PanelRow> = (0..LIST_ROWS_SHOWN + 7)
            .map(|i| row(&format!("r{i}"), None))
            .collect();
        let m = PanelModel {
            content: PanelContent::List {
                rows,
                row_actions: Vec::new(),
            },
            ..list_model()
        };
        let nodes = panel_nodes(&m, &who(false), None, "", None);
        let shown = nodes
            .iter()
            .filter(|n| matches!(n, Node::ListRow { .. }))
            .count();
        assert_eq!(shown, LIST_ROWS_SHOWN);
        assert!(nodes.contains(&label(
            "7 more rows are not shown. Type in the search field to find them.",
            Style::Dim
        )));
    }

    #[test]
    fn consent_cancel_is_the_default_and_accept_starts_disarmed() {
        use crabitty_plugin_api::Capability;
        let q = FirstUse::new(
            "A (unsigned plugin)",
            Some("unsigned".into()),
            &Capability::ClipboardRead,
        );
        let nodes = first_use_nodes(&q);
        assert_eq!(
            nodes[0],
            label(
                "Allow A (unsigned plugin)?  \u{26a0} unsigned",
                Style::Title
            )
        );
        let Some(Node::Row(b)) = nodes.last() else {
            panic!("buttons last")
        };
        assert!(
            matches!(&b[0], Node::Button { id, default: true, enabled: true, .. } if id == CANCEL)
        );
        assert!(matches!(&b[1], Node::Button { id, enabled: false, .. } if id == ACCEPT));
    }

    #[test]
    fn plugins_window_without_a_host_says_so() {
        let open = HashSet::new();
        let none = |_: &str| Vec::new();
        let no = |_: &str| false;
        let nodes = plugins_nodes(&PluginsInput {
            cards: None,
            enabled: false,
            open: &open,
            settings: &none,
            has_folder: &no,
            status: None,
        });
        assert!(matches!(&nodes[1], Node::Check { on: false, .. }));
        assert!(matches!(
            nodes.last(),
            Some(Node::Label {
                style: Style::Dim,
                ..
            })
        ));
        let nodes = plugins_nodes(&PluginsInput {
            cards: Some(&[]),
            enabled: true,
            open: &open,
            settings: &none,
            has_folder: &no,
            status: Some("Not installed"),
        });
        assert!(nodes.contains(&label("No plugins are installed.", Style::Dim)));
        assert!(nodes.contains(&label("Not installed", Style::Error)));
    }

    #[test]
    fn plugins_window_cards_and_actions() {
        use crabitty_core::plugins::{PluginState, PluginSummary};
        use crabitty_plugin_api::{Capability, PluginId};
        use crabitty_plugin_package::grants::{Grant, GrantHow};
        let mut admin = crabitty_plugin_ui::MemoryAdmin::default();
        admin
            .grants
            .plugin
            .entry(PluginId::parse("dev.example.a").unwrap())
            .or_default()
            .push(Grant {
                capability: Capability::ScrollbackRead,
                how: GrantHow::Individual,
                at: 0,
            });
        admin
            .logs
            .insert("dev.example.a".into(), vec!["one".into(), "two".into()]);
        let entries = crabitty_plugin_ui::page::entries(
            &[PluginSummary {
                id: "dev.example.a".into(),
                name: "A".into(),
                version: "1.0.0".into(),
                trust: "unsigned",
                untrusted: true,
                state: PluginState::Active,
                high_risk_active: true,
                high_risk_capability: None,
            }],
            &[],
            &admin,
        );
        let cards = crabitty_plugin_ui::page::cards(entries, &[]);
        let mut open = HashSet::new();
        open.insert(section_id("permissions", "dev.example.a"));
        let none = |_: &str| Vec::new();
        let yes = |_: &str| true;
        let nodes = plugins_nodes(&PluginsInput {
            cards: Some(&cards),
            enabled: true,
            open: &open,
            settings: &none,
            has_folder: &yes,
            status: None,
        });
        let Some(Node::Card(card)) = nodes.last() else {
            panic!("a card last")
        };
        assert!(
            matches!(&card[0], Node::Row(head) if matches!(head.last(), Some(Node::Switch { on: true, .. })))
        );
        assert!(card.contains(&label(
            "Using a high-risk capability now (the red indicator in the tab bar).",
            Style::Error
        )));
        let perms = card.iter().find_map(|n| match n {
            Node::Section {
                id, open, children, ..
            } if id == &section_id("permissions", "dev.example.a") => Some((*open, children)),
            _ => None,
        });
        let (is_open, children) = perms.expect("a permissions section");
        assert!(is_open);
        assert!(children.iter().any(|n| matches!(n, Node::Row(b) if matches!(&b[0], Node::Button { id, .. } if id == "revoke:dev.example.a:0"))));
        assert_eq!(
            plugins_action(&Event::Pressed("revoke:dev.example.a:0".into())),
            Some(PluginsAction::Revoke("dev.example.a".into(), 0))
        );
        assert_eq!(
            plugins_action(&Event::Toggled("enable:dev.example.a".into(), false)),
            Some(PluginsAction::Enable("dev.example.a".into(), false))
        );
        assert_eq!(
            plugins_action(&Event::Toggled("plugins.enabled".into(), true)),
            Some(PluginsAction::RunPlugins(true))
        );
        assert_eq!(
            plugins_action(&Event::Pressed("install".into())),
            Some(PluginsAction::Install)
        );
        assert_eq!(
            plugins_action(&Event::Pressed("folder:dev.example.a".into())),
            Some(PluginsAction::Folder("dev.example.a".into()))
        );
        assert_eq!(
            plugins_action(&Event::Committed("setting:plugin.a.x".into(), "1".into())),
            Some(PluginsAction::Setting)
        );
        // Titles a person reads carry no internal ids.
        fn titles(nodes: &[Node], out: &mut Vec<String>) {
            for n in nodes {
                match n {
                    Node::Button { title, .. } | Node::Section { title, .. } => {
                        out.push(title.clone());
                    }
                    _ => {}
                }
                match n {
                    Node::Row(c) | Node::Card(c) => titles(c, out),
                    Node::Section { children, .. } => titles(children, out),
                    _ => {}
                }
            }
        }
        let mut all = Vec::new();
        titles(&nodes, &mut all);
        assert!(
            all.iter().all(|t| !t.contains('_') && !t.contains(':')),
            "{all:?}"
        );
    }

    // Broken, this shows a setting of a plugin's card that the command
    // line or local.toml sets as a control that writes a value which never
    // takes effect, the card without the hint line the settings window
    // shows, or without the note that says why the setting does nothing.
    #[test]
    fn a_card_setting_shows_the_hint_line_and_the_note_and_is_locked_where_it_cannot_change() {
        let model =
            crabitty_core::settings::SettingsModel::build(&crabitty_config::Config::default());
        let mut row = model.row("cursor.shape").expect("a choice row").clone();
        let texts = |nodes: &[Node]| -> Vec<String> {
            nodes
                .iter()
                .filter_map(|n| match n {
                    Node::Label { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect()
        };
        let open = setting_nodes(&row);
        assert!(matches!(open[0], Node::Choice { .. }), "{open:?}");
        assert!(
            texts(&open).contains(&crabitty_core::settings::view::hint(&row)),
            "{open:?}"
        );
        row.source = ValueSource::CommandLine;
        row.note = Some("Set on the command line.".into());
        let locked = setting_nodes(&row);
        assert!(matches!(locked[0], Node::Label { .. }), "{locked:?}");
        assert!(
            texts(&locked)
                .iter()
                .any(|t| t == "Set on the command line."),
            "{locked:?}"
        );
        row.source = ValueSource::User;
        row.in_local_file = true;
        assert!(matches!(setting_nodes(&row)[0], Node::Label { .. }));
    }
}
