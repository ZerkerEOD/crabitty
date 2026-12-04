//! Plugin panels (`docs/specs/plugins.md` 6.6): a native GTK window per
//! (plugin, panel), built from the core's [`PanelModel`] after
//! [`clamp_panel`] bounded and sanitised it, like the settings window is
//! built from the settings model.
//!
//! - **Text**: a read-only `GtkTextView` in a monospace font.
//! - **List**: a search entry, then a `GtkListView` (virtualised: ten
//!   thousand rows cost ten thousand small objects, not widgets) of group
//!   headings and rows (title, detail, up to four badges drawn as pills,
//!   tone). A row's widgets are made once per recycled list item and only
//!   refilled when it is bound. A cut title or detail shows in full as the
//!   row's tooltip. An empty list says so in one line. Enter or a double
//!   click sends a row event without an action; the row-action buttons
//!   under the list act on the selected row.
//! - **Form**: the settings screen's widgets (entry, password entry,
//!   multi-line text, switch, spin button, drop-down) with help and
//!   validation text; every button submits all values.
//!
//! Every panel names its plugin in host text above the content (its name
//! as the heading, its trust caption beneath, in the warning tone for an
//! untrusted plugin) and in the window title; nothing a plugin sends is
//! markup. Colours come from the terminal theme and the window style
//! (`window_style.rs`, the style sheet of all our windows). A new model
//! for an open panel replaces its content in the same window (the seam
//! sends whole models). Closing by the user sends `PanelClosed`; closing
//! by the plugin does not.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};

use crabitty_core::plugin_ui::{
    self, Attribution, clamp_panel, filter_rows, group_rows, panel_window_title,
};
use crabitty_core::plugins::{FieldKind, PanelContent, PanelModel, PanelRow, Tone, UiEvent};
use gtk4::prelude::*;
use gtk4::{gio, glib};

use super::app::App;

pub(crate) use super::window_style as style;

/// Where panel events go (the process's bridge; a test double in tests).
pub(crate) type EventSink = Rc<dyn Fn(&str, UiEvent)>;

/// The open panels of the process.
#[derive(Default)]
pub(crate) struct Panels {
    open: HashMap<(String, String), Rc<PanelWindow>>,
}

impl std::fmt::Debug for Panels {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Panels")
            .field("open", &self.open.len())
            .finish()
    }
}

impl Panels {
    /// The open panel of `plugin` with id `panel`.
    pub(crate) fn get(&self, plugin: &str, panel: &str) -> Option<Rc<PanelWindow>> {
        self.open
            .get(&(plugin.to_owned(), panel.to_owned()))
            .cloned()
    }

    /// Closes every panel (shutdown).
    pub(crate) fn close_all(&mut self) {
        for (_, w) in self.open.drain() {
            w.window.destroy();
        }
    }
}

/// Opens or replaces a panel. `who` is the host's attribution of the
/// plugin.
pub(crate) fn show(
    app: &Rc<App>,
    model: &PanelModel,
    who: &Attribution,
    sink: EventSink,
) -> Rc<PanelWindow> {
    let (model, cuts) = clamp_panel(model);
    // The first window of ours installs the style sheet; later ones pick
    // up a theme changed meanwhile.
    style::ensure_for(app);
    let key = (model.plugin.clone(), model.panel.clone());
    let existing = app.panels.borrow().open.get(&key).cloned();
    let panel = match existing {
        Some(p) => p,
        None => {
            let p = PanelWindow::new(app, &model, sink);
            app.panels.borrow_mut().open.insert(key, p.clone());
            p
        }
    };
    panel.fill(&model, who, cuts.note());
    panel.window.present();
    panel
}

/// Closes a panel the plugin closed (no event goes back).
pub(crate) fn close(app: &App, plugin: &str, panel: &str) {
    let w = app
        .panels
        .borrow_mut()
        .open
        .remove(&(plugin.to_owned(), panel.to_owned()));
    if let Some(w) = w {
        w.window.destroy();
    }
}

/// One item of a list panel's view.
#[derive(Clone, Debug)]
enum Item {
    Header(String),
    Row(usize),
}

/// A form field's widget.
enum FieldWidget {
    Entry(gtk4::Entry),
    Password(gtk4::PasswordEntry),
    Lines(gtk4::TextView),
    Toggle(gtk4::Switch),
    Number(gtk4::SpinButton),
    Choice(gtk4::DropDown, Vec<String>),
}

