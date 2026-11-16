//! `[plugin."<id>"]` tables (`docs/specs/plugins.md` section 9.3): parsing,
//! the generic checks, the startup snapshot, diffing and lossless editing.

use hermitty_config::edit::{self, Edit};
use hermitty_config::plugin::{PluginTable, PluginValue};
use hermitty_config::{
    Config, Layer, Section, decode_snapshot, diff, encode_snapshot, parse_str, validate,
};

const FILE: &str = r#"
[font]
size = 13.0

# The failure counter.
[plugin."com.example.failures"]
label = "Failed"   # shown in the status item
count = 3
enabled = true
hosts = ["a", "b"]

[plugin."org.example.uninstalled"]
anything = "kept"
"#;

fn table(c: &Config, id: &str) -> PluginTable {
    c.plugin.get(id).cloned().unwrap_or_default()
}

#[test]
fn tables_parse_into_typed_values() {
    let l = parse_str(FILE, Layer::User).unwrap();
    assert!(l.warnings.is_empty(), "{:#?}", l.warnings);
    let t = table(&l.config, "com.example.failures");
    assert_eq!(t.get("label"), Some(&PluginValue::String("Failed".into())));
    assert_eq!(t.get("count"), Some(&PluginValue::Integer(3)));
    assert_eq!(t.get("enabled"), Some(&PluginValue::Bool(true)));
    assert_eq!(
        t.get("hosts"),
        Some(&PluginValue::StringList(vec!["a".into(), "b".into()]))
    );
    // A plugin that is not installed keeps its table.
    assert_eq!(
        table(&l.config, "org.example.uninstalled").get("anything"),
        Some(&PluginValue::String("kept".into()))
    );
    assert_eq!(validate(&l.config), Ok(()));
}

#[test]
fn bad_entries_are_warnings_and_left_out() {
    let text = r#"
[plugin."Not.An.Id"]
x = 1
[plugin."com.example.a"]
good = 1
"Bad-Key" = 2
ratio = 1.5
when = 1979-05-27
nested = { a = 1 }
mixed = ["a", 1]
nul = "a\u0000b"
[plugin."com.example.b"]
"#;
    let l = parse_str(text, Layer::User).expect("plugin tables never reject a file");
    let messages: Vec<&str> = l.warnings.iter().map(|d| d.message.as_str()).collect();
    assert_eq!(messages.len(), 7, "{messages:#?}");
    assert!(messages[0].contains("not a plugin id"), "{messages:#?}");
    assert!(!l.config.plugin.contains_key("Not.An.Id"));
    let a = table(&l.config, "com.example.a");
    assert_eq!(a.0.len(), 1, "{a:?}");
    assert_eq!(a.get("good"), Some(&PluginValue::Integer(1)));
    assert!(l.config.plugin.contains_key("com.example.b"));
}

#[test]
fn hostile_sizes_are_bounded() {
    let mut text = String::from("[plugin.\"com.example.big\"]\n");
    for i in 0..100 {
        text.push_str(&format!("k{i} = {i}\n"));
    }
    text.push_str(&format!("long = \"{}\"\n", "x".repeat(5000)));
    let l = parse_str(&text, Layer::User).unwrap();
    assert_eq!(table(&l.config, "com.example.big").0.len(), 64);
    assert!(!l.warnings.is_empty());
}

#[test]
fn every_existing_config_still_loads() {
    // A file without plugin tables loads exactly as before.
    let l = parse_str("[font]\nsize = 13.0\n", Layer::User).unwrap();
    assert!(l.config.plugin.is_empty());
    assert!(l.warnings.is_empty());
}

#[test]
fn snapshots_keep_the_tables() {
    let c = parse_str(FILE, Layer::User).unwrap().config;
    let bytes = encode_snapshot(7, &c);
    assert_eq!(decode_snapshot(&bytes, 7), Some(c.clone()));
    // A decoded snapshot with a table the validator would refuse is not
    // used.
    let mut bad = c;
    bad.plugin.insert("NOPE".into(), PluginTable::default());
    let bytes = encode_snapshot(7, &bad);
    assert_eq!(decode_snapshot(&bytes, 7), None);
}

#[test]
fn a_changed_table_is_a_live_plugins_change() {
    let a = parse_str(FILE, Layer::User).unwrap().config;
    let b = parse_str(&FILE.replace("count = 3", "count = 4"), Layer::User)
        .unwrap()
        .config;
    let changes = diff(&a, &b);
    assert_eq!(changes.len(), 1, "{changes:?}");
    assert_eq!(changes[0].section, Section::Plugins);
    assert_eq!(changes[0].path, "plugin");
}

#[test]
fn the_editor_writes_plugin_keys_losslessly() {
    let out = edit::apply_edits(
        FILE,
        &[Edit::set_in(
            &["plugin", "com.example.failures", "count"],
            toml_int(9),
        )],
    )
    .unwrap();
    assert_eq!(out, FILE.replace("count = 3", "count = 9"));

    // A new key in a new table.
    let out = edit::apply_edits(
        "[font]\nsize = 13.0\n",
        &[Edit::set_in(
            &["plugin", "com.example.new", "label"],
            edit::Value::String("x".into()),
        )],
    )
    .unwrap();
    let l = parse_str(&out, Layer::User).unwrap();
    assert_eq!(
        table(&l.config, "com.example.new").get("label"),
        Some(&PluginValue::String("x".into()))
    );
    assert!(out.starts_with("[font]\nsize = 13.0\n"), "{out}");

    // Reset removes the key and leaves the rest alone.
    let out = edit::apply_edits(
        FILE,
        &[Edit::unset_in(&["plugin", "com.example.failures", "count"])],
    )
    .unwrap();
    assert_eq!(out, FILE.replace("count = 3\n", ""));

    // Paths outside a plugin's own keys are refused.
    for bad in [
        &["plugin", "not-an-id", "x"][..],
        &["plugin", "com.example.failures", "Bad"][..],
        &["plugin", "com.example.failures", "a", "b"][..],
    ] {
        assert!(
            edit::apply_edits(FILE, &[Edit::set_in(bad, toml_int(1))]).is_err(),
            "{bad:?}"
        );
    }
}

fn toml_int(i: i64) -> edit::Value {
    edit::Value::Integer(i)
}
