//! Every manifest in the repository parses: the bundled plugins and the
//! SDK template (plugins spec 12, 11).

use crabitty_plugin_api::{Manifest, PluginKind};

fn read(rel: &str) -> Manifest {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let bytes = std::fs::read(root.join(rel)).unwrap();
    Manifest::parse(&bytes).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

#[test]
fn bundled_and_template_manifests_parse() {
    assert_eq!(
        read("plugins/ssh-manager/plugin.toml").kind,
        PluginKind::Service
    );
    assert_eq!(
        read("plugins/audit-log/plugin.toml").kind,
        PluginKind::Service
    );
    assert_eq!(
        read("sdk/rust/template/plugin.toml").kind,
        PluginKind::Component
    );
}