impl FieldWidget {
    fn value(&self) -> String {
        match self {
            Self::Entry(e) => e.text().to_string(),
            Self::Password(e) => e.text().to_string(),
            Self::Lines(t) => {
                let b = t.buffer();
                b.text(&b.start_iter(), &b.end_iter(), false).to_string()
            }
            Self::Toggle(s) => s.is_active().to_string(),
            Self::Number(s) => (s.value().round() as i64).to_string(),
            Self::Choice(d, values) => values
                .get(d.selected() as usize)
                .cloned()
                .unwrap_or_default(),
        }
    }
}

/// One panel window.
pub(crate) struct PanelWindow {
    pub(crate) window: gtk4::Window,
    plugin: String,
    sink: EventSink,
    state: RefCell<PanelState>,
}

#[derive(Default)]
struct PanelState {
    panel: String,
    rows: Vec<PanelRow>,
    store: Option<gio::ListStore>,
    selection: Option<gtk4::SingleSelection>,
    /// The empty-list line and the list it stands in for.
    empty: Option<(gtk4::Label, gtk4::ScrolledWindow)>,
    fields: Vec<(String, FieldWidget)>,
}

impl PanelWindow {
    fn new(app: &Rc<App>, model: &PanelModel, sink: EventSink) -> Rc<Self> {
        let window = gtk4::Window::builder()
            .default_width(620)
            .default_height(440)
            .build();
        window.set_widget_name("plugin-panel");
        window.add_css_class(style::WINDOW_CLASS);
        let p = Rc::new(Self {
            window,
            plugin: model.plugin.clone(),
            sink,
            state: RefCell::new(PanelState::default()),
        });
        let weak_app: Weak<App> = Rc::downgrade(app);
        let weak: Weak<Self> = Rc::downgrade(&p);
        p.window.connect_close_request(move |_| {
            if let Some(p) = weak.upgrade() {
                let panel = p.state.borrow().panel.clone();
                if let Some(a) = weak_app.upgrade() {
                    a.panels
                        .borrow_mut()
                        .open
                        .remove(&(p.plugin.clone(), panel.clone()));
                }
                (p.sink)(&p.plugin, UiEvent::PanelClosed(panel));
            }
            glib::Propagation::Proceed
        });
        p
    }

    fn send(&self, event: UiEvent) {
        (self.sink)(&self.plugin, event);
    }

    /// Builds the window's content from a clamped model.
    fn fill(self: &Rc<Self>, model: &PanelModel, who: &Attribution, note: Option<String>) {
        let title = panel_window_title(&model.title, &who.name);
        self.window.set_title(Some(&title));
        {
            let mut st = self.state.borrow_mut();
            *st = PanelState {
                panel: model.panel.clone(),
                ..PanelState::default()
            };
        }
        let outer = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
        outer.set_margin_top(16);
        outer.set_margin_bottom(16);
        outer.set_margin_start(18);
        outer.set_margin_end(18);
        outer.append(&heading(who));
        let content: gtk4::Widget = match &model.content {
            PanelContent::Text(t) => text_view(t),
            PanelContent::List { rows, row_actions } => self.list_view(rows, row_actions),
            PanelContent::Form(fields) => self.form_view(fields),
        };
        content.set_vexpand(true);
        outer.append(&content);
        if let Some(n) = note {
            let l = gtk4::Label::new(Some(&n));
            l.set_widget_name("panel-note");
            l.set_xalign(0.0);
            l.set_wrap(true);
            l.add_css_class("dim-label");
            outer.append(&l);
        }
        if !model.buttons.is_empty() {
            let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
            row.set_halign(gtk4::Align::End);
            row.set_margin_top(2);
            let form = matches!(model.content, PanelContent::Form(_));
            for (id, label, tone) in &model.buttons {
                let b = gtk4::Button::with_label(label);
                b.set_widget_name(&format!("button:{id}"));
                button_tone(&b, *tone);
                let weak = Rc::downgrade(self);
                let id = id.clone();
                b.connect_clicked(move |_| {
                    let Some(p) = weak.upgrade() else {
                        return;
                    };
                    let st = p.state.borrow();
                    let panel = st.panel.clone();
                    let event = if form {
                        UiEvent::Submitted {
                            panel,
                            button: id.clone(),
                            values: st
                                .fields
                                .iter()
                                .map(|(f, w)| (f.clone(), w.value()))
                                .collect(),
                        }
                    } else {
                        UiEvent::Button {
                            panel,
                            button: id.clone(),
                        }
                    };
                    drop(st);
                    p.send(event);
                });
                row.append(&b);
            }
            outer.append(&row);
        }
        self.window.set_child(Some(&outer));
    }

