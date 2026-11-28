//! The installed-plugins part of the settings window's **Plugins** page
//! (`docs/specs/plugins.md` 9.5, 7.2, 4.8), built from
//! `crabitty_plugin_ui::page`: per plugin its name, version, trust badge
//! and state, an enable switch, the indicator note while it uses a
//! high-risk capability, problems, its grants with how and when they were
//! given and **Revoke**, its settings (a "Settings (n)" section with the
//! same rows as every other setting), the last lines of its log (read
//! only while the Log section is open), and "Open plugin folder". The
//! `[plugins]` keys follow as ordinary settings rows.
//!
//! The section keeps a handle per card ([`Card`]): while the page is
//! open, a change of plugin state updates the cards in place
//! ([`Section::update`]); the settings window builds the section again
//! only when the plugins themselves change.
//!
//! **Install from file…** stages a package with the same installer path
//! as `+plugin install FILE` (`crabitty_plugin_ui::install`): the
//! signature beside it, key pinning, the downgrade and key-change
//! questions, then the install consent dialog; the host sees the new
//! plugin at once (`PluginBridge::grants_changed` also re-reads the
//! index). A stopped plugin offers **Restart**.
//!
//! The switch writes `plugins.disabled` through the lossless editor (the
//! config watcher then reaches every window) and tells the bridge at once;
//! a revoke rewrites the grants through the process's `PluginAdmin` and
//! reloads the plugin through the bridge (disable, enable: spec 7.2 "the
//! plugin is deactivated and re-activated with the smaller set").

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;

use crabitty_config::edit::{Edit, Value};
use crabitty_plugin_api::Risk;
use crabitty_plugin_ui::page::{self, PluginEntry};
use gtk4::prelude::*;
use gtk4::{gio, glib};

use super::app::App;

/// Builds the rows of a plugin's settings, by plugin id.
pub(crate) type SettingRows = Rc<dyn Fn(&str) -> Vec<gtk4::Widget>>;

/// What the section needs from the settings window.
pub(crate) struct Host {
    /// Rebuilds the page (open sections and the scroll place are kept).
    pub(crate) refresh: Rc<dyn Fn()>,
    /// The rows of a plugin's settings, drawn like every other setting
    /// (empty when it declares none).
    pub(crate) setting_rows: SettingRows,
    /// The open sections, by key (`settings:<id>`, `log:<id>`), kept by
    /// the window across rebuilds.
    pub(crate) expanded: Rc<RefCell<HashSet<String>>>,
}

/// The built section, with what a change of plugin state updates in
/// place ([`Section::update`]).
pub(crate) struct Section {
    /// The section's widget.
    pub(crate) widget: gtk4::Widget,
    /// The contributions' generation shown (`None`: no plugin host).
    generation: Cell<Option<u64>>,
    /// One per card, in the page's order.
    cards: Vec<Card>,
    /// Controls are being set from the host's state: no writes.
    filling: Rc<Cell<bool>>,
    expanded: Rc<RefCell<HashSet<String>>>,
}

/// The parts of a plugin's card that follow its state.
pub(crate) struct Card {
    /// The plugin's id.
    pub(crate) id: String,
    /// Its state in words.
    pub(crate) state: gtk4::Label,
    /// The enable switch.
    pub(crate) switch: gtk4::Switch,
    /// **Restart**, shown while the plugin is stopped.
    pub(crate) restart: gtk4::Button,
    /// The note shown while it uses a high-risk capability.
    pub(crate) high_risk: gtk4::Label,
    /// Its problem lines.
    pub(crate) problems: gtk4::Box,
    /// The Log section; its lines are read only while it is open.
    pub(crate) log: gtk4::Expander,
    /// The Log section's lines.
    pub(crate) log_lines: gtk4::Label,
}

impl Section {
    /// The contributions' generation the section shows.
    pub(crate) fn generation(&self) -> Option<u64> {
        self.generation.get()
    }

