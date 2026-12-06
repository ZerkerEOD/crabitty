//! The settings screen's model (`docs/specs/daily-driver.md` section 12).
//!
//! Generated, never hand-listed: one row per [`SETTINGS`] entry, with its
//! page, place and label from [`LAYOUT`] and the help text taken from the
//! JSON Schema descriptions (the doc comments of the config types, which
//! are written for the user: the first sentence stands on its own, and
//! developer notes are plain `//` comments), the value type and widget from the
//! schema's type, range and enum values, the default and current values
//! from the configuration, and the apply scope from the scope table. A
//! test fails when a key has no row, so the screen cannot drift from the
//! schema. The shells render the model with native widgets (GTK widgets on
//! Linux, Win32 common controls on Windows) and write changes through
//! [`crabitty_config::edit`]:
//!
//! ```text
//! let file  = edit::read_config_file(user_path)?;               // text + stamp
//! let model = SettingsModel::build_with_layers(&config, &LayerValues::read(&sources));
//! // user changes a control:
//! let stamp = edit::write_user_file(user_path, file.stamp, &[row.set(value)])?;
//! // "Reset": row.reset(); on EditError::Changed re-read and re-apply.
//! ```
//!
//! Our choices (spec section 23): pages group keys by what the user is
//! doing ([`PAGES`]: appearance, text, window, shell and so on, then
//! "Advanced" for tuning knobs and safety limits), not by config table;
//! choices show labels ([`CHOICE_LABELS`]) and write their values; number
//! steps are 1 for integers, 0.05 for fractions in
//! a range of at most 1 and 0.5 otherwise; `version` is shown read-only;
//! `shell.env` is read-only in Phase 3 (spec 12.3); the search scorer is
//! the palette's rule (spec 6.4) over path, title and description.
//!
//! Phase 5 (`docs/specs/remote-sessions.md` section 21: every key reachable
//! from the settings screen): durations and sizes are text fields (`"15s"`,
//! `"4MiB"`, checked when written); `[client.caps]` keys are choices of
//! `auto`, `true` and `false`; `client.prefix_keys` is shown like the key
//! bindings, and `session.host` and the `[notify]` rule, channel and
//! trigger arrays are read-only with "Open config file"
//! ([`SettingRow::read_only_reason`]). Daemon keys say when the daemon
//! applies them ([`SettingRow::scope_hint`]).
//!
//! Phase 6 (`docs/specs/supporter-services.md` section 19): every new key
//! is reachable from the settings screen, on the "Remote access and
//! devices", "Sync" and "Notifications" pages. The scrollback limits
//! (`scrollback.lines`, `scrollback.max_memory`) are text fields that take
//! a number or size, or "unlimited" ([`ValueKind::value_from_text`]).
//! `tabs.title` is a text field too: "auto", "program" or a pattern, all
//! named in its help text, like the "unlimited" of the scrollback limits.
//!
//! The status bar's three item lists are ordered lists
//! ([`Widget::OrderedList`]): the options are the item names, and the
//! operations add, remove, up and down ([`OrderedOp`]) are done here on the
//! model, so every shell writes the same file. A shell that does not draw
//! the widget yet gets the comma-separated text field of the other string
//! lists from [`view::row_view`] (see [`view::row_view_ordered`] for the
//! widget's own control). The status bar's commands and the daemon's table
//! of status commands are read-only with "Open config file", like the
//! notification arrays.

use crabitty_config::edit::{self, Edit, Table, Value};
use crabitty_config::{ApplyScope, Config, SETTINGS, Sources};

pub mod editor;
pub mod keys;
pub mod reference;
pub mod view;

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
    /// A list of values from `options`, in an order the person sets: add,
    /// remove, move up, move down ([`SettingRow::ordered_edit`]). An option
    /// ending in a capital placeholder after a colon, such as `disk:PATH`,
    /// stands for that word with any argument. A shell that does not draw
    /// it yet shows the comma-separated text field of [`Widget::TextList`].
    OrderedList {
        /// The values that may be added, in the order a picker lists them.
        options: Vec<String>,
    },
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
    /// What the screen shows ([`CHOICE_LABELS`]).
    pub label: String,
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
    /// A list of values from `options`, in order (the status bar's items):
    /// [`Widget::OrderedList`].
    OrderedList {
        /// The values that may be added ([`Widget::OrderedList`]).
        options: Vec<String>,
    },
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
    /// A number of lines, or `"unlimited"` (`scrollback.lines`): a text
    /// field; [`ValueKind::value_from_text`] turns digits into an integer.
    LineLimit,
    /// A size such as `"128MiB"`, or `"unlimited"`
    /// (`scrollback.max_memory`): a text field.
    MemoryLimit,
}

impl ValueKind {
    /// The value a text field of this kind writes for `text`: for
    /// [`ValueKind::LineLimit`] digits become an integer and any spelling
    /// of "unlimited" the word itself; every other kind writes the text
    /// as typed. The config editor checks the result, so a wrong value is
    /// refused with a message, never written.
    pub fn value_from_text(&self, text: &str) -> Value {
        let t = text.trim();
        match self {
            Self::LineLimit if !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()) => t
                .parse::<i64>()
                .map_or_else(|_| Value::String(t.to_owned()), Value::Integer),
            Self::LineLimit | Self::MemoryLimit if t.eq_ignore_ascii_case(UNLIMITED) => {
                Value::String(UNLIMITED.to_owned())
            }
            Self::LineLimit | Self::MemoryLimit => Value::String(t.to_owned()),
            _ => Value::String(text.to_owned()),
        }
    }
}

/// The word that sets no limit (`scrollback.lines`, `scrollback.max_memory`).
pub const UNLIMITED: &str = crabitty_config::units::UNLIMITED;

/// One row.
#[derive(Clone, Debug, PartialEq)]
pub struct SettingRow {
    /// Dotted key.
    pub path: &'static str,
    /// Page (the top-level section; `general` for top-level keys).
    pub page: &'static str,
    /// A short label: a few words, no code, no closing punctuation
    /// ([`LAYOUT`]; a plugin's own title, or its key humanised).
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
            ApplyScope::NewSurface => Some("Applies to new tabs, windows and panes"),
            ApplyScope::Restart if daemon => Some("Applies after the session daemon restarts"),
            ApplyScope::Restart => Some("Applies after the application restarts"),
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