    fn list_view(
        self: &Rc<Self>,
        rows: &[PanelRow],
        actions: &[(String, String, Tone)],
    ) -> gtk4::Widget {
        let store = gio::ListStore::new::<glib::BoxedAnyObject>();
        let selection = gtk4::SingleSelection::new(Some(store.clone()));
        selection.set_autoselect(false);
        selection.set_can_unselect(true);
        let factory = gtk4::SignalListItemFactory::new();
        factory.connect_setup(|_, obj| {
            if let Some(item) = obj.downcast_ref::<gtk4::ListItem>() {
                item.set_child(Some(&row_widgets()));
            }
        });
        let weak = Rc::downgrade(self);
        factory.connect_bind(move |_, obj| {
            let (Some(item), Some(p)) = (obj.downcast_ref::<gtk4::ListItem>(), weak.upgrade())
            else {
                return;
            };
            let Some(entry) = item
                .item()
                .and_then(|o| o.downcast::<glib::BoxedAnyObject>().ok())
            else {
                return;
            };
            let Some(w) = item.child().as_ref().and_then(RowParts::of) else {
                return;
            };
            let it = entry.borrow::<Item>().clone();
            match it {
                Item::Header(h) => {
                    item.set_selectable(false);
                    item.set_activatable(false);
                    w.show_group(&h);
                }
                Item::Row(i) => {
                    let st = p.state.borrow();
                    let Some(r) = st.rows.get(i) else {
                        return;
                    };
                    item.set_selectable(true);
                    item.set_activatable(true);
                    w.show_row(r);
                }
            }
        });
        let view = gtk4::ListView::new(Some(selection.clone()), Some(factory));
        view.set_widget_name("panel-list");
        let weak = Rc::downgrade(self);
        view.connect_activate(move |_, pos| {
            if let Some(p) = weak.upgrade()
                && let Some(row) = p.row_at(pos)
            {
                let panel = p.state.borrow().panel.clone();
                p.send(UiEvent::Row {
                    panel,
                    row,
                    action: String::new(),
                });
            }
        });
        let scroll = gtk4::ScrolledWindow::builder()
            .child(&view)
            .vexpand(true)
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .build();
        card(&scroll);
        let empty = gtk4::Label::new(None);
        empty.set_widget_name("panel-empty");
        empty.add_css_class("panel-empty");
        empty.set_vexpand(true);
        empty.set_halign(gtk4::Align::Center);
        empty.set_valign(gtk4::Align::Center);
        empty.set_justify(gtk4::Justification::Center);
        empty.set_visible(false);
        let search = gtk4::SearchEntry::new();
        search.set_widget_name("panel-search");
        search.set_placeholder_text(Some("Filter"));
        {
            let mut st = self.state.borrow_mut();
            st.rows = rows.to_vec();
            st.store = Some(store);
            st.selection = Some(selection.clone());
            st.empty = Some((empty.clone(), scroll.clone()));
        }
        self.refilter("");
        let weak = Rc::downgrade(self);
        search.connect_search_changed(move |s| {
            if let Some(p) = weak.upgrade() {
                p.refilter(&s.text());
            }
        });
        let col = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
        col.append(&search);
        col.append(&scroll);
        col.append(&empty);
        if !actions.is_empty() {
            let bar = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
            for (id, label, tone) in actions {
                let b = gtk4::Button::with_label(label);
                b.set_widget_name(&format!("row-action:{id}"));
                button_tone(&b, *tone);
                b.set_sensitive(false);
                let weak = Rc::downgrade(self);
                let id = id.clone();
                b.connect_clicked(move |_| {
                    let Some(p) = weak.upgrade() else {
                        return;
                    };
                    let sel = p.state.borrow().selection.as_ref().map(|s| s.selected());
                    if let Some(row) = sel.and_then(|pos| p.row_at(pos)) {
                        let panel = p.state.borrow().panel.clone();
                        p.send(UiEvent::Row {
                            panel,
                            row,
                            action: id.clone(),
                        });
                    }
                });
                let weak = Rc::downgrade(self);
                let button = b.clone();
                selection.connect_selected_notify(move |s| {
                    let ok = weak
                        .upgrade()
                        .is_some_and(|p| p.row_at(s.selected()).is_some());
                    button.set_sensitive(ok);
                });
                bar.append(&b);
            }
            col.append(&bar);
        }
        col.upcast()
    }