    /// Brings the cards to the host's current state in place. `false`
    /// when the plugins or their order changed: the section must be
    /// built again.
    pub(crate) fn update(&self, app: &Rc<App>) -> bool {
        let process = app.instance.borrow().process_state().clone();
        let Some(contributions) = process.with_plugin_bridge(|b| b.contributions()) else {
            return self.generation.get().is_none();
        };
        if self.generation.get().is_none()
            || self.cards.len() != contributions.plugins.len()
            || self
                .cards
                .iter()
                .zip(&contributions.plugins)
                .any(|(c, p)| c.id != p.id)
        {
            return false;
        }
        let entries = entries_of(app, &contributions.plugins, &self.expanded);
        for (card, e) in self.cards.iter().zip(&entries) {
            card.update(e, &self.filling);
        }
        self.generation.set(Some(contributions.generation));
        true
    }
}

impl Card {
    fn update(&self, e: &PluginEntry, filling: &Cell<bool>) {
        self.state.set_text(&e.state);
        if self.switch.is_active() != e.enabled {
            filling.set(true);
            self.switch.set_active(e.enabled);
            filling.set(false);
        }
        self.restart.set_visible(e.restartable);
        self.high_risk.set_visible(e.high_risk_active);
        while let Some(c) = self.problems.first_child() {
            self.problems.remove(&c);
        }
        fill_problems(&self.problems, &e.problems);
        if self.log.is_expanded() {
            show_log(&self.log, &self.log_lines, &e.log);
        }
    }
}

/// The page's entries; a plugin's log is read only while its Log section
/// is open.
fn entries_of(
    app: &Rc<App>,
    plugins: &[crabitty_core::plugins::PluginSummary],
    expanded: &RefCell<HashSet<String>>,
) -> Vec<PluginEntry> {
    let process = app.instance.borrow().process_state().clone();
    let disabled = app
        .config_in_force()
        .map(|c| c.plugins.disabled)
        .unwrap_or_default();
    let admin = app.plugin_admin.borrow();
    let logs = |id: &str| {
        if expanded.borrow().contains(&log_key(id)) {
            process
                .with_plugin_bridge(|b| b.log_tail(id))
                .unwrap_or_default()
        } else {
            Vec::new()
        }
    };
    let view = crabitty_plugin_ui::WithLogs {
        inner: admin.as_ref(),
        logs: &logs,
    };
    page::entries(plugins, &disabled, &view)
}

/// The log lines of one plugin as the page shows them.
fn log_of(app: &Rc<App>, id: &str) -> Vec<String> {
    let process = app.instance.borrow().process_state().clone();
    let Some(contributions) = process.with_plugin_bridge(|b| b.contributions()) else {
        return Vec::new();
    };
    let Some(p) = contributions.plugins.iter().find(|p| p.id == id) else {
        return Vec::new();
    };
    let open = RefCell::new(HashSet::from([log_key(id)]));
    entries_of(app, std::slice::from_ref(p), &open)
        .pop()
        .map(|e| e.log)
        .unwrap_or_default()
}

fn log_key(id: &str) -> String {
    format!("log:{id}")
}

fn settings_key(id: &str) -> String {
    format!("settings:{id}")
}

fn show_log(log: &gtk4::Expander, lines: &gtk4::Label, text: &[String]) {
    log.set_label(Some(&format!("Log ({} lines)", text.len())));
    lines.set_text(&if text.is_empty() {
        "Nothing logged this session.".to_owned()
    } else {
        text.join("\n")
    });
}

fn fill_problems(into: &gtk4::Box, problems: &[String]) {
    for p in problems {
        let l = gtk4::Label::new(Some(p));
        l.set_widget_name("plugin-problem");
        l.set_xalign(0.0);
        l.set_wrap(true);
        l.add_css_class("error");
        into.append(&l);
    }
    into.set_visible(!problems.is_empty());
}

