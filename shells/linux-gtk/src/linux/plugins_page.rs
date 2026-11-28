//! The installed-plugins part of the settings window's **Plugins** page
//! (`docs/specs/plugins.md` 9.5, 7.2, 4.8), built from
//! `crabitty_plugin_ui::page`: one card per plugin, the parts of a plugin
//! (its half in the background session service) inside the card of the
//! plugin they belong to. A card shows the name, the version and where
//! the plugin comes from, what it is doing (beside the switch), the
//! indicator note while it uses a high-risk capability, problems, and
//! sections that open: its settings ("Settings (n)", the same rows as
//! every other setting), its permissions with how and when they were
//! given and **Revoke** where a grant can be revoked, the last lines of
//! its log (read only while the Log section is open), and About (the
//! identifiers and "Open plugin folder"). The `[plugins]` keys follow as
//! ordinary settings rows.
//!
//! The section keeps a handle per card ([`Card`]): while the page is
//! open, a change of plugin state updates the cards in place
//! ([`Section::update`]); the settings window builds the section again
//! only when the cards themselves change.
//!
//! **Install from file…** stages a package with the same installer path
//! as `+plugin install FILE` (`crabitty_plugin_ui::install`): the
//! signature beside it, key pinning, the downgrade and key-change
//! questions, then the install consent dialog; the host sees the new
//! plugin at once (`PluginBridge::grants_changed` also re-reads the
//! index). A stopped plugin offers **Restart**.
//!
//! The switch writes `plugins.disabled` for every member of the card
//! through the lossless editor (the config watcher then reaches every
//! window) and tells the bridge at once; a revoke rewrites the grants
//! through the process's `PluginAdmin` and reloads the plugin through the
//! bridge (disable, enable: spec 7.2 "the plugin is deactivated and
//! re-activated with the smaller set").

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;

use crabitty_config::edit::{Edit, Value};
use crabitty_core::plugins::{Contributions, PluginState};
use crabitty_plugin_api::Risk;
use crabitty_plugin_ui::page::{self, PermissionRow, PluginCard};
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
    /// Rebuilds the page (Revoke).
    refresh: Rc<dyn Fn()>,
}

/// The parts of a card that follow the state of its plugins.
pub(crate) struct Card {
    /// The primary's id.
    pub(crate) id: String,
    /// Every member's id, the primary first.
    pub(crate) members: Vec<String>,
    /// What the primary is doing.
    pub(crate) state: gtk4::Label,
    /// What each part is doing, in the order of the parts.
    pub(crate) parts: Vec<gtk4::Label>,
    /// The enable switch (every member).
    pub(crate) switch: gtk4::Switch,
    /// **Restart**, shown while a member is stopped.
    pub(crate) restart: gtk4::Button,
    /// The note shown while a member uses a high-risk capability.
    pub(crate) high_risk: gtk4::Label,
    /// The problem lines.
    pub(crate) problems: gtk4::Box,
    /// The Permissions section's rows.
    pub(crate) permissions: gtk4::Box,
    /// The rows the permissions box shows, by member.
    shown: RefCell<Vec<(String, PermissionRow)>>,
    /// The Log section (none when no member runs in the window); its
    /// lines are read only while it is open.
    pub(crate) log: Option<gtk4::Expander>,
    /// The Log section's lines.
    pub(crate) log_lines: gtk4::Label,
}

impl Section {
    /// The contributions' generation the section shows.
    pub(crate) fn generation(&self) -> Option<u64> {
        self.generation.get()
    }

    /// Brings the cards to the host's current state in place. `false`
    /// when the cards, their order or their members changed: the section
    /// must be built again.
    pub(crate) fn update(&self, app: &Rc<App>) -> bool {
        let process = app.instance.borrow().process_state().clone();
        let Some(contributions) = process.with_plugin_bridge(|b| b.contributions()) else {
            return self.generation.get().is_none();
        };
        if self.generation.get().is_none() {
            return false;
        }
        let cards = cards_of(app, &contributions, &self.expanded);
        if self.cards.len() != cards.len()
            || self
                .cards
                .iter()
                .zip(&cards)
                .any(|(c, n)| c.id != n.primary.id || c.members != n.members)
        {
            return false;
        }
        for (card, c) in self.cards.iter().zip(&cards) {
            card.update(app, c, &self.filling, &self.refresh);
        }
        self.generation.set(Some(contributions.generation));
        true
    }
}

