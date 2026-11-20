//! The installed-plugins part of the settings window's **Plugins** page
//! (`docs/specs/plugins.md` 9.5, 7.2, 4.8), built from
//! `crabitty_plugin_ui::page`: per plugin its name, version, trust badge
//! and state, an enable switch, the indicator note while it uses a
//! high-risk capability, problems, its grants with how and when they were
//! given and **Revoke**, the last lines of its log, and "Open plugin
//! folder". The `[plugins]` keys follow as ordinary settings rows.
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

use std::rc::Rc;

use crabitty_config::edit::{Edit, Value};
use crabitty_plugin_api::Risk;
use crabitty_plugin_ui::page::{self, PluginEntry};
use gtk4::prelude::*;
use gtk4::{gio, glib};

use super::app::App;

/// The page's installed-plugins section. `refresh` rebuilds the page.
pub(crate) fn section(app: &Rc<App>, refresh: Rc<dyn Fn()>) -> gtk4::Widget {
    let col = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
    col.set_widget_name("plugins-section");
    let title = gtk4::Label::new(Some("Installed plugins"));
    title.set_xalign(0.0);
    title.add_css_class("title-4");
    col.append(&title);
    let process = app.instance.borrow().process_state().clone();
    let Some(contributions) = process.with_plugin_bridge(|b| b.contributions()) else {
        col.append(&dim(
            "Plugins are not running: they start after the first window is shown, \
             unless plugins.enabled is false.",
        ));
        return col.upcast();
    };
    let disabled = app
        .config_in_force()
        .map(|c| c.plugins.disabled)
        .unwrap_or_default();
    let entries = {
        let admin = app.plugin_admin.borrow();
        let logs = |id: &str| {
            process
                .with_plugin_bridge(|b| b.log_tail(id))
                .unwrap_or_default()
        };
        let view = crabitty_plugin_ui::WithLogs {
            inner: admin.as_ref(),
            logs: &logs,
        };
        page::entries(&contributions.plugins, &disabled, &view)
    };
    let install = gtk4::Button::with_label("Install from file\u{2026}");
    install.set_widget_name("plugins-install-file");
    install.set_halign(gtk4::Align::Start);
    let (weak, r) = (Rc::downgrade(app), refresh.clone());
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
    for e in entries {
        col.append(&entry_widget(app, &e, &disabled, refresh.clone()));
    }
    let status = gtk4::Label::new(None);
    status.set_widget_name("plugins-status");
    status.set_xalign(0.0);
    status.add_css_class("error");
    // An empty line takes no room: the cards below keep an even gap.
    status.set_visible(false);
    status.connect_label_notify(|l| l.set_visible(!l.text().is_empty()));
    col.append(&status);
    col.upcast()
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
    disabled: &[String],
    refresh: Rc<dyn Fn()>,
) -> gtk4::Widget {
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
    state.set_hexpand(true);
    state.set_xalign(1.0);
    state.add_css_class("dim-label");
    head.append(&state);
    if e.restartable {
        // Spec 4.7: a stopped plugin offers Restart (and Disable, the
        // switch); "Enable again" after repeated failures is the same.
        let b = gtk4::Button::with_label("Restart");
        b.set_widget_name(&format!("restart:{}", e.id));
        b.set_valign(gtk4::Align::Center);
        let (weak, id, r) = (Rc::downgrade(app), e.id.clone(), refresh.clone());
        b.connect_clicked(move |_| {
            if let Some(app) = weak.upgrade() {
                let process = app.instance.borrow().process_state().clone();
                process.with_plugin_bridge(|b| b.resume(&id));
                let r = r.clone();
                glib::idle_add_local_once(move || r());
            }
        });
        head.append(&b);
    }
    let switch = gtk4::Switch::new();
    switch.set_widget_name(&format!("enable:{}", e.id));
    switch.set_active(e.enabled);
    switch.set_valign(gtk4::Align::Center);
    let (weak, id, list, r) = (
        Rc::downgrade(app),
        e.id.clone(),
        disabled.to_vec(),
        refresh.clone(),
    );
    switch.connect_state_set(move |_, on| {
        if let Some(app) = weak.upgrade() {
            set_enabled(&app, &id, &list, on);
            let r = r.clone();
            glib::idle_add_local_once(move || r());
        }
        glib::Propagation::Proceed
    });
    head.append(&switch);
    col.append(&head);
    col.append(&dim(&e.id));
    if e.high_risk_active {
        let l = gtk4::Label::new(Some(
            "Using a high-risk capability now (the red indicator in the tab bar).",
        ));
        l.set_xalign(0.0);
        l.add_css_class("error");
        col.append(&l);
    }
    for p in &e.problems {
        let l = gtk4::Label::new(Some(p));
        l.set_widget_name("plugin-problem");
        l.set_xalign(0.0);
        l.set_wrap(true);
        l.add_css_class("error");
        col.append(&l);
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
    // Log.
    let log = gtk4::Expander::new(Some(&format!("Log ({} lines)", e.log.len())));
    log.set_widget_name(&format!("log:{}", e.id));
    let text = if e.log.is_empty() {
        "Nothing logged this session.".to_owned()
    } else {
        e.log.join("\n")
    };
    let lines = gtk4::Label::new(Some(&text));
    lines.set_xalign(0.0);
    lines.set_selectable(true);
    lines.add_css_class("monospace");
    let scroll = gtk4::ScrolledWindow::builder()
        .child(&lines)
        .max_content_height(200)
        .propagate_natural_height(true)
        .build();
    log.set_child(Some(&scroll));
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
    frame.upcast()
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