/// Keeps `key` in the window's open sections while `expander` is open.
fn remember(expander: &gtk4::Expander, expanded: &Rc<RefCell<HashSet<String>>>, key: String) {
    expander.set_expanded(expanded.borrow().contains(&key));
    let expanded = Rc::downgrade(expanded);
    expander.connect_expanded_notify(move |x| {
        if let Some(set) = expanded.upgrade() {
            if x.is_expanded() {
                set.borrow_mut().insert(key.clone());
            } else {
                set.borrow_mut().remove(&key);
            }
        }
    });
}

/// The page's installed-plugins section.
pub(crate) fn section(app: &Rc<App>, host: &Host) -> Section {
    let col = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
    col.set_widget_name("plugins-section");
    let title = gtk4::Label::new(Some("Installed plugins"));
    title.set_xalign(0.0);
    title.add_css_class("title-4");
    col.append(&title);
    let filling = Rc::new(Cell::new(false));
    let process = app.instance.borrow().process_state().clone();
    let Some(contributions) = process.with_plugin_bridge(|b| b.contributions()) else {
        col.append(&dim(
            "Plugins are not running: they start after the first window is shown, \
             unless plugins.enabled is false.",
        ));
        return Section {
            widget: col.upcast(),
            generation: Cell::new(None),
            cards: Vec::new(),
            filling,
            expanded: host.expanded.clone(),
        };
    };
    let entries = entries_of(app, &contributions.plugins, &host.expanded);
    let install = gtk4::Button::with_label("Install from file\u{2026}");
    install.set_widget_name("plugins-install-file");
    install.set_halign(gtk4::Align::Start);
    let (weak, r) = (Rc::downgrade(app), host.refresh.clone());
    install.connect_clicked(move |b| {
        if let Some(app) = weak.upgrade() {
            let parent = b.root().and_then(|r| r.downcast::<gtk4::Window>().ok());
            choose_package(&app, parent, r.clone());
        }
    });
    col.append(&install);
    if entries.is_empty() {
        col.append(&dim("No plugins are installed."));
    }
    let mut cards = Vec::with_capacity(entries.len());
    for e in entries {
        let (widget, card) = entry_widget(app, &e, host, &filling);
        col.append(&widget);
        cards.push(card);
    }
    let status = gtk4::Label::new(None);
    status.set_widget_name("plugins-status");
    status.set_xalign(0.0);
    status.add_css_class("error");
    // An empty line takes no room: the cards below keep an even gap.
    status.set_visible(false);
    status.connect_label_notify(|l| l.set_visible(!l.text().is_empty()));
    col.append(&status);
    Section {
        widget: col.upcast(),
        generation: Cell::new(Some(contributions.generation)),
        cards,
        filling,
        expanded: host.expanded.clone(),
    }
}

fn dim(text: &str) -> gtk4::Label {
    let l = gtk4::Label::new(Some(text));
    l.set_xalign(0.0);
    l.set_wrap(true);
    l.set_max_width_chars(70);
    l.add_css_class("dim-label");
    l
}