    /// What a choice control shows: one label per value of
    /// [`Widget::Choice`], in the same order (the control writes the
    /// value). Empty for other widgets.
    pub fn choice_labels(&self) -> Vec<String> {
        match (&self.widget, &self.kind) {
            (Widget::Choice(values), ValueKind::Enum(choices)) => values
                .iter()
                .map(|v| {
                    choices
                        .iter()
                        .find(|c| &c.value == v)
                        .map_or_else(|| v.clone(), |c| c.label.clone())
                })
                .collect(),
            (Widget::Choice(values), _) => values.clone(),
            _ => Vec::new(),
        }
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

/// One change to an ordered list ([`Widget::OrderedList`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OrderedOp {
    /// Adds the value at the end.
    Add(String),
    /// Removes the item at this index.
    Remove(usize),
    /// Moves the item at this index one place towards the start.
    Up(usize),
    /// Moves the item at this index one place towards the end.
    Down(usize),
}

/// Refused: a value that is not one of the options.
pub const ORDERED_NOT_AN_OPTION: &str = "That is not an item this list can show.";
/// Refused: a value already on the list.
pub const ORDERED_ALREADY_THERE: &str = "That item is already on the list.";
/// Refused: an index past the end of the list.
pub const ORDERED_NO_SUCH_ITEM: &str = "That item is no longer on the list.";

/// Whether an option stands for a word with any argument: `disk:PATH`
/// (a colon, then capital letters only). Returns the part before the
/// colon and the colon.
fn placeholder_prefix(option: &str) -> Option<&str> {
    let (kind, arg) = option.split_once(':')?;
    (!arg.is_empty() && arg.bytes().all(|b| b.is_ascii_uppercase()))
        .then_some(&option[..=kind.len()])
}

/// Whether `value` may be added to an ordered list of `options`: one of
/// them, or a placeholder option filled in (`disk:/home` for `disk:PATH`).
/// The config file checks the argument when the list is written.
pub fn ordered_accepts(options: &[String], value: &str) -> bool {
    options.iter().any(|o| match placeholder_prefix(o) {
        Some(prefix) => value.len() > prefix.len() && value.starts_with(prefix),
        None => o == value,
    })
}

/// `items` after `op`, or the sentence that says why it cannot be done.
/// Moving the first item up or the last one down changes nothing.
pub fn ordered_apply(
    items: &[String],
    options: &[String],
    op: &OrderedOp,
) -> Result<Vec<String>, &'static str> {
    let mut out = items.to_vec();
    match op {
        OrderedOp::Add(v) => {
            if !ordered_accepts(options, v) {
                return Err(ORDERED_NOT_AN_OPTION);
            }
            if out.iter().any(|i| i == v) {
                return Err(ORDERED_ALREADY_THERE);
            }
            out.push(v.clone());
        }
        OrderedOp::Remove(i) => {
            if *i >= out.len() {
                return Err(ORDERED_NO_SUCH_ITEM);
            }
            out.remove(*i);
        }
        OrderedOp::Up(i) => {
            if *i >= out.len() {
                return Err(ORDERED_NO_SUCH_ITEM);
            }
            if *i > 0 {
                out.swap(*i - 1, *i);
            }
        }
        OrderedOp::Down(i) => {
            if *i >= out.len() {
                return Err(ORDERED_NO_SUCH_ITEM);
            }
            if *i + 1 < out.len() {
                out.swap(*i, *i + 1);
            }
        }
    }
    Ok(out)
}

