//! The manifest against the program: the settings the card shows are the
//! ones the screen reads, and what the plugin declares is what its two
//! roles use.

use crabitty_core::plugins::PluginSettingKind;
use crabitty_plugin_api::manifest::{ArgumentKind, HostKind, MenuLocation};
use crabitty_plugin_api::{Manifest, PluginKind};
use crabitty_plugin_repositories::part::host::ITEM;
use crabitty_plugin_repositories::{PLUGIN_ID, VERSION, settings};

fn manifest() -> Manifest {
    Manifest::parse(include_bytes!("../plugin.toml")).expect("the manifest is read")
}

fn value(text: &str) -> toml::Value {
    toml::from_str::<toml::Table>(&format!("v = {text}"))
        .unwrap_or_else(|e| panic!("{text}: {e}"))
        .remove("v")
        .expect("a value")
}

/// A kind without the words the card shows for a choice, which are the
/// manifest's alone.
fn plain(kind: &PluginSettingKind) -> PluginSettingKind {
    match kind {
        PluginSettingKind::Choice(c) => {
            PluginSettingKind::Choice(c.iter().map(|(v, _)| (v.clone(), String::new())).collect())
        }
        k => k.clone(),
    }
}

// Broken, the settings card would show a default or a range the screen does
// not use, or a setting would exist for one of the two only.
#[test]
fn the_card_and_the_screen_have_the_same_settings() {
    let shown = crabitty_plugin_host::activation::settings_page(&manifest());
    let used = settings::page();
    assert_eq!((&shown.plugin, &shown.name), (&used.plugin, &used.name));
    let keys = |p: &crabitty_core::plugins::PluginSettingsPage| -> Vec<String> {
        p.settings.iter().map(|s| s.key.clone()).collect()
    };
    assert_eq!(keys(&shown), keys(&used));
    for (a, b) in shown.settings.iter().zip(&used.settings) {
        assert_eq!(plain(&a.kind), plain(&b.kind), "{}", a.key);
        assert_eq!(value(&a.default), value(&b.default), "{}", a.key);
        assert!(
            !a.title.is_empty() && !a.description.is_empty(),
            "{}",
            a.key
        );
        // A choice says something a person reads, not its value.
        if let PluginSettingKind::Choice(c) = &a.kind {
            assert!(c.iter().all(|(v, l)| v != l), "{}: {c:?}", a.key);
        }
    }
}

// Broken, the screen would name a setting ("Open with", "Editor") that the
// card calls something else.
#[test]
fn settings_have_the_names_the_screen_uses() {
    let m = manifest();
    let title = |key: &str| {
        let s = m.settings.iter().find(|s| s.key == key);
        s.map(|s| s.title.clone()).unwrap_or_default()
    };
    assert_eq!(title("open_with"), "Open with");
    assert_eq!(title("editor"), "Editor");
}

// Broken, the plugin would ask for more than it uses, start another
// program than its own, or say another version than its program.
#[test]
fn what_is_declared_is_what_is_used() {
    let m = manifest();
    assert_eq!(m.id.to_string(), PLUGIN_ID);
    assert_eq!(m.version.to_string(), VERSION);
    assert_eq!(m.kind, PluginKind::Service);
    assert_eq!(m.hosts, [HostKind::Gui]);
    let caps: Vec<String> = m.capabilities.iter().map(ToString::to_string).collect();
    assert_eq!(
        caps,
        [
            "terminal.info",
            "ui.status",
            "pane.open:repositories",
            "process.spawn:git"
        ]
    );
    let exe = env!("CARGO_BIN_EXE_repositories");
    let exe = std::path::Path::new(exe).file_stem().expect("a name");
    let exe = exe.to_str().expect("text");
    assert_eq!(m.entry.linux.as_deref(), Some(&*format!("bin/{exe}")));
    assert_eq!(m.entry.macos.as_deref(), Some(&*format!("bin/{exe}")));
    assert_eq!(m.entry.windows.as_deref(), Some(&*format!("bin/{exe}.exe")));

    let actions: Vec<(&str, &str, ArgumentKind)> = m
        .actions
        .iter()
        .map(|a| (a.name.as_str(), a.title.as_str(), a.argument))
        .collect();
    assert_eq!(
        actions,
        [
            ("open", "Repositories", ArgumentKind::Optional),
            ("activity", "Repositories: Activity", ArgumentKind::None),
        ]
    );
    assert_eq!(m.actions[0].keys, ["ctrl+alt+g"]);
    let menus: Vec<(MenuLocation, &str)> = m
        .menus
        .iter()
        .map(|e| (e.location, e.action.as_str()))
        .collect();
    assert_eq!(
        menus,
        [
            (MenuLocation::NewTab, "open"),
            (MenuLocation::Context, "open")
        ]
    );
    assert_eq!(m.status.len(), 1);
    assert_eq!(m.status[0].id, ITEM);
}

// Broken, the key would be one the window has already, so that it would be
// skipped for everybody.
#[test]
fn the_default_key_is_free() {
    use crabitty_core::keybind::Chord;
    let key = &manifest().actions[0].keys[0];
    let chord = Chord::parse(key).expect("a key");
    let config = crabitty_config::Config::default();
    let model = crabitty_core::help::HelpModel::from_config(&config);
    for s in model.sections() {
        for l in &s.lines {
            assert!(!l.keys.contains(&chord.to_string()), "{key}: {}", l.title);
        }
    }
}