    /// The row id at a view position (`None` for a heading).
    fn row_at(&self, pos: u32) -> Option<String> {
        let st = self.state.borrow();
        let obj = st.store.as_ref()?.item(pos)?;
        let entry = obj.downcast::<glib::BoxedAnyObject>().ok()?;
        let item = entry.borrow::<Item>().clone();
        match item {
            Item::Row(i) => st.rows.get(i).map(|r| r.id.clone()),
            Item::Header(_) => None,
        }
    }

    /// Fills the list with the rows matching `query`, under their group
    /// headings.
    fn refilter(&self, query: &str) {
        let (store, items) = {
            let st = self.state.borrow();
            let Some(store) = st.store.clone() else {
                return;
            };
            let shown = filter_rows(&st.rows, query);
            let mut items: Vec<glib::BoxedAnyObject> = Vec::with_capacity(shown.len() + 8);
            let groups = group_rows(&st.rows, &shown);
            // Rows without a group get a heading of their own when other
            // rows have one, so they do not look like the last group's.
            let any = groups.iter().any(|(g, _)| g.is_some());
            for (group, rows) in groups {
                if let Some(g) = group.or_else(|| any.then(|| "Other".to_owned())) {
                    items.push(glib::BoxedAnyObject::new(Item::Header(g)));
                }
                items.extend(
                    rows.into_iter()
                        .map(|i| glib::BoxedAnyObject::new(Item::Row(i))),
                );
            }
            (store, items)
        };
        let none = items.is_empty();
        store.splice(0, store.n_items(), &items);
        let empty = self.state.borrow().empty.clone();
        if let Some((label, list)) = empty {
            label.set_text(empty_text(query));
            label.set_visible(none);
            list.set_visible(!none);
        }
    }

    fn form_view(self: &Rc<Self>, fields: &[crabitty_core::plugins::FormField]) -> gtk4::Widget {
        let grid = gtk4::Grid::new();
        grid.set_row_spacing(10);
        grid.set_column_spacing(14);
        let mut widgets = Vec::new();
        for (y, f) in (0i32..).zip(fields) {
            let label = gtk4::Label::new(Some(&f.label));
            label.set_xalign(1.0);
            label.set_valign(gtk4::Align::Start);
            label.set_margin_top(6);
            grid.attach(&label, 0, y, 1, 1);
            let (widget, w): (gtk4::Widget, FieldWidget) = match &f.kind {
                FieldKind::Text(true) => {
                    let e = gtk4::PasswordEntry::new();
                    e.set_show_peek_icon(true);
                    e.set_text(&f.value);
                    (e.clone().upcast(), FieldWidget::Password(e))
                }
                FieldKind::Text(false) => {
                    let e = gtk4::Entry::new();
                    e.set_text(&f.value);
                    (e.clone().upcast(), FieldWidget::Entry(e))
                }
                FieldKind::Multiline => {
                    let t = gtk4::TextView::new();
                    t.buffer().set_text(&f.value);
                    t.set_monospace(true);
                    t.add_css_class("panel-field");
                    t.set_top_margin(6);
                    t.set_bottom_margin(6);
                    t.set_left_margin(8);
                    t.set_right_margin(8);
                    let s = gtk4::ScrolledWindow::builder()
                        .child(&t)
                        .min_content_height(80)
                        .build();
                    (s.upcast(), FieldWidget::Lines(t))
                }
                FieldKind::Toggle => {
                    let s = gtk4::Switch::new();
                    s.set_halign(gtk4::Align::Start);
                    s.set_active(f.value == "true");
                    (s.clone().upcast(), FieldWidget::Toggle(s))
                }
                FieldKind::Integer(min, max) => {
                    let s = gtk4::SpinButton::with_range(*min as f64, *max as f64, 1.0);
                    s.set_digits(0);
                    s.set_value(f.value.parse::<f64>().unwrap_or(*min as f64));
                    s.set_halign(gtk4::Align::Start);
                    (s.clone().upcast(), FieldWidget::Number(s))
                }
                FieldKind::Choice(choices) => {
                    let labels: Vec<&str> = choices.iter().map(|(_, l)| l.as_str()).collect();
                    let d = gtk4::DropDown::from_strings(&labels);
                    if let Some(i) = choices.iter().position(|(v, _)| *v == f.value) {
                        d.set_selected(i as u32);
                    }
                    d.set_halign(gtk4::Align::Start);
                    let values = choices.iter().map(|(v, _)| v.clone()).collect();
                    (d.clone().upcast(), FieldWidget::Choice(d, values))
                }
            };
            widget.set_widget_name(&format!("field:{}", f.id));
            widget.set_hexpand(true);
            let col = gtk4::Box::new(gtk4::Orientation::Vertical, 3);
            col.append(&widget);
            if let Some(h) = &f.help {
                let l = gtk4::Label::new(Some(h));
                l.set_xalign(0.0);
                l.set_wrap(true);
                l.add_css_class("dim-label");
                col.append(&l);
            }
            if let Some(e) = &f.error {
                let l = gtk4::Label::new(Some(e));
                l.set_xalign(0.0);
                l.set_wrap(true);
                l.add_css_class("error");
                col.append(&l);
            }
            grid.attach(&col, 1, y, 1, 1);
            widgets.push((f.id.clone(), w));
        }
        self.state.borrow_mut().fields = widgets;
        gtk4::ScrolledWindow::builder()
            .child(&grid)
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .vexpand(true)
            .build()
            .upcast()
    }