fn entry_widget(
    app: &Rc<App>,
    e: &PluginEntry,
    host: &Host,
    filling: &Rc<Cell<bool>>,
) -> (gtk4::Widget, Card) {
    let refresh = &host.refresh;
    let frame = gtk4::Frame::new(None);
    frame.set_widget_name(&format!("plugin:{}", e.id));
    let col = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    col.set_margin_top(12);
    col.set_margin_bottom(12);
    col.set_margin_start(14);
    col.set_margin_end(14);
    // Name, version, badge, state, switch.
    let head = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
    let name = gtk4::Label::new(Some(&format!("{} {}", e.name, e.version)));
    name.set_xalign(0.0);
    name.add_css_class("heading");
    head.append(&name);
    if let Some(b) = &e.badge {
        let l = gtk4::Label::new(Some(&format!("\u{26a0} {b}")));
        l.set_widget_name("plugin-badge");
        l.add_css_class("warning");
        head.append(&l);
    } else {
        let l = gtk4::Label::new(Some(&e.trust));
        l.add_css_class("dim-label");
        head.append(&l);
    }
    let state = gtk4::Label::new(Some(&e.state));
    state.set_widget_name("plugin-state");
    state.set_hexpand(true);
    state.set_xalign(1.0);
    state.add_css_class("dim-label");
    head.append(&state);
    // Spec 4.7: a stopped plugin offers Restart (and Disable, the
    // switch); "Enable again" after repeated failures is the same. Built
    // for every card and shown while the plugin is stopped.
    let restart = gtk4::Button::with_label("Restart");
    restart.set_widget_name(&format!("restart:{}", e.id));
    restart.set_valign(gtk4::Align::Center);
    restart.set_visible(e.restartable);
    let (weak, id, r) = (Rc::downgrade(app), e.id.clone(), refresh.clone());
    restart.connect_clicked(move |_| {
        if let Some(app) = weak.upgrade() {
            let process = app.instance.borrow().process_state().clone();
            process.with_plugin_bridge(|b| b.resume(&id));
            let r = r.clone();
            glib::idle_add_local_once(move || r());
        }
    });
    head.append(&restart);
    let switch = gtk4::Switch::new();
    switch.set_widget_name(&format!("enable:{}", e.id));
    switch.set_active(e.enabled);
    switch.set_valign(gtk4::Align::Center);
    let (weak, id, r, guard) = (
        Rc::downgrade(app),
        e.id.clone(),
        refresh.clone(),
        filling.clone(),
    );
    switch.connect_state_set(move |_, on| {
        if guard.get() {
            return glib::Propagation::Proceed;
        }
        if let Some(app) = weak.upgrade() {
            // The list in force now, not the one the card was built with.
            let disabled = app
                .config_in_force()
                .map(|c| c.plugins.disabled)
                .unwrap_or_default();
            set_enabled(&app, &id, &disabled, on);
            let r = r.clone();
            glib::idle_add_local_once(move || r());
        }
        glib::Propagation::Proceed
    });
    head.append(&switch);
    col.append(&head);
    col.append(&dim(&e.id));
    let high_risk = gtk4::Label::new(Some(
        "Using a high-risk capability now (the red indicator in the tab bar).",
    ));
    high_risk.set_xalign(0.0);
    high_risk.add_css_class("error");
    high_risk.set_visible(e.high_risk_active);
    col.append(&high_risk);
    let problems = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    fill_problems(&problems, &e.problems);
    col.append(&problems);
    // Settings, drawn like every other setting.
    let rows = (host.setting_rows)(&e.id);
    if !rows.is_empty() {
        let settings = gtk4::Expander::new(Some(&format!("Settings ({})", rows.len())));
        settings.set_widget_name(&settings_key(&e.id));
        let list = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
        list.set_margin_top(6);
        for w in rows {
            list.append(&w);
        }
        settings.set_child(Some(&list));
        remember(&settings, &host.expanded, settings_key(&e.id));
        col.append(&settings);
    }
    // Grants.
    let grants = gtk4::Grid::new();
    grants.set_column_spacing(12);
    grants.set_row_spacing(8);
    grants.set_margin_top(4);
    for (y, g) in e.grants.iter().enumerate() {
        let what = gtk4::Label::new(Some(&g.text));
        what.set_xalign(0.0);
        what.set_wrap(true);
        what.set_max_width_chars(48);
        if g.risk == Risk::High {
            what.add_css_class("warning");
        }
        let meta = gtk4::Label::new(Some(&format!(
            "{} \u{b7} {} \u{b7} {}",
            g.code, g.how, g.when
        )));
        meta.set_xalign(0.0);
        meta.set_wrap(true);
        meta.set_max_width_chars(48);
        meta.add_css_class("dim-label");
        meta.add_css_class("caption");
        let text = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        text.set_hexpand(true);
        text.append(&what);
        text.append(&meta);
        grants.attach(&text, 0, y as i32, 1, 1);
        let b = gtk4::Button::with_label("Revoke");
        b.set_widget_name(&format!("revoke:{}:{}", e.id, g.code));
        b.set_valign(gtk4::Align::Center);
        b.set_sensitive(g.revocable);
        if !g.revocable {
            b.set_tooltip_text(Some("Declared by the plugin: disable the plugin instead"));
        }
        let (weak, id, cap, r, enabled) = (
            Rc::downgrade(app),
            e.id.clone(),
            g.capability.clone(),
            refresh.clone(),
            e.enabled,
        );
        b.connect_clicked(move |_| {
            if let Some(app) = weak.upgrade() {
                revoke(&app, &id, &cap, enabled);
                r();
            }
        });
        grants.attach(&b, 1, y as i32, 1, 1);
    }
    if e.grants.is_empty() {
        col.append(&dim("No capabilities granted."));
    } else {
        col.append(&grants);
    }
    // Log: read when opened (and while open, on every update).
    let log = gtk4::Expander::new(Some("Log"));
    log.set_widget_name(&log_key(&e.id));
    let lines = gtk4::Label::new(None);
    lines.set_xalign(0.0);
    lines.set_selectable(true);
    lines.add_css_class("monospace");
    let scroll = gtk4::ScrolledWindow::builder()
        .child(&lines)
        .max_content_height(200)
        .propagate_natural_height(true)
        .build();
    log.set_child(Some(&scroll));
    remember(&log, &host.expanded, log_key(&e.id));
    if log.is_expanded() {
        show_log(&log, &lines, &e.log);
    }
    let (weak, id, l) = (Rc::downgrade(app), e.id.clone(), lines.clone());
    log.connect_expanded_notify(move |x| {
        if let Some(app) = weak.upgrade() {
            if x.is_expanded() {
                show_log(x, &l, &log_of(&app, &id));
            } else {
                x.set_label(Some("Log"));
            }
        }
    });
    col.append(&log);
    let folder = app.plugin_admin.borrow().folder(&e.id);
    if let Some(path) = folder {
        let b = gtk4::Button::with_label("Open plugin folder");
        b.set_halign(gtk4::Align::Start);
        b.connect_clicked(move |b| {
            let parent = b.root().and_then(|r| r.downcast::<gtk4::Window>().ok());
            gtk4::FileLauncher::new(Some(&gio::File::for_path(&path))).launch(
                parent.as_ref(),
                None::<&gio::Cancellable>,
                |_| {},
            );
        });
        col.append(&b);
    }
    frame.set_child(Some(&col));
    let card = Card {
        id: e.id.clone(),
        state,
        switch,
        restart,
        high_risk,
        problems,
        log,
        log_lines: lines,
    };
    (frame.upcast(), card)
}

