//! The settings screen's model (`docs/specs/daily-driver.md` section 12).
//!
//! Generated, never hand-listed: one row per [`SETTINGS`] entry, with a
//! short title from the key (humanised, or the [`TITLES`] table where that
//! reads badly) and the help text taken from the JSON Schema descriptions
//! (the doc comments of the config types), the value type and widget from the
//! schema's type, range and enum values, the default and current values
//! from the configuration, and the apply scope from the scope table. A
//! test fails when a key has no row, so the screen cannot drift from the
//! schema. The shells render the model with native widgets (GTK widgets on
//! Linux, Win32 common controls on Windows) and write changes through
//! [`hermitty_config::edit`]:
//!
//! ```text
//! let file  = edit::read_config_file(user_path)?;               // text + stamp
//! let model = SettingsModel::build_with_layers(&config, &LayerValues::read(&sources));
//! // user changes a control:
//! let stamp = edit::write_user_file(user_path, file.stamp, &[row.set(value)])?;
//! // "Reset": row.reset(); on EditError::Changed re-read and re-apply.
//! ```
//!
//! Our choices (spec section 23): the "general" page holds the top-level
//! scalar keys; number steps are 1 for integers, 0.05 for fractions in
//! a range of at most 1 and 0.5 otherwise; `version` is shown read-only;
//! `shell.env` is read-only in Phase 3 (spec 12.3); the search scorer is
//! the palette's rule (spec 6.4) over path, title and description.
//!
//! Phase 5 (`docs/specs/remote-sessions.md` section 21: every key reachable
//! from the settings screen): the new tables get pages of their own
//! ([`PAGE_TITLES`]); durations and sizes are text fields (`"15s"`,
//! `"4MiB"`, checked when written); `[client.caps]` keys are choices of
//! `auto`, `true` and `false`; `client.prefix_keys` is shown like the key
//! bindings, and `session.host` and the `[notify]` rule, channel and
//! trigger arrays are read-only with "Open config file"
//! ([`SettingRow::read_only_reason`]). Daemon keys say when the daemon
//! applies them ([`SettingRow::scope_hint`]).
//!
//! Phase 6 (`docs/specs/supporter-services.md` section 19: every new key
//! reachable from the settings screen): `[sessiond.listen]` joins the
//! session daemon's page and `notify.accept_managed` the notification
//! rules; `[broker]`, `[services]` and `[sync]` get pages of their own.

use hermitty_config::edit::{self, Edit, Table, Value};
use hermitty_config::{ApplyScope, Config, SETTINGS, Sources};

/// The input control for one key.
#[derive(Clone, Debug, PartialEq)]
pub enum Widget {
    /// A switch.
    Toggle,
    /// An integer or number in a range.
    Number {
        /// Minimum.
        min: f64,
        /// Maximum.
        max: f64,
        /// Integer only.
        integer: bool,
    },
    /// One of these values.
    Choice(Vec<String>),
    /// Free text (paths, font families as one item, separators).
    Text,
    /// A list of strings.
    TextList,
    /// `#rrggbb`, optionally unset.
    Color {
        /// The key may be unset (the theme decides).
        optional: bool,
    },
    /// The theme picker (bundled and user themes, with preview).
    Theme,
    /// The key-binding editor (every action of the registry).
    Keybinds,
    /// The profile list editor.
    Profiles,
    /// Environment variables (read-only in Phase 3, spec 12.3: shown with
    /// "Open config file").
    EnvMap,
    /// Not editable in Phase 3: shown read-only with "edit the file".
    Unsupported,
}

/// Which layer a value comes from (shown next to the control).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ValueSource {
    /// Built-in default.
    Default,
    /// The system file.
    System,
    /// The user file (editable).
    User,
    /// A `-o` override on the command line (not editable here).
    CommandLine,
    /// Chosen for this session only (the palette's theme choice), in no
    /// file; choosing a value on the settings screen saves it to the user
    /// file and drops the session choice.
    Session,
    /// The theme: a colour key no layer sets.
    Theme,
}

/// One allowed value of an enum key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    /// The value written in the file.
    pub value: String,
    /// What it means (from the schema).
    pub description: String,
}

/// The value type of a key, in more detail than [`Widget`].
#[derive(Clone, Debug, PartialEq)]
pub enum ValueKind {
    /// `true` or `false`.
    Bool,
    /// An integer in `min..=max`.
    Integer {
        /// Minimum.
        min: i64,
        /// Maximum.
        max: i64,
        /// Spin-button step.
        step: i64,
    },
    /// A number in `min..=max`.
    Float {
        /// Minimum.
        min: f64,
        /// Maximum.
        max: f64,
        /// Spin-button step.
        step: f64,
    },
    /// One of these values.
    Enum(Vec<Choice>),
    /// A string.
    String {
        /// The key may be unset.
        optional: bool,
    },
    /// `#rrggbb`.
    Color {
        /// The key may be unset (the theme decides).
        optional: bool,
    },
    /// A list of `#rrggbb` colours.
    ColorList {
        /// Most entries.
        max_len: usize,
    },
    /// A list of strings.
    StringList,
    /// Font families in preference order (a font picker may help).
    FontFamilies,
    /// `keybinds`: key chords to actions.
    KeyChordMap,
    /// A table of strings, such as `shell.env`.
    StringMap,
    /// `theme`: a name or `{ dark, light }`.
    Theme,
    /// `[profile.NAME]` tables.
    Profiles,
}

/// One row.
#[derive(Clone, Debug, PartialEq)]
pub struct SettingRow {
    /// Dotted key.
    pub path: &'static str,
    /// Page (the top-level section; `general` for top-level keys).
    pub page: &'static str,
    /// A short label: a few words, no code, no closing punctuation (the
    /// key humanised, or [`TITLES`]).
    pub title: String,
    /// Help text shown under the title: the whole cleaned description.
    pub help: String,
    /// Control.
    pub widget: Widget,
    /// When a change applies; shown as a hint for `new-surface` and
    /// `restart` ([`SettingRow::scope_hint`]).
    pub scope: ApplyScope,
    /// Where the current value comes from.
    pub source: ValueSource,
    /// The whole description, cleaned for display (never empty).
    pub description: String,
    /// The value type.
    pub kind: ValueKind,
    /// The built-in default (`None`: unset by default).
    pub default: Option<Value>,
    /// The value in force (`None`: unset).
    pub current: Option<Value>,
    /// Whether the screen edits this key in Phase 3 (spec 12.3).
    pub editable: bool,
}

