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
        match self.scope {
            ApplyScope::Live => None,
            ApplyScope::NewSurface => Some("Applies to new tabs and windows"),
            ApplyScope::Restart => Some("Applies after a restart"),
        }
    }

    /// The edit that sets this key in the user file.
    pub fn set(&self, value: Value) -> Edit {
        Edit::set(self.path, value)
    }

    /// The edit behind "Reset": removes the key from the user file.
    pub fn reset(&self) -> Edit {
        Edit::unset(self.path)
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

/// Every row, in [`SETTINGS`] order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SettingsModel {
    /// Rows.
    pub rows: Vec<SettingRow>,
}

impl SettingsModel {
    /// Builds the model for the current configuration, without layer
    /// information (every value shows as a default, or the theme's).
    pub fn build(config: &Config) -> Self {
        Self::build_with_layers(config, &LayerValues::default())
    }

    /// Builds the model with each value's source.
    pub fn build_with_layers(config: &Config, layers: &LayerValues) -> Self {
        let schema = schema_rows();
        let defaults = edit::config_table(&Config::default());
        let current = edit::config_table(config);
        let get = |t: &Option<Table>, p: &str| t.as_ref().and_then(|t| edit::lookup(t, p)).cloned();
        let rows = SETTINGS
            .iter()
            .map(|s| {
                let info = schema
                    .iter()
                    .find(|(p, _)| p == s.path)
                    .map(|(_, i)| i.clone())
                    .unwrap_or_else(|| SchemaInfo::unknown(s.path));
                let description = describe(&info.description, s.path);
                let title = title_for(s.path);
                let help = description.clone();
                let editable = s.path != "version" && info.kind != ValueKind::StringMap;
                let widget = if s.path == "version" {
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
        Self { rows }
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
                out.push(Page {
                    id: r.page,
                    title: page_title(r.page),
                });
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

fn page_title(id: &str) -> String {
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
    for marker in ["Phase 3.", "Phase 4."] {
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
    ("keybinds", "Key bindings"),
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
            } else if path == "keybinds" {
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
        assert_eq!(m.rows.len(), SETTINGS.len());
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
