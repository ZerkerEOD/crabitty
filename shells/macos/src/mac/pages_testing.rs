//! What the end-to-end test of the pages, plugin windows, dialogs and
//! notices (`tests/pages.rs`) drives. The app never calls any of it. Call
//! every function on the main thread (`testing::on_main`), except the
//! scripted answers of alerts and menus and what they showed
//! (`mac::scripted`, re-exported here), which any thread reaches, also
//! while an alert holds the main thread.

use std::sync::Mutex;

use crabitty_core::notify::{DesktopNotification, NotificationId};
use crabitty_core::plugins::PanelModel;
use crabitty_plugin_ui::{FirstUse, InstallConsent};

use super::{form, notify, pages, plugin_dialogs, plugin_panel, plugins, plugins_page, window};
use crate::form::Node;

pub use super::scripted::{
    AlertShown, MenuShown, SHOT_WAIT, Scripted, alerts_shown, alerts_waiting, files_opened,
    menus_shown, script_alert, script_menu_close, shot_taken,
};

/// Every form window: key, title, the ids of its controls.
pub fn forms() -> Vec<(u64, String, Vec<String>)> {
    form::facts()
}

/// The texts of form `key`'s labels, nested ones included.
pub fn texts(key: u64) -> Vec<String> {
    fn walk(nodes: &[Node], out: &mut Vec<String>) {
        for n in nodes {
            match n {
                Node::Label { text, .. } | Node::TextBlock(text) => out.push(text.clone()),
                Node::ListRow { text, .. } => out.push(text.clone()),
                Node::Row(c) | Node::Card(c) => walk(c, out),
                Node::Section {
                    title, children, ..
                } => {
                    out.push(title.clone());
                    walk(children, out);
                }
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    walk(&form::nodes(key), &mut out);
    out
}

/// Clicks control `id` of form `key`.
pub fn click(key: u64, id: &str) -> bool {
    form::click(key, id)
}

/// Whether control `id` of form `key` can be used.
pub fn enabled(key: u64, id: &str) -> Option<bool> {
    form::enabled(key, id)
}

/// Whether form `key` is open.
pub fn is_open(key: u64) -> bool {
    form::is_open(key)
}

/// The open page windows: (key, title).
pub fn page_windows() -> Vec<(u64, String)> {
    pages::open_pages()
}

/// The open plugin panels: (plugin, panel, key).
pub fn panels() -> Vec<(String, String, u64)> {
    plugin_panel::open_panels()
}

/// Opens or replaces a panel as `Host::show_plugin_panel` does.
pub fn show_panel(model: &PanelModel) {
    plugin_panel::show(model);
}

/// Opens the Plugins window; its key.
pub fn open_plugins() -> Option<u64> {
    plugins_page::open();
    plugins_page::window_key()
}

/// The plugins the window app's plugin host runs: (id, state), `None`
/// without a host.
pub fn host_plugins() -> Option<Vec<(String, String)>> {
    let c = plugins::process()?.with_plugin_bridge(|b| b.contributions())?;
    Some(
        c.plugins
            .iter()
            .map(|p| (p.id.clone(), format!("{:?}", p.state)))
            .collect(),
    )
}

static CONSENT: Mutex<Option<String>> = Mutex::new(None);

/// Opens an install consent; the answer is kept for [`consent_answer`].
pub fn install_consent(c: &InstallConsent) -> Option<u64> {
    plugin_dialogs::install_consent(
        c,
        Box::new(|grants| {
            if let Ok(mut a) = CONSENT.lock() {
                *a = Some(match grants {
                    Some(g) => format!("granted {}", g.len()),
                    None => "cancelled".to_owned(),
                });
            }
        }),
    )
}

/// Opens a first-use question; the answer is kept for [`consent_answer`].
pub fn first_use(q: &FirstUse) -> Option<u64> {
    plugin_dialogs::first_use(
        q,
        Box::new(|yes| {
            if let Ok(mut a) = CONSENT.lock() {
                *a = Some(if yes { "allowed" } else { "denied" }.to_owned());
            }
        }),
    )
}

/// The last consent answer.
pub fn consent_answer() -> Option<String> {
    CONSENT.lock().ok().and_then(|a| a.clone())
}

/// Whether a file panel is open.
pub fn file_panel_open() -> bool {
    plugin_dialogs::panel_open()
}

/// Whether terminal window `key` shows a sheet (the file panel shows as
/// one).
pub fn sheet_on(key: u64) -> bool {
    window::cell(key).is_some_and(|c| plugin_dialogs::has_sheet(&c.window))
}

/// Ends the open file panel as Cancel does.
pub fn cancel_file_panel() {
    plugin_dialogs::cancel_panel();
}

/// Runs action `id` in terminal window `key` as the menu bar does.
pub fn perform(key: u64, id: &str) {
    if let Ok(a) = crabitty_config::ActionRef::parse(id) {
        window::perform(key, &a);
    }
}

/// What the view tab terminal window `key` shows holds (its query, hits
/// with the selected one, the timeline's title and selected block, the
/// display pane's rows), read from the model the window draws it from;
/// `None` when the window shows no view tab. The same reading the Windows
/// shell writes into its test report.
pub fn view_facts(key: u64) -> Option<crabitty_core::views::ViewFacts> {
    window::with_shell(key, |s| s.terminal().and_then(|t| t.view_facts())).flatten()
}

/// A key a person presses in a view tab, by name: `up`, `down`, `enter`,
/// `escape`, `backspace`. Sent as AppKit key events through the
/// application to the window that has the keyboard, as the keyboard sends
/// them ([`super::testing::press`]). Returns false for another name.
pub fn press_named(name: &str) -> bool {
    // The characters AppKit gives these keys (NSEvent.h function-key
    // constants for the arrows).
    let (code, chars) = match name {
        "up" => (crate::keys::vk::UP_ARROW, "\u{F700}"),
        "down" => (0x7D, "\u{F701}"),
        "enter" => (crate::keys::vk::RETURN, "\r"),
        "escape" => (crate::keys::vk::ESCAPE, "\u{1b}"),
        "backspace" => (crate::keys::vk::DELETE, "\u{7f}"),
        _ => return false,
    };
    super::testing::press(code, chars, 0);
    true
}

/// Shows a notification as the core's policy hands one over, about the
/// focused pane of terminal window `key`.
pub fn notify(key: u64, title: &str) {
    let source = window::with_shell(key, |s| {
        s.terminal()
            .and_then(|t| Some((t.id(), *t.tabs().first()?, t.focused_pane())))
    })
    .flatten();
    if let Some(source) = source {
        notify::show(&DesktopNotification {
            id: NotificationId(7),
            title: title.to_owned(),
            body: "in the test".to_owned(),
            source,
            replaces: None,
            urgency: None,
        });
    }
}

/// What the system answered about notifications so far.
pub fn notifications_said() -> Vec<String> {
    notify::said()
}

/// This process's bundle identifier.
pub fn bundle_id() -> Option<String> {
    notify::bundle_id()
}

/// The system's number of form window `key` (for a picture), 0 when gone.
pub fn window_number(key: u64) -> isize {
    form::window(key).map_or(0, |w| super::sys::window_number(&w))
}

/// Closes form `key` as the program does (no `Closed` event).
pub fn close(key: u64) {
    form::close(key);
}

/// Closes form `key` as its close button does.
pub fn close_by_person(key: u64) {
    if let Some(w) = form::window(key) {
        super::sys::window_action(&w, objc2::sel!(performClose:));
    }
}

/// Closes a panel as its plugin does.
pub fn close_panel(plugin: &str, panel: &str) {
    plugin_panel::close(plugin, panel);
}
