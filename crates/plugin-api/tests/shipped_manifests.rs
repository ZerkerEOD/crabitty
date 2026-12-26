//! Every manifest in the repository parses: the bundled plugins and the
//! SDK template (plugins spec 12, 11).

use crabitty_plugin_api::manifest::HostKind;
use crabitty_plugin_api::{Manifest, PluginKind};

fn read(rel: &str) -> Manifest {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let bytes = std::fs::read(root.join(rel)).unwrap();
    Manifest::parse(&bytes).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

/// Broken, a bundled plugin would be missing from the application without
/// a word: its manifest does not parse, or the scripts that lay the plugins
/// out look for it in another place.
#[test]
fn bundled_and_template_manifests_parse() {
    let bundled = [
        ("agents-ui/pkg/plugin.toml", PluginKind::Component),
        ("agents/plugin.toml", PluginKind::Service),
        ("audit-log/plugin.toml", PluginKind::Service),
        ("layouts/plugin.toml", PluginKind::Component),
        ("notify-channels/plugin.toml", PluginKind::Component),
        ("repositories/plugin.toml", PluginKind::Service),
        ("ssh-manager/plugin.toml", PluginKind::Service),
    ];
    for (path, kind) in bundled {
        let m = read(&format!("plugins/{path}"));
        assert_eq!(m.kind, kind, "{path}");
        if kind == PluginKind::Service {
            let e = &m.entry;
            assert!(
                e.linux.is_some() && e.macos.is_some() && e.windows.is_some(),
                "{path} has a program for every system"
            );
        }
    }
    // The list above is every one there is.
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins");
    let mut found: Vec<String> = std::fs::read_dir(&root)
        .unwrap()
        .flatten()
        .flat_map(|d| {
            ["plugin.toml", "pkg/plugin.toml"].map(|f| (d.file_name(), d.path().join(f), f))
        })
        .filter(|(_, p, _)| p.is_file())
        .map(|(name, _, f)| format!("{}/{f}", name.to_string_lossy()))
        .collect();
    found.sort();
    assert_eq!(found, bundled.map(|(p, _)| p.to_owned()));
    assert_eq!(
        read("sdk/rust/template/plugin.toml").kind,
        PluginKind::Component
    );
}

/// Broken, the Repositories plugin would run in the session daemon, where
/// it has nothing to show, or its key would be gone.
#[test]
fn repositories_is_the_windows_and_has_a_key() {
    let m = read("plugins/repositories/plugin.toml");
    assert_eq!(m.hosts, [HostKind::Gui]);
    let keys: Vec<&str> = m
        .actions
        .iter()
        .flat_map(|a| a.keys.iter().map(String::as_str))
        .collect();
    assert_eq!(keys, ["ctrl+alt+g"]);
}

/// The audit log's full-screen setting shows words, not its raw values.
#[test]
fn the_audit_logs_choices_have_words() {
    let m = read("plugins/audit-log/plugin.toml");
    let s = m
        .settings
        .iter()
        .find(|s| s.key == "output_fullscreen")
        .expect("the full-screen setting");
    let c: Vec<(&str, &str)> = s
        .choices
        .iter()
        .map(|c| (c.value.as_str(), c.label.as_str()))
        .collect();
    assert_eq!(
        c,
        [
            ("marker", "Only how long it ran"),
            ("keep", "Everything it drew")
        ]
    );
}
