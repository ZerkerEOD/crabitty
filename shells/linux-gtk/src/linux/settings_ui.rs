//! The settings window (daily-driver spec 12): a native GTK window
//! generated from the core's [`SettingsModel`], built when it is first
//! opened (never at start-up) and kept until closed.
//!
//! - A page list (the model's pages) and a search field (the model's
//!   fuzzy search over key, title, help and a plugin's name) on the left;
//!   the rows of the page or of the search on the right. A plugin's
//!   settings are not a page: they sit in its card on the Plugins page; a
//!   search hit among them names the plugin and offers "Show in Plugins".
//! - Each row: title, help text, where the value comes from (default,
//!   theme, system file, user file, command line), the scope hint for
//!   `new-surface` and `restart` keys, the control for its widget kind,
//!   and "Reset", which removes the key from the user file.
//! - Controls: switch (bool), spin button (numbers in the schema's
//!   range), drop-down (enums; the theme list), entry (strings; string
//!   lists as comma-separated text), colour button (`#rrggbb`). Key
//!   bindings, profiles, `shell.env`, a `{ dark, light }` theme and the
//!   file's version have no editor here in this version: the row says why
//!   (`SettingRow::read_only_reason`) and has a working "Open config file"
//!   button (spec 12.3 lists them as editable: not done yet).
//! - Writes go through the lossless editor (`crabitty_config::edit`):
//!   comments and formatting stay, the file is replaced atomically and
//!   refused when it changed since it was read (then read again and
//!   retried once). The config watcher reloads every window as for any
//!   save; the window then rebuilds its rows from the new model, keeping
//!   the open sections, the scroll place and the focused control.
//! - While the Plugins page shows, a change of plugin state reaches its
//!   cards ([`Settings::plugins_maybe_changed`]).

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::time::Duration;

use crabitty_config::edit::{Edit, Value};
use crabitty_core::settings::{SettingRow, SettingsModel, ValueKind, ValueSource, Widget};
use gtk4::prelude::*;
use gtk4::{gdk, glib};

use super::app::App;
use super::plugins_page;
use super::window::Shell;
use super::window_style;

/// How a value's source is shown.
pub(crate) fn source_label(s: ValueSource) -> &'static str {
    match s {
        ValueSource::Default => "Default",
        ValueSource::System => "System file",
        ValueSource::User => "Your config file",
        ValueSource::CommandLine => "Command line (-o)",
        ValueSource::Session => "This session",
        ValueSource::Theme => "Theme",
    }
}

/// A value as text (entries, labels).
pub(crate) fn value_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Integer(i) => i.to_string(),
        Value::Float(f) => f.to_string(),
        Value::Boolean(b) => b.to_string(),
        Value::Array(a) => a.iter().map(value_text).collect::<Vec<_>>().join(", "),
        other => format!("{other:?}"),
    }
}

/// A comma-separated list (string lists in an entry).
pub(crate) fn parse_list(text: &str) -> Value {
    Value::Array(
        text.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| Value::String(s.to_owned()))
            .collect(),
    )
}

/// A spin button's value for the key's type.
pub(crate) fn number_value(v: f64, integer: bool) -> Value {
    if integer {
        Value::Integer(v.round() as i64)
    } else {
        // Two decimals are what the spin buttons show.
        Value::Float((v * 100.0).round() / 100.0)
    }
}

/// What the "Background opacity" row shows for the stored `value` and
/// its highest value `max`. A glass window has the glass default while
/// the setting is 1 and is never opaque: the row then shows the opacity
/// the window has, and stops below 1.
pub(crate) fn opacity_row(value: f64, max: f64, glass: bool) -> (f64, f64) {
    if !glass {
        return (value, max);
    }
    let shown = f64::from(crabitty_core::apply::glass_opacity(value as f32));
    let highest = f64::from(crabitty_core::apply::GLASS_OPACITY_HIGHEST) / 100.0;
    ((shown * 100.0).round() / 100.0, max.min(highest))
}

/// `#rrggbb` from a GDK colour.
pub(crate) fn hex(c: &gdk::RGBA) -> String {
    let b = |x: f32| (x.clamp(0.0, 1.0) * 255.0).round() as u8;
    format!("#{:02x}{:02x}{:02x}", b(c.red()), b(c.green()), b(c.blue()))
}

/// The settings window.
pub(crate) struct Settings {
    pub(crate) window: gtk4::Window,
    inner: Rc<Inner>,
}