impl SettingRow {
    /// The hint shown for keys that do not apply at once.
    pub fn scope_hint(&self) -> Option<&'static str> {
        let daemon = self.path.starts_with("sessiond.") || self.path == "tmux.path";
        match self.scope {
            ApplyScope::Live => None,
            ApplyScope::NewSurface if daemon => Some("Applies to new panes"),
            ApplyScope::NewSurface => Some("Applies to new tabs and windows"),
            ApplyScope::Restart if daemon => Some("Applies after the session daemon restarts"),
            ApplyScope::Restart => Some("Applies after a restart"),
        }
    }

    /// The edit that sets this key in the user file.
    pub fn set(&self, value: Value) -> Edit {
        match plugin_path(self.path) {
            Some((id, key)) => Edit::set_in(&["plugin", id, key], value),
            None => Edit::set(self.path, value),
        }
    }

    /// The edit behind "Reset": removes the key from the user file.
    pub fn reset(&self) -> Edit {
        match plugin_path(self.path) {
            Some((id, key)) => Edit::unset_in(&["plugin", id, key]),
            None => Edit::unset(self.path),
        }
    }

    /// The plugin id of a plugin setting's row (`plugin.<id>.<key>`).
    pub fn plugin(&self) -> Option<&str> {
        plugin_path(self.path).map(|(id, _)| id)
    }

    /// Whether the value in force is the default.
    pub fn is_default(&self) -> bool {
        self.current == self.default
    }

    /// Why the screen has no editor for this row in this version, if it
    /// has none: key bindings, profiles, `shell.env`, a `theme` that
    /// follows the system appearance (`{ dark, light }`) and the file's
    /// `version`. Both shells show it next to an "Open config file"
    /// button, which always works.
    pub fn read_only_reason(&self) -> Option<&'static str> {
        if let Some(reason) = file_only_reason(self.path) {
            return Some(reason);
        }
        match (&self.widget, &self.current) {
            (Widget::Keybinds, _) => {
                Some("Key bindings are edited in the config file in this version.")
            }
            (Widget::Profiles, _) => {
                Some("Profiles are edited in the config file in this version.")
            }
            (Widget::EnvMap, _) => {
                Some("Environment variables are edited in the config file in this version.")
            }
            (Widget::Theme, Some(Value::Table(_))) => Some(
                "A theme that follows the system's light or dark mode is edited in the config file.",
            ),
            (Widget::Unsupported, _) => Some("Set by the config file's format, not a preference."),
            _ => None,
        }
    }
}

/// Keys of Phase 5 that the screen shows read-only, with why: tables and
/// arrays of tables that need an editor of their own.
fn file_only_reason(path: &str) -> Option<&'static str> {
    Some(match path {
        "session.host" => "SSH hosts are edited in the config file in this version.",
        "client.prefix_keys" => "Prefix keys are edited in the config file in this version.",
        "notify.rule" => {
            "Notification rules are edited in the config file in this version; problems \
             found when loading them are reported."
        }
        "notify.channel" => {
            "Notification channels are edited in the config file in this version; problems \
             found when loading them are reported."
        }
        "notify.trigger" => {
            "Output triggers are edited in the config file in this version; problems found \
             when loading them are reported."
        }
        _ => return None,
    })
}

/// A page of the settings window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    /// The id rows carry in [`SettingRow::page`].
    pub id: &'static str,
    /// Shown in the page list.
    pub title: String,
}

/// The parsed layers, for [`ValueSource`]. Missing or unparsable layers
/// are `None`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LayerValues {
    /// The system file.
    pub system: Option<Table>,
    /// The user file.
    pub user: Option<Table>,
    /// Every `-o` override, merged.
    pub command_line: Option<Table>,
    /// Session choices above every file (the palette's theme choice).
    pub session: Option<Table>,
}

impl LayerValues {
    /// Reads the layers of `sources` (with the loader's size cap).
    pub fn read(sources: &Sources) -> Self {
        let file = |p: &Option<std::path::PathBuf>| {
            p.as_deref()
                .and_then(|p| edit::read_config_file(p).ok())
                .filter(|f| f.stamp.is_some())
                .and_then(|f| edit::parse_table(&f.text))
        };
        let mut command_line: Option<Table> = None;
        for o in &sources.overrides {
            if let Some(t) = edit::parse_table(o) {
                merge(command_line.get_or_insert_with(Table::new), t);
            }
        }
        Self {
            system: file(&sources.system),
            user: file(&sources.user),
            command_line,
            session: None,
        }
    }

    /// Records the session's theme choice (`set_theme`), shown as
    /// [`ValueSource::Session`].
    pub fn with_session_theme(mut self, theme: Option<&str>) -> Self {
        self.session = theme.map(|t| {
            let mut table = Table::new();
            table.insert("theme".to_owned(), Value::String(t.to_owned()));
            table
        });
        self
    }

    /// The highest layer that sets `path`, if any.
    pub fn source_of(&self, path: &str) -> Option<ValueSource> {
        let has = |t: &Option<Table>| t.as_ref().is_some_and(|t| edit::lookup(t, path).is_some());
        if has(&self.session) {
            Some(ValueSource::Session)
        } else if has(&self.command_line) {
            Some(ValueSource::CommandLine)
        } else if has(&self.user) {
            Some(ValueSource::User)
        } else if has(&self.system) {
            Some(ValueSource::System)
        } else {
            None
        }
    }
}

fn merge(base: &mut Table, over: Table) {
    for (k, v) in over {
        match (base.get_mut(&k), v) {
            (Some(Value::Table(b)), Value::Table(o)) => merge(b, o),
            (_, v) => {
                base.insert(k, v);
            }
        }
    }
}

/// Every row, in [`SETTINGS`] order, then one page per plugin with
/// settings ([`build_with_plugins`](Self::build_with_plugins)).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SettingsModel {
    /// Rows.
    pub rows: Vec<SettingRow>,
    /// Plugin pages: (page id, title).
    plugin_pages: Vec<(&'static str, String)>,
}

/// `plugin.<id>.<key>` split into the plugin id and the key (the id has
/// dots; the key has none).
fn plugin_path(path: &str) -> Option<(&str, &str)> {
    path.strip_prefix("plugin.")?.rsplit_once('.')
}

/// Most distinct plugin page ids and setting paths interned for the
/// model's `&'static str` rows (our choice; 64 settings for each of 256
/// plugins).
const MAX_INTERNED: usize = 64 * 256 + 256;

/// A process-lifetime copy of `s`, so plugin rows can use the same
/// `&'static str` paths and page ids as schema rows. Interned once per
/// distinct string (rebuilding the model reuses them); `None` past
/// [`MAX_INTERNED`] distinct strings (that row is left out).
fn intern(s: &str) -> Option<&'static str> {
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock};
    static SET: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    let mut set = SET
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(found) = set.get(s) {
        return Some(found);
    }
    if set.len() >= MAX_INTERNED {
        return None;
    }
    let leaked: &'static str = Box::leak(s.to_owned().into_boxed_str());
    set.insert(leaked);
    Some(leaked)
}

impl SettingsModel {
    /// Builds the model for the current configuration, without layer
    /// information (every value shows as a default, or the theme's).
    pub fn build(config: &Config) -> Self {
        Self::build_with_layers(config, &LayerValues::default())
    }