    // ------------------------------------------------------------ tests

    /// The heading: the plugin's name.
    pub(crate) fn attribution_text(&self) -> String {
        named_label_text(&self.window, "panel-who")
    }

    /// The trust caption under the heading, and whether it is drawn as a
    /// warning.
    pub(crate) fn caption(&self) -> (String, bool) {
        let warns = self
            .widget("panel-caption")
            .is_some_and(|w| w.has_css_class("untrusted"));
        (named_label_text(&self.window, "panel-caption"), warns)
    }

    /// Whether the panel is drawn with the theme's style sheet.
    pub(crate) fn styled(&self) -> bool {
        self.window.has_css_class(style::WINDOW_CLASS) && style::installed().is_some()
    }

    /// The empty-list line, when shown.
    pub(crate) fn empty_text(&self) -> Option<String> {
        self.widget("panel-empty")
            .filter(|w| w.is_visible())
            .and_then(|w| w.downcast::<gtk4::Label>().ok())
            .map(|l| l.text().to_string())
    }

    /// The list rows bound to widgets now: (title, shown badge widgets,
    /// the tooltip a cut row shows), group headings as `#title`.
    pub(crate) fn bound_rows(&self) -> Vec<(String, Vec<String>, Option<String>)> {
        let mut out = Vec::new();
        if let Some(list) = self.widget("panel-list") {
            collect_rows(&list, &mut out);
        }
        out
    }

    /// The items the list shows: `#heading` or row ids.
    pub(crate) fn list_items(&self) -> Vec<String> {
        let st = self.state.borrow();
        let Some(store) = st.store.as_ref() else {
            return Vec::new();
        };
        (0..store.n_items())
            .filter_map(|i| store.item(i))
            .filter_map(|o| o.downcast::<glib::BoxedAnyObject>().ok())
            .map(|e| match &*e.borrow::<Item>() {
                Item::Header(h) => format!("#{h}"),
                Item::Row(i) => st.rows.get(*i).map(|r| r.id.clone()).unwrap_or_default(),
            })
            .collect()
    }

    /// The rows of the list shown now, as the plugin sent them (tests).
    pub(crate) fn rows(&self) -> Vec<PanelRow> {
        self.state.borrow().rows.clone()
    }

    /// Selects the view position of row `id` (tests).
    pub(crate) fn select_row(&self, id: &str) -> Option<u32> {
        let pos = self.list_items().iter().position(|r| r == id)? as u32;
        let sel = self.state.borrow().selection.clone()?;
        sel.set_selected(pos);
        Some(pos)
    }

    /// Activates the view position (as Enter or a double click would).
    pub(crate) fn activate(&self, pos: u32) {
        if let Some(v) = super::settings_ui::find_named(self.window.upcast_ref(), "panel-list")
            .and_then(|w| w.downcast::<gtk4::ListView>().ok())
        {
            v.emit_by_name::<()>("activate", &[&pos]);
        }
    }

    /// A widget by name (tests).
    pub(crate) fn widget(&self, name: &str) -> Option<gtk4::Widget> {
        super::settings_ui::find_named(self.window.upcast_ref(), name)
    }