struct Inner {
    app: Weak<App>,
    from: Weak<Shell>,
    pages: gtk4::ListBox,
    rows: gtk4::Box,
    /// The scrolled area around `rows`.
    main: gtk4::ScrolledWindow,
    search: gtk4::SearchEntry,
    /// The shown page's title above its rows.
    heading: gtk4::Label,
    status: gtk4::Label,
    page: RefCell<String>,
    model: RefCell<SettingsModel>,
    /// The user file.
    path: RefCell<Option<PathBuf>>,
    /// Controls are being filled from the model: no writes.
    filling: Cell<bool>,
    refresh_pending: Cell<bool>,
    /// The open sections of the Plugins page (`settings:<id>`,
    /// `log:<id>`), kept across rebuilds.
    expanded: Rc<RefCell<HashSet<String>>>,
    /// The Plugins page's section while it shows.
    section: RefCell<Option<plugins_page::Section>>,
    /// The plugin rows' paths the section was built with.
    plugin_paths: RefCell<Vec<&'static str>>,
    /// The plugins changed while the keyboard focus was in the section:
    /// it is built again once the focus leaves.
    rebuild_waiting: Cell<bool>,
    /// Page and search changes made by the window itself: their handlers
    /// do not rebuild.
    quiet: Cell<bool>,
}

impl Settings {
    pub(crate) fn new(app: &Rc<App>, from: &Rc<Shell>) -> Self {
        let window = gtk4::Window::builder()
            .title(format!("{} Settings", crabitty_brand::PRODUCT_NAME))
            .default_width(900)
            .default_height(600)
            .build();
        window.set_widget_name("settings");
        window_style::adopt(Some(app), &window);
        let search = gtk4::SearchEntry::new();
        search.set_placeholder_text(Some("Search settings"));
        search.set_widget_name("settings-search");
        let pages = gtk4::ListBox::new();
        pages.set_selection_mode(gtk4::SelectionMode::Single);
        // The page list is a surface of its own to the window's edge: its
        // padding comes from the style sheet, not from margins.
        let side = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
        side.add_css_class(window_style::SIDEBAR_CLASS);
        side.append(&search);
        let side_scroll = gtk4::ScrolledWindow::builder()
            .child(&pages)
            .vexpand(true)
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .build();
        side.append(&side_scroll);
        let rows = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
        rows.set_margin_top(4);
        rows.set_margin_bottom(18);
        rows.set_margin_start(22);
        rows.set_margin_end(22);
        // No horizontal scrolling: rows wrap their text to the width, so
        // every control and its Reset button stay visible.
        let main = gtk4::ScrolledWindow::builder()
            .child(&rows)
            .hexpand(true)
            .vexpand(true)
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .build();
        let status = gtk4::Label::new(None);
        status.set_xalign(0.0);
        status.set_wrap(true);
        status.set_margin_start(22);
        status.set_margin_end(22);
        status.set_margin_bottom(8);
        status.add_css_class("error");
        // An empty line takes no room below the settings.
        status.set_visible(false);
        status.connect_label_notify(|l| l.set_visible(!l.text().is_empty()));
        let heading = gtk4::Label::new(None);
        heading.set_widget_name("page-title");
        heading.set_xalign(0.0);
        heading.set_margin_top(18);
        heading.set_margin_bottom(10);
        heading.set_margin_start(22);
        heading.set_margin_end(22);
        heading.add_css_class(window_style::PAGE_TITLE_CLASS);
        let right = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        right.append(&heading);
        right.append(&main);
        right.append(&status);
        let pane = gtk4::Paned::new(gtk4::Orientation::Horizontal);
        pane.set_start_child(Some(&side));
        pane.set_end_child(Some(&right));
        pane.set_position(220);
        pane.set_shrink_start_child(false);
        window.set_child(Some(&pane));

        let inner = Rc::new(Inner {
            app: Rc::downgrade(app),
            from: Rc::downgrade(from),
            pages,
            rows,
            main: main.clone(),
            search,
            heading,
            status,
            page: RefCell::new(String::new()),
            model: RefCell::new(SettingsModel::default()),
            path: RefCell::new(None),
            filling: Cell::new(false),
            refresh_pending: Cell::new(false),
            expanded: Rc::default(),
            section: RefCell::new(None),
            plugin_paths: RefCell::new(Vec::new()),
            rebuild_waiting: Cell::new(false),
            quiet: Cell::new(false),
        });
        inner.reload_model();
        inner.fill_pages();
        let weak = Rc::downgrade(&inner);
        inner.pages.connect_row_selected(move |_, row| {
            let (Some(inner), Some(row)) = (weak.upgrade(), row) else {
                return;
            };
            if inner.quiet.get() {
                return;
            }
            let id = row.widget_name().to_string();
            *inner.page.borrow_mut() = id;
            inner.quiet.set(true);
            inner.search.set_text("");
            inner.quiet.set(false);
            inner.fill_rows(false);
        });
        let weak = Rc::downgrade(&inner);
        inner.search.connect_search_changed(move |_| {
            if let Some(inner) = weak.upgrade()
                && !inner.quiet.get()
            {
                inner.fill_rows(false);
            }
        });
        // A rebuild of the plugins section that waited for the focus to
        // leave it.
        let weak = Rc::downgrade(&inner);
        window.connect_focus_widget_notify(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.rebuild_if_waiting();
            }
        });
        let weak = Rc::downgrade(&inner);
        window.connect_is_active_notify(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.rebuild_if_waiting();
            }
        });
        if let Some(first) = inner.pages.row_at_index(0) {
            inner.pages.select_row(Some(&first));
        }
        let weak_app = Rc::downgrade(app);
        window.connect_close_request(move |_| {
            if let Some(a) = weak_app.upgrade() {
                a.settings.borrow_mut().take();
            }
            glib::Propagation::Proceed
        });
        Self { window, inner }
    }

    /// The config was reloaded: rebuild the rows from the new model (from
    /// a fresh main-loop turn).
    pub(crate) fn refresh_later(&self) {
        if self.inner.refresh_pending.replace(true) {
            return;
        }
        let weak = Rc::downgrade(&self.inner);
        glib::idle_add_local_once(move || {
            if let Some(inner) = weak.upgrade() {
                inner.refresh_pending.set(false);
                inner.reload_model();
                inner.fill_rows(true);
            }
        });
    }

    /// After every wake: when the Plugins page shows and the plugins'
    /// state changed since its section was built, brings the section up
    /// to date (in place when the same plugins are listed). Returns at
    /// once otherwise.
    pub(crate) fn plugins_maybe_changed(&self) {
        self.inner.plugins_maybe_changed();
    }

    /// Selects a page by id (tests).
    pub(crate) fn select_page(&self, id: &str) {
        let mut i = 0;
        while let Some(row) = self.inner.pages.row_at_index(i) {
            if row.widget_name() == id {
                self.inner.pages.select_row(Some(&row));
                return;
            }
            i += 1;
        }
    }

    /// The control of a key on the shown page, also inside a plugin's
    /// card (tests).
    pub(crate) fn control(&self, path: &str) -> Option<gtk4::Widget> {
        self.row(path).and_then(|r| find_named(&r, "control"))
    }

    /// The row of a key on the shown page, also inside a plugin's card
    /// (tests).
    pub(crate) fn row(&self, path: &str) -> Option<gtk4::Widget> {
        find_named(self.inner.rows.upcast_ref(), path)
    }

    /// The ids of the page list's entries, in order (tests).
    pub(crate) fn page_ids(&self) -> Vec<String> {
        let mut out = Vec::new();
        while let Some(row) = self.inner.pages.row_at_index(out.len() as i32) {
            out.push(row.widget_name().to_string());
        }
        out
    }

    /// The search field's text (tests).
    pub(crate) fn search_text(&self) -> String {
        self.inner.search.text().to_string()
    }

    /// The status line (last write error, if any).
    pub(crate) fn status(&self) -> String {
        self.inner.status.text().to_string()
    }

    pub(crate) fn destroy(&self) {
        self.window.destroy();
    }
}

