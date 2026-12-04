//! The Plugins window on macOS, followed from the GTK settings window's Plugins page
//! (`plugins_page.rs`), built from `crabitty_plugin_ui::page`: whether
//! plugins run (`plugins.enabled`), then one card per plugin, the parts of
//! a plugin (its half in the background session service) inside the card
//! of the plugin they belong to. A card shows the name, what it is doing
//! beside its switch, Restart while a member is stopped, where it comes
//! from, the note while it uses a high-risk capability, problems, and
//! sections that open: its settings ("Settings (n)", the same rows as the
//! configuration has), its permissions with how and when they were given
//! and Revoke where a grant can be revoked, the last lines of its log
//! (read only while the Log section is open), and About (the identifiers
//! and Open Plugin Folder). Install from File stages a package with the
//! same installer path as `+plugin install FILE`: the signature beside it,
//! the downgrade and key-change questions, then the install consent.
//!
//! macOS has no settings window of this app yet, so the page is a window
//! of its own (Plugins… in the application menu); a settings window can
//! open it with [`open`]. While it is open it follows the plugins' state
//! once a second (drawn again only when what it shows changed).
//!
//! The switch writes `plugins.disabled` for every member of the card
//! through the configuration editor (the watcher then reaches every
//! window) and tells the bridge at once; a revoke rewrites the grants and
//! reloads the plugin through the bridge.

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

use crabitty_config::edit::{Edit, Value};
use crabitty_core::plugins::{Contributions, PluginState};
use crabitty_core::settings::SettingRow;
use crabitty_plugin_ui::PluginAdmin;
use crabitty_plugin_ui::page::{self, PluginCard};
use objc2::MainThreadMarker;

use super::form::{self, Size};
use super::{app, plugin_dialogs, plugins, sys};
use crate::form::{
    Event, PLUGINS_TITLE, PluginsAction, PluginsInput, permission_rows, plugins_action,
    plugins_nodes, setting_edit,
};

/// How often an open window follows the plugins' state.
const FOLLOW: Duration = Duration::from_secs(1);

struct State {
    form: Option<u64>,
    open: HashSet<String>,
    status: Option<String>,
    admin: Box<dyn PluginAdmin>,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> R {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        let st = s.get_or_insert_with(|| State {
            form: None,
            open: HashSet::new(),
            status: None,
            admin: match crabitty_plugin_ui::GrantsFile::platform() {
                Some(f) => Box::new(f),
                None => Box::new(crabitty_plugin_ui::MemoryAdmin::default()),
            },
        });
        f(st)
    })
}

fn config() -> Option<crabitty_config::Config> {
    app::with_app(|a| a.config_now()).flatten()
}

fn contributions() -> Option<std::sync::Arc<Contributions>> {
    plugins::process().and_then(|p| p.with_plugin_bridge(|b| b.contributions()))
}

/// The cards; a plugin's log is read only while its Log section is open.
fn cards(c: &Contributions, open: &HashSet<String>, admin: &dyn PluginAdmin) -> Vec<PluginCard> {
    let disabled = config().map(|c| c.plugins.disabled).unwrap_or_default();
    let process = plugins::process();
    let details = &c.details;
    let logs = |id: &str| {
        let card = details
            .iter()
            .find(|d| d.id == id)
            .and_then(|d| d.part_of.as_deref())
            .unwrap_or(id);
        if open.contains(&crate::form::section_id("log", card)) {
            process
                .as_ref()
                .and_then(|p| p.with_plugin_bridge(|b| b.log_tail(id)))
                .unwrap_or_default()
        } else {
            Vec::new()
        }
    };
    let view = crabitty_plugin_ui::WithLogs {
        inner: admin,
        logs: &logs,
    };
    let entries = page::entries_with(&c.plugins, details, &disabled, &view);
    page::cards(entries, details)
}

fn settings_rows() -> Vec<SettingRow> {
    app::with_app(|a| a.instance().settings_model().rows).unwrap_or_default()
}

