//! Plugin panels (`docs/specs/plugins.md` 6.6): a native GTK window per
//! (plugin, panel), built from the core's [`PanelModel`] after
//! [`clamp_panel`] bounded and sanitised it, like the settings window is
//! built from the settings model.
//!
//! - **Text**: a read-only `GtkTextView` in a monospace font.
//! - **List**: a search entry, then a `GtkListView` (virtualised: ten
//!   thousand rows cost ten thousand small objects, not widgets) of group
//!   headings and rows (title, detail, badges, tone). Enter or a double
//!   click sends a row event without an action; the row-action buttons
//!   under the list act on the selected row.
//! - **Form**: the settings screen's widgets (entry, password entry,
//!   multi-line text, switch, spin button, drop-down) with help and
//!   validation text; every button submits all values.
//!
//! Every panel names its plugin in host text above the content and in the
//! window title, with the trust badge of an untrusted plugin; nothing a
//! plugin sends is markup. A new model for an open panel replaces its
//! content in the same window (the seam sends whole models). Closing by
//! the user sends `PanelClosed`; closing by the plugin does not.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};

use gtk4::prelude::*;
use gtk4::{gio, glib};
use hermitty_core::plugin_ui::{self, clamp_panel, filter_rows, group_rows};
use hermitty_core::plugins::{FieldKind, PanelContent, PanelModel, PanelRow, Tone, UiEvent};

use super::app::App;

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
/// plugin, `badge` its trust badge when untrusted.
pub(crate) fn show(
    app: &Rc<App>,
    model: &PanelModel,
    who: &str,
    badge: Option<&str>,
    sink: EventSink,
) -> Rc<PanelWindow> {
    let (model, cuts) = clamp_panel(model);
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
    panel.fill(&model, who, badge, cuts.note());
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
    fields: Vec<(String, FieldWidget)>,
}