    /// The panel's shown title.
    pub(crate) fn title(&self) -> String {
        self.window
            .title()
            .map(|t| t.to_string())
            .unwrap_or_default()
    }
}

fn named_label_text(window: &gtk4::Window, name: &str) -> String {
    super::settings_ui::find_named(window.upcast_ref(), name)
        .and_then(|w| w.downcast::<gtk4::Label>().ok())
        .map(|l| l.text().to_string())
        .unwrap_or_default()
}

/// The host's line naming the plugin, with its badge: never plugin text.
/// (The plugin dialogs' header.)
pub(crate) fn attribution_bar(who: &str, badge: Option<&str>) -> gtk4::Widget {
    let bar = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    let l = gtk4::Label::new(Some(who));
    l.set_widget_name("panel-who");
    l.set_xalign(0.0);
    l.add_css_class("heading");
    bar.append(&l);
    if let Some(b) = badge {
        let badge = gtk4::Label::new(Some(&format!("\u{26a0} {b}")));
        badge.set_widget_name("panel-badge");
        badge.add_css_class("warning");
        bar.append(&badge);
    }
    bar.upcast()
}

/// A panel's heading: the plugin's name, its trust caption beneath (a
/// warning for an untrusted plugin). Host text only.
fn heading(who: &Attribution) -> gtk4::Widget {
    let bar = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
    bar.set_margin_bottom(2);
    let name = gtk4::Label::new(Some(&who.name));
    name.set_widget_name("panel-who");
    name.set_xalign(0.0);
    name.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    name.add_css_class("panel-heading");
    let caption = gtk4::Label::new(Some(who.caption));
    caption.set_widget_name("panel-caption");
    caption.set_xalign(0.0);
    caption.add_css_class("panel-caption");
    if who.untrusted {
        caption.add_css_class("untrusted");
    }
    bar.append(&name);
    bar.append(&caption);
    bar.upcast()
}

/// The line an empty list shows.
fn empty_text(query: &str) -> &'static str {
    if query.trim().is_empty() {
        "Nothing to show yet"
    } else {
        "No rows match the filter"
    }
}

const TONES: [&str; 3] = ["tone-accent", "tone-warning", "tone-error"];

fn set_tone(w: &impl IsA<gtk4::Widget>, tone: Tone) {
    for c in TONES {
        w.remove_css_class(c);
    }
    let class = match tone {
        Tone::Normal => return,
        Tone::Accent => TONES[0],
        Tone::Warning => TONES[1],
        Tone::Error => TONES[2],
    };
    w.add_css_class(class);
}

/// A list item's widgets, made once per item the view recycles: the
/// title and up to [`plugin_ui::limits::BADGES`] badge pills on one line,
/// the detail beneath.
fn row_widgets() -> gtk4::Widget {
    let root = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
    root.add_css_class("panel-row");
    root.set_margin_start(12);
    root.set_margin_end(12);
    let top = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    let title = gtk4::Label::new(None);
    title.set_xalign(0.0);
    title.set_hexpand(true);
    title.set_width_chars(12);
    title.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    let pills = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
    pills.set_valign(gtk4::Align::Center);
    for _ in 0..plugin_ui::limits::BADGES {
        let pill = gtk4::Label::new(None);
        pill.add_css_class("panel-pill");
        pill.set_visible(false);
        pills.append(&pill);
    }
    top.append(&title);
    top.append(&pills);
    let detail = gtk4::Label::new(None);
    detail.set_xalign(0.0);
    detail.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    detail.add_css_class("panel-row-detail");
    root.append(&top);
    root.append(&detail);
    root.set_has_tooltip(true);
    root.connect_query_tooltip(|w, _, _, _, tip| {
        match RowParts::of(w.upcast_ref()).and_then(|p| p.cut_text()) {
            Some(t) => {
                tip.set_text(Some(&t));
                true
            }
            None => false,
        }
    });
    root.upcast()
}

/// The widgets of [`row_widgets`].
struct RowParts {
    root: gtk4::Box,
    title: gtk4::Label,
    pills: gtk4::Box,
    detail: gtk4::Label,
}

impl RowParts {
    fn of(w: &gtk4::Widget) -> Option<Self> {
        let root = w.clone().downcast::<gtk4::Box>().ok()?;
        let top = root.first_child()?.downcast::<gtk4::Box>().ok()?;
        Some(Self {
            title: top.first_child()?.downcast().ok()?,
            pills: top.last_child()?.downcast().ok()?,
            detail: root.last_child()?.downcast().ok()?,
            root,
        })
    }

