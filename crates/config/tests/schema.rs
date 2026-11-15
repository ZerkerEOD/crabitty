//! The generated JSON Schema (renderer spec section 11.6) and the scope
//! table checked against it (section 11.2).

use std::collections::BTreeSet;
use std::path::Path;

use hermitty_config::{SETTINGS, json_schema};
use serde_json::Value;

const COMMITTED: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/config/config-v1.schema.json"
);

/// The schema as committed: pretty JSON with a final newline.
fn rendered() -> String {
    format!("{:#}\n", json_schema().as_value())
}

/// Fails when `docs/config/config-v1.schema.json` is not what the types
/// generate. Run with `BLESS=1` to rewrite it.
#[test]
fn committed_schema_is_current() {
    let fresh = rendered();
    if std::env::var_os("BLESS").is_some_and(|v| !v.is_empty()) {
        let path = Path::new(COMMITTED);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).expect("create docs/config");
        }
        std::fs::write(path, &fresh).expect("write the schema");
    }
    let committed = std::fs::read_to_string(Path::new(COMMITTED))
        .expect("docs/config/config-v1.schema.json is missing; run the tests with BLESS=1");
    // Windows checkouts may convert line endings.
    let committed = committed.replace("\r\n", "\n");
    assert!(
        committed == fresh,
        "docs/config/config-v1.schema.json is stale; run `BLESS=1 cargo test --test schema` in crates/config"
    );
}

fn resolve<'a>(root: &'a Value, mut v: &'a Value) -> &'a Value {
    // `{"$ref": "#/$defs/Font"}`, possibly wrapped in `allOf`.
    loop {
        if let Some(r) = v.get("$ref").and_then(Value::as_str) {
            let name = r.strip_prefix("#/$defs/").expect("local ref");
            v = &root["$defs"][name];
        } else if let Some(all) = v.get("allOf").and_then(Value::as_array) {
            v = &all[0];
        } else {
            return v;
        }
    }
}

/// Dotted paths of the schema's leaves: properties whose schema has no
/// `properties` of its own (maps such as `keybinds` and `shell.env` are
/// leaves).
fn leaves() -> BTreeSet<String> {
    let schema = json_schema();
    let root = schema.as_value();
    let mut out = BTreeSet::new();
    let mut stack = vec![(String::new(), root)];
    while let Some((prefix, node)) = stack.pop() {
        let props = node["properties"].as_object().expect("object schema");
        for (key, sub) in props {
            let path = if prefix.is_empty() {
                key.clone()
            } else {
                format!("{prefix}.{key}")
            };
            let sub = resolve(root, sub);
            if sub.get("properties").is_some() {
                stack.push((path, sub));
            } else {
                out.insert(path);
            }
        }
    }
    out
}

#[test]
fn every_schema_key_has_exactly_one_scope() {
    let table: Vec<_> = SETTINGS.iter().map(|s| s.path.to_owned()).collect();
    let unique: BTreeSet<_> = table.iter().cloned().collect();
    assert_eq!(unique.len(), table.len(), "a path is listed twice");
    let schema = leaves();
    let missing: Vec<_> = schema.difference(&unique).collect();
    let extra: Vec<_> = unique.difference(&schema).collect();
    assert!(
        missing.is_empty() && extra.is_empty(),
        "keys without a scope: {missing:?}; scopes without a key: {extra:?}"
    );
}

#[test]
fn schema_declares_ranges_and_defaults() {
    let schema = json_schema();
    let v = schema.as_value();
    let font = &v["$defs"]["Font"]["properties"]["size"];
    assert_eq!(font["minimum"].as_f64(), Some(4.0), "{font}");
    assert_eq!(font["maximum"].as_f64(), Some(200.0), "{font}");
    assert_eq!(
        v["properties"]["font"]["default"]["size"].as_f64(),
        Some(11.0)
    );
}