/// The paths of the plugins' rows, in model order.
fn plugin_paths(model: &SettingsModel) -> Vec<&'static str> {
    model
        .rows
        .iter()
        .filter(|r| r.plugin().is_some())
        .map(|r| r.path)
        .collect()
}

/// The name of the plugin a plugin row belongs to (its id when the model
/// has no name for it).
fn plugin_name(model: &SettingsModel, r: &SettingRow) -> String {
    model
        .plugin_page_title(r.page)
        .map(str::to_owned)
        .or_else(|| r.plugin().map(str::to_owned))
        .unwrap_or_default()
}

/// Sets the scroll place to `value` now and once more when the rebuilt
/// rows have their size (the adjustment's range changes then); a range
/// change after that is the person's and is left alone.
fn keep_place(adjustment: &gtk4::Adjustment, value: f64) {
    adjustment.set_value(value);
    let handler: Rc<Cell<Option<glib::SignalHandlerId>>> = Rc::default();
    let h = handler.clone();
    let id = adjustment.connect_changed(move |a| {
        a.set_value(value);
        if let Some(id) = h.take() {
            a.disconnect(id);
        }
    });
    handler.set(Some(id));
    let a = adjustment.clone();
    glib::timeout_add_local_once(Duration::from_millis(300), move || {
        if let Some(id) = handler.take() {
            a.disconnect(id);
        }
    });
}