    /// Builds the model with each value's source, plus one page per plugin
    /// in `pages` (plugins spec 9.5: "Plugins → <name>", generated from
    /// the manifest's `[[settings]]`): a row per declared setting with the
    /// path `plugin.<id>.<key>`, its widget from the declared type, the
    /// manifest's default, and the value in force (the configured one when
    /// it fits the declaration, else the default). Writing a row edits
    /// `[plugin."<id>"]` through the lossless editor ([`SettingRow::set`]).
    pub fn build_with_plugins(
        config: &Config,
        layers: &LayerValues,
        pages: &[crate::plugins::PluginSettingsPage],
    ) -> Self {
        use crate::plugins::PluginSettingKind as K;
        let mut model = Self::build_with_layers(config, layers);
        for page in pages {
            if !hermitty_config::plugin::is_plugin_id(&page.plugin) {
                continue;
            }
            let Some(page_id) = intern(&format!("plugin:{}", page.plugin)) else {
                continue;
            };
            let table = config.plugin.get(&page.plugin);
            let in_layer = |t: &Option<Table>, key: &str| {
                t.as_ref()
                    .and_then(|t| t.get("plugin"))
                    .and_then(|p| p.get(page.plugin.as_str()))
                    .and_then(|p| p.get(key))
                    .is_some()
            };
            let mut any = false;
            for s in &page.settings {
                if !hermitty_config::plugin::is_setting_key(&s.key) {
                    continue;
                }
                let Some(path) = intern(&format!("plugin.{}.{}", page.plugin, s.key)) else {
                    continue;
                };
                let kind = match &s.kind {
                    K::Bool => ValueKind::Bool,
                    K::Integer { min, max } => ValueKind::Integer {
                        min: *min,
                        max: *max,
                        step: 1,
                    },
                    K::String => ValueKind::String { optional: false },
                    K::Choice(c) => ValueKind::Enum(
                        c.iter()
                            .map(|v| Choice {
                                value: v.clone(),
                                description: String::new(),
                            })
                            .collect(),
                    ),
                    K::StringList => ValueKind::StringList,
                };
                let default = s.default_value();
                let current = table
                    .and_then(|t| t.get(&s.key))
                    .filter(|v| s.accepts(v))
                    .cloned()
                    .or_else(|| default.clone());
                let source = if in_layer(&layers.command_line, &s.key) {
                    ValueSource::CommandLine
                } else if in_layer(&layers.user, &s.key) {
                    ValueSource::User
                } else if in_layer(&layers.system, &s.key) {
                    ValueSource::System
                } else {
                    ValueSource::Default
                };
                let clean_title = clean(&s.title);
                let description = clean(&s.description);
                model.rows.push(SettingRow {
                    path,
                    page: page_id,
                    title: if clean_title.is_empty() {
                        title_for(&s.key)
                    } else {
                        clean_title.clone()
                    },
                    help: if description.is_empty() {
                        clean_title
                    } else {
                        description.clone()
                    },
                    widget: widget_for(&kind),
                    scope: ApplyScope::Live,
                    source,
                    description: if description.is_empty() {
                        s.key.clone()
                    } else {
                        description
                    },
                    kind,
                    default: default.map(|v| v.to_toml()),
                    current: current.map(|v| v.to_toml()),
                    editable: true,
                });
                any = true;
            }
            if any {
                model
                    .plugin_pages
                    .push((page_id, format!("Plugins → {}", clean(&page.name))));
            }
        }
        model
    }

    /// Builds the model with each value's source.
    pub fn build_with_layers(config: &Config, layers: &LayerValues) -> Self {
        let schema = schema_rows();
        let defaults = edit::config_table(&Config::default());
        let current = edit::config_table(config);
        let get = |t: &Option<Table>, p: &str| t.as_ref().and_then(|t| edit::lookup(t, p)).cloned();
        let rows = SETTINGS
            .iter()
            // `[plugin."<id>"]` tables are shown as one page per plugin
            // (`build_with_plugins`), not as one row.
            .filter(|s| s.path != "plugin")
            .map(|s| {
                let info = schema
                    .iter()
                    .find(|(p, _)| p == s.path)
                    .map(|(_, i)| i.clone())
                    .unwrap_or_else(|| SchemaInfo::unknown(s.path));
                let description = describe(&info.description, s.path);
                let title = title_for(s.path);
                let help = description.clone();
                // `client.prefix_keys` is shown like `keybinds` (an editor
                // planned, the file for now); the host tables and the raw
                // `[notify]` arrays have no control at all.
                let file_only =
                    file_only_reason(s.path).is_some() && s.path != "client.prefix_keys";
                let editable =
                    s.path != "version" && info.kind != ValueKind::StringMap && !file_only;
                let widget = if s.path == "version" || file_only {
                    Widget::Unsupported
                } else {
                    widget_for(&info.kind)
                };
                let colour = matches!(
                    info.kind,
                    ValueKind::Color { .. } | ValueKind::ColorList { .. }
                );
                let source = layers.source_of(s.path).unwrap_or(if colour {
                    ValueSource::Theme
                } else {
                    ValueSource::Default
                });
                SettingRow {
                    path: s.path,
                    page: page_of(s.path),
                    title,
                    help,
                    widget,
                    scope: s.scope,
                    source,
                    description,
                    default: get(&defaults, s.path).map(|v| shortest(&info.kind, v)),
                    current: get(&current, s.path).map(|v| shortest(&info.kind, v)),
                    kind: info.kind,
                    editable,
                }
            })
            .collect();
        Self {
            rows,
            plugin_pages: Vec::new(),
        }
    }

    /// The row for a dotted key.
    pub fn row(&self, path: &str) -> Option<&SettingRow> {
        self.rows.iter().find(|r| r.path == path)
    }

    /// The pages, in the order their first row appears.
    pub fn pages(&self) -> Vec<Page> {
        let mut out: Vec<Page> = Vec::new();
        for r in &self.rows {
            if !out.iter().any(|p| p.id == r.page) {
                let title = self
                    .plugin_pages
                    .iter()
                    .find(|(id, _)| *id == r.page)
                    .map_or_else(|| page_title(r.page), |(_, t)| t.clone());
                out.push(Page { id: r.page, title });
            }
        }
        out
    }

    /// Rows whose key, title or help text match `query` (the palette's
    /// fuzzy rule, spec section 6.4), best first; ties keep table order.
    /// An empty query returns every row.
    pub fn search(&self, query: &str) -> Vec<&SettingRow> {
        if query.trim().is_empty() {
            return self.rows.iter().collect();
        }
        let mut hits: Vec<(u32, usize, &SettingRow)> = self
            .rows
            .iter()
            .enumerate()
            .filter_map(|(i, r)| {
                [r.path, r.title.as_str(), r.description.as_str()]
                    .into_iter()
                    .filter_map(|c| fuzzy_score(query, c))
                    .max()
                    .map(|s| (s, i, r))
            })
            .collect();
        hits.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        hits.into_iter().map(|(_, _, r)| r).collect()
    }
}

