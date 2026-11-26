//! The shipped manifest parses with the host's own parser and agrees with
//! the code: a component for the GUI only, started right after the first
//! frame, with exactly the permissions it uses (and no permission to start
//! sessions, which this version of the host cannot do), the actions,
//! status item and settings the code names, and the setting for the
//! layout `last` off by default.

use crabitty_plugin_api::manifest::{ArgumentKind, HostKind, Priority, SettingType};
use crabitty_plugin_api::{Manifest, PluginKind};
use crabitty_plugin_layouts::{glue, keep_last, text};

const MANIFEST: &str = include_str!("../plugin.toml");

fn manifest() -> Manifest {
    Manifest::parse(MANIFEST.as_bytes()).expect("the manifest parses")
}

#[test]
fn a_gui_component_started_after_the_first_frame() {
    let m = manifest();
    assert_eq!(m.kind, PluginKind::Component);
    assert!(m.runs_in(HostKind::Gui));
    assert!(!m.runs_in(HostKind::Daemon));
    assert_eq!(m.priority, Priority::PostFirstFrame);
    assert_eq!(m.entry.component.as_deref(), Some("layouts.wasm"));
    assert_eq!(
        m.activation
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        ["onStartupFinished"]
    );
}

#[test]
fn exactly_the_permissions_it_uses() {
    let m = manifest();
    let caps: Vec<String> = m.capabilities.iter().map(ToString::to_string).collect();
    assert_eq!(
        caps,
        [
            "windows.read",
            "windows.manage",
            "ui.prompt",
            "ui.status",
            "ui.notify"
        ]
    );
    assert!(
        !caps.iter().any(|c| c.starts_with("sessions.")),
        "no permission the host cannot serve"
    );
}

#[test]
fn actions_menus_status_and_settings_match_the_code() {
    let m = manifest();
    let save = m.action("save").expect("save");
    assert!(save.palette && save.argument == ArgumentKind::None);
    let apply = m.action("apply").expect("apply");
    assert!(apply.palette && apply.argument == ArgumentKind::Optional);
    let restore = m.action("restore").expect("restore");
    // Listed by the plugin itself, only while there is something to bring
    // back, under the same title.
    assert!(!restore.palette);
    assert_eq!(restore.title, text::RESTORE_ENTRY);
    assert_eq!(m.actions.len(), 3);
    let menus: Vec<&str> = m.menus.iter().map(|x| x.action.as_str()).collect();
    assert_eq!(menus, ["save", "apply"]);
    assert_eq!(m.status.len(), 1);
    assert_eq!(m.status[0].id, glue::STATUS_ITEM);

    let keep = m
        .settings
        .iter()
        .find(|s| s.key == glue::KEEP_LAST)
        .expect("keep_last");
    assert_eq!(keep.kind, SettingType::Bool);
    assert_eq!(keep.default, "false", "off by default");
    let wait = m
        .settings
        .iter()
        .find(|s| s.key == glue::LAST_WAIT)
        .expect("last_wait_seconds");
    assert_eq!(wait.kind, SettingType::Integer);
    assert_eq!(wait.default, keep_last::DEFAULT_WAIT_SECONDS.to_string());
    assert_eq!(wait.min, Some(1));
    assert_eq!(wait.max, Some(i64::from(keep_last::MAX_WAIT_SECONDS)));
    assert_eq!(m.settings.len(), 2);
}

#[test]
fn what_the_user_reads_names_no_internal_identifier() {
    let m = manifest();
    let mut shown: Vec<&str> = vec![&m.name, &m.description];
    shown.extend(m.actions.iter().map(|a| a.title.as_str()));
    shown.extend(m.menus.iter().map(|x| x.title.as_str()));
    shown.extend(m.status.iter().map(|s| s.title.as_str()));
    for s in &m.settings {
        shown.push(&s.title);
        shown.push(&s.description);
    }
    for s in shown {
        for word in ["windows.", "ui.", "_", "wasm", "plugin api", "D9", "spec"] {
            assert!(!s.contains(word), "{s:?} holds {word:?}");
        }
    }
}
