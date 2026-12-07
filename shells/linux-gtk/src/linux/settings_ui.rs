//! The settings window (daily-driver spec 12): a native GTK window
//! generated from the core's [`SettingsModel`], built when it is first
//! opened (never at start-up) and kept until closed.
//!
//! - A page list (the model's pages) and a search field (the model's
//!   fuzzy search over key, title, help and a plugin's name) on the left;
//!   the rows of the page or of the search on the right. A plugin's
//!   settings are not a page: they sit in its card on the Plugins page; a
//!   search hit among them names the plugin and offers "Show in Plugins".
//! - The rows are this system's (`SettingsModel` built for it: a setting
//!   that does nothing on Linux has no row and no search hit).
//! - Each row: title, help text, the note of why the setting has no
//!   effect now when there is one (`effect::Facts`: what blur this desktop
//!   gives, what reopened windows get here, and what the terminal window
//!   in front knows of itself, its session daemon and its notification
//!   rules), the key and the hint line (`view::hint`: where the value
//!   comes from and when a change applies), the control for its widget
//!   kind showing the value in force where that differs from the stored
//!   one, and "Reset", which removes the key from the user file (off,
//!   with the reason as its tooltip, where it cannot change the value).
//!   The notes are computed again when those facts change (another
//!   terminal window comes in front, the settings window comes in front
//!   again, the session daemon is updated, a program chooses its own
//!   cursor); the rows are built again only when a note changed.
//! - Controls: switch (bool), spin button (numbers in the schema's
//!   range), drop-down (enums; the theme list), entry (strings; string
//!   lists as comma-separated text), colour button (`#rrggbb`), the
//!   ordered lists of the status bar (each item with up, down and remove,
//!   and an "Add" choice with a field for the part after a colon), and the
//!   two key-binding lists (the window's and the terminal client's): each
//!   action with its keys, the person's own marked, "Add a key" (the next
//!   key pressed in this window, caught before any control sees it; Escape
//!   stops), "Type it", a remove button per key, "Reset", and "Reset all"
//!   after a question. Profiles, `shell.env`, a `{ dark, light }` theme
//!   and the file's version have no editor here in this version: the row
//!   says why (`SettingRow::read_only_reason`) and has a working "Open
//!   config file" button.
//! - Writes go through the lossless editor (`crabitty_config::edit`):
//!   comments and formatting stay, the file is replaced atomically and
//!   refused when it changed since it was read (then read again and
//!   retried once). The config watcher reloads every window as for any
//!   save; the window then rebuilds its rows from the new model, keeping
//!   the open sections, the scroll place and the focused control.
//! - While the Plugins page shows, a change of plugin state reaches its
//!   cards ([`Settings::plugins_maybe_changed`]).

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::time::Duration;

use crabitty_config::edit::{Edit, Value};
use crabitty_core::input::KeyEvent;
use crabitty_core::settings::editor::{self, KeyRecorder, Step};
use crabitty_core::settings::effect::{DaemonFacts, Facts};
use crabitty_core::settings::keys::{self as keys_words, KeyList, KeysModel};
use crabitty_core::settings::view;
use crabitty_core::settings::{
    OrderedOp, SettingRow, SettingsModel, ValueKind, ValueSource, Widget,
};
use gtk4::prelude::*;
use gtk4::{gdk, glib};

use super::app::App;
use super::input::{self, RawKey};
use super::keys::KeyTracker;
use super::window::Shell;
use super::{appearance, placement, plugins_page, window_style};

/// The tooltip of a "Reset" that is offered.
const RESET_TOOLTIP: &str = "Remove this key from your config file";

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

/// A value the command line or local.toml sets: it wins over what this
/// window writes, so its row shows it and does not edit it (the row's note
/// says where to change it).
pub(crate) fn locked(r: &SettingRow) -> bool {
    r.source == ValueSource::CommandLine || (r.in_local_file && r.source == ValueSource::User)
}

/// The value a row's control shows: the value in force where the model
/// gives one that differs from the stored value (a glass window's
/// opacity of 1 is in force as 0.72), else the stored value. Writes still
/// go from the control, so an untouched control writes nothing.
pub(crate) fn shown_value(r: &SettingRow) -> Option<Value> {
    r.in_force
        .as_deref()
        .and_then(|text| view::parse_input(&r.kind, text).ok().flatten())
        .or_else(|| r.current.clone())
}

/// What a row says beside its control and on its "Reset", as one value: a
/// change of facts builds the rows again only where one of these changed.
fn notes_of(model: &SettingsModel) -> Vec<(&'static str, Option<String>, Option<String>)> {
    model
        .rows
        .iter()
        .map(|r| (r.path, r.note.clone(), r.in_force.clone()))
        .collect()
}

