//! Validation: the parsed document against [`KINDS`](crate::keys::KINDS),
//! and a resolved [`Config`] against the same bounds (for snapshots that
//! did not come from TOML).

use toml::Spanned;
use toml::de::{DeTable, DeValue};

use crate::keys::{self, Kind, MAX_CHORD_BYTES, MAX_PALETTE};
use crate::load::Sink;
use crate::{ColorValue, Config, SCHEMA_VERSION};

/// Where a diagnostic points.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Located {
    /// A byte offset into the text.
    Offset(usize),
    /// Already a 1-based line and column.
    LineCol(u32, u32),
    /// The whole file.
    Unknown,
}

fn at<T>(v: &Spanned<T>) -> Located {
    Located::Offset(v.span().start)
}

/// Validates a parsed document and returns its known keys as a plain table
/// (unknown keys dropped with a warning, invalid values dropped with an
/// error).
pub(crate) fn walk_document(text: &str, doc: &DeTable<'_>, sink: &mut Sink<'_>) -> toml::Table {
    // A file from a newer schema is rejected on its version alone; its
    // other keys would only produce noise.
    if let Some((_, v)) = doc.iter().find(|(k, _)| k.get_ref() == "version")
        && let DeValue::Integer(i) = v.get_ref()
        && let Ok(n) = i64::from_str_radix(i.as_str(), i.radix())
        && n > i64::from(SCHEMA_VERSION)
    {
        sink.error(
            text,
            at(v),
            format!(
                "this file uses config schema version {n}; this build reads version {SCHEMA_VERSION}"
            ),
        );
        return toml::Table::new();
    }
    let mut out = toml::Table::new();
    walk_table(text, doc, "", &mut out, sink);
    out
}

fn walk_table(
    text: &str,
    table: &DeTable<'_>,
    prefix: &str,
    out: &mut toml::Table,
    sink: &mut Sink<'_>,
) {
    for (key, value) in table {
        let name: &str = key.get_ref();
        let path = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}.{name}")
        };
        if let Some(kind) = keys::kind_of(&path) {
            if let Some(v) = check(text, &path, kind, value, sink) {
                out.insert(name.to_owned(), v);
            }
        } else if keys::is_section(&path) {
            match value.get_ref() {
                DeValue::Table(sub) => {
                    let entry = out
                        .entry(name.to_owned())
                        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
                    if let toml::Value::Table(sub_out) = entry {
                        walk_table(text, sub, &path, sub_out, sink);
                    }
                }
                other => sink.error(
                    text,
                    at(value),
                    format!("`{path}` must be a table, found {}", type_name(other)),
                ),
            }
        } else if sink.is_full() {
            // Counted, not formatted.
            sink.warning(text, at(key), String::new());
        } else {
            let hint = keys::replaced_by(&path)
                .map(|s| format!("; it was replaced by {s}"))
                .or_else(|| keys::suggest(&path).map(|s| format!("; did you mean `{s}`?")))
                .unwrap_or_default();
            sink.warning(
                text,
                at(key),
                format!("unknown key `{}` is ignored{hint}", clip(&path)),
            );
        }
    }
}

