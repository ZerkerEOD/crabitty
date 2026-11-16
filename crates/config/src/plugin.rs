//! `[plugin."<id>"]` tables (`docs/specs/plugins.md` section 9.3): one
//! table of settings per plugin, written by the settings screen through the
//! lossless editor and read by the plugin host.
//!
//! The configuration crate does not know which plugins are installed or
//! what they declare, so it checks only what holds for every plugin:
//!
//! - the table name is a plugin id: reverse DNS, at least three labels of
//!   `[a-z0-9][a-z0-9-]*`, 5 to 64 bytes (the plugin API's rule, repeated
//!   here because the launcher, which links this crate, links no plugin
//!   crate);
//! - keys are 1 to 32 bytes of `[a-z0-9_]` (the manifest's setting keys);
//! - values are booleans, integers, strings (at most [`MAX_STRING_BYTES`],
//!   no NUL) or arrays of such strings (at most [`MAX_LIST_ITEMS`]) — the
//!   value types a manifest can declare;
//! - at most [`MAX_PLUGIN_TABLES`] tables of at most [`MAX_KEYS`] keys.
//!
//! Anything else is a warning and that key (or table) is left out; a
//! plugin table never makes a file fail to load. Tables of plugins that are
//! not installed are kept (the plugin may come back). Checking a value
//! against the plugin's declared type, range and choices happens in the
//! core once the manifest index is known (`core::plugins::effective_settings`).
//!
//! In the startup snapshot a table is stored as a typed list
//! ([`PluginValue`]), not as TOML text: the snapshot is postcard, which
//! cannot carry untyped values, and the values are already restricted to
//! four types.

use std::borrow::Cow;
use std::collections::BTreeMap;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Most `[plugin."<id>"]` tables.
pub const MAX_PLUGIN_TABLES: usize = 256;
/// Most keys in one plugin's table (a manifest declares at most 64
/// settings).
pub const MAX_KEYS: usize = 64;
/// Longest string value, in bytes.
pub const MAX_STRING_BYTES: usize = 4096;
/// Most items in a string list.
pub const MAX_LIST_ITEMS: usize = 256;
/// Longest setting key, in bytes.
pub const MAX_KEY_BYTES: usize = 32;

/// One setting value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PluginValue {
    /// `true` / `false`.
    Bool(bool),
    /// An integer.
    Integer(i64),
    /// A string.
    String(String),
    /// A list of strings.
    StringList(Vec<String>),
}

impl PluginValue {
    /// As TOML.
    pub fn to_toml(&self) -> toml::Value {
        match self {
            Self::Bool(b) => toml::Value::Boolean(*b),
            Self::Integer(i) => toml::Value::Integer(*i),
            Self::String(s) => toml::Value::String(s.clone()),
            Self::StringList(l) => {
                toml::Value::Array(l.iter().cloned().map(toml::Value::String).collect())
            }
        }
    }

    /// From TOML, when it is one of the four types within bounds.
    pub fn from_toml(v: &toml::Value) -> Result<Self, String> {
        match v {
            toml::Value::Boolean(b) => Ok(Self::Bool(*b)),
            toml::Value::Integer(i) => Ok(Self::Integer(*i)),
            toml::Value::String(s) => check_string(s).map(|()| Self::String(s.clone())),
            toml::Value::Array(items) => {
                if items.len() > MAX_LIST_ITEMS {
                    return Err(format!("a list holds at most {MAX_LIST_ITEMS} strings"));
                }
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    match item {
                        toml::Value::String(s) => {
                            check_string(s)?;
                            out.push(s.clone());
                        }
                        _ => return Err("a list may hold strings only".into()),
                    }
                }
                Ok(Self::StringList(out))
            }
            toml::Value::Float(_) => Err("a plugin setting cannot be a float".into()),
            toml::Value::Datetime(_) => Err("a plugin setting cannot be a date-time".into()),
            toml::Value::Table(_) => Err("a plugin setting cannot be a table".into()),
        }
    }

    /// The value as TOML text (`true`, `5`, `"x"`, `["a", "b"]`), the form
    /// manifest defaults use.
    pub fn to_toml_text(&self) -> String {
        fn quote(s: &str) -> String {
            let mut out = String::with_capacity(s.len() + 2);
            out.push('"');
            for c in s.chars() {
                match c {
                    '"' => out.push_str("\\\""),
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
                    c => out.push(c),
                }
            }
            out.push('"');
            out
        }
        match self {
            Self::Bool(b) => b.to_string(),
            Self::Integer(i) => i.to_string(),
            Self::String(s) => quote(s),
            Self::StringList(l) => {
                let items: Vec<String> = l.iter().map(|s| quote(s)).collect();
                format!("[{}]", items.join(", "))
            }
        }
    }

    /// Parses TOML text of one value (a manifest default).
    pub fn parse_toml_text(text: &str) -> Option<Self> {
        if text.len() > MAX_STRING_BYTES * 2 {
            return None;
        }
        let table: toml::Table = toml::from_str(&format!("v = {text}")).ok()?;
        Self::from_toml(table.get("v")?).ok()
    }
}

fn check_string(s: &str) -> Result<(), String> {
    if s.len() > MAX_STRING_BYTES {
        Err(format!("a string is at most {MAX_STRING_BYTES} bytes"))
    } else if s.contains('\0') {
        Err("a string must not contain NUL".into())
    } else {
        Ok(())
    }
}