/// The terminal window whose facts the notes use: the one in front (the
/// most recently focused), else the one the settings were opened from.
fn facts_window(app: &App, from: &Weak<Shell>) -> Option<Rc<Shell>> {
    app.most_recent().or_else(|| from.upgrade())
}

/// What is known now for the rows' notes: this system, what blur this
/// desktop can give, what reopened windows get here, and what the
/// terminal window in front knows (itself, the session daemon behind it,
/// the problems in its notification rules). `None` while that window is
/// busy in a call of its own: the caller asks again later.
fn facts_now(app: &App, from: &Weak<Shell>, display: &gdk::Display) -> Option<Facts> {
    let mut facts = Facts::unknown(crabitty_config::System::current());
    facts.blur = appearance::blur_support(display);
    facts.placement = placement::note(app);
    if let Some(shell) = facts_window(app, from) {
        shell.with_term(|t, _| t.fill_settings_facts(&mut facts))?;
    }
    Some(facts)
}

/// [`facts_now`] with only what may change between two wakes taken anew
/// (the window in front, its focused pane and its session daemon); the
/// rest from `known`. Cheap enough for every wake while the settings
/// window is open. `None` while the window is busy.
fn facts_after_wake(app: &App, from: &Weak<Shell>, known: &Facts) -> Option<Facts> {
    let mut facts = known.clone();
    match facts_window(app, from) {
        Some(shell) => shell.with_term(|t, _| {
            facts.window = Some(t.settings_facts());
            facts.daemon = t
                .session_daemon_state()
                .map(|(order, config_problem)| DaemonFacts {
                    order,
                    config_problem,
                });
        })?,
        None => {
            facts.window = None;
            facts.daemon = None;
        }
    }
    Some(facts)
}

/// `#rrggbb` from a GDK colour.
pub(crate) fn hex(c: &gdk::RGBA) -> String {
    let b = |x: f32| (x.clamp(0.0, 1.0) * 255.0).round() as u8;
    format!("#{:02x}{:02x}{:02x}", b(c.red()), b(c.green()), b(c.blue()))
}

/// An ordered list's buttons.
const ORDERED_UP: &str = "Up";
const ORDERED_DOWN: &str = "Down";
const ORDERED_REMOVE: &str = "Remove";
const ORDERED_ADD: &str = "Add";