fn nodes() -> Vec<crate::form::Node> {
    let contributions = contributions();
    let rows = settings_rows();
    let enabled = config().is_none_or(|c| c.plugins.enabled);
    with_state(|st| {
        let built = contributions
            .as_ref()
            .map(|c| cards(c, &st.open, st.admin.as_ref()));
        let settings = |id: &str| -> Vec<SettingRow> {
            rows.iter()
                .filter(|r| r.plugin() == Some(id))
                .cloned()
                .collect()
        };
        let admin = &st.admin;
        let has_folder = |id: &str| admin.folder(id).is_some();
        plugins_nodes(&PluginsInput {
            cards: built.as_deref(),
            enabled,
            open: &st.open,
            settings: &settings,
            has_folder: &has_folder,
            status: st.status.as_deref(),
        })
    })
}

/// Opens (or brings to the front) the Plugins window.
pub(crate) fn open() {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    if let Some(f) = with_state(|st| st.form).filter(|f| form::is_open(*f)) {
        form::present(f);
        return;
    }
    let handler: form::Handler = Rc::new(event);
    let key = form::open(
        mtm,
        PLUGINS_TITLE,
        Size {
            width: 620.0,
            height: 720.0,
            fit: false,
        },
        nodes(),
        handler,
    );
    with_state(|st| {
        st.form = Some(key);
        st.status = None;
    });
    form::later(FOLLOW, move || follow(key));
}

/// The open window's key, for the end-to-end test.
pub(crate) fn window_key() -> Option<u64> {
    with_state(|st| st.form).filter(|f| form::is_open(*f))
}

fn follow(key: u64) {
    if !form::is_open(key) || with_state(|st| st.form) != Some(key) {
        return;
    }
    refresh();
    form::later(FOLLOW, move || follow(key));
}

fn refresh() {
    if let Some(f) = with_state(|st| st.form) {
        form::set_nodes(f, nodes());
    }
}

fn report(text: impl Into<String>) {
    with_state(|st| st.status = Some(text.into()));
    refresh();
}

fn event(key: u64, e: Event) {
    if e == Event::Closed {
        with_state(|st| {
            if st.form == Some(key) {
                st.form = None;
            }
        });
        return;
    }
    let Some(action) = plugins_action(&e) else {
        return;
    };
    match action {
        PluginsAction::Section(id, on) => {
            with_state(|st| {
                if on {
                    st.open.insert(id);
                } else {
                    st.open.remove(&id);
                }
            });
        }
        PluginsAction::RunPlugins(on) => {
            save(&[Edit::set("plugins.enabled", Value::Boolean(on))]);
        }
        PluginsAction::Enable(id, on) => set_enabled(&id, on),
        PluginsAction::Restart(id) => restart(&id),
        PluginsAction::Revoke(member, i) => revoke(&member, i),
        PluginsAction::Folder(id) => {
            if let Some(p) = with_state(|st| st.admin.folder(&id)) {
                let _ = sys::open_file(&p);
            }
        }
        PluginsAction::Install => choose_package(),
        PluginsAction::Setting => {
            let rows = settings_rows();
            if let Some(edit) = rows.iter().find_map(|r| setting_edit(r, &e)) {
                save(&[edit]);
            }
        }
    }
    refresh();
}

/// Writes `edits` to the user's configuration file; a failure is said
/// under the install button.
fn save(edits: &[Edit]) {
    let r = app::with_app(|a| a.instance_mut().apply_setting(edits));
    match r {
        Some(Ok(())) => {}
        Some(Err(e)) => report(format!("Not saved: {e}")),
        None => report("Not saved: the window app is busy. Try again."),
    }
}

/// The card whose primary is `id`.
fn card(id: &str) -> Option<PluginCard> {
    let c = contributions()?;
    with_state(|st| {
        cards(&c, &st.open, st.admin.as_ref())
            .into_iter()
            .find(|k| k.primary.id == id)
    })
}

/// Switches the members of a card on or off: `plugins.disabled` in one
/// edit, and the bridge at once for each.
fn set_enabled(id: &str, on: bool) {
    let Some(c) = card(id) else { return };
    let disabled = config().map(|c| c.plugins.disabled).unwrap_or_default();
    let list = page::disabled_after_all(&disabled, &c.members, on);
    save(&[Edit::set(
        "plugins.disabled",
        Value::Array(list.into_iter().map(Value::String).collect()),
    )]);
    if let Some(p) = plugins::process() {
        for m in &c.members {
            p.with_plugin_bridge(|b| b.set_enabled(m, on));
        }
    }
}