impl PanelWindow {
    fn new(app: &Rc<App>, model: &PanelModel, sink: EventSink) -> Rc<Self> {
        let window = gtk4::Window::builder()
            .default_width(620)
            .default_height(440)
            .build();
        window.set_widget_name("plugin-panel");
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
    fn fill(
        self: &Rc<Self>,
        model: &PanelModel,
        who: &str,
        badge: Option<&str>,
        note: Option<String>,
    ) {
        let title = if model.title.is_empty() {
            who.to_owned()
        } else {
            format!("{} \u{2014} {who}", model.title)
        };
        self.window.set_title(Some(&title));
        {
            let mut st = self.state.borrow_mut();
            *st = PanelState {
                panel: model.panel.clone(),
                ..PanelState::default()
            };
        }
        let outer = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        outer.set_margin_top(8);
        outer.set_margin_bottom(8);
        outer.set_margin_start(10);
        outer.set_margin_end(10);
        outer.append(&attribution_bar(who, badge));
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
            let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
            row.set_halign(gtk4::Align::End);
            let form = matches!(model.content, PanelContent::Form(_));
            for (id, label, tone) in &model.buttons {
                let b = gtk4::Button::with_label(label);
                b.set_widget_name(&format!("button:{id}"));
                tone_class(&b, *tone, true);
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
            let Some(item) = obj.downcast_ref::<gtk4::ListItem>() else {
                return;
            };
            let b = gtk4::Box::new(gtk4::Orientation::Vertical, 1);
            b.set_margin_top(3);
            b.set_margin_bottom(3);
            b.set_margin_start(4);
            let top = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
            let title = gtk4::Label::new(None);
            title.set_xalign(0.0);
            title.set_hexpand(true);
            title.set_ellipsize(gtk4::pango::EllipsizeMode::End);
            let badges = gtk4::Label::new(None);
            badges.add_css_class("dim-label");
            badges.set_ellipsize(gtk4::pango::EllipsizeMode::End);
            badges.set_max_width_chars(28);
            title.set_width_chars(12);
            top.append(&title);
            top.append(&badges);
            let detail = gtk4::Label::new(None);
            detail.set_xalign(0.0);
            detail.set_ellipsize(gtk4::pango::EllipsizeMode::End);
            detail.add_css_class("dim-label");
            b.append(&top);
            b.append(&detail);
            item.set_child(Some(&b));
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
            let Some(b) = item.child().and_then(|c| c.downcast::<gtk4::Box>().ok()) else {
                return;
            };
            let Some(top) = b.first_child().and_then(|c| c.downcast::<gtk4::Box>().ok()) else {
                return;
            };
            let title = top
                .first_child()
                .and_then(|c| c.downcast::<gtk4::Label>().ok());
            let badges = top
                .last_child()
                .and_then(|c| c.downcast::<gtk4::Label>().ok());
            let detail = b
                .last_child()
                .and_then(|c| c.downcast::<gtk4::Label>().ok());
            let (Some(title), Some(badges), Some(detail)) = (title, badges, detail) else {
                return;
            };
            for c in ["heading", "error", "warning", "accent", "success"] {
                title.remove_css_class(c);
            }
            let it = entry.borrow::<Item>().clone();
            match it {
                Item::Header(h) => {
                    title.set_text(&h);
                    title.add_css_class("heading");
                    item.set_selectable(false);
                    item.set_activatable(false);
                    badges.set_text("");
                    detail.set_visible(false);
                }
                Item::Row(i) => {
                    let st = p.state.borrow();
                    let Some(r) = st.rows.get(i) else {
                        return;
                    };
                    item.set_selectable(true);
                    item.set_activatable(true);
                    title.set_text(&r.title);
                    tone_class(&title, r.tone, false);
                    badges.set_text(
                        &r.badges
                            .iter()
                            .map(|b| format!("[{b}]"))
                            .collect::<Vec<_>>()
                            .join(" "),
                    );
                    detail.set_text(r.detail.as_deref().unwrap_or(""));
                    detail.set_visible(r.detail.is_some());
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
        let search = gtk4::SearchEntry::new();
        search.set_widget_name("panel-search");
        search.set_placeholder_text(Some("Filter"));
        {
            let mut st = self.state.borrow_mut();
            st.rows = rows.to_vec();
            st.store = Some(store);
            st.selection = Some(selection.clone());
        }
        self.refilter("");
        let weak = Rc::downgrade(self);
        search.connect_search_changed(move |s| {
            if let Some(p) = weak.upgrade() {
                p.refilter(&s.text());
            }
        });
        let col = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        col.append(&search);
        col.append(&scroll);
        if !actions.is_empty() {
            let bar = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
            for (id, label, tone) in actions {
                let b = gtk4::Button::with_label(label);
                b.set_widget_name(&format!("row-action:{id}"));
                tone_class(&b, *tone, true);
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
        store.splice(0, store.n_items(), &items);
    }

    fn form_view(self: &Rc<Self>, fields: &[hermitty_core::plugins::FormField]) -> gtk4::Widget {
        let grid = gtk4::Grid::new();
        grid.set_row_spacing(4);
        grid.set_column_spacing(12);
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
            let col = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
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

    /// Text of the attribution line.
    pub(crate) fn attribution_text(&self) -> String {
        named_label_text(&self.window, "panel-who")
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

fn text_view(text: &str) -> gtk4::Widget {
    let view = gtk4::TextView::new();
    view.set_widget_name("panel-text");
    view.set_editable(false);
    view.set_cursor_visible(false);
    view.set_monospace(true);
    view.set_wrap_mode(gtk4::WrapMode::None);
    view.buffer().set_text(text);
    gtk4::ScrolledWindow::builder()
        .child(&view)
        .vexpand(true)
        .build()
        .upcast()
}

fn tone_class(w: &impl IsA<gtk4::Widget>, tone: Tone, button: bool) {
    let class = match (tone, button) {
        (Tone::Normal, _) => return,
        (Tone::Accent, true) => "suggested-action",
        (Tone::Error, true) => "destructive-action",
        (Tone::Warning, true) => return,
        (Tone::Accent, false) => "accent",
        (Tone::Warning, false) => "warning",
        (Tone::Error, false) => "error",
    };
    w.add_css_class(class);
}

/// The plugin's attribution and badge as the process knows them.
pub(crate) fn who(app: &App, plugin: &str) -> (String, Option<String>) {
    let summary = app
        .instance
        .borrow()
        .process_state()
        .with_plugin_bridge(|b| b.contributions())
        .and_then(|c| c.plugins.iter().find(|s| s.id == plugin).cloned());
    (
        plugin_ui::attribution(summary.as_ref(), plugin),
        plugin_ui::badge(summary.as_ref()),
    )
}