/// The settings key of a key list.
fn list_path(list: KeyList) -> &'static str {
    match list {
        KeyList::Window => "keybinds",
        KeyList::Client => "client.prefix_keys",
    }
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
    /// What the model's notes were computed from.
    facts: RefCell<Facts>,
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
    /// The key-binding lists' model (`None` before the configuration is
    /// known), built again with the settings model.
    keys: RefCell<Option<KeysModel>>,
    /// "Add a key" in progress, or its question.
    recorder: RefCell<KeyRecorder>,
    /// Modifiers held, for the keys the recorder is given.
    key_tracker: RefCell<KeyTracker>,
    /// Each key list's filter text, kept across rebuilds.
    key_filters: RefCell<HashMap<&'static str, String>>,
    /// A sentence under a key list (a key that cannot be used), until the
    /// next recording.
    key_note: RefCell<Option<(KeyList, String)>>,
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
        // The terminal window is not busy here (the settings open from a
        // fresh main-loop turn); if it were, the facts follow at once
        // below.
        let facts = facts_now(app, &Rc::downgrade(from), &WidgetExt::display(&window))
            .unwrap_or_else(|| Facts::unknown(crabitty_config::System::current()));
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
            facts: RefCell::new(facts),
            path: RefCell::new(None),
            filling: Cell::new(false),
            refresh_pending: Cell::new(false),
            expanded: Rc::default(),
            section: RefCell::new(None),
            plugin_paths: RefCell::new(Vec::new()),
            rebuild_waiting: Cell::new(false),
            quiet: Cell::new(false),
            keys: RefCell::new(None),
            recorder: RefCell::new(KeyRecorder::new()),
            key_tracker: RefCell::new(KeyTracker::default()),
            key_filters: RefCell::new(HashMap::new()),
            key_note: RefCell::new(None),
        });
        inner.reload_model();
        // "Add a key": while it records, every key pressed in this window
        // goes to the recorder first, before the focused control.
        let key_ctl = gtk4::EventControllerKey::new();
        key_ctl.set_propagation_phase(gtk4::PropagationPhase::Capture);
        let weak = Rc::downgrade(&inner);
        key_ctl.connect_key_pressed(move |ctl, _, _, _| {
            let Some(inner) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            inner.key_event(ctl, false)
        });
        let weak = Rc::downgrade(&inner);
        key_ctl.connect_key_released(move |ctl, _, _, _| {
            if let Some(inner) = weak.upgrade() {
                let _ = inner.key_event(ctl, true);
            }
        });
        window.add_controller(key_ctl);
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
        // Back in front: the terminal window in front, its pane or its
        // session daemon may have changed meanwhile.
        let weak = Rc::downgrade(&inner);
        window.connect_is_active_notify(move |w| {
            if let Some(inner) = weak.upgrade() {
                inner.rebuild_if_waiting();
                if w.is_active() {
                    inner.facts_later();
                }
            }
        });
        if let Some(first) = inner.pages.row_at_index(0) {
            inner.pages.select_row(Some(&first));
        }
        // Facts the first build could not have (a busy window).
        inner.facts_later();
        let weak_app = Rc::downgrade(app);
        let weak = Rc::downgrade(&inner);
        window.connect_close_request(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.recorder.borrow_mut().cancel();
            }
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
                // The notification rules come from the files: their
                // problems are known anew.
                if let Some(facts) = inner.gather_facts() {
                    *inner.facts.borrow_mut() = facts;
                }
                inner.reload_model();
                inner.fill_rows(true);
            }
        });
    }

    /// After every wake: when the terminal window in front, its focused
    /// pane or its session daemon now says something else for the notes
    /// (a program chose its own cursor, the daemon was updated), the
    /// notes are computed again and the rows built again where one
    /// changed. Cheap otherwise.
    pub(crate) fn facts_maybe_changed(&self) {
        self.inner.facts_maybe_changed(false);
    }

    /// Another terminal window came in front: every fact is gathered again
    /// from a fresh main-loop turn, and the rows follow where a note
    /// changed.
    pub(crate) fn facts_later(&self) {
        self.inner.facts_later();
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

    /// The note under the row of `path` on the shown page or search, if the
    /// row shows one (tests).
    pub(crate) fn note(&self, path: &str) -> Option<String> {
        let row = self.row(path)?;
        let note = find_named(&row, "note")?;
        note.downcast::<gtk4::Label>()
            .ok()
            .map(|l| l.text().to_string())
    }

    /// The hint line of the row of `path` (tests).
    pub(crate) fn hint(&self, path: &str) -> Option<String> {
        let row = self.row(path)?;
        let hint = find_named(&row, "hint")?;
        hint.downcast::<gtk4::Label>()
            .ok()
            .map(|l| l.text().to_string())
    }

    /// The shown page's heading ("Search results" during a search)
    /// (tests).
    pub(crate) fn heading(&self) -> String {
        self.inner.heading.text().to_string()
    }

    /// Types `text` into the search field, as a person does: the field's
    /// own handler shows the results (tests).
    pub(crate) fn search(&self, text: &str) {
        self.inner.search.set_text(text);
    }

    /// Whether "Add a key" is recording (tests).
    pub(crate) fn recording(&self) -> bool {
        self.inner.recorder.borrow().recording()
    }

    /// A key as the recorder gets it after GDK's event is translated
    /// (tests: no display delivers keys to a window it did not focus).
    pub(crate) fn recorded_key(&self, ev: &KeyEvent) {
        self.inner.recorded_key(ev);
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
    /// Rebuilds the model from the window's configuration and the layers,
    /// for this system, with the notes of the facts last gathered.
    fn reload_model(&self) {
        let Some(app) = self.app.upgrade() else {
            return;
        };
        let instance = app.instance.borrow();
        *self.model.borrow_mut() = instance.settings_model_with(&self.facts.borrow());
        *self.path.borrow_mut() = instance.user_config_path();
        *self.keys.borrow_mut() = KeysModel::for_process(instance.process_state());
    }

    /// Every fact anew ([`facts_now`]); `None` while the terminal window in
    /// front is busy.
    fn gather_facts(&self) -> Option<Facts> {
        let app = self.app.upgrade()?;
        facts_now(&app, &self.from, &WidgetExt::display(&self.rows))
    }

    /// [`Settings::facts_later`].
    fn facts_later(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(inner) = weak.upgrade() {
                inner.facts_maybe_changed(true);
            }
        });
    }

    /// Gathers the facts (`full`: all of them; else what may change
    /// between wakes) and, when they differ from those the model has,
    /// builds the model again; the rows follow only when a row's note or
    /// value in force changed. A window that is busy is asked again at the
    /// next wake or focus change.
    fn facts_maybe_changed(self: &Rc<Self>, full: bool) {
        let now = if full {
            self.gather_facts()
        } else {
            let Some(app) = self.app.upgrade() else {
                return;
            };
            facts_after_wake(&app, &self.from, &self.facts.borrow())
        };
        let Some(now) = now else { return };
        if now == *self.facts.borrow() {
            return;
        }
        *self.facts.borrow_mut() = now;
        let before = notes_of(&self.model.borrow());
        self.reload_model();
        if notes_of(&self.model.borrow()) == before {
            return;
        }
        // Not under the keyboard focus of a plugin card's control.
        if self.focus_in_section() {
            self.rebuild_waiting.set(true);
        } else {
            self.fill_rows(true);
        }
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
        if !keep {
            self.recorder.borrow_mut().cancel();
            self.key_note.borrow_mut().take();
        }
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

    /// One setting: a card with its title, help, note and hint line at
    /// the left, its control and Reset at the right. A plugin's setting
    /// found by a search (`hit`) also names the plugin and offers "Show in
    /// Plugins".
    fn row_widget(self: &Rc<Self>, r: &SettingRow, hit: bool) -> gtk4::Widget {
        // The same words as every other system's settings window.
        let v = view::row_view(r, &[]);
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
        // Why the setting has no effect now, or what limits it: read in
        // full, not hidden in a tooltip.
        if let Some(n) = &v.note {
            let note = gtk4::Label::new(Some(n));
            note.set_widget_name("note");
            note.set_xalign(0.0);
            note.set_wrap(true);
            note.set_max_width_chars(48);
            text.append(&note);
        }
        // The key, then where the value comes from and when a change
        // applies; a plugin's row names no key: its path is the tooltip.
        let meta = if plugin.is_some() {
            v.hint.clone()
        } else {
            format!("{} \u{b7} {}", r.path, v.hint)
        };
        let meta = gtk4::Label::new(Some(&meta));
        meta.set_widget_name("hint");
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
        // A key list or an ordered list takes the row's width, below its
        // title and help.
        let wide = Self::wide(r);
        if !wide {
            row.append(&control);
        }
        let reset = gtk4::Button::with_label("Reset");
        reset.add_css_class("flat");
        reset.set_valign(gtk4::Align::Center);
        reset.set_widget_name("reset");
        reset.set_sensitive(v.can_reset);
        reset.set_tooltip_text(if v.can_reset {
            Some(RESET_TOOLTIP)
        } else {
            v.reset_reason.as_deref()
        });
        let weak = Rc::downgrade(self);
        let edit = r.reset();
        reset.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.write(vec![edit.clone()]);
            }
        });
        // A key list has "Reset" per action and "Reset all" instead.
        if !(wide && r.widget == Widget::Keybinds) {
            row.append(&reset);
        }
        if !wide {
            return row.upcast();
        }
        row.set_widget_name("");
        row.remove_css_class(window_style::CARD_CLASS);
        row.remove_css_class(window_style::PADDED_CLASS);
        let outer = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
        outer.set_widget_name(r.path);
        outer.add_css_class(window_style::CARD_CLASS);
        outer.add_css_class(window_style::PADDED_CLASS);
        control.set_hexpand(true);
        outer.append(&row);
        outer.append(&control);
        outer.upcast()
    }

    /// Whether `r` gets a control as wide as the row: a key list, or an
    /// ordered list this window edits.
    fn wide(r: &SettingRow) -> bool {
        match &r.widget {
            Widget::Keybinds => KeyList::of_path(r.path).is_some(),
            Widget::OrderedList { .. } => Self::orders(r),
            _ => false,
        }
    }

    /// Whether the ordered list `r` is edited here (a value the command
    /// line or local.toml sets, or a read-only row, is shown as text).
    fn orders(r: &SettingRow) -> bool {
        matches!(r.widget, Widget::OrderedList { .. })
            && r.editable
            && r.read_only_reason().is_none()
            && !locked(r)
    }

    /// The control for a row, wired to write its key.
    fn control_for(self: &Rc<Self>, r: &SettingRow) -> gtk4::Widget {
        // The theme is chosen in the theme chooser, which also edits a
        // dark and light pair: its row always has the button.
        if r.widget == Widget::Theme {
            return self.theme_control(r);
        }
        if r.widget == Widget::Keybinds
            && let Some(list) = KeyList::of_path(r.path)
            && self.keys.borrow().is_some()
        {
            return self.keys_control(list);
        }
        if let Widget::OrderedList { options } = &r.widget
            && Self::orders(r)
        {
            return self.ordered_control(r, options);
        }
        if let Some(reason) = r.read_only_reason() {
            return self.open_config_control(reason);
        }
        let editable = r.editable && !locked(r);
        // What the control shows; what it writes comes from the person.
        let shown = shown_value(r);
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
                s.set_active(matches!(shown, Some(Value::Boolean(true))));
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
                let v = match &shown {
                    Some(Value::Integer(i)) => *i as f64,
                    Some(Value::Float(f)) => *f,
                    _ => *min,
                };
                let b = gtk4::SpinButton::with_range(*min, *max, step);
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
                let cur = shown.as_ref().map(value_text);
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
                if let Some(v) = &shown {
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
                if let Some(Value::String(s)) = &shown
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

    // ------------------------------------------------------ key lists

    /// The key list `list`: its heading, the filter and "Reset all", a
    /// line for what the recorder says, and the actions with their keys.
    fn keys_control(self: &Rc<Self>, list: KeyList) -> gtk4::Widget {
        let col = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
        let heading = gtk4::Label::new(Some(editor::list_heading(list)));
        heading.set_xalign(0.0);
        heading.set_wrap(true);
        heading.add_css_class("heading");
        col.append(&heading);
        let top = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        let filter = gtk4::SearchEntry::new();
        filter.set_widget_name("keys-filter");
        filter.set_placeholder_text(Some(keys_words::FILTER_PLACEHOLDER));
        filter.set_hexpand(true);
        let path = list_path(list);
        if let Some(text) = self.key_filters.borrow().get(path) {
            filter.set_text(text);
        }
        top.append(&filter);
        let reset_all = gtk4::Button::with_label(keys_words::RESET_ALL_LABEL);
        reset_all.set_widget_name("keys-reset-all");
        let weak = Rc::downgrade(self);
        reset_all.connect_clicked(move |b| {
            if let Some(inner) = weak.upgrade() {
                inner.ask_reset_all(b, list);
            }
        });
        top.append(&reset_all);
        top.append(&self.open_config_control(""));
        col.append(&top);
        let note = gtk4::Label::new(None);
        note.set_widget_name("keys-note");
        note.set_xalign(0.0);
        note.set_wrap(true);
        note.add_css_class("dim-label");
        let text = self.note_for(list);
        note.set_visible(!text.is_empty());
        note.set_text(&text);
        col.append(&note);
        let rows = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
        rows.set_widget_name("keys-rows");
        self.fill_key_rows(&rows, list);
        col.append(&rows);
        let (weak, rows_w) = (Rc::downgrade(self), rows.downgrade());
        filter.connect_search_changed(move |f| {
            let (Some(inner), Some(rows)) = (weak.upgrade(), rows_w.upgrade()) else {
                return;
            };
            inner
                .key_filters
                .borrow_mut()
                .insert(list_path(list), f.text().to_string());
            inner.fill_key_rows(&rows, list);
        });
        col.upcast()
    }

    /// What the line under list `list` says: the recording hint while one
    /// of its actions records, else the last note about it.
    fn note_for(&self, list: KeyList) -> String {
        let keys = self.keys.borrow();
        let recorder = self.recorder.borrow();
        let recording_here = recorder.recording()
            && recorder
                .row()
                .and_then(|i| keys.as_ref()?.row_at(i))
                .is_some_and(|r| r.list == list);
        if recording_here {
            return keys_words::RECORDING_HINT.to_owned();
        }
        match &*self.key_note.borrow() {
            Some((l, text)) if *l == list => text.clone(),
            _ => String::new(),
        }
    }

    /// The actions of `list` that the filter keeps, as rows of `into`.
    fn fill_key_rows(self: &Rc<Self>, into: &gtk4::Box, list: KeyList) {
        while let Some(c) = into.first_child() {
            into.remove(&c);
        }
        let keys = self.keys.borrow();
        let Some(model) = keys.as_ref() else {
            return;
        };
        let filter = self
            .key_filters
            .borrow()
            .get(list_path(list))
            .cloned()
            .unwrap_or_default();
        let shown = model.filter(&filter);
        let recording = {
            let r = self.recorder.borrow();
            r.recording().then(|| r.row()).flatten()
        };
        for i in model.rows_of(list) {
            if !shown.contains(&i) {
                continue;
            }
            let Some(row) = model.row_at(i) else { continue };
            into.append(&self.key_row(row, recording == Some(i)));
        }
    }

    /// One action: its title, its keys (each with a remove button), "Add
    /// a key", "Type it" and "Reset".
    fn key_row(
        self: &Rc<Self>,
        row: &crabitty_core::settings::keys::KeyRow,
        recording: bool,
    ) -> gtk4::Widget {
        let (list, action) = (row.list, row.action.clone());
        let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        line.set_widget_name(&format!("keys:{action}"));
        let title = gtk4::Label::new(Some(&row.title));
        title.set_xalign(0.0);
        title.set_hexpand(true);
        title.set_wrap(true);
        title.set_max_width_chars(28);
        line.append(&title);
        let chips = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        if row.keys.is_empty() {
            let none = gtk4::Label::new(Some(editor::NO_KEY));
            none.add_css_class("dim-label");
            chips.append(&none);
        }
        for k in &row.keys {
            let chip = gtk4::Box::new(gtk4::Orientation::Horizontal, 2);
            chip.set_widget_name(&format!("key:{}", k.config));
            let key = gtk4::Label::new(Some(&k.label));
            chip.append(&key);
            let mark = gtk4::Label::new(Some(if k.default {
                keys_words::DEFAULT_MARK
            } else {
                keys_words::YOURS_MARK
            }));
            mark.add_css_class("dim-label");
            mark.add_css_class("caption");
            chip.append(&mark);
            let remove = gtk4::Button::with_label("\u{d7}");
            remove.set_widget_name("key-remove");
            remove.add_css_class("flat");
            remove.set_tooltip_text(Some(&format!("{} {}", keys_words::REMOVE_LABEL, k.label)));
            let (weak, action, press) = (Rc::downgrade(self), action.clone(), k.press);
            remove.connect_clicked(move |_| {
                let Some(inner) = weak.upgrade() else { return };
                let edits = inner.keys.borrow().as_ref().and_then(|m| {
                    let i = m.find(list, &action)?;
                    Some(m.unbind(i, press))
                });
                inner.key_step_later(Step::Write(edits.unwrap_or_default()));
            });
            chip.append(&remove);
            chips.append(&chip);
        }
        line.append(&chips);
        let record = gtk4::Button::with_label(if recording {
            keys_words::RECORDING_HINT
        } else {
            keys_words::RECORD_LABEL
        });
        record.set_widget_name("key-record");
        if recording {
            record.add_css_class("suggested-action");
        }
        let (weak, a) = (Rc::downgrade(self), action.clone());
        record.connect_clicked(move |_| {
            let Some(inner) = weak.upgrade() else { return };
            let at = inner.keys.borrow().as_ref().and_then(|m| m.find(list, &a));
            let Some(at) = at else { return };
            {
                let mut r = inner.recorder.borrow_mut();
                if r.recording() && r.row() == Some(at) {
                    r.cancel();
                } else {
                    r.start(at);
                }
            }
            inner.key_note.borrow_mut().take();
            inner.key_tracker.borrow_mut().clear();
            // From a fresh turn: the rebuild removes this button.
            let weak = Rc::downgrade(&inner);
            glib::idle_add_local_once(move || {
                if let Some(inner) = weak.upgrade() {
                    inner.fill_rows(true);
                }
            });
        });
        line.append(&record);
        let typed = gtk4::MenuButton::new();
        typed.set_label(keys_words::TYPE_IT_LABEL);
        typed.set_widget_name("key-type");
        let entry = gtk4::Entry::new();
        entry.set_placeholder_text(Some(keys_words::TYPE_IT_PLACEHOLDER));
        entry.set_width_chars(22);
        let pop = gtk4::Popover::new();
        pop.set_child(Some(&entry));
        typed.set_popover(Some(&pop));
        let (weak, a, pop_w) = (Rc::downgrade(self), action.clone(), pop.downgrade());
        entry.connect_activate(move |e| {
            let Some(inner) = weak.upgrade() else { return };
            let text = e.text().to_string();
            if let Some(p) = pop_w.upgrade() {
                p.popdown();
            }
            let step = {
                let keys = inner.keys.borrow();
                let Some(m) = keys.as_ref() else { return };
                let Some(at) = m.find(list, &a) else { return };
                inner.recorder.borrow_mut().typed(m, at, &text)
            };
            inner.key_step_later(step);
        });
        line.append(&typed);
        let reset = gtk4::Button::with_label(keys_words::RESET_LABEL);
        reset.set_widget_name("key-reset");
        reset.set_sensitive(row.changed);
        let (weak, a) = (Rc::downgrade(self), action);
        reset.connect_clicked(move |_| {
            let Some(inner) = weak.upgrade() else { return };
            let edits = inner.keys.borrow().as_ref().and_then(|m| {
                let i = m.find(list, &a)?;
                Some(m.reset(i))
            });
            inner.key_step_later(Step::Write(edits.unwrap_or_default()));
        });
        line.append(&reset);
        line.upcast()
    }

    /// A key event of this window: while the recorder records or asks, it
    /// goes there and no further.
    fn key_event(
        self: &Rc<Self>,
        ctl: &gtk4::EventControllerKey,
        release: bool,
    ) -> glib::Propagation {
        let busy = {
            let r = self.recorder.borrow();
            r.recording() || r.asking()
        };
        if !busy {
            return glib::Propagation::Proceed;
        }
        let raw = ctl
            .current_event()
            .and_then(|e| e.downcast_ref::<gdk::KeyEvent>().map(RawKey::from_event));
        let Some(raw) = raw else {
            return glib::Propagation::Stop;
        };
        let display = WidgetExt::display(&self.rows);
        let key = input::translate_key(
            &display,
            &mut self.key_tracker.borrow_mut(),
            raw,
            release,
            None,
        );
        if let Some(k) = key {
            self.recorded_key(&k.event);
        }
        glib::Propagation::Stop
    }

    /// A translated key while "Add a key" records.
    fn recorded_key(self: &Rc<Self>, ev: &KeyEvent) {
        let step = {
            let keys = self.keys.borrow();
            let Some(m) = keys.as_ref() else { return };
            self.recorder.borrow_mut().key(m, ev)
        };
        self.key_step(step);
    }

    /// [`key_step`](Self::key_step) from a fresh main-loop turn (from a
    /// control's handler: the list is built again).
    fn key_step_later(self: &Rc<Self>, step: Step) {
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(inner) = weak.upgrade() {
                inner.key_step(step);
            }
        });
    }

    /// Does what the recorder said.
    fn key_step(self: &Rc<Self>, step: Step) {
        let list = {
            let keys = self.keys.borrow();
            self.recorder
                .borrow()
                .row()
                .and_then(|i| keys.as_ref()?.row_at(i).map(|r| r.list))
        };
        match step {
            Step::Ignored | Step::Wait => {}
            Step::Note(text) => {
                if let Some(list) = list {
                    *self.key_note.borrow_mut() = Some((list, text.to_owned()));
                }
                self.fill_rows(true);
            }
            Step::Stopped => {
                self.key_note.borrow_mut().take();
                self.fill_rows(true);
            }
            Step::Ask(question) => self.ask_replace(&question),
            Step::Write(edits) => {
                self.key_note.borrow_mut().take();
                if !edits.is_empty() {
                    self.write(edits);
                }
                self.fill_rows(true);
            }
            Step::Refused(why) => {
                // The row is no longer the recorder's: the note goes under
                // the list of the last action asked about.
                let list = list.or_else(|| self.last_key_list());
                if let Some(list) = list {
                    *self.key_note.borrow_mut() = Some((list, why.to_owned()));
                }
                self.fill_rows(true);
            }
        }
    }

    /// The list shown on the page, for a note that lost its row.
    fn last_key_list(&self) -> Option<KeyList> {
        let model = self.model.borrow();
        let page = self.page.borrow();
        model
            .rows
            .iter()
            .filter(|r| r.page == *page)
            .find_map(|r| KeyList::of_path(r.path))
    }

    /// "KEY runs OTHER now. Use it for THIS instead?" with Cancel and
    /// Replace; the answer goes to the recorder.
    fn ask_replace(self: &Rc<Self>, question: &str) {
        let Some(window) = self.rows.root().and_downcast::<gtk4::Window>() else {
            let step = self.answer_replace(false);
            self.key_step(step);
            return;
        };
        let dialog = gtk4::AlertDialog::builder()
            .modal(true)
            .message(editor::KEYS_QUESTION_TITLE)
            .detail(question)
            .buttons([editor::CANCEL_LABEL, editor::REPLACE_LABEL])
            .cancel_button(0)
            .default_button(1)
            .build();
        let weak = Rc::downgrade(self);
        dialog.choose(Some(&window), None::<&gtk4::gio::Cancellable>, move |res| {
            if let Some(inner) = weak.upgrade() {
                let step = inner.answer_replace(matches!(res, Ok(1)));
                inner.key_step(step);
            }
        });
    }

    fn answer_replace(&self, replace: bool) -> Step {
        let keys = self.keys.borrow();
        match keys.as_ref() {
            Some(m) => self.recorder.borrow_mut().answer(m, replace),
            None => {
                self.recorder.borrow_mut().cancel();
                Step::Stopped
            }
        }
    }

    /// "Reset all" of `list`, after a yes.
    fn ask_reset_all(self: &Rc<Self>, from: &gtk4::Button, list: KeyList) {
        let Some(window) = from.root().and_downcast::<gtk4::Window>() else {
            return;
        };
        let dialog = gtk4::AlertDialog::builder()
            .modal(true)
            .message(editor::KEYS_QUESTION_TITLE)
            .detail(editor::reset_all_question(list))
            .buttons([editor::CANCEL_LABEL, keys_words::RESET_ALL_LABEL])
            .cancel_button(0)
            .default_button(0)
            .build();
        let weak = Rc::downgrade(self);
        dialog.choose(Some(&window), None::<&gtk4::gio::Cancellable>, move |res| {
            let Some(inner) = weak.upgrade() else { return };
            if !matches!(res, Ok(1)) {
                return;
            }
            let edits = inner
                .keys
                .borrow()
                .as_ref()
                .map(|m| m.reset_all(list))
                .unwrap_or_default();
            inner.recorder.borrow_mut().cancel();
            inner.key_step(Step::Write(edits));
        });
    }

    // -------------------------------------------------- ordered lists

    /// An ordered list: its items in order, each with "Up", "Down" and
    /// "Remove", then the items that may be added, a field for the part
    /// after the colon where the chosen item has one, and "Add".
    fn ordered_control(self: &Rc<Self>, r: &SettingRow, options: &[String]) -> gtk4::Widget {
        let col = gtk4::Box::new(gtk4::Orientation::Vertical, 4);
        let items = r.ordered_items();
        let path = r.path;
        let last = items.len().saturating_sub(1);
        for (i, item) in items.iter().enumerate() {
            let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
            line.set_widget_name(&format!("item:{i}"));
            let label = gtk4::Label::new(Some(item));
            label.set_xalign(0.0);
            label.set_hexpand(true);
            line.append(&label);
            for (text, name, op, enabled) in [
                (ORDERED_UP, "item-up", OrderedOp::Up(i), i > 0),
                (ORDERED_DOWN, "item-down", OrderedOp::Down(i), i < last),
                (ORDERED_REMOVE, "item-remove", OrderedOp::Remove(i), true),
            ] {
                let b = gtk4::Button::with_label(text);
                b.set_widget_name(name);
                b.add_css_class("flat");
                b.set_sensitive(enabled);
                let weak = Rc::downgrade(self);
                b.connect_clicked(move |_| {
                    if let Some(inner) = weak.upgrade() {
                        inner.ordered_later(path, op.clone());
                    }
                });
                line.append(&b);
            }
            col.append(&line);
        }
        let choices = editor::add_choices(&items, options);
        if choices.is_empty() {
            return col.upcast();
        }
        let add_line = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        let labels: Vec<&str> = choices.iter().map(|c| c.label.as_str()).collect();
        let pick = gtk4::DropDown::from_strings(&labels);
        pick.set_widget_name("item-add-choice");
        add_line.append(&pick);
        let arg = gtk4::Entry::new();
        arg.set_widget_name("item-add-field");
        arg.set_hexpand(true);
        let show_field = {
            let (arg, choices) = (arg.clone(), choices.clone());
            move |i: u32| {
                let field = choices.get(i as usize).and_then(|c| c.field);
                arg.set_visible(field.is_some());
                arg.set_placeholder_text(field);
            }
        };
        show_field(pick.selected());
        pick.connect_selected_notify(move |p| show_field(p.selected()));
        add_line.append(&arg);
        let add = gtk4::Button::with_label(ORDERED_ADD);
        add.set_widget_name("item-add");
        let (weak, pick_w, arg_w) = (Rc::downgrade(self), pick.downgrade(), arg.downgrade());
        add.connect_clicked(move |_| {
            let (Some(inner), Some(pick), Some(arg)) =
                (weak.upgrade(), pick_w.upgrade(), arg_w.upgrade())
            else {
                return;
            };
            let Some(choice) = choices.get(pick.selected() as usize) else {
                return;
            };
            match editor::add_value(choice, &arg.text()) {
                Ok(v) => inner.ordered_later(path, OrderedOp::Add(v)),
                Err(why) => inner.status.set_text(&why),
            }
        });
        add_line.append(&add);
        col.append(&add_line);
        col.upcast()
    }

    /// Applies `op` to the ordered list `path` and writes it, from a fresh
    /// main-loop turn (the rows are built again after the write).
    fn ordered_later(self: &Rc<Self>, path: &'static str, op: OrderedOp) {
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            let Some(inner) = weak.upgrade() else { return };
            let edit = inner.model.borrow().row(path).map(|r| r.ordered_edit(&op));
            match edit {
                Some(Ok(e)) => inner.write(vec![e]),
                Some(Err(why)) => inner.status.set_text(why),
                None => {}
            }
        });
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

    /// Broken, this shows a glass window's opacity row at 1 while the
    /// window is see-through at 0.72, a stored value shown where nothing
    /// else is in force, or a value from local.toml or the command line
    /// offered for editing although what this window writes would not
    /// show.
    #[test]
    fn rows_show_the_value_in_force_and_lock_what_wins_over_the_file() {
        use crabitty_config::Config;
        use crabitty_config::model::WindowStyle;
        use crabitty_core::settings::LayerValues;
        let mut glass = Config::default();
        glass.window.style = WindowStyle::Glass;
        let facts = Facts::unknown(crabitty_config::System::Linux);
        let model = SettingsModel::build_for(
            &glass,
            &LayerValues::default(),
            crabitty_config::System::Linux,
        )
        .with_facts(&glass, &facts);
        let opacity = model.row("window.opacity").expect("the row");
        assert_eq!(opacity.current, Some(Value::Float(1.0)));
        let shown = match shown_value(opacity) {
            Some(Value::Float(f)) => f,
            other => panic!("{other:?}"),
        };
        assert!(
            (shown - f64::from(crabitty_core::apply::GLASS_OPACITY)).abs() < 1e-6,
            "{shown}"
        );
        let solid = SettingsModel::build_for(
            &Config::default(),
            &LayerValues::default(),
            crabitty_config::System::Linux,
        )
        .with_facts(&Config::default(), &facts);
        let size = solid.row("font.size").expect("the row");
        assert_eq!(shown_value(size), size.current);
        let mut r = size.clone();
        assert!(!locked(&r));
        r.source = ValueSource::CommandLine;
        assert!(locked(&r));
        r.source = ValueSource::User;
        r.in_local_file = true;
        assert!(locked(&r));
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
    fn colours() {
        let c = gdk::RGBA::new(1.0, 0.5, 0.0, 1.0);
        assert_eq!(hex(&c), "#ff8000");
    }
}