/// Switches a plugin on or off: `plugins.disabled` in the user file, and
/// the bridge at once.
fn set_enabled(app: &Rc<App>, id: &str, disabled: &[String], on: bool) {
    let list = page::disabled_after(disabled, id, on);
    let value = Value::Array(list.into_iter().map(Value::String).collect());
    let result = app
        .instance
        .borrow_mut()
        .apply_setting(&[Edit::set("plugins.disabled", value)]);
    if let Err(e) = result {
        report(app, &format!("Not saved: {e}"));
    }
    let process = app.instance.borrow().process_state().clone();
    process.with_plugin_bridge(|b| b.set_enabled(id, on));
}

fn revoke(app: &Rc<App>, id: &str, cap: &crabitty_plugin_api::Capability, enabled: bool) {
    let result = app.plugin_admin.borrow_mut().revoke(id, cap);
    match result {
        Ok(true) if enabled => {
            // The host restarts it with the smaller set (spec 7.2).
            let process = app.instance.borrow().process_state().clone();
            process.with_plugin_bridge(|b| b.grants_changed());
        }
        Ok(_) => {}
        Err(e) => report(app, &format!("Not revoked: {e}")),
    }
}

/// Asks for a package file, then installs it.
fn choose_package(app: &Rc<App>, parent: Option<gtk4::Window>, refresh: Rc<dyn Fn()>) {
    let filter = gtk4::FileFilter::new();
    filter.set_name(Some("Plugin packages"));
    filter.add_suffix(crabitty_brand::PLUGIN_PACKAGE_EXTENSION);
    let filters = gio::ListStore::new::<gtk4::FileFilter>();
    filters.append(&filter);
    let dialog = gtk4::FileDialog::builder()
        .title("Install a plugin from a file")
        .modal(true)
        .filters(&filters)
        .build();
    let weak = Rc::downgrade(app);
    let p = parent.clone();
    dialog.open(parent.as_ref(), None::<&gio::Cancellable>, move |res| {
        let (Some(app), Some(path)) = (weak.upgrade(), res.ok().and_then(|f| f.path())) else {
            return;
        };
        let Some(layout) = crabitty_plugin_package::store::Layout::platform() else {
            report(
                &app,
                "Not installed: there is no plugin store (no home directory)",
            );
            return;
        };
        let allow = app
            .config_in_force()
            .map(|c| c.plugins.allow_untrusted)
            .unwrap_or(false);
        match crabitty_plugin_ui::install::FileInstall::stage(layout, &path, allow) {
            Ok(f) => install_step(&app, p, f, refresh),
            Err(e) => report(&app, &format!("Not installed: {e}")),
        }
    });
}