impl Card {
    fn update(&self, app: &Rc<App>, c: &PluginCard, filling: &Cell<bool>, refresh: &Rc<dyn Fn()>) {
        self.state.set_text(&c.primary.activity);
        for (label, part) in self.parts.iter().zip(&c.parts) {
            label.set_text(&part_line(c, part));
        }
        if self.switch.is_active() != c.primary.enabled {
            filling.set(true);
            self.switch.set_active(c.primary.enabled);
            filling.set(false);
        }
        self.restart.set_visible(c.all().any(|e| e.restartable));
        self.high_risk
            .set_visible(c.all().any(|e| e.high_risk_active));
        while let Some(w) = self.problems.first_child() {
            self.problems.remove(&w);
        }
        fill_problems(&self.problems, &problems_of(c));
        // First-use answers change during a session; the rows are drawn
        // again only when they changed, so a focused Revoke stays.
        let rows = permission_rows(c);
        if *self.shown.borrow() != rows {
            fill_permissions(app, &self.permissions, c, &rows, refresh);
            *self.shown.borrow_mut() = rows;
        }
        if let Some(log) = &self.log
            && log.is_expanded()
        {
            show_log(log, &self.log_lines, &window_log(c));
        }
    }
}

/// The page's cards; a plugin's log is read only while the Log section
/// of its card is open.
fn cards_of(
    app: &Rc<App>,
    contributions: &Contributions,
    expanded: &RefCell<HashSet<String>>,
) -> Vec<PluginCard> {
    let process = app.instance.borrow().process_state().clone();
    let disabled = app
        .config_in_force()
        .map(|c| c.plugins.disabled)
        .unwrap_or_default();
    let admin = app.plugin_admin.borrow();
    let details = &contributions.details;
    let logs = |id: &str| {
        // The card's key is its primary's; a part is read with its card.
        let card = details
            .iter()
            .find(|d| d.id == id)
            .and_then(|d| d.part_of.as_deref())
            .unwrap_or(id);
        if expanded.borrow().contains(&log_key(card)) {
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
    let entries = page::entries_with(&contributions.plugins, details, &disabled, &view);
    page::cards(entries, details)
}

/// The log lines of the card of `id` as the page shows them.
fn log_of(app: &Rc<App>, id: &str) -> Vec<String> {
    let process = app.instance.borrow().process_state().clone();
    let Some(contributions) = process.with_plugin_bridge(|b| b.contributions()) else {
        return Vec::new();
    };
    let open = RefCell::new(HashSet::from([log_key(id)]));
    cards_of(app, &contributions, &open)
        .iter()
        .find(|c| c.primary.id == id)
        .map(window_log)
        .unwrap_or_default()
}

/// The log of the members that run in the window's plugin host, in
/// member order (the background session service's log is not read from
/// here).
fn window_log(c: &PluginCard) -> Vec<String> {
    c.all()
        .filter(|e| !e.background_only)
        .flat_map(|e| e.log.iter().cloned())
        .collect()
}

/// A part's line under the heading: what it is doing, after its name
/// when that differs from the card's. A part of the same name that runs
/// in the background session service is said as a part, so the line does
/// not read as a second state of the plugin beside the first.
fn part_line(c: &PluginCard, part: &page::PluginEntry) -> String {
    if part.name != c.primary.name {
        format!("{}: {}", part.name, part.activity)
    } else if part.background_only && part.activity == crabitty_core::plugin_ui::RUNS_IN_SERVICE {
        "A part of it runs in the background session service.".to_owned()
    } else {
        part.activity.clone()
    }
}

/// Every member's problem lines.
fn problems_of(c: &PluginCard) -> Vec<String> {
    c.all().flat_map(|e| e.problems.iter().cloned()).collect()
}

/// Every member's permissions, by member id. A permission two members
/// hold in the same way is listed once (under the first), unless it can
/// be revoked: a consent is each member's own.
fn permission_rows(c: &PluginCard) -> Vec<(String, PermissionRow)> {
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
    remember_any(expander, expanded, vec![key]);
}

/// [`remember`] for a section that several keys open (a card's Settings:
/// "Show in Plugins" names the member whose row it shows). Opening keeps
/// the first key; closing forgets them all.
fn remember_any(
    expander: &gtk4::Expander,
    expanded: &Rc<RefCell<HashSet<String>>>,
    keys: Vec<String>,
) {
    expander.set_expanded(keys.iter().any(|k| expanded.borrow().contains(k)));
    let expanded = Rc::downgrade(expanded);
    expander.connect_expanded_notify(move |x| {
        if let Some(set) = expanded.upgrade() {
            let mut set = set.borrow_mut();
            if x.is_expanded() {
                if !keys.iter().any(|k| set.contains(k)) {
                    set.insert(keys[0].clone());
                }
            } else {
                for k in &keys {
                    set.remove(k);
                }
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
            refresh: host.refresh.clone(),
        };
    };
    let built = cards_of(app, &contributions, &host.expanded);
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
    if built.is_empty() {
        col.append(&dim("No plugins are installed."));
    }
    let mut cards = Vec::with_capacity(built.len());
    for c in &built {
        let (widget, card) = entry_widget(app, c, host, &filling);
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
        refresh: host.refresh.clone(),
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
    c: &PluginCard,
    host: &Host,
    filling: &Rc<Cell<bool>>,
) -> (gtk4::Widget, Card) {
    let refresh = &host.refresh;
    let e = &c.primary;
    let frame = gtk4::Frame::new(None);
    frame.set_widget_name(&format!("plugin:{}", e.id));
    let col = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    col.set_margin_top(12);
    col.set_margin_bottom(12);
    col.set_margin_start(14);
    col.set_margin_end(14);
    // Name and, under it, the version and where it comes from; on the
    // right what it is doing, Restart and the switch.
    let head = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
    let title = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
    title.set_hexpand(true);
    let name = gtk4::Label::new(Some(&e.name));
    name.set_xalign(0.0);
    name.add_css_class("heading");
    title.append(&name);
    let trust_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    if e.badge.is_some() {
        let l = gtk4::Label::new(Some("\u{26a0}"));
        l.set_widget_name("plugin-badge");
        l.add_css_class("warning");
        l.set_tooltip_text(Some(&e.trust_line));
        trust_row.append(&l);
    }
    let trust = gtk4::Label::new(Some(&e.trust_line));
    trust.set_widget_name("plugin-trust");
    trust.set_xalign(0.0);
    trust.set_wrap(true);
    trust.add_css_class("dim-label");
    trust.add_css_class("caption");
    if e.badge.is_some() {
        trust.add_css_class("warning");
    }
    trust_row.append(&trust);
    title.append(&trust_row);
    head.append(&title);
    let state = gtk4::Label::new(Some(&e.activity));
    state.set_widget_name("plugin-state");
    state.set_xalign(1.0);
    state.set_wrap(true);
    state.set_max_width_chars(36);
    state.set_valign(gtk4::Align::Center);
    state.add_css_class("dim-label");
    head.append(&state);
    // Spec 4.7: a stopped plugin offers Restart (and Disable, the
    // switch); "Enable again" after repeated failures is the same. Built
    // for every card and shown while a member is stopped.
    let restart = gtk4::Button::with_label("Restart");
    restart.set_widget_name(&format!("restart:{}", e.id));
    restart.set_valign(gtk4::Align::Center);
    restart.set_visible(c.all().any(|m| m.restartable));
    let (weak, members, r) = (Rc::downgrade(app), c.members.clone(), refresh.clone());
    restart.connect_clicked(move |_| {
        if let Some(app) = weak.upgrade() {
            let process = app.instance.borrow().process_state().clone();
            process.with_plugin_bridge(|b| {
                let now = b.contributions();
                for p in now.plugins.iter().filter(|p| members.contains(&p.id)) {
                    if matches!(p.state, PluginState::Failed(_)) {
                        b.resume(&p.id);
                    }
                }
            });
            let r = r.clone();
            glib::idle_add_local_once(move || r());
        }
    });
    head.append(&restart);
    let switch = gtk4::Switch::new();
    switch.set_widget_name(&format!("enable:{}", e.id));
    switch.set_active(e.enabled);
    switch.set_valign(gtk4::Align::Center);
    let (weak, members, r, guard) = (
        Rc::downgrade(app),
        c.members.clone(),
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
            set_enabled(&app, &members, &disabled, on);
            let r = r.clone();
            glib::idle_add_local_once(move || r());
        }
        glib::Propagation::Proceed
    });
    head.append(&switch);
    col.append(&head);
    // What each part is doing, quietly, under the heading.
    let mut parts = Vec::with_capacity(c.parts.len());
    for part in &c.parts {
        let l = dim(&part_line(c, part));
        l.set_widget_name(&format!("plugin-part-state:{}", part.id));
        col.append(&l);
        parts.push(l);
    }
    let mut background: Vec<&String> = Vec::new();
    for line in c.all().filter_map(|m| m.background_line.as_ref()) {
        if !background.contains(&line) {
            background.push(line);
        }
    }
    for line in background {
        col.append(&dim(line));
    }
    let high_risk = gtk4::Label::new(Some(
        "Using a high-risk capability now (the red indicator in the tab bar).",
    ));
    high_risk.set_xalign(0.0);
    high_risk.add_css_class("error");
    high_risk.set_visible(c.all().any(|m| m.high_risk_active));
    col.append(&high_risk);
    let problems = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    fill_problems(&problems, &problems_of(c));
    col.append(&problems);
    // Settings of every member, drawn like every other setting; those of
    // a member that runs only in the background session service under a
    // caption.
    let list = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
    list.set_margin_top(6);
    let mut count = 0;
    for m in c.all() {
        let rows = (host.setting_rows)(&m.id);
        if rows.is_empty() {
            continue;
        }
        count += rows.len();
        if m.background_only {
            let l = dim("These apply to the background session service.");
            l.set_widget_name(&format!("background-settings:{}", m.id));
            list.append(&l);
        }
        for w in rows {
            list.append(&w);
        }
    }
    if count > 0 {
        let settings = gtk4::Expander::new(Some(&format!("Settings ({count})")));
        settings.set_widget_name(&settings_key(&e.id));
        settings.set_child(Some(&list));
        remember_any(
            &settings,
            &host.expanded,
            c.members.iter().map(|m| settings_key(m)).collect(),
        );
        col.append(&settings);
    }
    // Permissions of every member.
    let permissions = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
    permissions.set_margin_top(6);
    let rows = permission_rows(c);
    fill_permissions(app, &permissions, c, &rows, refresh);
    let section = gtk4::Expander::new(Some("Permissions"));
    section.set_widget_name(&format!("permissions:{}", e.id));
    section.set_child(Some(&permissions));
    remember(&section, &host.expanded, format!("permissions:{}", e.id));
    col.append(&section);
    // Log of the members that run in the window: read when opened (and
    // while open, on every update).
    let lines = gtk4::Label::new(None);
    lines.set_xalign(0.0);
    lines.set_selectable(true);
    lines.add_css_class("monospace");
    let log = c.all().any(|m| !m.background_only).then(|| {
        let log = gtk4::Expander::new(Some("Log"));
        log.set_widget_name(&log_key(&e.id));
        let scroll = gtk4::ScrolledWindow::builder()
            .child(&lines)
            .max_content_height(200)
            .propagate_natural_height(true)
            .build();
        log.set_child(Some(&scroll));
        remember(&log, &host.expanded, log_key(&e.id));
        if log.is_expanded() {
            show_log(&log, &lines, &window_log(c));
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
        log
    });
    // About: the identifiers and the folders.
    let about = gtk4::Expander::new(Some("About"));
    about.set_widget_name(&format!("about:{}", e.id));
    let inner = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    inner.set_margin_top(6);
    for m in c.all() {
        let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
        let id = gtk4::Label::new(Some(&m.id));
        id.set_widget_name(&format!("plugin-id:{}", m.id));
        id.set_xalign(0.0);
        id.set_hexpand(true);
        id.set_selectable(true);
        id.add_css_class("monospace");
        row.append(&id);
        if let Some(path) = app.plugin_admin.borrow().folder(&m.id) {
            let b = gtk4::Button::with_label("Open plugin folder");
            b.set_valign(gtk4::Align::Center);
            b.connect_clicked(move |b| {
                let parent = b.root().and_then(|r| r.downcast::<gtk4::Window>().ok());
                gtk4::FileLauncher::new(Some(&gio::File::for_path(&path))).launch(
                    parent.as_ref(),
                    None::<&gio::Cancellable>,
                    |_| {},
                );
            });
            row.append(&b);
        }
        inner.append(&row);
    }
    about.set_child(Some(&inner));
    remember(&about, &host.expanded, format!("about:{}", e.id));
    col.append(&about);
    frame.set_child(Some(&col));
    let card = Card {
        id: e.id.clone(),
        members: c.members.clone(),
        state,
        parts,
        switch,
        restart,
        high_risk,
        problems,
        permissions,
        shown: RefCell::new(rows),
        log,
        log_lines: lines,
    };
    (frame.upcast(), card)
}

/// Fills a card's Permissions section: per permission what it allows,
/// how (and when) it was given, the code as tooltip, and **Revoke** where
/// the grant can be revoked.
fn fill_permissions(
    app: &Rc<App>,
    into: &gtk4::Box,
    c: &PluginCard,
    rows: &[(String, PermissionRow)],
    refresh: &Rc<dyn Fn()>,
) {
    while let Some(w) = into.first_child() {
        into.remove(&w);
    }
    if rows.is_empty() {
        into.append(&dim("Needs no permissions."));
        return;
    }
    let grid = gtk4::Grid::new();
    grid.set_column_spacing(12);
    grid.set_row_spacing(8);
    for (y, (member, p)) in rows.iter().enumerate() {
        let what = gtk4::Label::new(Some(&p.sentence));
        what.set_xalign(0.0);
        what.set_wrap(true);
        what.set_max_width_chars(56);
        what.set_tooltip_text(Some(&p.tooltip));
        if p.risk == Some(Risk::High) {
            what.add_css_class("warning");
        }
        let how = match &p.when {
            Some(when) => format!("{} \u{b7} {when}", p.caption),
            None => p.caption.clone(),
        };
        let meta = gtk4::Label::new(Some(&how));
        meta.set_xalign(0.0);
        meta.set_wrap(true);
        meta.set_max_width_chars(56);
        meta.set_tooltip_text(Some(&p.tooltip));
        meta.add_css_class("dim-label");
        meta.add_css_class("caption");
        let text = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        text.set_hexpand(true);
        text.append(&what);
        text.append(&meta);
        grid.attach(&text, 0, y as i32, 1, 1);
        let Some(cap) = p.capability.clone().filter(|_| p.revocable) else {
            continue;
        };
        let b = gtk4::Button::with_label("Revoke");
        b.set_widget_name(&format!("revoke:{member}:{}", p.tooltip));
        b.set_valign(gtk4::Align::Center);
        let enabled = c.all().any(|m| m.id == *member && m.enabled);
        let (weak, id, r) = (Rc::downgrade(app), member.clone(), refresh.clone());
        b.connect_clicked(move |_| {
            if let Some(app) = weak.upgrade() {
                revoke(&app, &id, &cap, enabled);
                r();
            }
        });
        grid.attach(&b, 1, y as i32, 1, 1);
    }
    into.append(&grid);
}

/// Switches the members of a card on or off: `plugins.disabled` in the
/// user file in one edit, and the bridge at once for each.
fn set_enabled(app: &Rc<App>, members: &[String], disabled: &[String], on: bool) {
    let list = page::disabled_after_all(disabled, members, on);
    let value = Value::Array(list.into_iter().map(Value::String).collect());
    let result = app
        .instance
        .borrow_mut()
        .apply_setting(&[Edit::set("plugins.disabled", value)]);
    if let Err(e) = result {
        report(app, &format!("Not saved: {e}"));
    }
    let process = app.instance.borrow().process_state().clone();
    for id in members {
        process.with_plugin_bridge(|b| b.set_enabled(id, on));
    }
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