/// Whether `id` is a valid plugin id (reverse DNS, at least three labels of
/// `[a-z0-9][a-z0-9-]*`, 5 to 64 bytes).
pub fn is_plugin_id(id: &str) -> bool {
    (5..=64).contains(&id.len())
        && id.split('.').count() >= 3
        && id.split('.').all(|label| {
            let b = label.as_bytes();
            !b.is_empty()
                && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
                && b.iter()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
        })
}

/// Whether `key` is a valid setting key (1 to 32 bytes of `[a-z0-9_]`).
pub fn is_setting_key(key: &str) -> bool {
    (1..=MAX_KEY_BYTES).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// One plugin's table: setting key to value.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PluginTable(pub BTreeMap<String, PluginValue>);

impl PluginTable {
    /// The value of `key`.
    pub fn get(&self, key: &str) -> Option<&PluginValue> {
        self.0.get(key)
    }

    /// Checks a table as the validator does (for a decoded snapshot).
    pub(crate) fn check(&self) -> Result<(), String> {
        if self.0.len() > MAX_KEYS {
            return Err(format!("a plugin table holds at most {MAX_KEYS} keys"));
        }
        for (k, v) in &self.0 {
            if !is_setting_key(k) {
                return Err(format!("invalid plugin setting key {k:?}"));
            }
            PluginValue::from_toml(&v.to_toml())?;
        }
        Ok(())
    }
}

/// The snapshot form of a value.
#[derive(Serialize, Deserialize)]
enum Compact {
    Bool(bool),
    Integer(i64),
    String(String),
    StringList(Vec<String>),
}

impl Serialize for PluginTable {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if s.is_human_readable() {
            let t: toml::Table = self
                .0
                .iter()
                .map(|(k, v)| (k.clone(), v.to_toml()))
                .collect();
            t.serialize(s)
        } else {
            let list: Vec<(&String, Compact)> = self
                .0
                .iter()
                .map(|(k, v)| {
                    let c = match v {
                        PluginValue::Bool(b) => Compact::Bool(*b),
                        PluginValue::Integer(i) => Compact::Integer(*i),
                        PluginValue::String(x) => Compact::String(x.clone()),
                        PluginValue::StringList(l) => Compact::StringList(l.clone()),
                    };
                    (k, c)
                })
                .collect();
            list.serialize(s)
        }
    }
}

impl<'de> Deserialize<'de> for PluginTable {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        if d.is_human_readable() {
            let t = toml::Table::deserialize(d)?;
            let mut out = BTreeMap::new();
            for (k, v) in &t {
                let v = PluginValue::from_toml(v).map_err(D::Error::custom)?;
                out.insert(k.clone(), v);
            }
            Ok(Self(out))
        } else {
            let list = Vec::<(String, Compact)>::deserialize(d)?;
            Ok(Self(
                list.into_iter()
                    .map(|(k, c)| {
                        let v = match c {
                            Compact::Bool(b) => PluginValue::Bool(b),
                            Compact::Integer(i) => PluginValue::Integer(i),
                            Compact::String(s) => PluginValue::String(s),
                            Compact::StringList(l) => PluginValue::StringList(l),
                        };
                        (k, v)
                    })
                    .collect(),
            ))
        }
    }
}

impl JsonSchema for PluginTable {
    fn schema_name() -> Cow<'static, str> {
        "PluginSettings".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "object",
            "description": "One plugin's settings, as its manifest declares them: booleans, integers, strings and lists of strings. Edited on the plugin's settings page.",
            "propertyNames": { "pattern": "^[a-z0-9_]{1,32}$" },
            "maxProperties": MAX_KEYS,
            "additionalProperties": {
                "anyOf": [
                    { "type": "boolean" },
                    { "type": "integer" },
                    { "type": "string", "maxLength": MAX_STRING_BYTES },
                    {
                        "type": "array",
                        "items": { "type": "string", "maxLength": MAX_STRING_BYTES },
                        "maxItems": MAX_LIST_ITEMS
                    }
                ]
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_ids() {
        for ok in ["com.example.hello", "io.a-b.c9", "a.b.c.d"] {
            assert!(is_plugin_id(ok), "{ok}");
        }
        for bad in [
            "",
            "a.b",
            "com.Example.x",
            "com..x",
            "com.-x.y",
            "com.example.hel_lo",
            "com.example.hello/x",
        ] {
            assert!(!is_plugin_id(bad), "{bad}");
        }
        assert!(!is_plugin_id(&format!("a.b.{}", "c".repeat(62))));
    }

    #[test]
    fn toml_text_round_trips() {
        for v in [
            PluginValue::Bool(true),
            PluginValue::Integer(-5),
            PluginValue::String("a \"q\" \\ \n\t\u{1}".into()),
            PluginValue::StringList(vec!["x".into(), "y z".into()]),
            PluginValue::StringList(Vec::new()),
        ] {
            assert_eq!(PluginValue::parse_toml_text(&v.to_toml_text()), Some(v));
        }
        assert_eq!(PluginValue::parse_toml_text("1.5"), None);
        assert_eq!(PluginValue::parse_toml_text("{ a = 1 }"), None);
    }

    #[test]
    fn snapshot_form_round_trips() {
        let mut t = PluginTable::default();
        t.0.insert("label".into(), PluginValue::String("Fails".into()));
        t.0.insert("count".into(), PluginValue::Integer(3));
        t.0.insert("on".into(), PluginValue::Bool(false));
        t.0.insert("hosts".into(), PluginValue::StringList(vec!["a".into()]));
        let bytes = postcard::to_stdvec(&t).unwrap();
        assert_eq!(postcard::from_bytes::<PluginTable>(&bytes).unwrap(), t);
    }
}