/// The next question of an install from a file (spec 7.5: downgrade and
/// key change; 7.2: the consent), then the install.
fn install_step(
    app: &Rc<App>,
    parent: Option<gtk4::Window>,
    mut f: crabitty_plugin_ui::install::FileInstall,
    refresh: Rc<dyn Fn()>,
) {
    use crabitty_plugin_ui::install::Step;
    match f.next() {
        Step::AlreadyInstalled => report(app, "This version is installed already."),
        Step::Confirm(c) => {
            let (heading, detail, accept) = c.text();
            let d = gtk4::AlertDialog::builder()
                .message(heading)
                .detail(detail)
                .buttons(["Cancel", accept])
                .cancel_button(0)
                .default_button(0)
                .modal(true)
                .build();
            let weak = Rc::downgrade(app);
            let p = parent.clone();
            d.choose(parent.as_ref(), None::<&gio::Cancellable>, move |r| {
                let Some(app) = weak.upgrade() else { return };
                if r.ok() == Some(1) {
                    f.confirm(c);
                    install_step(&app, p, f, refresh);
                } else {
                    report(&app, "Not installed");
                }
            });
        }
        Step::Consent(consent) => {
            let weak = Rc::downgrade(app);
            let answer: super::plugin_dialogs::InstallAnswer = Box::new(move |grants| {
                let Some(app) = weak.upgrade() else { return };
                let Some(grants) = grants else {
                    report(&app, "Not installed");
                    return;
                };
                let caps: Vec<_> = grants.into_iter().map(|(c, _)| c).collect();
                match f.commit(&caps) {
                    Ok(what) => {
                        let process = app.instance.borrow().process_state().clone();
                        process.with_plugin_bridge(|b| b.grants_changed());
                        report(&app, &format!("Installed {what}"));
                        refresh();
                    }
                    Err(e) => report(&app, &format!("Not installed: {e}")),
                }
            });
            let _ = super::plugin_dialogs::install_consent(parent.as_ref(), &consent, answer);
        }
    }
}

fn report(app: &App, text: &str) {
    if let Some(s) = app.settings.borrow().as_ref()
        && let Some(l) = super::settings_ui::find_named(s.window.upcast_ref(), "plugins-status")
            .and_then(|w| w.downcast::<gtk4::Label>().ok())
    {
        l.set_text(text);
    }
}