/// Number keys are `f32` in the configuration: show `0.8`, not
/// `0.800000011920929`.
fn shortest(kind: &ValueKind, v: Value) -> Value {
    match (kind, v) {
        (ValueKind::Float { .. }, Value::Float(f)) => {
            Value::Float(format!("{}", f as f32).parse().unwrap_or(f))
        }
        (_, v) => v,
    }
}

fn page_of(path: &'static str) -> &'static str {
    match path.split_once('.') {
        Some((section, _)) => section,
        None if matches!(path, "keybinds" | "profile") => path,
        None => "general",
    }
}

/// Page titles where the section name reads badly (Phase 5 and 6).
pub const PAGE_TITLES: &[(&str, &str)] = &[
    ("session", "Sessions"),
    ("sessiond", "Session daemon"),
    ("client", "Terminal client"),
    ("notify", "Notification rules"),
    ("relay", "Relay"),
    ("tmux", "tmux"),
    // Phase 6.
    ("broker", "Hosted channel"),
    ("services", "Services"),
    ("sync", "Settings sync"),
];

fn page_title(id: &str) -> String {
    if let Some((_, t)) = PAGE_TITLES.iter().find(|(p, _)| *p == id) {
        return (*t).to_owned();
    }
    let words = id.replace('_', " ");
    let mut c = words.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

fn widget_for(kind: &ValueKind) -> Widget {
    match kind {
        ValueKind::Bool => Widget::Toggle,
        ValueKind::Integer { min, max, .. } => Widget::Number {
            min: *min as f64,
            max: *max as f64,
            integer: true,
        },
        ValueKind::Float { min, max, .. } => Widget::Number {
            min: *min,
            max: *max,
            integer: false,
        },
        ValueKind::Enum(c) => Widget::Choice(c.iter().map(|c| c.value.clone()).collect()),
        ValueKind::String { .. } => Widget::Text,
        ValueKind::Color { optional } => Widget::Color {
            optional: *optional,
        },
        ValueKind::ColorList { .. } | ValueKind::StringList | ValueKind::FontFamilies => {
            Widget::TextList
        }
        ValueKind::KeyChordMap => Widget::Keybinds,
        ValueKind::StringMap => Widget::EnvMap,
        ValueKind::Theme => Widget::Theme,
        ValueKind::Profiles => Widget::Profiles,
    }
}

// ------------------------------------------------------------ text

/// Joins lines, drops "Phase N." markers and spec references.
fn clean(text: &str) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    // Parenthesised references to the specs or ADRs.
    let mut out = String::with_capacity(joined.len());
    let mut rest = joined.as_str();
    while let Some(open) = rest.find(" (") {
        let after = &rest[open + 2..];
        match after.find(')') {
            Some(close)
                if {
                    let inner = &after[..close];
                    inner.contains("spec ") || inner.starts_with("spec") || inner.contains("ADR ")
                } =>
            {
                out.push_str(&rest[..open]);
                rest = &after[close + 1..];
            }
            _ => {
                out.push_str(&rest[..open + 2]);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    let mut s = out;
    for marker in ["Phase 3.", "Phase 4.", "Phase 5."] {
        s = s.replace(&format!(" {marker}"), "").replace(marker, "");
    }
    s.trim().to_owned()
}

/// The cleaned description shown as a row's help text; the key when the
/// schema has none.
fn describe(raw: &str, path: &str) -> String {
    let d = clean(raw);
    if d.is_empty() { path.to_owned() } else { d }
}

/// Titles where the humanised key reads badly or says too little out of
/// its page (search results mix pages). Every other key's title is its
/// last component with `_` as spaces, capitalised.
pub const TITLES: &[(&str, &str)] = &[
    ("version", "Config file version"),
    ("profile", "Profiles"),
    ("profile_detection.enabled", "Detect installed shells"),
    ("profile_detection.hidden", "Hidden detected profiles"),
    ("font.family", "Font family"),
    ("font.size", "Font size"),
    ("font.features", "OpenType features"),
    ("font.hinting", "Hinting"),
    ("font.builtin_box_drawing", "Built-in box drawing"),
    ("colors.cursor", "Cursor colour"),
    ("colors.cursor_text", "Text under the cursor"),
    ("colors.palette", "ANSI colours"),
    ("colors.bold_is_bright", "Bold text in bright colours"),
    ("colors.accent", "Accent colour"),
    ("colors.divider", "Split divider"),
    ("cursor.shape", "Cursor shape"),
    ("cursor.blink", "Blinking cursor"),
    ("cursor.blink_interval_ms", "Blink interval in ms"),
    ("window.columns", "Columns of a new window"),
    ("window.rows", "Rows of a new window"),
    ("window.blur", "Blur behind the window"),
    ("shell.program", "Shell program"),
    ("shell.args", "Shell arguments"),
    ("shell.login", "Login shell"),
    ("shell.working_directory", "Start directory"),
    ("shell.env", "Environment variables"),
    ("shell.term", "TERM variable"),
    ("shell.on_exit", "When the shell exits"),
    ("scrollback.lines", "Scrollback lines"),
    (
        "clipboard.confirm_multiline_paste",
        "Confirm multi-line paste",
    ),
    ("mouse.hide_while_typing", "Hide pointer while typing"),
    ("mouse.scroll_lines", "Lines per wheel step"),
    ("tabs.show", "Show the tab bar"),
    ("tabs.working_directory", "New tab directory"),
    ("tabs.confirm_close", "Confirm closing"),
    ("splits.inactive_dim", "Dim inactive panes"),
    ("splits.working_directory", "New pane directory"),
    ("search.case", "Case sensitivity"),
    ("search.regex", "Regular expressions"),
    ("search.wrap", "Wrap around"),
    ("search.max_matches", "Most matches"),
    ("shell_integration.enabled", "Shell integration"),
    ("notifications.enabled", "Notifications"),
    ("notifications.when", "When to notify"),
    ("notifications.osc", "Notifications from programs"),
    ("notifications.bell", "Notify on bell"),
    (
        "notifications.command_finished_seconds",
        "Long command threshold",
    ),
    ("links.detect_urls", "Detect URLs"),
    ("links.modifier", "Link modifier"),
    ("links.confirm", "Confirm opening links"),
    ("instance.mode", "Single instance"),
    ("instance.open", "A second launch opens"),
    ("parking.preview", "Preview parked panes"),
    ("parking.preview_rows", "Preview lines"),
    ("parking.restore_replaces", "Restoring replaces"),
    ("parking.notify", "Notify when parked tasks end"),
    ("parking.ctrl_z", "Ctrl+Z parks a running command"),
    ("jobs.enabled", "Report shell jobs"),
    ("jobs.notify", "Notify when a job finishes"),
    ("keybinds", "Key bindings"),
    // Phase 5.
    ("colors.letterbox", "Letterbox"),
    ("session.lost_after", "Connection lost after"),
    (
        "session.snapshot_history_rows",
        "Scrollback rows sent on attach",
    ),
    ("session.subscribe", "Panes that stream output"),
    ("session.reattach_banner", "Offer to reattach sessions"),
    ("session.host", "SSH hosts"),
    ("sessiond.size_policy", "Size with several clients"),
    ("sessiond.exit_when_idle", "Exit when idle for"),
    ("sessiond.output_ring", "Output kept per pane"),
    ("sessiond.persist_scrollback", "Save scrollback to disk"),
    ("sessiond.resurrect", "After a daemon restart"),
    ("sessiond.dormant_days", "Days to keep saved sessions"),
    ("sessiond.default_persistent", "Persistent new windows"),
    ("sessiond.host_label", "Host label"),
    ("sessiond.host_tags", "Host tags"),
    ("sessiond.plugins", "Plugins in the daemon"),
    ("sessiond.limits.sessions", "Most sessions"),
    (
        "sessiond.limits.panes_per_session",
        "Most panes per session",
    ),
    ("sessiond.limits.panes", "Most panes"),
    ("sessiond.limits.tabs_per_session", "Most tabs per session"),
    (
        "sessiond.limits.clients_per_session",
        "Most clients per session",
    ),
    ("sessiond.limits.clients", "Most clients"),
    (
        "sessiond.limits.pending_connections",
        "Most pending connections",
    ),
    ("sessiond.limits.image_budget", "Image memory"),
    ("sessiond.limits.event_rate", "Events per second"),
    ("client.prefix", "Prefix key"),
    ("client.status", "Status line"),
    ("client.direct_bindings", "Key bindings without the prefix"),
    ("client.copy_on_select", "Terminal copy on select"),
    ("client.bell", "Bell in the terminal client"),
    ("client.desktop_notifications", "Terminal notifications"),
    ("client.prefix_keys", "Prefix keys"),
    ("client.caps.truecolor", "Direct colour (24-bit)"),
    ("client.caps.kitty_keyboard", "Kitty keyboard protocol"),
    ("client.caps.kitty_graphics", "Kitty graphics"),
    ("client.caps.hyperlinks", "Terminal hyperlinks"),
    ("client.caps.osc52", "Clipboard through the terminal"),
    ("notify.long_command", "Long command time"),
    ("notify.default_rules", "Built-in rules"),
    ("notify.log_text", "Log event text"),
    ("notify.rule", "Rules"),
    ("notify.channel", "Channels"),
    ("notify.trigger", "Output triggers"),
    ("relay.url", "Relay address"),
    ("relay.interval", "Heartbeat interval"),
    ("relay.deadline", "Alert after silence of"),
    ("relay.alert_on_clean_stop", "Alert on a clean stop"),
    ("relay.allow_http_private", "Plain HTTP on private networks"),
    ("tmux.path", "Path to tmux"),
    ("tmux.adopt", "Adopted tmux sessions"),
    ("tmux.pause_after", "Pause output after"),
    // Phase 6.
    ("sessiond.listen.enabled", "Network listener"),
    ("sessiond.listen.address", "Listen address"),
    (
        "sessiond.listen.allow_public_bind",
        "Allow public addresses",
    ),
    ("notify.accept_managed", "Accept rules from admin devices"),
    ("broker.enabled", "Use the hosted channel"),
    (
        "broker.allow_plain_private",
        "Plain WebSocket on private networks",
    ),
    ("services.sync", "Sync service address"),
    ("services.tunnel", "Tunnel service address"),
    ("sync.enabled", "Sync settings"),
    ("sync.interval", "Check for changes every"),
];

/// The short title of a key: [`TITLES`], else its last component
/// humanised (`tab_bar_background` → "Tab bar background").
pub fn title_for(path: &str) -> String {
    if let Some((_, t)) = TITLES.iter().find(|(p, _)| *p == path) {
        return (*t).to_owned();
    }
    let last = path.rsplit('.').next().unwrap_or(path);
    page_title(last)
}

// ------------------------------------------------------------ schema

#[derive(Clone, Debug)]
struct SchemaInfo {
    description: String,
    kind: ValueKind,
}

impl SchemaInfo {
    fn unknown(path: &str) -> Self {
        Self {
            description: path.to_owned(),
            kind: ValueKind::String { optional: true },
        }
    }
}

/// Follows `$ref` (and single `allOf`) to the definition.
macro_rules! resolve {
    ($root:expr, $v:expr) => {{
        let mut v = $v;
        for _ in 0..16 {
            if let Some(name) = v
                .get("$ref")
                .and_then(|r| r.as_str())
                .and_then(|r| r.strip_prefix("#/$defs/"))
            {
                v = &$root["$defs"][name];
            } else if let Some(first) = v
                .get("allOf")
                .and_then(|a| a.as_array())
                .and_then(|a| a.first())
            {
                v = first;
            } else {
                break;
            }
        }
        v
    }};
}

/// Whether a schema node is (a `$ref` to) the colour definition.
macro_rules! is_color_ref {
    ($v:expr) => {
        $v.get("$ref")
            .and_then(|r| r.as_str())
            .is_some_and(|r| r == "#/$defs/Color")
    };
}

/// Every leaf of the JSON Schema (a property whose definition has no
/// `properties`; maps are leaves), with its description and kind.
fn schema_rows() -> Vec<(String, SchemaInfo)> {
    let schema = hermitty_config::json_schema();
    let root = schema.as_value();
    let mut out = Vec::new();
    let mut stack = vec![(String::new(), root)];
    while let Some((prefix, node)) = stack.pop() {
        let Some(props) = node.get("properties").and_then(|p| p.as_object()) else {
            continue;
        };
        for (key, prop) in props {
            let path = if prefix.is_empty() {
                key.clone()
            } else {
                format!("{prefix}.{key}")
            };
            let def = resolve!(root, prop);
            if def.get("properties").is_some() {
                stack.push((path, def));
                continue;
            }
            let description = prop
                .get("description")
                .or_else(|| def.get("description"))
                .and_then(|d| d.as_str())
                .unwrap_or("")
                .to_owned();
            // `Option<T>`: `anyOf: [T, null]` or `type: [t, "null"]`.
            let (inner, optional) = match prop.get("anyOf").and_then(|a| a.as_array()) {
                Some(alts)
                    if alts
                        .iter()
                        .any(|a| a.get("type").and_then(|t| t.as_str()) == Some("null")) =>
                {
                    match alts
                        .iter()
                        .find(|a| a.get("type").and_then(|t| t.as_str()) != Some("null"))
                    {
                        Some(a) => (a, true),
                        None => (prop, true),
                    }
                }
                _ => (prop, false),
            };
            let types: Vec<&str> = match def.get("type") {
                Some(t) if t.is_string() => t.as_str().into_iter().collect(),
                Some(t) => t
                    .as_array()
                    .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
                    .unwrap_or_default(),
                None => Vec::new(),
            };
            let optional = optional || types.contains(&"null");
            let ty = types.iter().copied().find(|t| *t != "null").unwrap_or("");
            let inner_def = resolve!(root, inner);
            let num = |k: &str| def.get(k).and_then(|v| v.as_f64());
            let kind = if path == "theme" {
                ValueKind::Theme
            } else if path == "keybinds" || path == "client.prefix_keys" {
                ValueKind::KeyChordMap
            } else if path == "profile" {
                ValueKind::Profiles
            } else if path == "font.family" {
                ValueKind::FontFamilies
            } else if is_color_ref!(inner) {
                ValueKind::Color { optional }
            } else if let Some(alts) = inner_def.get("oneOf").and_then(|o| o.as_array()) {
                ValueKind::Enum(
                    alts.iter()
                        .filter_map(|a| {
                            let value = a.get("const")?.as_str()?.to_owned();
                            let d = a.get("description").and_then(|d| d.as_str()).unwrap_or("");
                            Some(Choice {
                                value,
                                description: clean(d),
                            })
                        })
                        .collect(),
                )
            } else {
                match ty {
                    "boolean" => ValueKind::Bool,
                    "integer" => {
                        let min = num("minimum").unwrap_or(i64::MIN as f64) as i64;
                        let max = num("maximum").unwrap_or(i64::MAX as f64) as i64;
                        ValueKind::Integer { min, max, step: 1 }
                    }
                    "number" => {
                        let min = num("minimum").unwrap_or(f64::MIN);
                        let max = num("maximum").unwrap_or(f64::MAX);
                        let step = if max - min <= 1.0 { 0.05 } else { 0.5 };
                        ValueKind::Float { min, max, step }
                    }
                    "string" => ValueKind::String { optional },
                    "array" => {
                        let items = def.get("items");
                        if items.is_some_and(|i| is_color_ref!(i)) {
                            let max_len = def
                                .get("maxItems")
                                .and_then(|m| m.as_u64())
                                .map_or(usize::MAX, |m| usize::try_from(m).unwrap_or(usize::MAX));
                            ValueKind::ColorList { max_len }
                        } else {
                            ValueKind::StringList
                        }
                    }
                    "object" => ValueKind::StringMap,
                    _ => ValueKind::String { optional },
                }
            };
            out.push((path, SchemaInfo { description, kind }));
        }
    }
    out
}

// ------------------------------------------------------------ fuzzy

/// Longest candidate text scored, in characters.
const MAX_CANDIDATE_CHARS: usize = 512;
/// Longest query scored, in characters.
const MAX_QUERY_CHARS: usize = 128;

fn lower(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

/// The palette's fuzzy rule (spec section 6.4): the lower-cased query must
/// be a subsequence of the lower-cased candidate; each matched character
/// scores 16, plus 24 at a word start (first character, after space, `_`,
/// `-`, `.`, `:`, `/`, or a lower-to-upper change), plus 12 when it
/// directly follows the previous match, minus 1 per skipped character
/// between matches (at most 8 per gap), plus 32 when the first match is
/// the candidate's first character. The best-scoring alignment counts.
fn fuzzy_score(query: &str, candidate: &str) -> Option<u32> {
    let q: Vec<char> = query.chars().map(lower).collect();
    if q.is_empty() {
        return Some(0);
    }
    if q.len() > MAX_QUERY_CHARS {
        return None;
    }
    let orig: Vec<char> = candidate.chars().take(MAX_CANDIDATE_CHARS).collect();
    let low: Vec<char> = orig.iter().copied().map(lower).collect();
    let n = low.len();
    if q.len() > n {
        return None;
    }
    let word_start = |j: usize| {
        j == 0
            || matches!(orig[j - 1], ' ' | '_' | '-' | '.' | ':' | '/')
            || (orig[j - 1].is_lowercase() && orig[j].is_uppercase())
    };
    const NONE: i64 = i64::MIN / 4;
    let mut prev = vec![NONE; n];
    for (i, &qc) in q.iter().enumerate() {
        let mut cur = vec![NONE; n];
        let mut far = NONE; // best prev[k] with k <= j - 10 (gap capped at 8)
        for j in 0..n {
            if i > 0 && j >= 10 {
                far = far.max(prev[j - 10]);
            }
            if low[j] != qc {
                continue;
            }
            let mut gain = 16 + if word_start(j) { 24 } else { 0 };
            if i == 0 && j == 0 {
                gain += 32;
            }
            let before = if i == 0 {
                0
            } else {
                let mut b = NONE;
                if j >= 1 && prev[j - 1] > NONE {
                    b = b.max(prev[j - 1] + 12);
                }
                let lo = j.saturating_sub(9);
                for (k, &p) in prev.iter().enumerate().take(j.saturating_sub(1)).skip(lo) {
                    if p > NONE {
                        b = b.max(p - (j - k - 1) as i64);
                    }
                }
                if far > NONE {
                    b = b.max(far - 8);
                }
                if b == NONE {
                    continue;
                }
                b
            };
            cur[j] = before + gain;
        }
        prev = cur;
    }
    let best = prev.into_iter().max().unwrap_or(NONE);
    (best > NONE).then(|| u32::try_from(best.max(0)).unwrap_or(u32::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn every_key_has_a_row() {
        let m = SettingsModel::build(&Config::default());
        // All but `plugin`, whose tables become one page per plugin.
        assert_eq!(m.rows.len(), SETTINGS.len() - 1);
        assert!(m.row("plugin").is_none());
    }

    #[test]
    fn schema_leaves_are_exactly_the_scope_table() {
        let leaves: BTreeSet<String> = schema_rows().into_iter().map(|(p, _)| p).collect();
        let table: BTreeSet<String> = SETTINGS.iter().map(|s| s.path.to_owned()).collect();
        assert_eq!(leaves, table);
    }

    #[test]
    fn defaults_match_the_schema_defaults() {
        let schema = hermitty_config::json_schema();
        let root = schema.as_value();
        let m = SettingsModel::build(&Config::default());
        for row in &m.rows {
            // Walk to the property node.
            let mut node = root;
            let segs: Vec<&str> = row.path.split('.').collect();
            for seg in &segs {
                let def = resolve!(root, node);
                node = &def["properties"][*seg];
                assert!(!node.is_null(), "{}: no schema node at {seg}", row.path);
            }
            let d = &node["default"];
            match &row.default {
                None => assert!(d.is_null(), "{}: {d}", row.path),
                Some(Value::Boolean(b)) => assert_eq!(d.as_bool(), Some(*b), "{}", row.path),
                Some(Value::Integer(i)) => assert_eq!(d.as_i64(), Some(*i), "{}", row.path),
                Some(Value::Float(f)) => {
                    let s = d.as_f64().expect("number");
                    assert!((s - f).abs() < 1e-6, "{}: {s} vs {f}", row.path);
                }
                Some(Value::String(s)) => assert_eq!(d.as_str(), Some(s.as_str()), "{}", row.path),
                Some(Value::Array(a)) => {
                    assert_eq!(d.as_array().map(Vec::len), Some(a.len()), "{}", row.path);
                }
                Some(Value::Table(t)) => {
                    assert_eq!(
                        d.as_object().map(|o| o.len()),
                        Some(t.len()),
                        "{}",
                        row.path
                    );
                }
                Some(other) => panic!("{}: {other:?}", row.path),
            }
        }
    }

    #[test]
    fn descriptions_are_cleaned_and_titles_are_short() {
        assert_eq!(
            describe(
                "Size in points (1 pt = 96/72 logical\npixels). 4..=200.",
                "font.size"
            ),
            "Size in points (1 pt = 96/72 logical pixels). 4..=200."
        );
        assert_eq!(describe("Tabs. Phase 3.", "tabs.x"), "Tabs.");
        assert_eq!(
            clean("`TERM` for the child (spec 5.5; daily-driver spec section 14.1)."),
            "`TERM` for the child."
        );
        assert_eq!(clean("Mica Alt (ADR 0110), Acrylic."), "Mica Alt, Acrylic.");
        assert_eq!(clean("Keep (this one)."), "Keep (this one).");
        assert_eq!(describe("", "x.y"), "x.y");
        assert_eq!(title_for("theme"), "Theme");
        assert_eq!(title_for("colors.tab_bar_background"), "Tab bar background");
        assert_eq!(title_for("font.size"), "Font size");
        // Every override names a real key.
        for (p, _) in TITLES {
            assert!(SETTINGS.iter().any(|s| s.path == *p), "{p}");
        }
    }

    /// Remote-sessions spec 21: every key of the new tables is reachable
    /// from the settings screen: a row on a page of its own, found by
    /// searching for its key, with help text, and either a control or the
    /// reason it is edited in the file.
    #[test]
    fn every_phase5_key_is_reachable() {
        let m = SettingsModel::build(&Config::default());
        let pages = m.pages();
        let phase5: Vec<&str> = SETTINGS
            .iter()
            .map(|s| s.path)
            .filter(|p| {
                [
                    "session.",
                    "sessiond.",
                    "client.",
                    "notify.",
                    "relay.",
                    "tmux.",
                ]
                .iter()
                .any(|s| p.starts_with(s))
                    || *p == "colors.letterbox"
            })
            // Phase 6 keys in these tables: `every_phase6_key_is_reachable`.
            .filter(|p| !p.starts_with("sessiond.listen.") && *p != "notify.accept_managed")
            .collect();
        assert_eq!(phase5.len(), 51, "{phase5:?}");
        for path in phase5 {
            let row = m.row(path).unwrap_or_else(|| panic!("{path}: no row"));
            let page = pages
                .iter()
                .find(|p| p.id == row.page)
                .unwrap_or_else(|| panic!("{path}: no page"));
            assert!(!page.title.is_empty() && page.title != "Sessiond", "{path}");
            assert!(
                m.search(path).iter().take(3).any(|r| r.path == path),
                "{path}: not among the first search hits for its key"
            );
            assert!(
                m.search(&row.title).iter().any(|r| r.path == path),
                "{path}: not found by its title"
            );
            assert_ne!(row.help, path, "{path}: no description");
            assert!(!row.help.contains("Phase 5"), "{path}: {}", row.help);
            assert!(!row.title.contains('_'), "{path}: {}", row.title);
            assert!(
                row.editable || row.read_only_reason().is_some(),
                "{path}: neither editable nor explained"
            );
            assert_eq!(row.current, row.default, "{path}");
        }
        let titles: Vec<String> = pages.iter().map(|p| p.title.clone()).collect();
        for want in [
            "Sessions",
            "Session daemon",
            "Terminal client",
            "Notification rules",
            "Relay",
            "tmux",
        ] {
            assert!(titles.iter().any(|t| t == want), "{want} in {titles:?}");
        }
    }

    /// Supporter-services spec 19: every new key is reachable from the
    /// settings screen, as the Phase 5 keys are.
    #[test]
    fn every_phase6_key_is_reachable() {
        let m = SettingsModel::build(&Config::default());
        let pages = m.pages();
        let phase6 = [
            "sessiond.listen.enabled",
            "sessiond.listen.address",
            "sessiond.listen.allow_public_bind",
            "notify.accept_managed",
            "broker.enabled",
            "broker.allow_plain_private",
            "services.sync",
            "services.tunnel",
            "sync.enabled",
            "sync.interval",
        ];
        let listed: Vec<&str> = SETTINGS
            .iter()
            .map(|s| s.path)
            .filter(|p| {
                ["sessiond.listen.", "broker.", "services.", "sync."]
                    .iter()
                    .any(|s| p.starts_with(s))
                    || *p == "notify.accept_managed"
            })
            .collect();
        assert_eq!(listed, phase6);
        for path in phase6 {
            let row = m.row(path).unwrap_or_else(|| panic!("{path}: no row"));
            let page = pages
                .iter()
                .find(|p| p.id == row.page)
                .unwrap_or_else(|| panic!("{path}: no page"));
            assert!(!page.title.is_empty(), "{path}");
            assert!(
                m.search(path).iter().take(3).any(|r| r.path == path),
                "{path}: not among the first search hits for its key"
            );
            assert!(
                m.search(&row.title).iter().any(|r| r.path == path),
                "{path}: not found by its title"
            );
            assert_ne!(row.help, path, "{path}: no description");
            assert!(!row.help.contains("Phase"), "{path}: {}", row.help);
            assert!(!row.title.contains('_'), "{path}: {}", row.title);
            assert!(row.editable, "{path}: not editable");
            assert_eq!(row.scope, ApplyScope::Live, "{path}");
            assert_eq!(row.current, row.default, "{path}");
        }
        let titles: Vec<String> = pages.iter().map(|p| p.title.clone()).collect();
        for want in ["Hosted channel", "Services", "Settings sync"] {
            assert!(titles.iter().any(|t| t == want), "{want} in {titles:?}");
        }
        let row = |p: &str| m.row(p).unwrap();
        assert_eq!(
            row("sessiond.listen.allow_public_bind").widget,
            Widget::Choice(vec!["".into(), "i-understand".into()])
        );
        assert_eq!(row("sync.interval").widget, Widget::Text);
        assert_eq!(
            row("sync.interval").current,
            Some(Value::String("600s".into()))
        );
        assert_eq!(row("services.sync").widget, Widget::Text);
        assert_eq!(row("broker.enabled").widget, Widget::Toggle);
        // Every row writes a value the config accepts, and resets.
        let file = "font.size = 12\n";
        for (path, value) in [
            ("sessiond.listen.enabled", Value::Boolean(true)),
            (
                "sessiond.listen.address",
                Value::String("10.0.0.2:7443".into()),
            ),
            (
                "sessiond.listen.allow_public_bind",
                Value::String("i-understand".into()),
            ),
            ("notify.accept_managed", Value::Boolean(false)),
            ("broker.enabled", Value::Boolean(true)),
            ("broker.allow_plain_private", Value::Boolean(true)),
            (
                "services.sync",
                Value::String("https://sync.example".into()),
            ),
            (
                "services.tunnel",
                Value::String("https://tunnel.example".into()),
            ),
            ("sync.enabled", Value::Boolean(true)),
            ("sync.interval", Value::String("1h".into())),
        ] {
            let row = m.row(path).unwrap();
            let out = edit::apply_edits(file, &[row.set(value)])
                .unwrap_or_else(|e| panic!("{path}: {e}"));
            let c = hermitty_config::parse_str(&out, hermitty_config::Layer::User)
                .unwrap_or_else(|r| panic!("{path}: {:?}", r.diagnostics))
                .config;
            assert_ne!(c, Config::default(), "{path}");
            assert_eq!(
                edit::apply_edits(&out, &[row.reset()]).unwrap(),
                file,
                "{path}"
            );
        }
        // A credential in a service address is refused by the editor.
        let row = m.row("services.tunnel").unwrap();
        assert!(
            edit::apply_edits(
                file,
                &[row.set(Value::String("https://TESTKEY-x@t".into()))]
            )
            .is_err()
        );
    }

    #[test]
    fn phase5_widgets() {
        let m = SettingsModel::build(&Config::default());
        let row = |p: &str| m.row(p).unwrap();
        // Capabilities: a choice that writes the strings the config accepts.
        let caps = row("client.caps.osc52");
        assert_eq!(
            caps.widget,
            Widget::Choice(vec!["auto".into(), "true".into(), "false".into()])
        );
        assert_eq!(caps.current, Some(Value::String("true".into())));
        assert_eq!(
            row("client.caps.truecolor").current,
            Some(Value::String("auto".into()))
        );
        // Durations and sizes are text.
        assert_eq!(row("session.lost_after").widget, Widget::Text);
        assert_eq!(
            row("session.lost_after").current,
            Some(Value::String("15s".into()))
        );
        assert_eq!(
            row("sessiond.output_ring").current,
            Some(Value::String("4MiB".into()))
        );
        // Bounded integers are spin buttons with the hard maxima.
        assert_eq!(
            row("sessiond.limits.panes").widget,
            Widget::Number {
                min: 1.0,
                max: 4096.0,
                integer: true
            }
        );
        // Enums.
        assert_eq!(
            row("sessiond.size_policy").widget,
            Widget::Choice(vec!["smallest".into(), "active".into(), "largest".into()])
        );
        // Lists stay editable as text lists.
        assert_eq!(row("tmux.adopt").widget, Widget::TextList);
        assert!(row("tmux.adopt").editable);
        // Read-only with a reason.
        for p in [
            "session.host",
            "notify.rule",
            "notify.channel",
            "notify.trigger",
        ] {
            assert_eq!(row(p).widget, Widget::Unsupported, "{p}");
            assert!(!row(p).editable, "{p}");
            assert!(
                row(p)
                    .read_only_reason()
                    .is_some_and(|r| r.contains("config file")),
                "{p}"
            );
        }
        let keys = row("client.prefix_keys");
        assert_eq!(keys.widget, Widget::Keybinds);
        assert!(
            keys.read_only_reason()
                .is_some_and(|r| r.contains("Prefix keys"))
        );
        // The colour is optional (derived when unset).
        assert_eq!(
            row("colors.letterbox").widget,
            Widget::Color { optional: true }
        );
        // Scope hints name the daemon.
        assert_eq!(
            row("sessiond.limits.sessions").scope_hint(),
            Some("Applies after the session daemon restarts")
        );
        assert_eq!(
            row("sessiond.output_ring").scope_hint(),
            Some("Applies to new panes")
        );
        assert_eq!(row("session.lost_after").scope_hint(), None);
        assert_eq!(
            row("window.columns").scope_hint(),
            Some("Applies to new tabs and windows")
        );
    }

    #[test]
    fn phase5_rows_write_values_the_config_accepts() {
        let m = SettingsModel::build(&Config::default());
        let file = "font.size = 12\n";
        for (path, value) in [
            ("client.caps.osc52", Value::String("false".into())),
            ("client.caps.truecolor", Value::String("true".into())),
            ("session.lost_after", Value::String("30s".into())),
            ("sessiond.output_ring", Value::String("8MiB".into())),
            ("sessiond.limits.sessions", Value::Integer(32)),
            ("sessiond.size_policy", Value::String("largest".into())),
            (
                "tmux.adopt",
                Value::Array(vec![Value::String("main".into())]),
            ),
            ("relay.url", Value::String("https://relay.example".into())),
            ("colors.letterbox", Value::String("#202020".into())),
        ] {
            let row = m.row(path).unwrap();
            let out = edit::apply_edits(file, &[row.set(value)])
                .unwrap_or_else(|e| panic!("{path}: {e}"));
            let c = hermitty_config::parse_str(&out, hermitty_config::Layer::User)
                .unwrap_or_else(|r| panic!("{path}: {:?}", r.diagnostics))
                .config;
            assert_ne!(c, Config::default(), "{path}");
            let back = edit::apply_edits(&out, &[row.reset()]).unwrap();
            assert_eq!(back, file, "{path}");
        }
        // A value out of range is refused by the editor.
        let row = m.row("sessiond.limits.sessions").unwrap();
        assert!(edit::apply_edits(file, &[row.set(Value::Integer(5000))]).is_err());
        let row = m.row("session.lost_after").unwrap();
        assert!(edit::apply_edits(file, &[row.set(Value::String("soon".into()))]).is_err());
    }

    #[test]
    fn fuzzy_rule_table() {
        // (query, candidate, score)
        let cases: &[(&str, &str, Option<u32>)] = &[
            ("", "anything", Some(0)),
            ("a", "a", Some(16 + 24 + 32)),
            ("ab", "ab", Some(72 + 16 + 12)),
            ("b", "ab", Some(16)),
            ("s", "font.size", Some(16 + 24)),
            ("fs", "font.size", Some(72 + 40 - 4)),
            ("FS", "font.size", Some(108)),
            ("fs", "fontSize", Some(72 + 40 - 3)),
            ("ax", "a0123456789x", Some(72 + 16 - 8)),
            ("x", "abc", None),
            ("abc", "ab", None),
            ("ba", "ab", None),
        ];
        for (q, c, want) in cases {
            assert_eq!(fuzzy_score(q, c), *want, "{q:?} in {c:?}");
        }
        // The best alignment counts: the word-start `s` beats the
        // adjacent one.
        assert_eq!(fuzzy_score("ts", "ts_s"), Some(72 - 2 + 40));
        assert!(fuzzy_score(&"a".repeat(200), &"a".repeat(300)).is_none());
    }

    #[test]
    fn agrees_with_the_palette_scorer_once_it_exists() {
        // The palette's scorer (work package WP-A) implements the same
        // rule; until then it returns `None` and this test checks nothing.
        let cases = [
            ("fs", "font.size"),
            ("opa", "window.opacity"),
            ("ab", "ab"),
            ("lig", "Programming ligatures"),
            ("nt", "new_tab"),
        ];
        for (q, c) in cases {
            if let Some(theirs) = crate::action::fuzzy_score(q, c) {
                assert_eq!(Some(theirs), fuzzy_score(q, c), "{q:?} in {c:?}");
            }
        }
    }
}