/// Scrolls to the row of `path` and focuses its control once it has its
/// size (tries again every 25 ms, `tries` times).
fn reveal_row(inner: Weak<Inner>, path: String, tries: u32) {
    glib::timeout_add_local_once(Duration::from_millis(25), move || {
        let Some(me) = inner.upgrade() else {
            return;
        };
        let Some(row) = find_named(me.rows.upcast_ref(), &path) else {
            return;
        };
        if row.height() == 0 && tries > 0 {
            reveal_row(inner, path, tries - 1);
            return;
        }
        if let Some(p) = row.compute_point(&me.rows, &gtk4::graphene::Point::new(0.0, 0.0)) {
            me.main
                .vadjustment()
                .set_value((f64::from(p.y()) - 12.0).max(0.0));
        }
        me.focus_key(&path);
    });
}

pub(crate) fn find_named(w: &gtk4::Widget, name: &str) -> Option<gtk4::Widget> {
    if w.widget_name() == name {
        return Some(w.clone());
    }
    let mut child = w.first_child();
    while let Some(c) = child {
        if let Some(f) = find_named(&c, name) {
            return Some(f);
        }
        child = c.next_sibling();
    }
    None
}

impl Inner {
    /// Rebuilds the model from the window's configuration and the layers.
    fn reload_model(&self) {
        let Some(app) = self.app.upgrade() else {
            return;
        };
        let instance = app.instance.borrow();
        *self.model.borrow_mut() = instance.settings_model();
        *self.path.borrow_mut() = instance.user_config_path();
    }

    fn fill_pages(&self) {
        let mut pages = self.model.borrow().pages();
        // The Plugins page holds the installed plugins (plugins spec 9.5)
        // even when the model has no `[plugins]` rows.
        if !pages.iter().any(|p| p.id == "plugins") {
            pages.push(crabitty_core::settings::Page {
                id: "plugins",
                title: "Plugins".into(),
            });
        }
        for p in pages {
            let label = gtk4::Label::new(Some(&p.title));
            label.set_xalign(0.0);
            let row = gtk4::ListBoxRow::new();
            row.set_child(Some(&label));
            row.set_widget_name(p.id);
            self.pages.append(&row);
        }
    }

    /// Rebuilds the rows of the page or the search. `keep`: after a write
    /// or a reload, the scroll place and the focused control stay (open
    /// sections always do); a change of page or search starts at the top.
    fn fill_rows(self: &Rc<Self>, keep: bool) {
        let adjustment = self.main.vadjustment();
        let place = adjustment.value();
        let focused = if keep { self.focused_key() } else { None };
        while let Some(c) = self.rows.first_child() {
            self.rows.remove(&c);
        }
        self.rebuild_waiting.set(false);
        let query = self.search.text().to_string();
        let model = self.model.borrow().clone();
        let page = self.page.borrow().clone();
        let rows: Vec<&SettingRow> = if query.trim().is_empty() {
            model.rows.iter().filter(|r| r.page == page).collect()
        } else {
            model.search(&query).into_iter().take(60).collect()
        };
        let searching = !query.trim().is_empty();
        self.heading.set_text(&if searching {
            "Search results".to_owned()
        } else {
            self.page_title(&page)
        });
        self.filling.set(true);
        if searching && rows.is_empty() {
            let none = gtk4::Label::new(Some("No settings match your search"));
            none.set_widget_name("no-results");
            none.set_xalign(0.0);
            none.add_css_class("dim-label");
            self.rows.append(&none);
        }
        let section = if page == "plugins"
            && !searching
            && let Some(app) = self.app.upgrade()
        {
            let section = plugins_page::section(&app, &self.plugins_host());
            self.rows.append(&section.widget);
            *self.plugin_paths.borrow_mut() = plugin_paths(&model);
            Some(section)
        } else {
            None
        };
        *self.section.borrow_mut() = section;
        for r in rows {
            let w = self.row_widget(r, searching);
            self.rows.append(&w);
        }
        self.filling.set(false);
        if !keep {
            adjustment.set_value(0.0);
            return;
        }
        if let Some(key) = focused {
            self.focus_key(&key);
        }
        keep_place(&adjustment, place);
    }