impl SettingRow {
    /// The items of an ordered-list row in force, in order (empty for any
    /// other row).
    pub fn ordered_items(&self) -> Vec<String> {
        match (&self.widget, &self.current) {
            (Widget::OrderedList { .. }, Some(Value::Array(a))) => a
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// The edit that applies `op` to this ordered-list row, or the sentence
    /// that says why it cannot be done (also for a row of another kind).
    /// The config editor checks the written list as it checks every value.
    pub fn ordered_edit(&self, op: &OrderedOp) -> Result<Edit, &'static str> {
        let Widget::OrderedList { options } = &self.widget else {
            return Err(ORDERED_NOT_AN_OPTION);
        };
        let items = ordered_apply(&self.ordered_items(), options, op)?;
        Ok(self.set(Value::Array(items.into_iter().map(Value::String).collect())))
    }
}

/// Keys of Phase 5 that the screen shows read-only, with why: tables and
/// arrays of tables that need an editor of their own.
fn file_only_reason(path: &str) -> Option<&'static str> {
    Some(match path {
        "session.host" => "SSH hosts are edited in the config file in this version.",
        "client.prefix_keys" => "Prefix keys are edited in the config file in this version.",
        "sharing.accounts" => {
            "The accounts that can attach to your sessions are edited in the config file in \
             this version, or with the access commands."
        }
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
        "status_bar.command" => {
            "Status bar commands are edited in the config file in this version; problems \
             found when loading them are reported."
        }
        "sessiond.status_command" => {
            "The commands this computer runs for status bars are edited in the config file \
             in this version; problems found when loading them are reported."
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

/// Every row, in [`SETTINGS`] order, then the rows of each plugin with
/// settings ([`build_with_plugins`](Self::build_with_plugins)).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SettingsModel {
    /// Rows.
    pub rows: Vec<SettingRow>,
    /// Plugin pages: (page id, the plugin's cleaned name).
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

    /// Builds the model with each value's source, plus the rows of each
    /// plugin in `pages` (generated from the manifest's `[[settings]]`, on
    /// the page `plugin:<id>`): a row per declared setting with the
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
            if !crabitty_config::plugin::is_plugin_id(&page.plugin) {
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
                if !crabitty_config::plugin::is_setting_key(&s.key) {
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
                            .map(|(v, label)| Choice {
                                label: clean(label),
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
                model.plugin_pages.push((page_id, clean(&page.name)));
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
        let mut settings: Vec<_> = SETTINGS.iter().collect();
        // Screen order: [`LAYOUT`]'s (a stable sort keeps any key it does
        // not list at the end, in table order).
        settings.sort_by_key(|s| layout_index(s.path));
        let rows = settings
            .into_iter()
            // `[plugin."<id>"]` tables are shown as one page per plugin
            // (`build_with_plugins`), not as one row.
            .filter(|s| s.path != "plugin" && !NOT_SHOWN.contains(&s.path))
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

    /// The pages, in the order their first row appears, without plugin
    /// pages: a plugin's rows are shown in its card on the Plugins page
    /// ([`plugin_rows`](Self::plugin_rows)).
    pub fn pages(&self) -> Vec<Page> {
        self.pages_with_plugins()
            .into_iter()
            .filter(|p| !p.id.starts_with("plugin:"))
            .collect()
    }

    /// Every page, in the order its first row appears, plugin pages
    /// included and titled "Plugins → <name>" (for a shell that shows a
    /// plugin's settings on a page of their own).
    pub fn pages_with_plugins(&self) -> Vec<Page> {
        let mut out: Vec<Page> = Vec::new();
        for r in &self.rows {
            if !out.iter().any(|p| p.id == r.page) {
                let title = self
                    .plugin_page_title(r.page)
                    .map_or_else(|| page_title(r.page), |t| format!("Plugins → {t}"));
                out.push(Page { id: r.page, title });
            }
        }
        out
    }

    /// The plugin's name for its page `page` (`plugin:<id>`), cleaned for
    /// display; `None` for any other page.
    pub fn plugin_page_title(&self, page: &str) -> Option<&str> {
        self.plugin_pages
            .iter()
            .find(|(id, _)| *id == page)
            .map(|(_, t)| t.as_str())
    }

    /// The rows of the plugin `plugin_id`, in manifest order.
    pub fn plugin_rows(&self, plugin_id: &str) -> Vec<&SettingRow> {
        self.rows
            .iter()
            .filter(|r| r.plugin() == Some(plugin_id))
            .collect()
    }

    /// Rows whose key, title or help text match `query` (the palette's
    /// fuzzy rule, spec section 6.4), best first: matches in the key or
    /// title before matches in the help text only; ties keep screen order.
    /// A plugin's rows also match by the plugin's name, as a title does.
    /// An empty query returns every row.
    pub fn search(&self, query: &str) -> Vec<&SettingRow> {
        if query.trim().is_empty() {
            return self.rows.iter().collect();
        }
        // A match in the key or the label ranks above one found only in
        // the help text: a long description holds the letters of most
        // short queries at word starts, which the rule scores highly.
        let mut hits: Vec<(bool, u32, usize, &SettingRow)> = self
            .rows
            .iter()
            .enumerate()
            .filter_map(|(i, r)| {
                let plugin = self.plugin_page_title(r.page).unwrap_or_default();
                let named = [r.path, r.title.as_str(), plugin]
                    .into_iter()
                    .filter(|c| !c.is_empty())
                    .filter_map(|c| fuzzy_score(query, c))
                    .max();
                match named {
                    Some(s) => Some((true, s, i, r)),
                    None => fuzzy_score(query, &r.description).map(|s| (false, s, i, r)),
                }
            })
            .collect();
        hits.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)));
        hits.into_iter().map(|(_, _, _, r)| r).collect()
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

/// The page of a key ([`LAYOUT`]); "advanced" for a key it does not list.
fn page_of(path: &str) -> &'static str {
    LAYOUT
        .iter()
        .find(|(p, _, _)| *p == path)
        .map_or("advanced", |(_, page, _)| page)
}

/// Where a key sits in [`LAYOUT`]; past the end for a key it does not list.
fn layout_index(path: &str) -> usize {
    LAYOUT
        .iter()
        .position(|(p, _, _)| *p == path)
        .unwrap_or(LAYOUT.len())
}

fn page_title(id: &str) -> String {
    if let Some((_, t)) = PAGES.iter().find(|(p, _)| *p == id) {
        return (*t).to_owned();
    }
    humanise(id)
}

/// `tab_bar_background` as "Tab bar background".
fn humanise(id: &str) -> String {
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
        ValueKind::OrderedList { options } => Widget::OrderedList {
            options: options.clone(),
        },
        ValueKind::LineLimit | ValueKind::MemoryLimit => Widget::Text,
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

// ------------------------------------------------------------ layout

/// The pages of the settings window, in order: (id, title). Every page
/// holds the rows [`LAYOUT`] gives it; plugin pages follow these.
pub const PAGES: &[(&str, &str)] = &[
    ("appearance", "Appearance"),
    ("text", "Text and font"),
    ("cursor", "Cursor"),
    ("window", "Window"),
    ("shell", "Shell"),
    ("scrollback", "Scrollback"),
    ("clipboard", "Clipboard and mouse"),
    ("tabs", "Tabs and splits"),
    ("overview", "Overview"),
    ("status_bar", "Status bar"),
    ("search", "Search"),
    ("notifications", "Notifications"),
    ("alerts", "Offline alerts"),
    ("links", "Links"),
    ("session", "Sessions"),
    ("client", "Attach from a terminal"),
    ("remote", "Remote access and devices"),
    ("sync", "Sync"),
    ("plugins", "Plugins"),
    ("keybinds", "Key bindings"),
    ("advanced", "Advanced"),
];

/// The keys shown as ordered lists ([`Widget::OrderedList`]), with the
/// status bar's item names as options.
pub const ORDERED_LISTS: &[&str] = &["status_bar.left", "status_bar.center", "status_bar.right"];

/// Keys a file may still set (an old file loads without a diagnostic)
/// that nothing reads any more: the settings screen has no row for them.
pub const NOT_SHOWN: &[&str] = &["parking.restore_replaces"];

/// Every row of the settings screen, in screen order: (key, page id,
/// label). Labels are short and plain: a few words in sentence case,
/// no code, no closing punctuation. Tuning knobs and safety limits are
/// on the "advanced" page. A test checks that this lists every key of
/// [`SETTINGS`] but `plugin` once, grouped by page in [`PAGES`] order.
pub const LAYOUT: &[(&str, &str, &str)] = &[
    // Appearance.
    ("theme", "appearance", "Theme"),
    ("colors.foreground", "appearance", "Text colour"),
    ("colors.background", "appearance", "Background colour"),
    (
        "colors.selection_background",
        "appearance",
        "Selection background",
    ),
    (
        "colors.selection_foreground",
        "appearance",
        "Selection text colour",
    ),
    ("colors.palette", "appearance", "Colour palette"),
    (
        "colors.bold_is_bright",
        "appearance",
        "Bold text in bright colours",
    ),
    ("colors.minimum_contrast", "appearance", "Minimum contrast"),
    ("colors.accent", "appearance", "Accent colour"),
    ("colors.divider", "appearance", "Divider colour"),
    (
        "colors.tab_bar_background",
        "appearance",
        "Tab bar background",
    ),
    (
        "colors.tab_active_background",
        "appearance",
        "Active tab background",
    ),
    (
        "colors.tab_active_foreground",
        "appearance",
        "Active tab text",
    ),
    (
        "colors.tab_inactive_foreground",
        "appearance",
        "Inactive tab text",
    ),
    (
        "colors.search_match_background",
        "appearance",
        "Search match background",
    ),
    (
        "colors.search_match_foreground",
        "appearance",
        "Search match text",
    ),
    (
        "colors.search_current_background",
        "appearance",
        "Current match background",
    ),
    (
        "colors.search_current_foreground",
        "appearance",
        "Current match text",
    ),
    (
        "colors.letterbox",
        "appearance",
        "Area outside a shared session",
    ),
    // Text and font.
    ("font.family", "text", "Font"),
    ("font.size", "text", "Font size"),
    ("font.ligatures", "text", "Ligatures"),
    ("font.features", "text", "Font features"),
    ("font.hinting", "text", "Hinting"),
    ("font.builtin_box_drawing", "text", "Built-in box drawing"),
    // Cursor.
    ("cursor.shape", "cursor", "Cursor shape"),
    ("cursor.blink", "cursor", "Blinking cursor"),
    ("cursor.blink_interval_ms", "cursor", "Blink interval"),
    ("colors.cursor", "cursor", "Cursor colour"),
    ("colors.cursor_text", "cursor", "Text under the cursor"),
    // Window.
    ("window.columns", "window", "Width of new windows"),
    ("window.rows", "window", "Height of new windows"),
    ("window.padding", "window", "Padding"),
    ("window.decorations", "window", "Title bar and frame"),
    ("window.opacity", "window", "Background opacity"),
    ("window.blur", "window", "Blur behind the window"),
    ("window.backdrop", "window", "Windows backdrop"),
    ("window.style", "window", "Window style"),
    ("window.toasts", "window", "Show confirmations"),
    (
        "window.option_as_meta",
        "window",
        "Option keys as Meta (macOS)",
    ),
    ("instance.mode", "window", "Running copies"),
    ("instance.open", "window", "When launched again"),
    ("restore.after_crash", "window", "After a crash or restart"),
    ("restore.after_quit", "window", "After you quit"),
    (
        "restore.placement",
        "window",
        "Placement of restored windows",
    ),
    ("restore.max_windows", "window", "Maximum restored windows"),
    (
        "restore.persist_scrollback",
        "window",
        "Restore window text",
    ),
    ("layouts.offer_project", "window", "Offer project layouts"),
    // Shell.
    ("default_profile", "shell", "Default profile"),
    ("profile", "shell", "Profiles"),
    (
        "profile_detection.enabled",
        "shell",
        "Offer installed shells",
    ),
    ("profile_detection.hidden", "shell", "Hidden shells"),
    ("shell.program", "shell", "Shell program"),
    ("shell.args", "shell", "Shell arguments"),
    ("shell.login", "shell", "Login shell"),
    ("shell.working_directory", "shell", "Start directory"),
    ("shell.env", "shell", "Environment variables"),
    ("shell.term", "shell", "TERM value"),
    ("shell.on_exit", "shell", "When the shell exits"),
    ("shell_integration.enabled", "shell", "Shell integration"),
    ("jobs.enabled", "shell", "Track shell jobs"),
    // Scrollback.
    ("scrollback.lines", "scrollback", "Scrollback lines"),
    (
        "scrollback.max_memory",
        "scrollback",
        "Scrollback memory limit",
    ),
    // Clipboard and mouse.
    ("clipboard.copy_on_select", "clipboard", "Copy on select"),
    (
        "clipboard.trim_trailing_spaces",
        "clipboard",
        "Trim trailing spaces",
    ),
    (
        "clipboard.confirm_multiline_paste",
        "clipboard",
        "Confirm multi-line paste",
    ),
    (
        "clipboard.osc52_write",
        "clipboard",
        "Programs copying to clipboard",
    ),
    (
        "clipboard.osc52_read",
        "clipboard",
        "Programs reading clipboard",
    ),
    ("selection.word_separators", "clipboard", "Word separators"),
    (
        "mouse.hide_while_typing",
        "clipboard",
        "Hide pointer while typing",
    ),
    ("mouse.scroll_lines", "clipboard", "Lines per scroll step"),
    (
        "mouse.right_click",
        "clipboard",
        "Right-click in mouse programs",
    ),
    // Tabs and splits.
    ("tabs.show", "tabs", "Show the tab bar"),
    ("tabs.new_tab_position", "tabs", "New tab position"),
    ("tabs.working_directory", "tabs", "New tab directory"),
    ("tabs.confirm_close", "tabs", "Confirm closing"),
    ("tabs.title", "tabs", "Tab titles"),
    ("splits.divider_width", "tabs", "Divider width"),
    ("splits.inactive_dim", "tabs", "Dim inactive panes"),
    ("splits.focus_follows_mouse", "tabs", "Focus follows mouse"),
    ("splits.working_directory", "tabs", "New pane directory"),
    ("parking.preview", "tabs", "Preview parked panes"),
    ("parking.preview_rows", "tabs", "Preview lines"),
    ("parking.ctrl_z", "tabs", "Ctrl+Z parks a running command"),
    // Overview.
    ("overview.expand", "overview", "Rows open at first"),
    ("overview.enter", "overview", "Enter on a row"),
    // Status bar.
    ("status_bar.show", "status_bar", "Show the status bar"),
    ("status_bar.left", "status_bar", "Left side"),
    ("status_bar.center", "status_bar", "Middle"),
    ("status_bar.right", "status_bar", "Right side"),
    ("status_bar.interval", "status_bar", "Update every"),
    ("status_bar.separator", "status_bar", "Between items"),
    ("status_bar.format.time", "status_bar", "Time format"),
    ("status_bar.format.date", "status_bar", "Date format"),
    ("status_bar.format.cpu", "status_bar", "Processor format"),
    (
        "status_bar.format.load",
        "status_bar",
        "Load average format",
    ),
    ("status_bar.format.memory", "status_bar", "Memory format"),
    ("status_bar.format.disk", "status_bar", "Disk format"),
    ("status_bar.format.battery", "status_bar", "Battery format"),
    ("status_bar.format.uptime", "status_bar", "Uptime format"),
    ("status_bar.command", "status_bar", "Commands"),
    (
        "sessiond.status_command",
        "status_bar",
        "Commands run here for bars",
    ),
    // Search.
    ("search.case", "search", "Match case"),
    ("search.regex", "search", "Regular expressions"),
    ("search.wrap", "search", "Wrap around"),
    ("search.max_matches", "search", "Maximum matches"),
    // Notifications.
    (
        "notifications.enabled",
        "notifications",
        "Desktop notifications",
    ),
    ("notifications.when", "notifications", "When to notify"),
    (
        "notifications.osc",
        "notifications",
        "Notifications from programs",
    ),
    ("notifications.bell", "notifications", "Notify on bell"),
    (
        "notifications.command_finished_seconds",
        "notifications",
        "Long command threshold",
    ),
    ("jobs.notify", "notifications", "Background job finished"),
    ("parking.notify", "notifications", "Parked task finished"),
    (
        "notify.default_rules",
        "notifications",
        "Built-in notification rules",
    ),
    (
        "notify.long_command",
        "notifications",
        "Long command time for rules",
    ),
    ("notify.log_text", "notifications", "Log event text"),
    (
        "notify.accept_managed",
        "notifications",
        "Accept rules from admin devices",
    ),
    ("notify.rule", "notifications", "Notification rules"),
    ("notify.channel", "notifications", "Notification channels"),
    ("notify.trigger", "notifications", "Output triggers"),
    // Offline alerts.
    ("relay.url", "alerts", "Relay address"),
    ("relay.interval", "alerts", "Report interval"),
    ("relay.deadline", "alerts", "Alert after silence of"),
    (
        "relay.alert_on_clean_stop",
        "alerts",
        "Alert on a planned stop",
    ),
    (
        "relay.allow_http_private",
        "alerts",
        "Plain HTTP on private networks",
    ),
    // Links.
    ("links.detect_urls", "links", "Detect web addresses"),
    ("links.modifier", "links", "Click to open links"),
    ("links.confirm", "links", "Confirm opening links"),
    // Sessions.
    (
        "sessiond.default_persistent",
        "session",
        "Keep new windows running",
    ),
    (
        "session.reattach_banner",
        "session",
        "Offer to reattach sessions",
    ),
    ("sessions.on_close", "session", "When a window closes"),
    (
        "sessions.on_idle_close",
        "session",
        "Closing an idle kept window",
    ),
    (
        "sessiond.persist_scrollback",
        "session",
        "Save scrollback to disk",
    ),
    ("sessiond.resurrect", "session", "After a restart"),
    (
        "sessiond.dormant_days",
        "session",
        "Days to keep saved sessions",
    ),
    ("sessiond.size_policy", "session", "Session size"),
    ("sessiond.exit_when_idle", "session", "Stop when idle for"),
    ("session.lost_after", "session", "Connection lost after"),
    ("session.subscribe", "session", "Panes that stream output"),
    ("session.host", "session", "SSH hosts"),
    ("sharing.accounts", "session", "Shared with other accounts"),
    ("sessiond.host_label", "session", "Computer name"),
    ("sessiond.host_tags", "session", "Computer tags"),
    ("sessiond.plugins", "session", "Run plugins for sessions"),
    ("sessiond.start_at_login", "session", "Start at login"),
    (
        "sessiond.control.enabled",
        "session",
        "Let programs control sessions",
    ),
    (
        "sessiond.control.default_rights",
        "session",
        "What controlling programs may do",
    ),
    (
        "sessiond.control.log_text",
        "session",
        "Log text typed by programs",
    ),
    ("tmux.path", "session", "Path to tmux"),
    ("tmux.adopt", "session", "Adopted tmux sessions"),
    // Attach from a terminal.
    ("client.prefix", "client", "Prefix key"),
    ("client.prefix_keys", "client", "Prefix commands"),
    ("client.status", "client", "Status line"),
    (
        "client.direct_bindings",
        "client",
        "Shortcuts without the prefix",
    ),
    (
        "client.copy_on_select",
        "client",
        "Copy on select in terminal",
    ),
    ("client.bell", "client", "Bell from a pane"),
    (
        "client.desktop_notifications",
        "client",
        "Notify through the terminal",
    ),
    ("client.caps.truecolor", "client", "Full colour (24-bit)"),
    (
        "client.caps.kitty_keyboard",
        "client",
        "Kitty keyboard protocol",
    ),
    (
        "client.caps.kitty_graphics",
        "client",
        "Images (Kitty graphics)",
    ),
    ("client.caps.hyperlinks", "client", "Clickable links"),
    (
        "client.caps.osc52",
        "client",
        "Clipboard through the terminal",
    ),
    // Remote access and devices.
    (
        "sessiond.listen.enabled",
        "remote",
        "Allow connections from devices",
    ),
    ("sessiond.listen.address", "remote", "Listen address"),
    (
        "sessiond.listen.allow_public_bind",
        "remote",
        "Allow public addresses",
    ),
    ("services.tunnel", "remote", "Tunnel service address"),
    ("broker.enabled", "remote", "Use the tunnel service"),
    (
        "broker.allow_plain_private",
        "remote",
        "Unencrypted tunnel on LAN",
    ),
    // Sync.
    ("sync.enabled", "sync", "Sync settings"),
    ("sync.interval", "sync", "Check for changes every"),
    ("services.sync", "sync", "Sync service address"),
    // Plugins.
    ("plugins.enabled", "plugins", "Run plugins"),
    (
        "plugins.allow_untrusted",
        "plugins",
        "Allow unverified plugins",
    ),
    ("plugins.disabled", "plugins", "Turned-off plugins"),
    ("plugins.developer_mode", "plugins", "Developer mode"),
    ("plugins.registry_url", "plugins", "Plugin registry address"),
    (
        "plugins.hide_typed_echo",
        "plugins",
        "Hide typed keys in recordings",
    ),
    // Key bindings.
    ("keybinds", "keybinds", "Key bindings"),
    // Advanced.
    ("version", "advanced", "Config file version"),
    (
        "session.snapshot_history_rows",
        "advanced",
        "Scrollback sent on attach",
    ),
    (
        "sessiond.output_ring",
        "advanced",
        "Output kept for reconnecting",
    ),
    ("sessiond.limits.sessions", "advanced", "Maximum sessions"),
    (
        "sessiond.limits.panes_per_session",
        "advanced",
        "Maximum panes per session",
    ),
    ("sessiond.limits.panes", "advanced", "Maximum panes"),
    (
        "sessiond.limits.tabs_per_session",
        "advanced",
        "Maximum tabs per session",
    ),
    (
        "sessiond.limits.clients_per_session",
        "advanced",
        "Maximum viewers per session",
    ),
    ("sessiond.limits.clients", "advanced", "Maximum connections"),
    (
        "sessiond.limits.pending_connections",
        "advanced",
        "Maximum connection attempts",
    ),
    ("sessiond.limits.image_budget", "advanced", "Image memory"),
    (
        "sessiond.limits.event_rate",
        "advanced",
        "Events per second",
    ),
    (
        "sessiond.limits.control_per_session",
        "advanced",
        "Control programs per session",
    ),
    (
        "sessiond.limits.control",
        "advanced",
        "Maximum controlling programs",
    ),
    (
        "sessiond.limits.screen_watch.connections",
        "advanced",
        "Programs following screens",
    ),
    (
        "sessiond.limits.screen_watch.panes",
        "advanced",
        "Panes followed per program",
    ),
    (
        "tmux.pause_after",
        "advanced",
        "Pause slow tmux panes after",
    ),
    ("plugins.memory_limit_mb", "advanced", "Plugin memory limit"),
    ("plugins.call_timeout_ms", "advanced", "Plugin time limit"),
];

/// What the settings screen shows for each value of a choice: (key,
/// value written to the file, label). A value without an entry is shown
/// humanised.
pub const CHOICE_LABELS: &[(&str, &str, &str)] = &[
    ("font.hinting", "auto", "Automatic"),
    ("font.hinting", "none", "None"),
    ("font.hinting", "light", "Light"),
    ("font.hinting", "full", "Full"),
    ("cursor.shape", "block", "Block"),
    ("cursor.shape", "bar", "Vertical bar"),
    ("cursor.shape", "underline", "Underline"),
    ("window.decorations", "auto", "Show"),
    ("window.decorations", "none", "Hide"),
    ("window.backdrop", "auto", "Automatic"),
    ("window.backdrop", "mica", "Mica"),
    ("window.backdrop", "mica_alt", "Mica Alt"),
    ("window.backdrop", "acrylic", "Acrylic"),
    ("window.backdrop", "none", "None"),
    ("window.style", "solid", "Solid"),
    ("window.style", "glass", "Glass"),
    ("window.option_as_meta", "none", "Neither"),
    ("window.option_as_meta", "left", "Left Option key"),
    ("window.option_as_meta", "right", "Right Option key"),
    ("window.option_as_meta", "both", "Both Option keys"),
    ("instance.mode", "single", "One for all windows"),
    ("instance.mode", "multiple", "One per launch"),
    ("instance.open", "window", "A new window"),
    ("instance.open", "tab", "A new tab in the last used window"),
    ("restore.after_crash", "restore", "Restore windows"),
    ("restore.after_crash", "ask", "Ask first"),
    ("restore.after_crash", "off", "Do nothing"),
    ("restore.after_quit", "restore", "Restore windows"),
    ("restore.after_quit", "ask", "Ask first"),
    ("restore.after_quit", "off", "Do nothing"),
    ("restore.placement", "full", "Workspace, monitor and size"),
    ("restore.placement", "state", "Size and state only"),
    ("restore.placement", "off", "Leave it to the desktop"),
    ("shell.on_exit", "close", "Close it"),
    ("shell.on_exit", "hold", "Keep it open"),
    (
        "shell.on_exit",
        "hold_on_error",
        "Keep it open after an error",
    ),
    ("clipboard.osc52_write", "allow", "Allow"),
    ("clipboard.osc52_write", "deny", "Block"),
    ("clipboard.osc52_read", "ask", "Ask each time"),
    ("clipboard.osc52_read", "allow", "Allow"),
    ("clipboard.osc52_read", "deny", "Block"),
    ("tabs.show", "auto", "With two or more tabs"),
    ("tabs.show", "always", "Always"),
    ("tabs.show", "never", "Never"),
    ("tabs.new_tab_position", "end", "After the last tab"),
    (
        "tabs.new_tab_position",
        "after_current",
        "After the current tab",
    ),
    (
        "tabs.working_directory",
        "inherit",
        "Same as the current pane",
    ),
    ("tabs.working_directory", "home", "Home directory"),
    (
        "tabs.working_directory",
        "profile",
        "The profile's start directory",
    ),
    (
        "tabs.confirm_close",
        "running",
        "While a program is running",
    ),
    ("tabs.confirm_close", "always", "Always"),
    ("tabs.confirm_close", "never", "Never"),
    (
        "splits.working_directory",
        "inherit",
        "Same as the current pane",
    ),
    ("splits.working_directory", "home", "Home directory"),
    (
        "splits.working_directory",
        "profile",
        "The profile's start directory",
    ),
    ("search.case", "smart", "When the search has capitals"),
    ("search.case", "sensitive", "Always"),
    ("search.case", "insensitive", "Never"),
    (
        "notifications.when",
        "unfocused",
        "Only for panes out of view",
    ),
    ("notifications.when", "always", "Always"),
    ("links.modifier", "ctrl", "Ctrl+click"),
    ("links.modifier", "shift", "Shift+click"),
    ("links.modifier", "alt", "Alt+click"),
    ("links.modifier", "none", "Plain click"),
    (
        "links.confirm",
        "non_web",
        "For links that are not web pages",
    ),
    ("links.confirm", "always", "Always"),
    ("links.confirm", "never", "Never"),
    (
        "sessiond.resurrect",
        "shells",
        "Bring them back with new shells",
    ),
    (
        "sessiond.resurrect",
        "ask",
        "List them and bring back on request",
    ),
    ("sessiond.resurrect", "never", "Discard them"),
    (
        "sessiond.size_policy",
        "smallest",
        "Fit the smallest screen",
    ),
    ("sessiond.size_policy", "active", "Fit the screen used last"),
    ("sessiond.size_policy", "largest", "Fit the largest screen"),
    ("sessions.on_close", "ask", "Ask"),
    ("sessions.on_close", "detach", "Detach without asking"),
    ("sessions.on_close", "close", "Close without asking"),
    ("sessions.on_idle_close", "end", "End its session"),
    ("sessions.on_idle_close", "keep", "Keep its session running"),
    ("sessions.on_idle_close", "ask", "Ask"),
    ("mouse.right_click", "ask", "Ask the first time"),
    ("mouse.right_click", "menu", "Open the menu"),
    ("mouse.right_click", "program", "Pass it to the program"),
    ("overview.expand", "all", "Sessions, tabs and panes"),
    ("overview.expand", "sessions", "Sessions and their tabs"),
    ("overview.expand", "none", "Sessions only"),
    ("overview.enter", "window", "Go to its window"),
    ("overview.enter", "here", "Bring it here"),
    ("status_bar.show", "off", "Hidden"),
    ("status_bar.show", "top", "Top"),
    ("status_bar.show", "bottom", "Bottom"),
    ("session.subscribe", "all", "All panes"),
    ("session.subscribe", "visible", "Visible panes only"),
    ("client.status", "top", "Top"),
    ("client.status", "bottom", "Bottom"),
    ("client.status", "off", "Hidden"),
    ("client.bell", "forward", "Ring the outer terminal's bell"),
    ("client.bell", "ignore", "Nothing"),
    ("client.caps.truecolor", "auto", "Detect"),
    ("client.caps.truecolor", "true", "On"),
    ("client.caps.truecolor", "false", "Off"),
    ("client.caps.kitty_keyboard", "auto", "Detect"),
    ("client.caps.kitty_keyboard", "true", "On"),
    ("client.caps.kitty_keyboard", "false", "Off"),
    ("client.caps.kitty_graphics", "auto", "Detect"),
    ("client.caps.kitty_graphics", "true", "On"),
    ("client.caps.kitty_graphics", "false", "Off"),
    ("client.caps.hyperlinks", "auto", "Detect"),
    ("client.caps.hyperlinks", "true", "On"),
    ("client.caps.hyperlinks", "false", "Off"),
    ("client.caps.osc52", "auto", "Detect"),
    ("client.caps.osc52", "true", "On"),
    ("client.caps.osc52", "false", "Off"),
    ("sessiond.listen.allow_public_bind", "", "No"),
    (
        "sessiond.listen.allow_public_bind",
        "i-understand",
        "Yes, it may be reachable from the internet",
    ),
];

// ------------------------------------------------------------ end of layout

/// The label of a key: [`LAYOUT`]'s, else its last component humanised
/// (plugin settings without a title: `tab_bar_background` becomes "Tab
/// bar background").
pub fn title_for(path: &str) -> String {
    if let Some((_, _, t)) = LAYOUT.iter().find(|(p, _, _)| *p == path) {
        return (*t).to_owned();
    }
    let last = path.rsplit('.').next().unwrap_or(path);
    humanise(last)
}

/// The label of `value` of the choice key `path` ([`CHOICE_LABELS`]),
/// else the value humanised ("" reads "None").
pub fn choice_label(path: &str, value: &str) -> String {
    if let Some((_, _, l)) = CHOICE_LABELS
        .iter()
        .find(|(p, v, _)| *p == path && *v == value)
    {
        return (*l).to_owned();
    }
    if value.is_empty() {
        "None".to_owned()
    } else {
        humanise(value)
    }
}

// ------------------------------------------------------------ after a save

/// What saving `edits` asks of the system beyond the file: `Some(on)`
/// when they set `[sessiond] start_at_login` ("Start at login" on the
/// session page; a reset is its default, off). The last such edit counts.
pub fn start_at_login_after(edits: &[Edit]) -> Option<bool> {
    edits
        .iter()
        .rev()
        .find(|e| e.path == ["sessiond", "start_at_login"])
        .and_then(|e| match &e.value {
            edit::EditValue::Set(Value::Boolean(b)) => Some(*b),
            edit::EditValue::Set(_) => None,
            edit::EditValue::Unset => Some(false),
        })
}

/// The session executable's words that apply `[sessiond] start_at_login`:
/// the command `sessiond --at-login on|off`, as a person would type it
/// (it also leaves the setting as saved).
pub fn at_login_words(on: bool) -> Vec<std::ffi::OsString> {
    use crate::launch::{AtLogin, SessionCommand, SessiondOp, session_argv};
    let word = if on { "on" } else { "off" };
    let op = if on { AtLogin::On } else { AtLogin::Off };
    let args: Vec<std::ffi::OsString> = ["sessiond", "--at-login", word]
        .map(std::ffi::OsString::from)
        .into();
    session_argv(&SessionCommand::Sessiond(SessiondOp::AtLogin(op)), &args).unwrap_or_default()
}

/// Applies what a save asks beyond the file ([`start_at_login_after`]):
/// runs the session executable (found beside this program the way the
/// launcher finds it) with [`at_login_words`], in the background, with
/// null standard streams and no console window; a thread waits for it.
/// Nothing runs when no such edit is among `edits` or no session
/// executable is found. What the command says is not shown here:
/// `sessiond --at-login status` says when the system and the setting
/// differ. Called after the settings window saved (see
/// `Instance::apply_setting`).
pub fn apply_after_save(edits: &[Edit]) {
    let Some(on) = start_at_login_after(edits) else {
        return;
    };
    let Some(exe) = session_executable() else {
        return;
    };
    let mut cmd = std::process::Command::new(exe);
    cmd.args(at_login_words(on))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        // CREATE_NO_WINDOW: the session executable is a console program.
        cmd.creation_flags(0x0800_0000);
    }
    if let Ok(mut child) = cmd.spawn() {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

/// The session executable beside this program, in `<prefix>/lib/<dir>/`,
/// or on Windows in the installer's folder of this build.
fn session_executable() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    let name = format!(
        "{}{}",
        crabitty_brand::SESSION_BINARY_NAME,
        std::env::consts::EXE_SUFFIX
    );
    crabitty_config::dirs::helper_candidates(
        dir,
        std::env::consts::OS,
        crabitty_config::dirs::VERSION,
    )
    .into_iter()
    .map(|d| d.join(&name))
    .find(|p| p.is_file())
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
    let schema = crabitty_config::json_schema();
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
            } else if ORDERED_LISTS.contains(&path.as_str()) {
                ValueKind::OrderedList {
                    options: crabitty_config::status_bar::ITEM_NAMES
                        .iter()
                        .map(|n| (*n).to_owned())
                        .collect(),
                }
            } else if is_color_ref!(inner) {
                ValueKind::Color { optional }
            } else if let Some(alts) =
                inner_def
                    .get("anyOf")
                    .and_then(|a| a.as_array())
                    .filter(|alts| {
                        alts.iter()
                            .any(|a| a.get("const").and_then(|c| c.as_str()) == Some(UNLIMITED))
                    })
            {
                // A number or size that may also be "unlimited".
                if alts
                    .iter()
                    .any(|a| a.get("type").and_then(|t| t.as_str()) == Some("integer"))
                {
                    ValueKind::LineLimit
                } else {
                    ValueKind::MemoryLimit
                }
            } else if let Some(alts) = inner_def.get("oneOf").and_then(|o| o.as_array()) {
                ValueKind::Enum(
                    alts.iter()
                        .filter_map(|a| {
                            let value = a.get("const")?.as_str()?.to_owned();
                            let d = a.get("description").and_then(|d| d.as_str()).unwrap_or("");
                            Some(Choice {
                                label: choice_label(&path, &value),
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

    /// Broken, these show a save of "Start at login" not applied to the
    /// system, applied the wrong way round, a reset left on, or another
    /// key's save running the command.
    #[test]
    fn saving_start_at_login_asks_the_system_for_the_same() {
        let m = SettingsModel::build(&Config::default());
        let row = m.row("sessiond.start_at_login").expect("the row");
        assert_eq!(row.page, "session");
        assert_eq!(
            start_at_login_after(&[row.set(Value::Boolean(true))]),
            Some(true)
        );
        assert_eq!(
            start_at_login_after(&[row.set(Value::Boolean(false))]),
            Some(false)
        );
        assert_eq!(start_at_login_after(&[row.reset()]), Some(false));
        let other = m.row("sessiond.plugins").expect("another row");
        assert_eq!(
            start_at_login_after(&[other.set(Value::Boolean(true))]),
            None
        );
        assert_eq!(
            start_at_login_after(&[
                row.set(Value::Boolean(false)),
                row.set(Value::Boolean(true))
            ]),
            Some(true)
        );
        assert_eq!(start_at_login_after(&[]), None);
    }

    /// Broken, this shows the settings window running words the session
    /// executable reads as another command (or as nothing).
    #[test]
    fn the_words_after_a_save_are_the_at_login_command() {
        use crate::launch::{AtLogin, SessionCommand, SessiondOp, parse_session_command};
        for (on, op) in [(true, AtLogin::On), (false, AtLogin::Off)] {
            let words = at_login_words(on);
            assert_eq!(words[0], "ctl");
            assert_eq!(
                parse_session_command(&words[1..]).map(Result::ok),
                Some(Some(SessionCommand::Sessiond(SessiondOp::AtLogin(op))))
            );
        }
        assert_eq!(at_login_words(true)[1..], ["sessiond", "--at-login", "on"]);
    }

    #[test]
    fn every_key_has_a_row() {
        let m = SettingsModel::build(&Config::default());
        // All but `plugin`, whose tables become one page per plugin, and
        // the keys nothing reads any more.
        assert_eq!(m.rows.len(), SETTINGS.len() - 1 - NOT_SHOWN.len());
        assert!(m.row("plugin").is_none());
        assert!(m.row("parking.restore_replaces").is_none());
    }

    #[test]
    fn schema_leaves_are_exactly_the_scope_table() {
        let leaves: BTreeSet<String> = schema_rows().into_iter().map(|(p, _)| p).collect();
        let table: BTreeSet<String> = SETTINGS.iter().map(|s| s.path.to_owned()).collect();
        assert_eq!(leaves, table);
    }

    #[test]
    fn defaults_match_the_schema_defaults() {
        let schema = crabitty_config::json_schema();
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
        assert_eq!(title_for("plugin.x.y.some_key"), "Some key");
    }

    /// [`LAYOUT`] lists every key but `plugin` exactly once, its pages are
    /// [`PAGES`] in order, each page's rows are together, and the model's
    /// rows and pages follow it.
    #[test]
    fn layout_lists_every_key_once_grouped_by_page() {
        let listed: Vec<&str> = LAYOUT.iter().map(|(p, _, _)| *p).collect();
        let unique: BTreeSet<&str> = listed.iter().copied().collect();
        assert_eq!(unique.len(), listed.len(), "a key is listed twice");
        let keys: BTreeSet<&str> = SETTINGS
            .iter()
            .map(|s| s.path)
            .filter(|p| *p != "plugin" && !NOT_SHOWN.contains(p))
            .collect();
        assert_eq!(unique, keys);
        let mut seen: Vec<&str> = Vec::new();
        for (_, page, _) in LAYOUT {
            if seen.last() != Some(page) {
                assert!(!seen.contains(page), "{page} is split in two");
                seen.push(page);
            }
        }
        let ids: Vec<&str> = PAGES.iter().map(|(id, _)| *id).collect();
        assert_eq!(seen, ids);
        let m = SettingsModel::build(&Config::default());
        let rows: Vec<&str> = m.rows.iter().map(|r| r.path).collect();
        assert_eq!(rows, listed);
        let pages: Vec<(&str, String)> = m.pages().into_iter().map(|p| (p.id, p.title)).collect();
        let want: Vec<(&str, String)> = PAGES.iter().map(|(i, t)| (*i, (*t).to_owned())).collect();
        assert_eq!(pages, want);
        // Every choice label names a real value of a choice key.
        for (path, value, label) in CHOICE_LABELS {
            let row = m.row(path).unwrap_or_else(|| panic!("{path}"));
            match &row.kind {
                ValueKind::Enum(c) => assert!(
                    c.iter().any(|c| c.value == *value && c.label == *label),
                    "{path} {value}"
                ),
                other => panic!("{path}: {other:?}"),
            }
        }
        // Every choice of every row has a label of its own.
        for row in &m.rows {
            if let ValueKind::Enum(c) = &row.kind {
                for c in c {
                    assert!(
                        CHOICE_LABELS
                            .iter()
                            .any(|(p, v, _)| *p == row.path && *v == c.value),
                        "{} {:?} has no label",
                        row.path,
                        c.value
                    );
                }
                assert_eq!(row.choice_labels().len(), c.len(), "{}", row.path);
            }
        }
    }

    /// The copy rules: no internal names, no "Most" for maxima, no spec or
    /// phase references, no em dashes or exclamation marks, and help text
    /// that is whole sentences. The process that keeps sessions is named
    /// "the session daemon" (or "the daemon"), never by the old name
    /// "background session service"; "sessiond" is a word people type in
    /// the file, not one they read in a label. If a label or a hint went
    /// back to the old name or showed "sessiond", this test names the row.
    #[test]
    fn labels_and_help_read_plainly() {
        let m = SettingsModel::build(&Config::default());
        let banned = [
            "vt-core",
            "sessiond",
            "background session service",
            "session service",
            "Phase ",
            "spec ",
            "ADR ",
            "snapshot",
            "output ring",
            "\u{2014}",
            "!",
            "`",
        ];
        for row in &m.rows {
            assert!(
                !row.title.starts_with("Most "),
                "{}: {}",
                row.path,
                row.title
            );
            for text in [row.title.as_str(), row.help.as_str()] {
                for b in banned {
                    assert!(!text.contains(b), "{}: {b:?} in {text:?}", row.path);
                }
            }
            assert!(
                row.help.ends_with('.'),
                "{}: help is not a sentence: {:?}",
                row.path,
                row.help
            );
            if let Some(h) = row.scope_hint() {
                assert!(!h.contains("service"), "{}: {h}", row.path);
                assert!(!h.contains("sessiond"), "{}: {h}", row.path);
            }
        }
        // The hint of a daemon setting that waits for a restart names the
        // daemon in the agreed word.
        let daemon_restart = m
            .rows
            .iter()
            .filter(|r| r.path.starts_with("sessiond.") && r.scope == ApplyScope::Restart)
            .filter_map(|r| r.scope_hint())
            .collect::<Vec<_>>();
        assert!(!daemon_restart.is_empty());
        for h in daemon_restart {
            assert_eq!(h, "Applies after the session daemon restarts");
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
        // 51 keys of Phase 5, the five later ones for programs that
        // control a session, the two limits of programs that follow
        // screens, the switch that starts the daemon at login and the
        // daemon's table of status bar commands.
        assert_eq!(phase5.len(), 60, "{phase5:?}");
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
            "Attach from a terminal",
            "Notifications",
            "Offline alerts",
            "Advanced",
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
        for want in ["Remote access and devices", "Sync", "Notifications"] {
            assert!(titles.iter().any(|t| t == want), "{want} in {titles:?}");
        }
        let row = |p: &str| m.row(p).unwrap();
        assert_eq!(
            row("sessiond.listen.allow_public_bind").widget,
            Widget::Choice(vec!["".into(), "i-understand".into()])
        );
        assert_eq!(
            row("sessiond.listen.allow_public_bind").choice_labels(),
            ["No", "Yes, it may be reachable from the internet"]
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
            let c = crabitty_config::parse_str(&out, crabitty_config::Layer::User)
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

    /// The status bar, the overview and the right-click rule have their
    /// rows: on their own pages, with the right control, the choices
    /// labelled, the commands read-only with "Open config file", and
    /// values the file accepts. Broken, this shows a new key without a
    /// row, on the wrong page, with a control that writes something the
    /// file refuses, or a command editable where only the file should
    /// hold it.
    #[test]
    fn the_status_bar_overview_and_mouse_rows() {
        let m = SettingsModel::build(&Config::default());
        let row = |p: &str| m.row(p).unwrap_or_else(|| panic!("{p}"));
        let titles: Vec<(&str, String)> = m.pages().into_iter().map(|p| (p.id, p.title)).collect();
        assert!(titles.contains(&("overview", "Overview".to_owned())));
        assert!(titles.contains(&("status_bar", "Status bar".to_owned())));
        assert_eq!(row("mouse.right_click").page, "clipboard");
        assert_eq!(row("mouse.scroll_lines").page, "clipboard");
        assert_eq!(
            row("mouse.right_click").choice_labels(),
            [
                "Ask the first time",
                "Open the menu",
                "Pass it to the program"
            ]
        );
        assert_eq!(
            row("mouse.right_click").current,
            Some(Value::String("ask".into()))
        );
        for p in ["overview.expand", "overview.enter"] {
            assert_eq!(row(p).page, "overview", "{p}");
            assert!(matches!(row(p).widget, Widget::Choice(_)), "{p}");
        }
        assert_eq!(
            row("overview.expand").choice_labels(),
            [
                "Sessions, tabs and panes",
                "Sessions and their tabs",
                "Sessions only"
            ]
        );
        assert_eq!(
            row("overview.enter").choice_labels(),
            ["Go to its window", "Bring it here"]
        );
        for p in SETTINGS
            .iter()
            .map(|s| s.path)
            .filter(|p| p.starts_with("status_bar."))
        {
            assert_eq!(row(p).page, "status_bar", "{p}");
        }
        assert_eq!(row("sessiond.status_command").page, "status_bar");
        assert_eq!(
            row("status_bar.show").choice_labels(),
            ["Hidden", "Top", "Bottom"]
        );
        for p in ORDERED_LISTS.iter().copied() {
            let r = row(p);
            let Widget::OrderedList { options } = &r.widget else {
                panic!("{p}: {:?}", r.widget);
            };
            assert_eq!(options, crabitty_config::status_bar::ITEM_NAMES, "{p}");
            assert!(r.editable, "{p}");
            assert_eq!(r.read_only_reason(), None, "{p}");
        }
        for p in [
            "status_bar.interval",
            "status_bar.separator",
            "status_bar.format.time",
        ] {
            assert_eq!(row(p).widget, Widget::Text, "{p}");
        }
        for p in ["status_bar.command", "sessiond.status_command"] {
            assert_eq!(row(p).widget, Widget::Unsupported, "{p}");
            assert!(!row(p).editable, "{p}");
            assert!(
                row(p)
                    .read_only_reason()
                    .is_some_and(|r| r.contains("config file")),
                "{p}"
            );
        }
        let file = "font.size = 12\n";
        for (path, value) in [
            ("mouse.right_click", Value::String("menu".into())),
            ("overview.expand", Value::String("sessions".into())),
            ("overview.enter", Value::String("here".into())),
            ("status_bar.show", Value::String("bottom".into())),
            ("status_bar.interval", Value::String("10s".into())),
            ("status_bar.separator", Value::String(" | ".into())),
            ("status_bar.format.cpu", Value::String("{percent}%".into())),
            (
                "status_bar.left",
                Value::Array(vec!["time".into(), "disk:/".into()]),
            ),
        ] {
            let r = row(path);
            let out =
                edit::apply_edits(file, &[r.set(value)]).unwrap_or_else(|e| panic!("{path}: {e}"));
            let c = crabitty_config::parse_str(&out, crabitty_config::Layer::User)
                .unwrap_or_else(|e| panic!("{path}: {:?}", e.diagnostics))
                .config;
            assert_ne!(c, Config::default(), "{path}");
            assert_eq!(
                edit::apply_edits(&out, &[r.reset()]).unwrap(),
                file,
                "{path}"
            );
        }
        // A value the file refuses is refused by the editor.
        for (path, value) in [
            ("status_bar.interval", Value::String("90s".into())),
            ("status_bar.format.time", Value::String("%Q".into())),
            ("status_bar.right", Value::Array(vec!["clock".into()])),
        ] {
            assert!(
                edit::apply_edits(file, &[row(path).set(value)]).is_err(),
                "{path}"
            );
        }
        // The question about closing reads as the rule it is now.
        assert_eq!(
            row("sessions.on_close").choice_labels(),
            ["Ask", "Detach without asking", "Close without asking"]
        );
        assert_eq!(
            row("sessions.on_idle_close").current,
            Some(Value::String("ask".into()))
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
            "sharing.accounts",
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
            Some("Applies to new tabs, windows and panes")
        );
        // Choices show labels and write values.
        assert_eq!(
            row("client.caps.osc52").choice_labels(),
            ["Detect", "On", "Off"]
        );
        assert_eq!(
            row("sessiond.size_policy").choice_labels(),
            [
                "Fit the smallest screen",
                "Fit the screen used last",
                "Fit the largest screen"
            ]
        );
        // The scrollback limits are text fields taking a number or size,
        // or "unlimited".
        let lines = row("scrollback.lines");
        assert_eq!(lines.kind, ValueKind::LineLimit);
        assert_eq!(lines.widget, Widget::Text);
        assert_eq!(lines.current, Some(Value::Integer(10_000)));
        assert_eq!(
            lines.scope_hint(),
            Some("Applies to new tabs, windows and panes")
        );
        let k = &lines.kind;
        assert_eq!(k.value_from_text(" 2500000 "), Value::Integer(2_500_000));
        assert_eq!(
            k.value_from_text("Unlimited"),
            Value::String("unlimited".into())
        );
        assert_eq!(k.value_from_text("lots"), Value::String("lots".into()));
        let memory = row("scrollback.max_memory");
        assert_eq!(memory.kind, ValueKind::MemoryLimit);
        assert_eq!(memory.widget, Widget::Text);
        assert_eq!(memory.current, Some(Value::String("128MiB".into())));
        assert_eq!(
            memory.kind.value_from_text("2GiB"),
            Value::String("2GiB".into())
        );
        assert_eq!(
            memory.kind.value_from_text("UNLIMITED"),
            Value::String("unlimited".into())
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
            let c = crabitty_config::parse_str(&out, crabitty_config::Layer::User)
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