/// Restarts the stopped members of a card.
fn restart(id: &str) {
    let Some(c) = card(id) else { return };
    if let Some(p) = plugins::process() {
        p.with_plugin_bridge(|b| {
            let now = b.contributions();
            for s in now.plugins.iter().filter(|s| c.members.contains(&s.id)) {
                if matches!(s.state, PluginState::Failed(_)) {
                    b.resume(&s.id);
                }
            }
        });
    }
}

/// Revokes permission row `index` of the card that holds `member`; the
/// host restarts the plugin with the smaller set.
fn revoke(member: &str, index: usize) {
    let Some(c) = contributions() else { return };
    let found = with_state(|st| {
        cards(&c, &st.open, st.admin.as_ref())
            .into_iter()
            .find(|k| k.members.iter().any(|m| m == member))
    });
    let Some(card) = found else { return };
    let rows = permission_rows(&card);
    let Some((m, row)) = rows.get(index) else {
        return;
    };
    let Some(cap) = row.capability.clone().filter(|_| row.revocable) else {
        return;
    };
    let enabled = card.all().any(|e| e.id == *m && e.enabled);
    let result = with_state(|st| st.admin.revoke(m, &cap));
    match result {
        Ok(true) if enabled => {
            if let Some(p) = plugins::process() {
                p.with_plugin_bridge(|b| b.grants_changed());
            }
        }
        Ok(_) => {}
        Err(e) => report(format!("Not revoked: {e}")),
    }
}

/// Asks for a package file in a sheet of the Plugins window, then installs
/// it.
fn choose_package() {
    form::later(Duration::ZERO, || {
        let ask = plugin_dialogs::Ask {
            title: "Install a plugin from a file".to_owned(),
            save: false,
            name: None,
            types: vec![crabitty_brand::PLUGIN_PACKAGE_EXTENSION.to_owned()],
        };
        let parent = window_key().and_then(form::window);
        plugin_dialogs::choose(&ask, parent, Box::new(install_from));
    });
}

/// Installs the package at `path`, when one was chosen.
fn install_from(path: Option<std::path::PathBuf>) {
    let Some(path) = path else {
        return;
    };
    let Some(layout) = crabitty_plugin_package::store::Layout::platform() else {
        report("Not installed: there is no plugin store (no home folder).");
        return;
    };
    let allow = config().is_some_and(|c| c.plugins.allow_untrusted);
    match crabitty_plugin_ui::install::FileInstall::stage(layout, &path, allow) {
        Ok(f) => install_step(f),
        Err(e) => report(format!("Not installed: {e}")),
    }
}

/// The next question of an install from a file (downgrade and key
/// change, then the consent), then the install.
fn install_step(mut f: crabitty_plugin_ui::install::FileInstall) {
    use crabitty_plugin_ui::install::Step;
    match f.next() {
        Step::AlreadyInstalled => report("This version is installed already."),
        Step::Confirm(c) => {
            let Some(mtm) = MainThreadMarker::new() else {
                return;
            };
            let (heading, detail, accept) = c.text();
            // Cancel first: the default button never installs.
            let spec = crate::dialog::AlertSpec {
                message: heading.to_owned(),
                informative: detail.to_owned(),
                buttons: vec![crate::dialog::CANCEL.to_owned(), accept.to_owned()],
                destructive: None,
                tick: None,
                field: None,
            };
            let a = sys::run_alert(mtm, &spec);
            if a.response == crate::dialog::FIRST_BUTTON + 1 {
                f.confirm(c);
                install_step(f);
            } else {
                report("Not installed.");
            }
        }
        Step::Consent(consent) => {
            let answer: plugin_dialogs::InstallAnswer = Box::new(move |grants| {
                let Some(grants) = grants else {
                    report("Not installed.");
                    return;
                };
                let caps: Vec<_> = grants.into_iter().map(|(c, _)| c).collect();
                match f.commit(&caps) {
                    Ok(what) => {
                        if let Some(p) = plugins::process() {
                            p.with_plugin_bridge(|b| b.grants_changed());
                        }
                        report(format!("Installed {what}."));
                    }
                    Err(e) => report(format!("Not installed: {e}")),
                }
            });
            let _ = plugin_dialogs::install_consent(&consent, answer);
        }
    }
}