    fn pill_labels(&self) -> impl Iterator<Item = gtk4::Label> {
        let mut next = self.pills.first_child();
        std::iter::from_fn(move || {
            let w = next.take()?;
            next = w.next_sibling();
            w.downcast::<gtk4::Label>().ok()
        })
    }

    fn show_group(&self, heading: &str) {
        self.root.set_margin_top(14);
        self.root.set_margin_bottom(4);
        self.title.set_text(heading);
        set_tone(&self.title, Tone::Normal);
        self.title.add_css_class("panel-group");
        self.pills.set_visible(false);
        self.detail.set_visible(false);
    }

    fn show_row(&self, r: &PanelRow) {
        self.root.set_margin_top(8);
        self.root.set_margin_bottom(8);
        self.title.remove_css_class("panel-group");
        self.title.set_text(&r.title);
        set_tone(&self.title, r.tone);
        for (i, pill) in self.pill_labels().enumerate() {
            match r.badges.get(i) {
                Some(b) => {
                    pill.set_text(b);
                    set_tone(&pill, r.tone);
                    pill.set_visible(true);
                }
                None => pill.set_visible(false),
            }
        }
        self.pills.set_visible(!r.badges.is_empty());
        self.detail.set_text(r.detail.as_deref().unwrap_or(""));
        self.detail.set_visible(r.detail.is_some());
    }

    /// The full title and detail when either is cut on screen.
    fn cut_text(&self) -> Option<String> {
        let detail = self.detail.is_visible();
        let cut =
            self.title.layout().is_ellipsized() || (detail && self.detail.layout().is_ellipsized());
        cut.then(|| {
            if detail {
                format!("{}\n{}", self.title.text(), self.detail.text())
            } else {
                self.title.text().to_string()
            }
        })
    }
}

fn collect_rows(w: &gtk4::Widget, out: &mut Vec<(String, Vec<String>, Option<String>)>) {
    if w.has_css_class("panel-row")
        && let Some(p) = RowParts::of(w)
    {
        if !w.is_visible() || !w.is_mapped() {
            return;
        }
        let title = p.title.text().to_string();
        if p.title.has_css_class("panel-group") {
            out.push((format!("#{title}"), Vec::new(), None));
        } else {
            let pills = p
                .pill_labels()
                .filter(|l| l.is_visible())
                .map(|l| l.text().to_string())
                .collect();
            out.push((title, pills, p.cut_text()));
        }
        return;
    }
    let mut child = w.first_child();
    while let Some(c) = child {
        collect_rows(&c, out);
        child = c.next_sibling();
    }
}

fn text_view(text: &str) -> gtk4::Widget {
    let view = gtk4::TextView::new();
    view.set_widget_name("panel-text");
    view.set_editable(false);
    view.set_cursor_visible(false);
    view.set_monospace(true);
    view.set_wrap_mode(gtk4::WrapMode::None);
    view.set_top_margin(10);
    view.set_bottom_margin(10);
    view.set_left_margin(12);
    view.set_right_margin(12);
    view.buffer().set_text(text);
    let scroll = gtk4::ScrolledWindow::builder()
        .child(&view)
        .vexpand(true)
        .build();
    card(&scroll);
    scroll.upcast()
}

/// Draws a scrolled list or text as a card: a lifted surface with a
/// hairline border, its content clipped to the rounded corners.
fn card(scroll: &gtk4::ScrolledWindow) {
    scroll.add_css_class(style::CARD_CLASS);
    scroll.set_overflow(gtk4::Overflow::Hidden);
}

fn button_tone(b: &gtk4::Button, tone: Tone) {
    match tone {
        Tone::Accent => b.add_css_class("suggested-action"),
        Tone::Error => b.add_css_class("destructive-action"),
        Tone::Normal | Tone::Warning => {}
    }
}

/// The plugin's attribution as the process knows it.
pub(crate) fn who(app: &App, plugin: &str) -> Attribution {
    let summary = app
        .instance
        .borrow()
        .process_state()
        .with_plugin_bridge(|b| b.contributions())
        .and_then(|c| c.plugins.iter().find(|s| s.id == plugin).cloned());
    plugin_ui::attribution_parts(summary.as_ref(), plugin)
}