    /// What the Plugins page's section needs from the window.
    fn plugins_host(self: &Rc<Self>) -> plugins_page::Host {
        let weak = Rc::downgrade(self);
        let refresh: Rc<dyn Fn()> = Rc::new(move || {
            if let Some(inner) = weak.upgrade() {
                inner.fill_rows(true);
            }
        });
        let weak = Rc::downgrade(self);
        let setting_rows: plugins_page::SettingRows = Rc::new(move |id| {
            let Some(inner) = weak.upgrade() else {
                return Vec::new();
            };
            let rows: Vec<SettingRow> = inner
                .model
                .borrow()
                .plugin_rows(id)
                .into_iter()
                .cloned()
                .collect();
            rows.iter().map(|r| inner.row_widget(r, false)).collect()
        });
        plugins_page::Host {
            refresh,
            setting_rows,
            expanded: self.expanded.clone(),
        }
    }

    /// See [`Settings::plugins_maybe_changed`].
    fn plugins_maybe_changed(self: &Rc<Self>) {
        let Some(built) = self.section.borrow().as_ref().map(|s| s.generation()) else {
            return;
        };
        if self.rebuild_waiting.get() {
            self.rebuild_if_waiting();
            return;
        }
        let Some(app) = self.app.upgrade() else {
            return;
        };
        let process = app.instance.borrow().process_state().clone();
        let now = process.with_plugin_bridge(|b| b.contributions().generation);
        if now == built {
            return;
        }
        // The plugins' settings may have changed with them.
        self.reload_model();
        let same_settings = plugin_paths(&self.model.borrow()) == *self.plugin_paths.borrow();
        let updated = same_settings
            && self
                .section
                .borrow()
                .as_ref()
                .is_some_and(|s| s.update(&app));
        if updated {
            return;
        }
        // The plugins changed: build the section again, but not under the
        // keyboard focus of a control in it.
        if self.focus_in_section() {
            self.rebuild_waiting.set(true);
        } else {
            self.fill_rows(true);
        }
    }