/// Keys in messages are clipped: a hostile file can have huge keys.
fn clip(s: &str) -> String {
    const MAX: usize = 80;
    if s.chars().count() <= MAX {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(MAX).collect();
    out.push('…');
    out
}

fn type_name(v: &DeValue<'_>) -> &'static str {
    match v {
        DeValue::String(_) => "a string",
        DeValue::Integer(_) => "an integer",
        DeValue::Float(_) => "a float",
        DeValue::Boolean(_) => "a boolean",
        DeValue::Datetime(_) => "a date-time",
        DeValue::Array(_) => "an array",
        DeValue::Table(_) => "a table",
    }
}

fn mismatch(text: &str, path: &str, kind: Kind, v: &Spanned<DeValue<'_>>, sink: &mut Sink<'_>) {
    sink.error(
        text,
        at(v),
        format!(
            "`{path}` expects {}, found {}",
            kind.expected(),
            type_name(v.get_ref())
        ),
    );
}

/// A string without NUL (paths and arguments reach `execve` and the
/// environment, where NUL cannot be represented).
fn string(text: &str, path: &str, v: &Spanned<DeValue<'_>>, sink: &mut Sink<'_>) -> Option<String> {
    match v.get_ref() {
        DeValue::String(s) if s.contains('\0') => {
            sink.error(text, at(v), format!("`{path}` must not contain NUL"));
            None
        }
        DeValue::String(s) => Some(s.to_string()),
        _ => {
            mismatch(text, path, Kind::Str, v, sink);
            None
        }
    }
}

fn color(
    text: &str,
    path: &str,
    v: &Spanned<DeValue<'_>>,
    sink: &mut Sink<'_>,
) -> Option<toml::Value> {
    match v.get_ref() {
        DeValue::String(s) => match ColorValue::try_from(s.to_string()) {
            Ok(c) => Some(toml::Value::String(c.into())),
            Err(e) => {
                sink.error(text, at(v), format!("`{path}`: {e}"));
                None
            }
        },
        _ => {
            mismatch(text, path, Kind::Color, v, sink);
            None
        }
    }
}

fn integer(i: &toml::de::DeInteger<'_>) -> Option<i64> {
    i64::from_str_radix(i.as_str(), i.radix()).ok()
}

/// Checks one value; `None` when it is invalid (the error is in the sink).
fn check(
    text: &str,
    path: &str,
    kind: Kind,
    v: &Spanned<DeValue<'_>>,
    sink: &mut Sink<'_>,
) -> Option<toml::Value> {
    use toml::Value as V;
    match (kind, v.get_ref()) {
        (Kind::Bool, DeValue::Boolean(b)) => Some(V::Boolean(*b)),
        (Kind::Int { min, max }, DeValue::Integer(i)) => match integer(i) {
            Some(n) if (min..=max).contains(&n) => Some(V::Integer(n)),
            _ => {
                sink.error(
                    text,
                    at(v),
                    format!("`{path}` must be between {min} and {max}, found {i}"),
                );
                None
            }
        },
        (Kind::Float { min, max }, DeValue::Integer(_) | DeValue::Float(_)) => {
            let n = match v.get_ref() {
                DeValue::Integer(i) => integer(i).map(|n| n as f64),
                DeValue::Float(f) => f.as_str().parse::<f64>().ok(),
                _ => None,
            };
            let raw = match v.get_ref() {
                DeValue::Integer(i) => i.to_string(),
                DeValue::Float(f) => f.to_string(),
                _ => String::new(),
            };
            // `-0.0` and NaN fail the range check too.
            match n {
                Some(n) if n >= min && n <= max => Some(V::Float(n)),
                _ => {
                    sink.error(
                        text,
                        at(v),
                        format!("`{path}` must be between {min} and {max}, found {raw}"),
                    );
                    None
                }
            }
        }
        (Kind::Str, DeValue::String(_)) => string(text, path, v, sink).map(V::String),
        (Kind::StrList, DeValue::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            let mut ok = true;
            for item in items.iter() {
                match string(text, path, item, sink) {
                    Some(s) => out.push(V::String(s)),
                    None => ok = false,
                }
            }
            ok.then_some(V::Array(out))
        }
        (Kind::Color, DeValue::String(_)) => color(text, path, v, sink),
        (Kind::ColorList { max_len }, DeValue::Array(items)) => {
            if items.len() > max_len {
                sink.error(
                    text,
                    at(v),
                    format!(
                        "`{path}` has {} entries; at most {max_len} are allowed",
                        items.len()
                    ),
                );
                return None;
            }
            let mut out = Vec::with_capacity(items.len());
            let mut ok = true;
            for item in items.iter() {
                match color(text, path, item, sink) {
                    Some(c) => out.push(c),
                    None => ok = false,
                }
            }
            ok.then_some(V::Array(out))
        }
        (Kind::Enum(names), DeValue::String(s)) => {
            if names.contains(&s.as_ref()) {
                Some(V::String(s.to_string()))
            } else {
                sink.error(
                    text,
                    at(v),
                    format!(
                        "`{path}` must be {}, found \"{}\"",
                        kind.expected(),
                        clip(s)
                    ),
                );
                None
            }
        }
        (Kind::EnvMap, DeValue::Table(t)) => {
            let mut out = toml::Table::new();
            let mut ok = true;
            for (name, value) in t {
                let n: &str = name.get_ref();
                if n.is_empty() || n.contains(['=', '\0']) {
                    sink.error(
                        text,
                        at(name),
                        format!(
                            "`{path}`: \"{}\" is not a valid variable name (empty, `=` or NUL)",
                            clip(n)
                        ),
                    );
                    ok = false;
                    continue;
                }
                match string(text, &format!("{path}.{}", clip(n)), value, sink) {
                    Some(s) => {
                        out.insert(n.to_owned(), V::String(s));
                    }
                    None => ok = false,
                }
            }
            ok.then_some(V::Table(out))
        }
        (Kind::Keybinds, DeValue::Table(t)) => {
            let mut out = toml::Table::new();
            let mut ok = true;
            for (chord, action) in t {
                let c: &str = chord.get_ref();
                if c.is_empty() || c.len() > MAX_CHORD_BYTES || c.contains('\0') {
                    sink.error(
                        text,
                        at(chord),
                        format!(
                            "`{path}`: a key chord must be 1 to {MAX_CHORD_BYTES} bytes without NUL"
                        ),
                    );
                    ok = false;
                    continue;
                }
                match action.get_ref() {
                    DeValue::String(a) if crate::ActionRef::parse(a).is_ok() => {
                        out.insert(c.to_owned(), V::String(a.to_string()));
                    }
                    other => {
                        let found = match other {
                            DeValue::String(a) => format!("\"{}\"", clip(a)),
                            other => type_name(other).to_owned(),
                        };
                        sink.error(
                            text,
                            at(action),
                            format!(
                                "`{path}.{}`: expected an action ({}, or a plugin's \
                                 namespaced id, optionally followed by `:argument`), found {found}",
                                clip(c),
                                keys::quoted_list(crate::BUILTIN_ACTION_IDS)
                            ),
                        );
                        ok = false;
                    }
                }
            }
            ok.then_some(V::Table(out))
        }
        (Kind::Theme, DeValue::String(_)) => string(text, path, v, sink).map(V::String),
        (Kind::Theme, DeValue::Table(t)) => {
            let mut out = toml::Table::new();
            let mut ok = true;
            for (name, value) in t {
                let n: &str = name.get_ref();
                if n != "dark" && n != "light" {
                    sink.error(
                        text,
                        at(name),
                        format!(
                            "`{path}` takes only `dark` and `light`, found `{}`",
                            clip(n)
                        ),
                    );
                    ok = false;
                    continue;
                }
                match string(text, &format!("{path}.{n}"), value, sink) {
                    Some(s) => {
                        out.insert(n.to_owned(), V::String(s));
                    }
                    None => ok = false,
                }
            }
            if ok && out.len() != 2 {
                sink.error(
                    text,
                    at(v),
                    format!("`{path}` needs both `dark` and `light`"),
                );
                ok = false;
            }
            ok.then_some(V::Table(out))
        }
        (Kind::Profiles, DeValue::Table(t)) => profiles(text, path, t, sink),
        (Kind::PluginTables, DeValue::Table(t)) => Some(plugin_tables(text, path, t, sink)),
        (Kind::Duration { min_ms, max_ms }, DeValue::String(s)) => {
            use crate::units::Duration;
            match Duration::parse(s) {
                Ok(d) if (min_ms..=max_ms).contains(&d.as_millis()) => {
                    Some(V::String(s.to_string()))
                }
                Ok(d) => {
                    let (lo, hi) = (Duration::from_millis(min_ms), Duration::from_millis(max_ms));
                    sink.error(
                        text,
                        at(v),
                        format!("`{path}` must be between \"{lo}\" and \"{hi}\", found \"{d}\""),
                    );
                    None
                }
                Err(e) => {
                    sink.error(text, at(v), format!("`{path}`: {e}"));
                    None
                }
            }
        }
        (Kind::Size { min, max }, DeValue::String(s)) => {
            use crate::units::ByteSize;
            match ByteSize::parse(s) {
                Ok(b) if (min..=max).contains(&b.as_bytes()) => Some(V::String(s.to_string())),
                Ok(b) => {
                    let (lo, hi) = (ByteSize::from_bytes(min), ByteSize::from_bytes(max));
                    sink.error(
                        text,
                        at(v),
                        format!("`{path}` must be between \"{lo}\" and \"{hi}\", found \"{b}\""),
                    );
                    None
                }
                Err(e) => {
                    sink.error(text, at(v), format!("`{path}`: {e}"));
                    None
                }
            }
        }
        (Kind::LineLimit, DeValue::Integer(i)) => match integer(i) {
            Some(n) if (0..=i64::from(u32::MAX)).contains(&n) => Some(V::Integer(n)),
            _ => {
                sink.error(
                    text,
                    at(v),
                    format!(
                        "`{path}` must be between 0 and {}, or \"unlimited\", found {i}",
                        u32::MAX
                    ),
                );
                None
            }
        },
        (Kind::LineLimit, DeValue::String(s)) => {
            if s.as_ref() == crate::units::UNLIMITED {
                Some(V::String(s.to_string()))
            } else {
                sink.error(
                    text,
                    at(v),
                    format!(
                        "`{path}` must be a number of lines or \"unlimited\", found \"{}\"",
                        clip(s)
                    ),
                );
                None
            }
        }
        (Kind::MemoryLimit, DeValue::String(s)) => match crate::units::MemoryLimit::parse(s) {
            Ok(_) => Some(V::String(s.to_string())),
            Err(e) => {
                sink.error(text, at(v), format!("`{path}`: {e}"));
                None
            }
        },
        (Kind::Cap, DeValue::Boolean(b)) => Some(V::Boolean(*b)),
        (Kind::Cap, DeValue::String(s)) => {
            if crate::units::Cap::from_str_value(s).is_some() {
                Some(V::String(s.to_string()))
            } else {
                sink.error(
                    text,
                    at(v),
                    format!(
                        "`{path}` must be \"auto\", true or false, found \"{}\"",
                        clip(s)
                    ),
                );
                None
            }
        }
        (Kind::Prefix, DeValue::String(s)) => {
            checked_string(text, path, v, crate::remote::prefix_error(s), sink)
        }
        (Kind::HostLabel, DeValue::String(s)) => {
            checked_string(text, path, v, crate::remote::host_label_error(s), sink)
        }
        (Kind::RelayUrl, DeValue::String(s)) => {
            checked_string(text, path, v, crate::remote::relay_url_error(s), sink)
        }
        (Kind::Program, DeValue::String(s)) => {
            checked_string(text, path, v, crate::remote::program_path_error(s), sink)
        }
        (Kind::ListenAddress, DeValue::String(s)) => checked_string(
            text,
            path,
            v,
            crate::services::listen_address_error(s),
            sink,
        ),
        (Kind::ServiceUrl, DeValue::String(s)) => checked_string(
            text,
            path,
            v,
            crate::services::service_url_error(path, s),
            sink,
        ),
        (Kind::TabTitle, DeValue::String(s)) => {
            checked_string(text, path, v, crate::model::tab_title_error(s), sink)
        }
        (Kind::HostTags, DeValue::Array(items)) => string_list(
            text,
            path,
            v,
            items,
            crate::remote::MAX_HOST_TAGS,
            crate::remote::host_tag_error,
            sink,
        ),
        (Kind::Adopt, DeValue::Array(items)) => {
            let list = string_list(
                text,
                path,
                v,
                items,
                crate::remote::MAX_ADOPT,
                crate::remote::tmux_name_error,
                sink,
            )?;
            let names: Vec<String> = list
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect();
            match crate::remote::adopt_error(&names) {
                Some(e) => {
                    sink.error(text, at(v), format!("`{path}`: {e}"));
                    None
                }
                None => Some(list),
            }
        }
        (Kind::ControlRights, DeValue::Array(items)) => {
            let list = string_list(
                text,
                path,
                v,
                items,
                crate::remote::MAX_CONTROL_RIGHTS,
                crate::remote::control_right_error,
                sink,
            )?;
            let rights: Vec<crate::remote::ControlRight> = list
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|x| x.as_str().and_then(crate::remote::ControlRight::from_name))
                .collect();
            match crate::remote::control_rights_error(&rights) {
                Some(e) => {
                    sink.error(text, at(v), format!("`{path}`: {e}"));
                    None
                }
                None => Some(list),
            }
        }
        (Kind::Hosts, DeValue::Table(t)) => hosts(text, path, v, t, sink),
        (Kind::PrefixKeys, DeValue::Table(t)) => prefix_keys(text, path, v, t, sink),
        (Kind::RawArray { max_items }, DeValue::Array(items)) => {
            raw_array(text, path, v, items, max_items, sink)
        }
        (Kind::Monitor, DeValue::Table(t)) => monitor(text, path, t, sink),
        (Kind::SharedAccounts, DeValue::Array(items)) => {
            shared_accounts(text, path, v, items, sink)
        }
        (Kind::BarItems, DeValue::Array(items)) => bar_items(text, path, v, items, sink),
        (Kind::BarText, DeValue::String(s)) => checked_string(
            text,
            path,
            v,
            crate::status_bar::string_error(path, s),
            sink,
        ),
        (Kind::BarCommands, DeValue::Array(items)) => bar_commands(text, path, v, items, sink),
        (Kind::StatusCommands, DeValue::Table(t)) => status_commands(text, path, v, t, sink),
        _ => {
            mismatch(text, path, kind, v, sink);
            None
        }
    }
}

// ---------------------------------------------------------------- Phase 5

/// The string at `v`, unless a check of the `remote` module found a
/// `problem` with it.
fn checked_string(
    text: &str,
    path: &str,
    v: &Spanned<DeValue<'_>>,
    problem: Option<String>,
    sink: &mut Sink<'_>,
) -> Option<toml::Value> {
    if let Some(e) = problem {
        sink.error(text, at(v), format!("`{path}`: {e}"));
        return None;
    }
    string(text, path, v, sink).map(toml::Value::String)
}

/// An array of at most `max` strings, each passing `check`.
fn string_list(
    text: &str,
    path: &str,
    v: &Spanned<DeValue<'_>>,
    items: &toml::de::DeArray<'_>,
    max: usize,
    check: fn(&str) -> Option<String>,
    sink: &mut Sink<'_>,
) -> Option<toml::Value> {
    if items.len() > max {
        sink.error(
            text,
            at(v),
            format!(
                "`{path}` has {} entries; at most {max} are allowed",
                items.len()
            ),
        );
        return None;
    }
    let mut out = Vec::with_capacity(items.len());
    let mut ok = true;
    for item in items.iter() {
        match item.get_ref() {
            DeValue::String(s) => match check(s) {
                None => out.push(toml::Value::String(s.to_string())),
                Some(e) => {
                    sink.error(text, at(item), format!("`{path}`: {e}"));
                    ok = false;
                }
            },
            _ => {
                mismatch(text, path, Kind::StrList, item, sink);
                ok = false;
            }
        }
    }
    ok.then_some(toml::Value::Array(out))
}

/// `session.host`: `[session.host."<alias>"]` tables.
fn hosts(
    text: &str,
    path: &str,
    v: &Spanned<DeValue<'_>>,
    table: &DeTable<'_>,
    sink: &mut Sink<'_>,
) -> Option<toml::Value> {
    use crate::remote::{MAX_HOSTS, remote_command_error, ssh_alias_error};
    if table.len() > MAX_HOSTS {
        sink.error(
            text,
            at(v),
            format!(
                "`{path}` has {} hosts; at most {MAX_HOSTS} are allowed",
                table.len()
            ),
        );
        return None;
    }
    let mut out = toml::Table::new();
    let mut ok = true;
    for (alias, value) in table {
        let a: &str = alias.get_ref();
        if let Some(e) = ssh_alias_error(a) {
            sink.error(
                text,
                at(alias),
                format!("`{path}.\"{}\"`: {e}", clip(&a.escape_debug().to_string())),
            );
            ok = false;
            continue;
        }
        let prefix = format!("{path}.\"{a}\"");
        let DeValue::Table(keys_in) = value.get_ref() else {
            sink.error(
                text,
                at(value),
                format!(
                    "`{prefix}` must be a table, found {}",
                    type_name(value.get_ref())
                ),
            );
            ok = false;
            continue;
        };
        let mut h = toml::Table::new();
        for (key, x) in keys_in {
            let k: &str = key.get_ref();
            let key_path = format!("{prefix}.{}", clip(k));
            match (k, x.get_ref()) {
                ("remote_command", DeValue::String(s)) => {
                    match checked_string(text, &key_path, x, remote_command_error(s), sink) {
                        Some(c) => {
                            h.insert(k.to_owned(), c);
                        }
                        None => ok = false,
                    }
                }
                ("read_only", DeValue::Boolean(b)) => {
                    h.insert(k.to_owned(), toml::Value::Boolean(*b));
                }
                ("remote_command", _) => {
                    mismatch(text, &key_path, Kind::Str, x, sink);
                    ok = false;
                }
                ("read_only", _) => {
                    mismatch(text, &key_path, Kind::Bool, x, sink);
                    ok = false;
                }
                _ if sink.is_full() => sink.warning(text, at(key), String::new()),
                _ => sink.warning(
                    text,
                    at(key),
                    format!("unknown key `{key_path}` is ignored"),
                ),
            }
        }
        out.insert(a.to_owned(), toml::Value::Table(h));
    }
    ok.then_some(toml::Value::Table(out))
}

/// `client.prefix_keys`: key chords to client actions.
fn prefix_keys(
    text: &str,
    path: &str,
    v: &Spanned<DeValue<'_>>,
    table: &DeTable<'_>,
    sink: &mut Sink<'_>,
) -> Option<toml::Value> {
    use crate::remote::{CLIENT_ACTION_IDS, ClientAction, MAX_PREFIX_KEYS, chord_error};
    if table.len() > MAX_PREFIX_KEYS {
        sink.error(
            text,
            at(v),
            format!(
                "`{path}` has {} keys; at most {MAX_PREFIX_KEYS} are allowed",
                table.len()
            ),
        );
        return None;
    }
    let mut out = toml::Table::new();
    let mut ok = true;
    for (key, action) in table {
        let k: &str = key.get_ref();
        if let Some(e) = chord_error(k) {
            sink.error(
                text,
                at(key),
                format!("`{path}`: \"{}\": {e}", clip(&k.escape_debug().to_string())),
            );
            ok = false;
            continue;
        }
        match action.get_ref() {
            DeValue::String(a) if ClientAction::parse(a).is_ok() => {
                out.insert(k.to_owned(), toml::Value::String(a.to_string()));
            }
            other => {
                let found = match other {
                    DeValue::String(a) => format!("\"{}\"", clip(a)),
                    other => type_name(other).to_owned(),
                };
                sink.error(
                    text,
                    at(action),
                    format!(
                        "`{path}.{}`: expected an action ({}, {}, or a plugin's namespaced id, \
                         optionally followed by `:argument`), found {found}",
                        clip(k),
                        keys::quoted_list(CLIENT_ACTION_IDS),
                        keys::quoted_list(crate::BUILTIN_ACTION_IDS)
                    ),
                );
                ok = false;
            }
        }
    }
    ok.then_some(toml::Value::Table(out))
}

/// `notify.rule`, `notify.channel` and `notify.trigger`: arrays of tables
/// kept raw, checked for shape and size (remote-sessions spec 21).
fn raw_array(
    text: &str,
    path: &str,
    v: &Spanned<DeValue<'_>>,
    items: &toml::de::DeArray<'_>,
    max_items: usize,
    sink: &mut Sink<'_>,
) -> Option<toml::Value> {
    if items.len() > max_items {
        sink.error(
            text,
            at(v),
            format!(
                "`{path}` has {} entries; at most {max_items} are allowed",
                items.len()
            ),
        );
        return None;
    }
    let mut out = Vec::with_capacity(items.len());
    let mut ok = true;
    for item in items.iter() {
        let DeValue::Table(t) = item.get_ref() else {
            sink.error(
                text,
                at(item),
                format!(
                    "`{path}` entries must be tables, found {}",
                    type_name(item.get_ref())
                ),
            );
            ok = false;
            continue;
        };
        let mut nodes = 0;
        match raw_table(t, 1, &mut nodes) {
            Ok(table) => out.push(toml::Value::Table(table)),
            Err((offset, e)) => {
                sink.error(text, Located::Offset(offset), format!("`{path}`: {e}"));
                ok = false;
            }
        }
    }
    ok.then_some(toml::Value::Array(out))
}

/// `sharing.accounts`: an array of `{ user, role, sessions }` tables. The
/// list says who may read and type in the owner's sessions, so nothing is
/// passed over: an unknown key in an entry is an error (a misspelt `role`
/// or `sessions` must not fall back to a default), and an empty `sessions`
/// is an error and never "every session".
fn shared_accounts(
    text: &str,
    path: &str,
    v: &Spanned<DeValue<'_>>,
    items: &toml::de::DeArray<'_>,
    sink: &mut Sink<'_>,
) -> Option<toml::Value> {
    use crate::sharing::{
        EMPTY_SESSIONS, MAX_SHARED_ACCOUNTS, MAX_SHARED_SESSIONS, ShareRole, account_error,
        session_name_error,
    };
    if items.len() > MAX_SHARED_ACCOUNTS {
        sink.error(
            text,
            at(v),
            format!(
                "`{path}` has {} entries; at most {MAX_SHARED_ACCOUNTS} are allowed",
                items.len()
            ),
        );
        return None;
    }
    let mut out = Vec::with_capacity(items.len());
    let mut users: Vec<String> = Vec::with_capacity(items.len());
    let mut ok = true;
    for (i, item) in items.iter().enumerate() {
        let entry = format!("`{path}` entry {}", i + 1);
        let DeValue::Table(t) = item.get_ref() else {
            sink.error(
                text,
                at(item),
                format!(
                    "{entry} must be a table, found {}",
                    type_name(item.get_ref())
                ),
            );
            ok = false;
            continue;
        };
        let mut e = toml::Table::new();
        let mut has_user = false;
        for (key, x) in t {
            let k: &str = key.get_ref();
            match (k, x.get_ref()) {
                ("user", DeValue::String(s)) => {
                    let s: &str = s;
                    has_user = true;
                    if let Some(problem) = account_error(s) {
                        sink.error(text, at(x), format!("{entry}: {problem}"));
                        ok = false;
                    } else if users.iter().any(|u| crate::sharing::same_user(u, s)) {
                        sink.error(text, at(x), format!("{entry}: `{s}` is listed twice"));
                        ok = false;
                    } else {
                        users.push(s.to_owned());
                        e.insert(k.to_owned(), toml::Value::String(s.to_owned()));
                    }
                }
                ("role", DeValue::String(s)) => {
                    let s: &str = s;
                    if ShareRole::parse(s).is_some() {
                        e.insert(k.to_owned(), toml::Value::String(s.to_string()));
                    } else {
                        sink.error(
                            text,
                            at(x),
                            format!(
                                "{entry}: `role` must be one of {}",
                                keys::quoted_list(ShareRole::WORDS)
                            ),
                        );
                        ok = false;
                    }
                }
                ("sessions", DeValue::Array(names)) => {
                    if names.is_empty() {
                        sink.error(text, at(x), format!("{entry}: {EMPTY_SESSIONS}"));
                        ok = false;
                        continue;
                    }
                    if names.len() > MAX_SHARED_SESSIONS {
                        sink.error(
                            text,
                            at(x),
                            format!(
                                "{entry}: `sessions` has {} names; at most {MAX_SHARED_SESSIONS} are allowed",
                                names.len()
                            ),
                        );
                        ok = false;
                        continue;
                    }
                    let mut list: Vec<toml::Value> = Vec::with_capacity(names.len());
                    for name in names.iter() {
                        let DeValue::String(s) = name.get_ref() else {
                            sink.error(
                                text,
                                at(name),
                                format!(
                                    "{entry}: `sessions` expects an array of strings, found {}",
                                    type_name(name.get_ref())
                                ),
                            );
                            ok = false;
                            continue;
                        };
                        let s: &str = s;
                        if let Some(problem) = session_name_error(s) {
                            sink.error(text, at(name), format!("{entry}: {problem}"));
                            ok = false;
                        } else if list.iter().any(|n| n.as_str() == Some(s)) {
                            sink.error(
                                text,
                                at(name),
                                format!("{entry}: the session `{s}` is listed twice"),
                            );
                            ok = false;
                        } else {
                            list.push(toml::Value::String(s.to_string()));
                        }
                    }
                    e.insert(k.to_owned(), toml::Value::Array(list));
                }
                ("user" | "role", other) => {
                    has_user |= k == "user";
                    sink.error(
                        text,
                        at(x),
                        format!(
                            "{entry}: `{k}` expects a string, found {}",
                            type_name(other)
                        ),
                    );
                    ok = false;
                }
                ("sessions", other) => {
                    sink.error(
                        text,
                        at(x),
                        format!(
                            "{entry}: `sessions` expects an array of strings, found {}",
                            type_name(other)
                        ),
                    );
                    ok = false;
                }
                _ => {
                    sink.error(
                        text,
                        at(key),
                        format!(
                            "{entry} has the unknown key `{}`; an entry has `user`, `role` and `sessions`",
                            clip(k)
                        ),
                    );
                    ok = false;
                }
            }
        }
        if !has_user {
            sink.error(text, at(item), format!("{entry} has no `user`"));
            ok = false;
        }
        out.push(toml::Value::Table(e));
    }
    ok.then_some(toml::Value::Array(out))
}

// ------------------------------------------------------------ status bar

/// `status_bar.left`, `center` and `right`: item names, each parsed
/// ([`BarItem::parse`](crate::status_bar::BarItem::parse), whose error
/// names the item and lists the known ones), at most
/// [`MAX_BAR_ITEMS`](crate::status_bar::MAX_BAR_ITEMS), and at most
/// [`MAX_DISK_ITEMS`](crate::status_bar::MAX_DISK_ITEMS) disks. The disks
/// of the three lists together are counted when the layers are merged.
fn bar_items(
    text: &str,
    path: &str,
    v: &Spanned<DeValue<'_>>,
    items: &toml::de::DeArray<'_>,
    sink: &mut Sink<'_>,
) -> Option<toml::Value> {
    use crate::status_bar::{BarItem, MAX_BAR_ITEMS, item_list_error};
    if items.len() > MAX_BAR_ITEMS {
        sink.error(
            text,
            at(v),
            format!(
                "`{path}` has {} items; at most {MAX_BAR_ITEMS} are allowed",
                items.len()
            ),
        );
        return None;
    }
    let mut out = Vec::with_capacity(items.len());
    let mut parsed = Vec::with_capacity(items.len());
    let mut ok = true;
    for item in items.iter() {
        match item.get_ref() {
            DeValue::String(s) => match BarItem::parse(s) {
                Ok(i) => {
                    parsed.push(i);
                    out.push(toml::Value::String(s.to_string()));
                }
                Err(e) => {
                    sink.error(text, at(item), format!("`{path}`: {e}"));
                    ok = false;
                }
            },
            _ => {
                mismatch(text, path, Kind::Str, item, sink);
                ok = false;
            }
        }
    }
    if ok && let Some(e) = item_list_error(&parsed) {
        sink.error(text, at(v), format!("`{path}`: {e}"));
        return None;
    }
    ok.then_some(toml::Value::Array(out))
}

/// One table of `status_bar.command` or `sessiond.status_command` as plain
/// TOML within the raw bounds, deserialised into `T`; the error is
/// reported at `v` with `entry` in front.
fn typed_table<T: serde::de::DeserializeOwned>(
    text: &str,
    entry: &str,
    v: &Spanned<DeValue<'_>>,
    sink: &mut Sink<'_>,
) -> Option<(toml::Table, T)> {
    let DeValue::Table(t) = v.get_ref() else {
        sink.error(
            text,
            at(v),
            format!("{entry} must be a table, found {}", type_name(v.get_ref())),
        );
        return None;
    };
    let mut nodes = 0;
    let table = match raw_table(t, 1, &mut nodes) {
        Ok(table) => table,
        Err((offset, e)) => {
            sink.error(text, Located::Offset(offset), format!("{entry}: {e}"));
            return None;
        }
    };
    match <T as serde::Deserialize>::deserialize(toml::Value::Table(table.clone())) {
        Ok(typed) => Some((table, typed)),
        Err(e) => {
            sink.error(text, at(v), format!("{entry}: {}", clip(&e.to_string())));
            None
        }
    }
}

/// `status_bar.command`: an array of at most
/// [`MAX_BAR_COMMANDS`](crate::status_bar::MAX_BAR_COMMANDS) command
/// tables, each checked by
/// [`command_error`](crate::status_bar::command_error), with names used
/// once. An unknown key in an entry is an error: a misspelt `shell` or
/// `on` must not fall back to its default.
fn bar_commands(
    text: &str,
    path: &str,
    v: &Spanned<DeValue<'_>>,
    items: &toml::de::DeArray<'_>,
    sink: &mut Sink<'_>,
) -> Option<toml::Value> {
    use crate::status_bar::{BarCommand, MAX_BAR_COMMANDS, command_error};
    if items.len() > MAX_BAR_COMMANDS {
        sink.error(
            text,
            at(v),
            format!(
                "`{path}` has {} entries; at most {MAX_BAR_COMMANDS} are allowed",
                items.len()
            ),
        );
        return None;
    }
    let mut out = Vec::with_capacity(items.len());
    let mut names: Vec<String> = Vec::with_capacity(items.len());
    let mut ok = true;
    for (i, item) in items.iter().enumerate() {
        let entry = format!("`{path}` entry {}", i + 1);
        let Some((table, cmd)) = typed_table::<BarCommand>(text, &entry, item, sink) else {
            ok = false;
            continue;
        };
        if let Some(e) = command_error(&cmd) {
            sink.error(text, at(item), format!("{entry}: {e}"));
            ok = false;
        } else if names.contains(&cmd.name) {
            sink.error(
                text,
                at(item),
                format!("{entry}: the name \"{}\" is used twice", cmd.name),
            );
            ok = false;
        } else {
            names.push(cmd.name);
            out.push(toml::Value::Table(table));
        }
    }
    ok.then_some(toml::Value::Array(out))
}

/// `sessiond.status_command`: at most
/// [`MAX_STATUS_COMMANDS`](crate::status_bar::MAX_STATUS_COMMANDS) tables
/// named by command name, each checked by
/// [`status_command_error`](crate::status_bar::status_command_error).
fn status_commands(
    text: &str,
    path: &str,
    v: &Spanned<DeValue<'_>>,
    table: &DeTable<'_>,
    sink: &mut Sink<'_>,
) -> Option<toml::Value> {
    use crate::status_bar::{MAX_STATUS_COMMANDS, StatusCommandDef, status_command_error};
    if table.len() > MAX_STATUS_COMMANDS {
        sink.error(
            text,
            at(v),
            format!(
                "`{path}` has {} commands; at most {MAX_STATUS_COMMANDS} are allowed",
                table.len()
            ),
        );
        return None;
    }
    let mut out = toml::Table::new();
    let mut ok = true;
    for (name, value) in table {
        let n: &str = name.get_ref();
        let entry = format!("`{path}.{}`", clip(&n.escape_debug().to_string()));
        if let Some(e) = crate::status_bar::command_name_error(n) {
            sink.error(text, at(name), format!("{entry}: {e}"));
            ok = false;
            continue;
        }
        let Some((t, def)) = typed_table::<StatusCommandDef>(text, &entry, value, sink) else {
            ok = false;
            continue;
        };
        if let Some(e) = status_command_error(n, &def) {
            sink.error(text, at(value), format!("{entry}: {e}"));
            ok = false;
        } else {
            out.insert(n.to_owned(), toml::Value::Table(t));
        }
    }
    ok.then_some(toml::Value::Table(out))
}

/// A problem in a raw table: its byte offset and message.
type RawError = (usize, String);

/// One raw table at `depth` (the entry itself is 1), as plain TOML, within
/// the bounds of [`crate::remote::RawTables`]. Recursion stops at
/// [`crate::remote::RAW_MAX_DEPTH`].
fn raw_table(t: &DeTable<'_>, depth: usize, nodes: &mut usize) -> Result<toml::Table, RawError> {
    use crate::remote::RAW_MAX_STRING_BYTES;
    let mut out = toml::Table::new();
    for (k, v) in t {
        let key: &str = k.get_ref();
        if key.len() > RAW_MAX_STRING_BYTES || key.contains('\0') {
            return Err((k.span().start, "a key is too long or contains NUL".into()));
        }
        out.insert(key.to_owned(), raw_value(v, depth, nodes)?);
    }
    Ok(out)
}

fn raw_value(
    v: &Spanned<DeValue<'_>>,
    depth: usize,
    nodes: &mut usize,
) -> Result<toml::Value, RawError> {
    use crate::remote::{RAW_MAX_DEPTH, RAW_MAX_NODES, nesting, raw_string_error};
    use toml::Value as V;
    let here = v.span().start;
    *nodes += 1;
    if *nodes > RAW_MAX_NODES {
        return Err((
            here,
            format!("an entry holds at most {RAW_MAX_NODES} values"),
        ));
    }
    Ok(match v.get_ref() {
        DeValue::String(s) => match raw_string_error(s) {
            Some(e) => return Err((here, e)),
            None => V::String(s.to_string()),
        },
        DeValue::Integer(i) => match integer(i) {
            Some(n) => V::Integer(n),
            None => return Err((here, format!("integer {i} is out of range"))),
        },
        DeValue::Float(f) => match f.as_str().parse::<f64>() {
            Ok(x) if x.is_finite() => V::Float(x),
            _ => return Err((here, "a number must be finite".into())),
        },
        DeValue::Boolean(b) => V::Boolean(*b),
        DeValue::Datetime(d) => V::Datetime(*d),
        DeValue::Array(items) => {
            if depth >= RAW_MAX_DEPTH {
                return Err((here, nesting()));
            }
            let mut out = Vec::with_capacity(items.len().min(RAW_MAX_NODES));
            for item in items.iter() {
                out.push(raw_value(item, depth + 1, nodes)?);
            }
            V::Array(out)
        }
        DeValue::Table(t) => {
            if depth >= RAW_MAX_DEPTH {
                return Err((here, nesting()));
            }
            V::Table(raw_table(t, depth + 1, nodes)?)
        }
    })
}

/// A profile's `monitor = { activity, silence }`.
fn monitor(
    text: &str,
    path: &str,
    table: &DeTable<'_>,
    sink: &mut Sink<'_>,
) -> Option<toml::Value> {
    let mut out = toml::Table::new();
    let mut ok = true;
    for (key, x) in table {
        let k: &str = key.get_ref();
        let key_path = format!("{path}.{}", clip(k));
        let kind = match k {
            "activity" => Kind::Bool,
            "silence" => Kind::Int {
                min: 0,
                max: 86_400,
            },
            _ => {
                if sink.is_full() {
                    sink.warning(text, at(key), String::new());
                } else {
                    sink.warning(
                        text,
                        at(key),
                        format!("unknown key `{key_path}` is ignored"),
                    );
                }
                continue;
            }
        };
        match check(text, &key_path, kind, x, sink) {
            Some(c) => {
                out.insert(k.to_owned(), c);
            }
            None => ok = false,
        }
    }
    ok.then_some(toml::Value::Table(out))
}

// ---------------------------------------------------------------- profiles

/// The keys of a `[profile.NAME]` table and the key each overrides
/// (daily-driver spec section 8.1); `None` for the profile's own keys.
pub(crate) const PROFILE_KEYS: &[(&str, Option<&str>)] = &[
    ("title", None),
    ("hidden", None),
    ("program", Some("shell.program")),
    ("args", Some("shell.args")),
    ("login", Some("shell.login")),
    ("working_directory", Some("shell.working_directory")),
    ("env", Some("shell.env")),
    ("term", Some("shell.term")),
    ("theme", Some("theme")),
    ("font_family", Some("font.family")),
    ("font_size", Some("font.size")),
    ("opacity", Some("window.opacity")),
    ("cursor_shape", Some("cursor.shape")),
    ("scrollback_lines", Some("scrollback.lines")),
    ("shell_integration", Some("shell_integration.enabled")),
    ("persistent", None),
    ("monitor", None),
];

/// Longest profile name, in bytes (spec 8.2).
pub(crate) const MAX_PROFILE_NAME_BYTES: usize = 64;

/// Prefix reserved for detected profiles (spec 8.2).
pub(crate) const DETECTED_PROFILE_PREFIX: &str = "auto:";

/// Why `name` cannot name a user profile, if it cannot: 1 to 64 bytes, no
/// control characters, not starting with `auto:` (spec 8.2).
pub(crate) fn profile_name_error(name: &str) -> Option<String> {
    if name.is_empty() || name.len() > MAX_PROFILE_NAME_BYTES {
        Some(format!(
            "a profile name must be 1 to {MAX_PROFILE_NAME_BYTES} bytes"
        ))
    } else if name.chars().any(char::is_control) {
        Some("a profile name must not contain control characters".into())
    } else if name.starts_with(DETECTED_PROFILE_PREFIX) {
        Some(format!(
            "a profile name must not start with `{DETECTED_PROFILE_PREFIX}` (reserved for detected shells)"
        ))
    } else {
        None
    }
}

fn profile_kind(key: &str) -> Option<Kind> {
    let (_, target) = PROFILE_KEYS.iter().find(|(k, _)| *k == key)?;
    match target {
        None if key == "hidden" || key == "persistent" => Some(Kind::Bool),
        None if key == "monitor" => Some(Kind::Monitor),
        None => Some(Kind::Str),
        Some(t) => keys::kind_of(t),
    }
}

/// `profile`: every `[profile.NAME]` table, each key checked like the key
/// it overrides.
fn profiles(
    text: &str,
    path: &str,
    table: &DeTable<'_>,
    sink: &mut Sink<'_>,
) -> Option<toml::Value> {
    let mut out = toml::Table::new();
    let mut ok = true;
    for (name, value) in table {
        let n: &str = name.get_ref();
        if let Some(why) = profile_name_error(n) {
            sink.error(
                text,
                at(name),
                format!(
                    "`{path}`: \"{}\": {why}",
                    clip(&n.escape_debug().to_string())
                ),
            );
            ok = false;
            continue;
        }
        let prefix = format!("{path}.{}", clip(n));
        let DeValue::Table(keys_in) = value.get_ref() else {
            sink.error(
                text,
                at(value),
                format!(
                    "`{prefix}` must be a table, found {}",
                    type_name(value.get_ref())
                ),
            );
            ok = false;
            continue;
        };
        let mut p = toml::Table::new();
        for (key, v) in keys_in {
            let k: &str = key.get_ref();
            let key_path = format!("{prefix}.{}", clip(k));
            match profile_kind(k) {
                Some(kind) => match check(text, &key_path, kind, v, sink) {
                    Some(checked) => {
                        p.insert(k.to_owned(), checked);
                    }
                    None => ok = false,
                },
                None if sink.is_full() => sink.warning(text, at(key), String::new()),
                None => {
                    let hint = suggest_profile_key(k)
                        .map(|s| format!("; did you mean `{s}`?"))
                        .unwrap_or_default();
                    sink.warning(
                        text,
                        at(key),
                        format!("unknown key `{key_path}` is ignored{hint}"),
                    );
                }
            }
        }
        out.insert(n.to_owned(), toml::Value::Table(p));
    }
    ok.then_some(toml::Value::Table(out))
}

// ---------------------------------------------------------- plugin tables

/// `plugin`: every `[plugin."<id>"]` table (plugins spec 9.3). Problems are
/// warnings that leave out only the key or table concerned: a plugin's
/// settings never make the file fail to load.
fn plugin_tables(text: &str, path: &str, table: &DeTable<'_>, sink: &mut Sink<'_>) -> toml::Value {
    use crate::plugin::{MAX_KEYS, MAX_PLUGIN_TABLES, PluginValue, is_plugin_id, is_setting_key};
    let mut out = toml::Table::new();
    for (id, value) in table {
        let n: &str = id.get_ref();
        if !is_plugin_id(n) {
            sink.warning(
                text,
                at(id),
                format!(
                    "`{path}.\"{}\"` is ignored: not a plugin id (reverse DNS, like \"com.example.tool\")",
                    clip(&n.escape_debug().to_string())
                ),
            );
            continue;
        }
        if out.len() >= MAX_PLUGIN_TABLES {
            sink.warning(
                text,
                at(id),
                format!("`{path}`: at most {MAX_PLUGIN_TABLES} plugin tables are read"),
            );
            break;
        }
        let prefix = format!("{path}.\"{n}\"");
        let DeValue::Table(keys_in) = value.get_ref() else {
            sink.warning(
                text,
                at(value),
                format!(
                    "`{prefix}` is ignored: it must be a table, found {}",
                    type_name(value.get_ref())
                ),
            );
            continue;
        };
        let mut t = toml::Table::new();
        for (key, v) in keys_in {
            let k: &str = key.get_ref();
            if !is_setting_key(k) {
                sink.warning(
                    text,
                    at(key),
                    format!(
                        "`{prefix}.{}` is ignored: a setting key is 1 to 32 of a-z, 0-9 and _",
                        clip(&k.escape_debug().to_string())
                    ),
                );
                continue;
            }
            if t.len() >= MAX_KEYS {
                sink.warning(
                    text,
                    at(key),
                    format!("`{prefix}`: at most {MAX_KEYS} settings are read"),
                );
                break;
            }
            let checked = plain_value(v.get_ref())
                .ok_or_else(|| format!("{} is not a setting value", type_name(v.get_ref())))
                .and_then(|p| PluginValue::from_toml(&p).map(|pv| pv.to_toml()));
            match checked {
                Ok(value) => {
                    t.insert(k.to_owned(), value);
                }
                Err(why) => sink.warning(text, at(v), format!("`{prefix}.{k}` is ignored: {why}")),
            }
        }
        out.insert(n.to_owned(), toml::Value::Table(t));
    }
    toml::Value::Table(out)
}

/// A parsed value as a plain TOML value, for the four plugin setting types
/// (`None` for anything else: floats, date-times, tables, nested arrays).
fn plain_value(v: &DeValue<'_>) -> Option<toml::Value> {
    use toml::Value as V;
    Some(match v {
        DeValue::String(s) => V::String(s.to_string()),
        DeValue::Integer(i) => V::Integer(i64::from_str_radix(i.as_str(), i.radix()).ok()?),
        DeValue::Boolean(b) => V::Boolean(*b),
        DeValue::Array(items) => V::Array(
            items
                .iter()
                .map(|x| match x.get_ref() {
                    DeValue::String(s) => Some(V::String(s.to_string())),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()?,
        ),
        DeValue::Float(_) | DeValue::Datetime(_) | DeValue::Table(_) => return None,
    })
}

/// The profile key closest to `key` (at most two edits away).
fn suggest_profile_key(key: &str) -> Option<&'static str> {
    if key.len() > 64 {
        return None;
    }
    PROFILE_KEYS
        .iter()
        .map(|(k, _)| (distance(key, k), *k))
        .filter(|(d, _)| *d <= 2)
        .min_by_key(|(d, _)| *d)
        .map(|(_, k)| k)
}

/// Levenshtein distance over chars (both inputs are short).
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0; b.len() + 1];
    for (i, ca) in a.chars().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let sub = prev[j] + usize::from(ca != *cb);
            cur[j + 1] = sub.min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// The bounds of one profile of a resolved configuration.
fn validate_profile(name: &str, p: &crate::model::Profile) -> Result<(), String> {
    if let Some(why) = profile_name_error(name) {
        return Err(format!("`profile`: {why}"));
    }
    let float = |path: &str, v: Option<f32>| -> Result<(), String> {
        let Some(v) = v else { return Ok(()) };
        let (min, max) = keys::float_range(path);
        let v = f64::from(v);
        if v >= min && v <= max {
            Ok(())
        } else {
            Err(format!(
                "a profile's `{path}` must be between {min} and {max}"
            ))
        }
    };
    float("font.size", p.font_size)?;
    float("window.opacity", p.opacity)?;
    // `scrollback_lines`: every value of its type is valid.
    let nul = |s: &String| s.contains('\0');
    let strings = p
        .title
        .iter()
        .chain(p.program.iter())
        .chain(p.args.iter().flatten())
        .chain(p.working_directory.iter())
        .chain(p.term.iter())
        .chain(p.font_family.iter().flatten())
        .chain(p.env.iter().flat_map(|e| e.values()));
    let theme_nul = match &p.theme {
        Some(crate::model::ThemeSetting::Name(n)) => nul(n),
        Some(crate::model::ThemeSetting::FollowSystem { dark, light }) => nul(dark) || nul(light),
        None => false,
    };
    if strings.into_iter().any(nul) || theme_nul {
        return Err("a profile string contains NUL".into());
    }
    if let Some(env) = &p.env
        && env.keys().any(|k| k.is_empty() || k.contains(['=', '\0']))
    {
        return Err("a profile's `env` has an invalid variable name".into());
    }
    if let Some(e) = crate::remote::monitor_error(&p.monitor) {
        return Err(e);
    }
    Ok(())
}

/// Checks a resolved configuration against the bounds the loader enforces.
/// Used for configurations that did not come through [`load`](crate::load),
/// such as a decoded startup snapshot (which lives in a user-writable cache
/// directory and is therefore untrusted).
pub fn validate(config: &Config) -> Result<(), String> {
    let int = |path: &str, v: i64| -> Result<(), String> {
        let (min, max) = keys::int_range(path);
        if (min..=max).contains(&v) {
            Ok(())
        } else {
            Err(format!(
                "`{path}` must be between {min} and {max}, found {v}"
            ))
        }
    };
    let c = config;
    int("version", i64::from(c.version))?;
    let (min, max) = keys::float_range("font.size");
    let size = f64::from(c.font.size);
    if !(size >= min && size <= max) {
        return Err(format!("`font.size` must be between {min} and {max}"));
    }
    int(
        "cursor.blink_interval_ms",
        i64::from(c.cursor.blink_interval_ms),
    )?;
    int("window.columns", i64::from(c.window.columns))?;
    int("window.rows", i64::from(c.window.rows))?;
    int("window.padding", i64::from(c.window.padding))?;
    // `scrollback.lines` and `scrollback.max_memory`: every value of their
    // types is valid (a number of lines or bytes, or no limit).
    int("mouse.scroll_lines", i64::from(c.mouse.scroll_lines))?;
    int(
        "mouse.program_scroll_steps",
        i64::from(c.mouse.program_scroll_steps),
    )?;
    int("splits.divider_width", i64::from(c.splits.divider_width))?;
    int("search.max_matches", i64::from(c.search.max_matches))?;
    int("parking.preview_rows", i64::from(c.parking.preview_rows))?;
    int("restore.max_windows", i64::from(c.restore.max_windows))?;
    int(
        "notifications.command_finished_seconds",
        i64::from(c.notifications.command_finished_seconds),
    )?;
    for (path, value) in [
        ("colors.minimum_contrast", c.colors.minimum_contrast),
        ("window.opacity", c.window.opacity),
        ("splits.inactive_dim", c.splits.inactive_dim),
        ("mouse.touchpad_scroll_speed", c.mouse.touchpad_scroll_speed),
        ("mouse.scroll_acceleration", c.mouse.scroll_acceleration),
    ] {
        let (min, max) = keys::float_range(path);
        let v = f64::from(value);
        if !(v >= min && v <= max) {
            return Err(format!("`{path}` must be between {min} and {max}"));
        }
    }
    if c.colors.palette.len() > MAX_PALETTE {
        return Err(format!(
            "`colors.palette` has more than {MAX_PALETTE} entries"
        ));
    }
    let nul = |s: &str| s.contains('\0');
    let strings = c
        .font
        .family
        .iter()
        .chain(&c.font.features)
        .chain(&c.shell.args)
        .chain(c.shell.program.iter())
        .chain(c.shell.working_directory.iter())
        .chain(c.shell.term.iter())
        .chain(c.shell.env.values())
        .chain(std::iter::once(&c.selection.word_separators))
        .chain(std::iter::once(&c.tabs.title))
        .chain(c.default_profile.iter())
        .chain(&c.profile_detection.hidden)
        .chain(c.profile.keys());
    for s in strings {
        if nul(s) {
            return Err("a string contains NUL".into());
        }
    }
    if let Some(e) = crate::model::tab_title_error(&c.tabs.title) {
        return Err(format!("`tabs.title`: {e}"));
    }
    for k in c.shell.env.keys() {
        if k.is_empty() || k.contains(['=', '\0']) {
            return Err("`shell.env` has an invalid variable name".into());
        }
    }
    for k in c.keybinds.keys() {
        if k.is_empty() || k.len() > MAX_CHORD_BYTES || nul(k) {
            return Err("`keybinds` has an invalid key chord".into());
        }
    }
    let theme_ok = |t: &crate::model::ThemeSetting| match t {
        crate::model::ThemeSetting::Name(n) => !nul(n),
        crate::model::ThemeSetting::FollowSystem { dark, light } => !nul(dark) && !nul(light),
    };
    if !theme_ok(&c.theme) {
        return Err("`theme` contains NUL".into());
    }
    for (name, p) in &c.profile {
        validate_profile(name, p)?;
    }
    if c.plugin.len() > crate::plugin::MAX_PLUGIN_TABLES {
        return Err("too many `plugin` tables".into());
    }
    for (id, t) in &c.plugin {
        if !crate::plugin::is_plugin_id(id) {
            return Err("`plugin` has an invalid plugin id".into());
        }
        t.check()?;
    }
    crate::remote::validate(c)?;
    crate::services::validate(c)?;
    crate::sharing::validate(c)?;
    crate::status_bar::validate(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_valid() {
        assert_eq!(validate(&Config::default()), Ok(()));
    }

    #[test]
    fn violations_are_found() {
        type Mutation = Box<dyn Fn(&mut Config)>;
        let cases: Vec<Mutation> = vec![
            Box::new(|c| c.version = 2),
            Box::new(|c| c.version = 0),
            Box::new(|c| c.font.size = f32::NAN),
            Box::new(|c| c.font.size = 3.0),
            Box::new(|c| c.colors.minimum_contrast = 0.5),
            Box::new(|c| c.colors.minimum_contrast = f32::NAN),
            Box::new(|c| c.cursor.blink_interval_ms = 99),
            Box::new(|c| c.window.columns = 1),
            Box::new(|c| c.window.rows = 0),
            Box::new(|c| c.window.padding = 201),
            Box::new(|c| c.mouse.scroll_lines = 0),
            Box::new(|c| c.mouse.program_scroll_steps = 0),
            Box::new(|c| c.mouse.program_scroll_steps = 21),
            Box::new(|c| c.mouse.touchpad_scroll_speed = 0.05),
            Box::new(|c| c.mouse.touchpad_scroll_speed = 10.5),
            Box::new(|c| c.mouse.touchpad_scroll_speed = f32::NAN),
            Box::new(|c| c.mouse.scroll_acceleration = 0.5),
            Box::new(|c| c.mouse.scroll_acceleration = 11.0),
            Box::new(|c| c.mouse.scroll_acceleration = f32::INFINITY),
            Box::new(|c| c.mouse.scroll_acceleration = f32::NAN),
            Box::new(|c| c.colors.palette = vec![ColorValue::default(); 257]),
            Box::new(|c| c.shell.program = Some("a\0b".into())),
            Box::new(|c| {
                c.shell.env.insert("A=B".into(), "x".into());
            }),
            Box::new(|c| {
                c.keybinds.insert(String::new(), crate::Action::Copy.into());
            }),
            Box::new(|c| c.status_bar.separator = "\u{1b}".into()),
            Box::new(|c| c.status_bar.format.cpu = "{nope}".into()),
            Box::new(|c| {
                c.status_bar
                    .right
                    .push(crate::status_bar::BarItem::Cmd("missing".into()));
            }),
        ];
        for (i, f) in cases.iter().enumerate() {
            let mut c = Config::default();
            f(&mut c);
            assert!(validate(&c).is_err(), "case {i}");
        }
    }
}