    /// Builds the plugins section again when a rebuild waited and the
    /// focus has left it (from a fresh main-loop turn: this runs from
    /// focus notifications).
    fn rebuild_if_waiting(self: &Rc<Self>) {
        if !self.rebuild_waiting.get() || self.focus_in_section() {
            return;
        }
        self.rebuild_waiting.set(false);
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(inner) = weak.upgrade()
                && inner.section.borrow().is_some()
            {
                inner.fill_rows(true);
            }
        });
    }

    /// The window's focus widget while the window has the keyboard focus.
    fn focus_widget(&self) -> Option<gtk4::Widget> {
        let window = self.rows.root()?.downcast::<gtk4::Window>().ok()?;
        if !window.is_active() {
            return None;
        }
        gtk4::prelude::GtkWindowExt::focus(&window)
    }

    /// Whether the keyboard focus is in the plugins section.
    fn focus_in_section(&self) -> bool {
        let Some(focus) = self.focus_widget() else {
            return false;
        };
        self.section
            .borrow()
            .as_ref()
            .is_some_and(|s| focus == s.widget || focus.is_ancestor(&s.widget))
    }

    /// The name that finds the focused control again after a rebuild:
    /// its setting's path, or the name of a plugin card's control.
    fn focused_key(&self) -> Option<String> {
        let model = self.model.borrow();
        let mut w = self.focus_widget();
        while let Some(c) = w {
            if c == *self.rows.upcast_ref::<gtk4::Widget>() {
                return None;
            }
            let name = c.widget_name();
            let plugin_control = ["enable:", "restart:", "settings:", "log:", "revoke:"]
                .iter()
                .any(|p| name.starts_with(p));
            if plugin_control || model.row(&name).is_some() {
                return Some(name.to_string());
            }
            w = c.parent();
        }
        None
    }

    /// Gives the keyboard focus back to the control found by `key`.
    fn focus_key(&self, key: &str) {
        let Some(w) = find_named(self.rows.upcast_ref(), key) else {
            return;
        };
        let target = find_named(&w, "control").unwrap_or(w);
        if !target.grab_focus() {
            target.child_focus(gtk4::DirectionType::TabForward);
        }
    }

    /// "Show in Plugins": the Plugins page, without the search, with the
    /// plugin's Settings section open, scrolled to the row of `path`,
    /// whose control gets the keyboard focus.
    fn reveal_plugin_setting(self: &Rc<Self>, path: &str) {
        let Some(id) = self
            .model
            .borrow()
            .row(path)
            .and_then(|r| r.plugin().map(str::to_owned))
        else {
            return;
        };
        self.expanded.borrow_mut().insert(format!("settings:{id}"));
        self.quiet.set(true);
        *self.page.borrow_mut() = "plugins".to_owned();
        let mut i = 0;
        while let Some(row) = self.pages.row_at_index(i) {
            if row.widget_name() == "plugins" {
                self.pages.select_row(Some(&row));
                break;
            }
            i += 1;
        }
        self.search.set_text("");
        self.quiet.set(false);
        self.fill_rows(false);
        reveal_row(Rc::downgrade(self), path.to_owned(), 40);
    }
    /// The title of page `id` as the page list shows it.
    fn page_title(&self, id: &str) -> String {
        let mut i = 0;
        while let Some(row) = self.pages.row_at_index(i) {
            if row.widget_name() == id {
                return row
                    .child()
                    .and_then(|c| c.downcast::<gtk4::Label>().ok())
                    .map(|l| l.text().to_string())
                    .unwrap_or_default();
            }
            i += 1;
        }
        String::new()
    }

    /// One setting: a card with its title, help and source at the left,
    /// its control and Reset at the right. A plugin's setting found by a
    /// search (`hit`) also names the plugin and offers "Show in Plugins".
    fn row_widget(self: &Rc<Self>, r: &SettingRow, hit: bool) -> gtk4::Widget {
        let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 14);
        row.set_widget_name(r.path);
        row.add_css_class(window_style::CARD_CLASS);
        row.add_css_class(window_style::PADDED_CLASS);
        let text = gtk4::Box::new(gtk4::Orientation::Vertical, 3);
        text.set_hexpand(true);
        let plugin = r.plugin().map(|_| plugin_name(&self.model.borrow(), r));
        if hit && let Some(name) = &plugin {
            let caption = gtk4::Label::new(Some(&format!("{name} plugin")));
            caption.set_widget_name("plugin-caption");
            caption.set_xalign(0.0);
            caption.set_wrap(true);
            caption.set_max_width_chars(48);
            caption.add_css_class("dim-label");
            caption.add_css_class("caption");
            text.append(&caption);
        }
        let title = gtk4::Label::new(Some(&r.title));
        title.set_xalign(0.0);
        title.set_wrap(true);
        title.set_max_width_chars(48);
        title.add_css_class("heading");
        text.append(&title);
        if !r.help.is_empty() {
            let help = gtk4::Label::new(Some(&r.help));
            help.set_xalign(0.0);
            help.set_wrap(true);
            help.set_max_width_chars(48);
            help.add_css_class("dim-label");
            text.append(&help);
        }
        // What this desktop can and cannot do with a window's place.
        if r.path == "restore.placement"
            && let Some(note) = self
                .app
                .upgrade()
                .and_then(|app| super::placement::note(&app))
        {
            let note = gtk4::Label::new(Some(&note));
            note.set_widget_name("note");
            note.set_xalign(0.0);
            note.set_wrap(true);
            note.set_max_width_chars(48);
            note.add_css_class("dim-label");
            text.append(&note);
        }
        // A plugin's row names no key: its path is the tooltip.
        let mut meta = if plugin.is_some() {
            source_label(r.source).to_owned()
        } else {
            format!("{} \u{b7} {}", r.path, source_label(r.source))
        };
        if let Some(h) = r.scope_hint() {
            meta.push_str(" \u{b7} ");
            meta.push_str(h);
        }
        let meta = gtk4::Label::new(Some(&meta));
        meta.set_xalign(0.0);
        meta.set_wrap(true);
        meta.set_max_width_chars(48);
        meta.add_css_class("dim-label");
        meta.add_css_class("caption");
        if plugin.is_some() {
            meta.set_tooltip_text(Some(r.path));
        }
        text.append(&meta);
        if hit && plugin.is_some() {
            let show = gtk4::Button::with_label("Show in Plugins");
            show.set_widget_name("show-in-plugins");
            show.set_halign(gtk4::Align::Start);
            show.set_margin_top(4);
            let (weak, path) = (Rc::downgrade(self), r.path);
            show.connect_clicked(move |_| {
                // From a fresh turn: the rebuild removes this button.
                let weak = weak.clone();
                glib::idle_add_local_once(move || {
                    if let Some(inner) = weak.upgrade() {
                        inner.reveal_plugin_setting(path);
                    }
                });
            });
            text.append(&show);
        }
        row.append(&text);
        let control = self.control_for(r);
        control.set_widget_name("control");
        control.set_valign(gtk4::Align::Center);
        row.append(&control);
        let reset = gtk4::Button::with_label("Reset");
        reset.add_css_class("flat");
        reset.set_valign(gtk4::Align::Center);
        reset.set_sensitive(r.source == ValueSource::User && r.editable);
        reset.set_tooltip_text(Some("Remove this key from your config file"));
        let weak = Rc::downgrade(self);
        let edit = r.reset();
        reset.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.write(vec![edit.clone()]);
            }
        });
        row.append(&reset);
        row.upcast()
    }

    /// The control for a row, wired to write its key.
    fn control_for(self: &Rc<Self>, r: &SettingRow) -> gtk4::Widget {
        // The theme is chosen in the theme chooser, which also edits a
        // dark and light pair: its row always has the button.
        if r.widget == Widget::Theme {
            return self.theme_control(r);
        }
        if let Some(reason) = r.read_only_reason() {
            return self.open_config_control(reason);
        }
        let path = r.path;
        let editable = r.editable && r.source != ValueSource::CommandLine;
        let weak = Rc::downgrade(self);
        // The row's own edit: a plugin's id has dots, so its key is not
        // split at every dot.
        let row = r.clone();
        let set = move |v: Value| {
            if let Some(inner) = weak.upgrade()
                && !inner.filling.get()
            {
                inner.write(vec![row.set(v)]);
            }
        };
        let w: gtk4::Widget = match (&r.widget, &r.kind) {
            (Widget::Toggle, _) => {
                let s = gtk4::Switch::new();
                s.set_active(matches!(r.current, Some(Value::Boolean(true))));
                s.connect_active_notify(move |s| set(Value::Boolean(s.is_active())));
                s.upcast()
            }
            (Widget::Number { min, max, integer }, kind) => {
                let step = match kind {
                    ValueKind::Integer { step, .. } => *step as f64,
                    ValueKind::Float { step, .. } => *step,
                    _ => 1.0,
                }
                .max(if *integer { 1.0 } else { 0.01 });
                let v = match &r.current {
                    Some(Value::Integer(i)) => *i as f64,
                    Some(Value::Float(f)) => *f,
                    _ => *min,
                };
                let (v, max) = if path == "window.opacity" {
                    let glass = self.model.borrow().row("window.style").is_some_and(
                        |s| matches!(&s.current, Some(Value::String(v)) if v == "glass"),
                    );
                    opacity_row(v, *max, glass)
                } else {
                    (v, *max)
                };
                let b = gtk4::SpinButton::with_range(*min, max, step);
                b.set_digits(if *integer { 0 } else { 2 });
                b.set_value(v);
                let integer = *integer;
                b.connect_value_changed(move |b| set(number_value(b.value(), integer)));
                b.upcast()
            }
            (Widget::Choice(values), _) => {
                // Labels shown, values written.
                let labels = r.choice_labels();
                let names: Vec<&str> = labels.iter().map(String::as_str).collect();
                let d = gtk4::DropDown::from_strings(&names);
                let cur = r.current.as_ref().map(value_text);
                if let Some(i) = values.iter().position(|v| Some(v) == cur.as_ref()) {
                    d.set_selected(i as u32);
                }
                let values = values.clone();
                d.connect_selected_notify(move |d| {
                    if let Some(v) = values.get(d.selected() as usize) {
                        set(Value::String(v.clone()));
                    }
                });
                d.upcast()
            }
            (Widget::Theme, _) => self.theme_control(r),
            // An ordered list is typed as a comma-separated list until this
            // shell draws the list control.
            (Widget::Text | Widget::TextList | Widget::OrderedList { .. }, _) => {
                let e = gtk4::Entry::new();
                e.set_width_chars(24);
                if let Some(v) = &r.current {
                    e.set_text(&value_text(v));
                }
                let list = matches!(r.widget, Widget::TextList | Widget::OrderedList { .. });
                let kind = r.kind.clone();
                e.connect_activate(move |e| {
                    let t = e.text().to_string();
                    set(if list {
                        parse_list(&t)
                    } else {
                        // A line count becomes a number; "unlimited" stays.
                        kind.value_from_text(&t)
                    });
                });
                e.upcast()
            }
            (Widget::Color { .. }, _) => {
                let b = gtk4::ColorDialogButton::new(Some(gtk4::ColorDialog::new()));
                if let Some(Value::String(s)) = &r.current
                    && let Ok(c) = gdk::RGBA::parse(s.as_str())
                {
                    b.set_rgba(&c);
                }
                b.connect_rgba_notify(move |b| set(Value::String(hex(&b.rgba()))));
                b.upcast()
            }
            _ => self.open_config_control(""),
        };
        if !editable {
            w.set_sensitive(false);
        }
        w
    }

    /// A row without an editor: why, and "Open config file" (always
    /// sensitive; it runs `open_config_file` in the window the settings
    /// came from).
    fn open_config_control(&self, reason: &str) -> gtk4::Widget {
        let b = gtk4::Button::with_label("Open config file");
        b.set_widget_name("open_config");
        let from = self.from.clone();
        let app = self.app.clone();
        b.connect_clicked(move |_| {
            let shell = from
                .upgrade()
                .or_else(|| app.upgrade().and_then(|a| a.shells().into_iter().next()));
            if let Some(s) = shell
                && let Ok(a) = crabitty_config::ActionRef::parse("open_config_file")
            {
                s.menu_chosen(a);
            }
        });
        if reason.is_empty() {
            return b.upcast();
        }
        let col = gtk4::Box::new(gtk4::Orientation::Vertical, 4);
        let why = gtk4::Label::new(Some(reason));
        why.set_widget_name("read_only_reason");
        why.set_xalign(0.0);
        why.set_wrap(true);
        why.set_max_width_chars(28);
        why.add_css_class("dim-label");
        col.append(&why);
        b.set_halign(gtk4::Align::Start);
        col.append(&b);
        col.upcast()
    }

    /// The theme row: the theme's title (both titles of a dark and light
    /// pair) and the button that opens the theme chooser, where the choice
    /// is made and saved.
    fn theme_control(&self, r: &SettingRow) -> gtk4::Widget {
        let themes = self
            .from
            .upgrade()
            .and_then(|s| s.with_term(|t, _| t.process_state().themes()))
            .flatten();
        let setting = super::theme_chooser::setting_of(r.current.as_ref());
        let text = super::theme_chooser::setting_text(
            themes.as_ref().map_or(&[][..], |l| l.as_slice()),
            &setting,
        );
        let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
        let title = gtk4::Label::new(Some(&text));
        title.set_widget_name("theme_title");
        title.set_xalign(1.0);
        title.set_wrap(true);
        title.set_max_width_chars(28);
        line.append(&title);
        let choose = gtk4::Button::with_label("Choose\u{2026}");
        choose.set_widget_name("choose_theme");
        choose.set_valign(gtk4::Align::Center);
        let app = self.app.clone();
        choose.connect_clicked(move |_| {
            if let Some(app) = app.upgrade() {
                app.open_theme_chooser();
            }
        });
        line.append(&choose);
        line.upcast()
    }

    /// Writes edits to the user file.
    fn write(&self, edits: Vec<Edit>) {
        if self.path.borrow().is_none() {
            self.status
                .set_text("The location of your config file is not known.");
            return;
        }
        let Some(app) = self.app.upgrade() else {
            return;
        };
        // The core reads the file with its stamp, writes it losslessly and
        // retries once when another writer saved in between; a saved
        // `theme` replaces the session's (palette) choice.
        let result = app.instance.borrow_mut().apply_setting(&edits);
        match result {
            Ok(()) => self.status.set_text(""),
            Err(e) => self.status.set_text(&format!("Not saved: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_opacity_row_shows_the_opacity_a_glass_window_has() {
        // Solid: the setting as it is.
        assert_eq!(opacity_row(1.0, 1.0, false), (1.0, 1.0));
        assert_eq!(opacity_row(0.6, 1.0, false), (0.6, 1.0));
        // Glass: the glass default for a setting of 1, the setting below
        // it, and never up to 1.
        let glass = f64::from(crabitty_core::apply::GLASS_OPACITY);
        assert_eq!(
            opacity_row(1.0, 1.0, true),
            ((glass * 100.0).round() / 100.0, 0.95)
        );
        assert_eq!(opacity_row(0.6, 1.0, true), (0.6, 0.95));
    }

    #[test]
    fn values_as_text() {
        assert_eq!(value_text(&Value::String("x".into())), "x");
        assert_eq!(value_text(&Value::Integer(12)), "12");
        assert_eq!(value_text(&Value::Boolean(true)), "true");
        assert_eq!(
            value_text(&Value::Array(vec![
                Value::String("a".into()),
                Value::String("b".into())
            ])),
            "a, b"
        );
    }

    #[test]
    fn lists_and_numbers() {
        assert_eq!(
            parse_list(" Iosevka , ,Noto Sans Mono"),
            Value::Array(vec![
                Value::String("Iosevka".into()),
                Value::String("Noto Sans Mono".into())
            ])
        );
        assert_eq!(number_value(13.6, true), Value::Integer(14));
        assert_eq!(number_value(0.854, false), Value::Float(0.85));
    }

    #[test]
    fn colours_and_sources() {
        let c = gdk::RGBA::new(1.0, 0.5, 0.0, 1.0);
        assert_eq!(hex(&c), "#ff8000");
        assert_eq!(source_label(ValueSource::User), "Your config file");
        assert_eq!(source_label(ValueSource::CommandLine), "Command line (-o)");
        assert_eq!(source_label(ValueSource::Session), "This session");
    }
}
