//! `plugin.toml`, the manifest (spec 5). Hostile input: every size is
//! bounded, nesting is checked before the TOML parser runs, unknown keys
//! are errors, and nothing panics (fuzzed: `tests/hostile_manifest.rs` and
//! the `manifest` fuzz target of spec 14.2).
//!
//! ```toml
//! manifest = 1
//! id = "dev.example.hello"
//! name = "Hello"
//! version = "1.0.0"
//! api = "1.0.0-draft.1"
//! kind = "component"
//! activation = ["onCommand:greet"]
//! capabilities = ["ui.notify"]
//!
//! [entry]
//! component = "hello.wasm"
//!
//! [[actions]]
//! name = "greet"
//! title = "Say Hello"
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use semver::{Version, VersionReq};
use serde::{Deserialize, Serialize};

use crate::capability::Capability;
use crate::id::{ActionName, PluginId, clip};
use crate::version::ApiRange;

/// The manifest format this build reads (`manifest = 1`).
pub const MANIFEST_FORMAT: u32 = 1;
/// Largest manifest file.
pub const MAX_MANIFEST_BYTES: usize = 64 * 1024;
/// Deepest `[`/`{` nesting accepted before parsing.
pub const MAX_NESTING: usize = 16;
/// Most actions.
pub const MAX_ACTIONS: usize = 128;
/// Most settings.
pub const MAX_SETTINGS: usize = 64;
/// Most entries in any other list (capabilities, menus, status items,
/// panels, themes, dependencies, activation events, key bindings).
pub const MAX_LIST: usize = 64;
/// Longest title or name.
pub const MAX_TITLE: usize = 128;
/// Longest description.
pub const MAX_DESCRIPTION: usize = 1024;

/// Component or service tier (owner spec 5.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginKind {
    /// A WebAssembly component in the host process.
    Component,
    /// A native process in an OS sandbox, speaking the RPC of ADR 0114.
    Service,
}

/// When a startup-activated plugin starts (owner spec 5.6 priority bands).
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum Priority {
    /// Needed for the first paint. Reserved: no plugin runs before the
    /// first frame in v1 (spec 4.1); accepted for bundled plugins only and
    /// treated as `post-first-frame`.
    Critical,
    /// Right after the first frame.
    PostFirstFrame,
    /// When the UI thread has been idle for a moment after start.
    Idle,
    /// Only on its activation events.
    #[default]
    OnDemand,
}

/// What activates a plugin (spec 4.2).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ActivationEvent {
    /// `onStartupFinished`: in the plugin's priority band after start.
    StartupFinished,
    /// `onCommand:<action>`: one of its actions ran.
    Command(ActionName),
    /// `onView:<panel>`: the user opened one of its panels from a menu.
    View(String),
    /// `onUri:<scheme>`: a link with this scheme was opened.
    Uri(String),
    /// `onEvent:<kind>`: an event of a subscribed kind exists
    /// (`commands`, `panes`, `bell`).
    Event(String),
}

impl ActivationEvent {
    /// Parses `onCommand:greet` and friends.
    pub fn parse(s: &str) -> Result<Self, String> {
        let bad = |why: &str| format!("activation {:?}: {why}", clip(s));
        if s.len() > 128 {
            return Err(bad("at most 128 bytes"));
        }
        if s == "onStartupFinished" {
            return Ok(Self::StartupFinished);
        }
        let (kind, arg) = s.split_once(':').ok_or_else(|| bad("unknown event"))?;
        let word = |a: &str| {
            !a.is_empty()
                && a.len() <= 64
                && a.bytes().all(|b| {
                    b.is_ascii_lowercase()
                        || b.is_ascii_digit()
                        || b == b'-'
                        || b == b'_'
                        || b == b'.'
                        || b == b'+'
                })
        };
        match kind {
            "onCommand" => ActionName::parse(arg).map(Self::Command).map_err(|e| e.0),
            "onView" if word(arg) => Ok(Self::View(arg.to_owned())),
            "onUri" if word(arg) => Ok(Self::Uri(arg.to_owned())),
            "onEvent" if matches!(arg, "commands" | "panes" | "bell") => {
                Ok(Self::Event(arg.to_owned()))
            }
            _ => Err(bad("unknown event or bad argument")),
        }
    }
}

impl fmt::Display for ActivationEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StartupFinished => f.write_str("onStartupFinished"),
            Self::Command(a) => write!(f, "onCommand:{}", a.as_str()),
            Self::View(v) => write!(f, "onView:{v}"),
            Self::Uri(u) => write!(f, "onUri:{u}"),
            Self::Event(e) => write!(f, "onEvent:{e}"),
        }
    }
}

impl Serialize for ActivationEvent {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for ActivationEvent {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// What the plugin runs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    /// Component tier: the `.wasm` file, relative to the plugin directory.
    pub component: Option<String>,
    /// Service tier, Linux: the executable, relative.
    pub linux: Option<String>,
    /// Service tier, Windows: the executable, relative.
    pub windows: Option<String>,
}

/// Whether an action takes an argument.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArgumentKind {
    /// None.
    #[default]
    None,
    /// Optional.
    Optional,
    /// Required.
    Required,
}

/// A contributed action (spec 5.4): appears in the palette and can be bound
/// before the plugin activates.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionDecl {
    /// Name; the action id is `<plugin-id>.<name>`.
    pub name: ActionName,
    /// Palette title.
    pub title: String,
    /// Argument.
    #[serde(default)]
    pub argument: ArgumentKind,
    /// Default chords (`ctrl+alt+h`), merged under the user's
    /// `[keybinds]`; a chord the user or a built-in already uses is not
    /// taken (spec 5.4).
    #[serde(default)]
    pub keys: Vec<String>,
    /// Listed in the palette (default true).
    #[serde(default = "yes")]
    pub palette: bool,
}

fn yes() -> bool {
    true
}

/// Where a menu entry goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MenuLocation {
    /// The terminal's context menu.
    Context,
    /// The tab's menu.
    Tab,
    /// The new-tab (profiles) menu.
    NewTab,
}

/// A contributed menu entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MenuDecl {
    /// Where.
    pub location: MenuLocation,
    /// One of this plugin's action names, with optional `:argument`.
    pub action: String,
    /// Label.
    pub title: String,
}

/// Which end of the status area.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusSide {
    /// Left.
    Left,
    /// Right.
    #[default]
    Right,
}

/// A contributed status item (renderer-drawn segment of the chrome).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusDecl {
    /// Id used by `ui.set-status`.
    pub id: String,
    /// Shown in the settings screen's list of status items.
    pub title: String,
    /// Side.
    #[serde(default)]
    pub side: StatusSide,
    /// Order within the side (lower first).
    #[serde(default)]
    pub priority: i16,
}

/// A contributed panel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PanelDecl {
    /// Id used by `ui.show-*-panel` and `onView:`.
    pub id: String,
    /// Window title and menu label.
    pub title: String,
}

/// The type of a plugin setting (generates the settings-screen row).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingType {
    /// `true`/`false`.
    Bool,
    /// An integer in `min..=max`.
    Integer,
    /// A string.
    String,
    /// One of `choices`.
    Choice,
    /// A list of strings.
    StringList,
}

/// A contributed setting, stored under `[plugin."<id>"]` in the user's
/// config file (spec 9.3).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingDecl {
    /// Key (`[a-z0-9_]`, at most 32 bytes).
    pub key: String,
    /// Type.
    #[serde(rename = "type")]
    pub kind: SettingType,
    /// Default, as TOML text of the type (`"true"`, `"5"`, `"\"x\""`).
    pub default: String,
    /// Row title.
    pub title: String,
    /// Help text.
    #[serde(default)]
    pub description: String,
    /// Integer bounds.
    pub min: Option<i64>,
    /// Integer bounds.
    pub max: Option<i64>,
    /// Choice values.
    #[serde(default)]
    pub choices: Vec<String>,
}

/// A contributed theme file (the core's theme format).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThemeDecl {
    /// Theme name as offered in the picker.
    pub name: String,
    /// File, relative to the plugin directory.
    pub file: String,
}

/// Resource limits the plugin asks for; the host caps them (spec 4.6).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitsRequest {
    /// Linear memory in MiB.
    pub memory_mb: Option<u32>,
    /// Per-call deadline in milliseconds.
    pub call_timeout_ms: Option<u32>,
}

/// A parsed, validated manifest.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    /// Format (`manifest = 1`).
    pub manifest: u32,
    /// Id.
    pub id: PluginId,
    /// Display name.
    pub name: String,
    /// Plugin version.
    pub version: Version,
    /// API range.
    pub api: ApiRange,
    /// Tier.
    pub kind: PluginKind,
    /// Description.
    pub description: String,
    /// Publisher display name (informational; trust comes from the
    /// signature).
    pub publisher: String,
    /// SPDX licence expression (informational).
    pub license: String,
    /// Home page (informational; never fetched).
    pub homepage: String,
    /// Startup band.
    pub priority: Priority,
    /// Activation events.
    pub activation: Vec<ActivationEvent>,
    /// Requested capabilities.
    pub capabilities: Vec<Capability>,
    /// Required plugins and versions.
    pub depends: BTreeMap<PluginId, VersionReq>,
    /// Plugins to activate first when present (order only).
    pub load_after: Vec<PluginId>,
    /// What runs.
    pub entry: Entry,
    /// Actions.
    pub actions: Vec<ActionDecl>,
    /// Menu entries.
    pub menus: Vec<MenuDecl>,
    /// Status items.
    pub status: Vec<StatusDecl>,
    /// Panels.
    pub panels: Vec<PanelDecl>,
    /// Settings.
    pub settings: Vec<SettingDecl>,
    /// Themes.
    pub themes: Vec<ThemeDecl>,
    /// Limits.
    pub limits: LimitsRequest,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    manifest: u32,
    id: PluginId,
    name: String,
    version: Version,
    api: ApiRange,
    kind: PluginKind,
    #[serde(default)]
    description: String,
    #[serde(default)]
    publisher: String,
    #[serde(default)]
    license: String,
    #[serde(default)]
    homepage: String,
    #[serde(default)]
    priority: Priority,
    #[serde(default)]
    activation: Vec<ActivationEvent>,
    #[serde(default)]
    capabilities: Vec<Capability>,
    #[serde(default)]
    depends: BTreeMap<PluginId, VersionReq>,
    #[serde(default)]
    load_after: Vec<PluginId>,
    entry: Entry,
    #[serde(default)]
    actions: Vec<ActionDecl>,
    #[serde(default)]
    menus: Vec<MenuDecl>,
    #[serde(default)]
    status: Vec<StatusDecl>,
    #[serde(default)]
    panels: Vec<PanelDecl>,
    #[serde(default)]
    settings: Vec<SettingDecl>,
    #[serde(default)]
    themes: Vec<ThemeDecl>,
    #[serde(default)]
    limits: LimitsRequest,
}

/// Why a manifest was rejected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManifestError {
    /// Over [`MAX_MANIFEST_BYTES`] or nested deeper than [`MAX_NESTING`].
    TooLarge(&'static str),
    /// Not UTF-8, or TOML that does not parse into the schema.
    Syntax(String),
    /// A newer manifest format than this build reads.
    NewerFormat(u32),
    /// Parsed, but a rule of spec 5 is broken.
    Invalid(String),
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge(what) => write!(f, "manifest too large: {what}"),
            Self::Syntax(m) => write!(f, "manifest: {m}"),
            Self::NewerFormat(v) => write!(f, "manifest format {v} needs a newer version"),
            Self::Invalid(m) => write!(f, "manifest: {m}"),
        }
    }
}

impl std::error::Error for ManifestError {}

/// Checks bracket and brace nesting outside strings, so the TOML parser
/// never recurses deeply on hostile input.
fn nesting_ok(text: &str) -> bool {
    let (mut depth, mut quote, mut escaped, mut comment) = (0usize, None::<u8>, false, false);
    for b in text.bytes() {
        if comment {
            comment = b != b'\n';
            continue;
        }
        if let Some(q) = quote {
            if q == b'"' && b == b'\\' && !escaped {
                escaped = true;
                continue;
            }
            if b == q && !escaped {
                quote = None;
            }
            escaped = false;
            continue;
        }
        match b {
            b'"' | b'\'' => quote = Some(b),
            b'#' => comment = true,
            b'[' | b'{' => {
                depth += 1;
                if depth > MAX_NESTING {
                    return false;
                }
            }
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    true
}

impl Manifest {
    /// Parses and validates a manifest file's bytes.
    pub fn parse(bytes: &[u8]) -> Result<Self, ManifestError> {
        if bytes.len() > MAX_MANIFEST_BYTES {
            return Err(ManifestError::TooLarge("over 64 KiB"));
        }
        let text =
            std::str::from_utf8(bytes).map_err(|_| ManifestError::Syntax("not UTF-8".into()))?;
        if !nesting_ok(text) {
            return Err(ManifestError::TooLarge("nested too deeply"));
        }
        // Read the format first so a newer manifest gets a clear message
        // rather than "unknown field".
        #[derive(Deserialize)]
        struct Format {
            manifest: Option<u32>,
        }
        if let Ok(Format { manifest: Some(v) }) = toml::from_str::<Format>(text)
            && v > MANIFEST_FORMAT
        {
            return Err(ManifestError::NewerFormat(v));
        }
        let raw: Raw = toml::from_str(text)
            .map_err(|e| ManifestError::Syntax(clip_owned(&e.to_string(), 400)))?;
        let m = Manifest {
            manifest: raw.manifest,
            id: raw.id,
            name: raw.name,
            version: raw.version,
            api: raw.api,
            kind: raw.kind,
            description: raw.description,
            publisher: raw.publisher,
            license: raw.license,
            homepage: raw.homepage,
            priority: raw.priority,
            activation: raw.activation,
            capabilities: raw.capabilities,
            depends: raw.depends,
            load_after: raw.load_after,
            entry: raw.entry,
            actions: raw.actions,
            menus: raw.menus,
            status: raw.status,
            panels: raw.panels,
            settings: raw.settings,
            themes: raw.themes,
            limits: raw.limits,
        };
        m.validate()?;
        Ok(m)
    }

    /// The rules serde cannot express (spec 5.2 to 5.6).
    fn validate(&self) -> Result<(), ManifestError> {
        let inv = |m: String| Err(ManifestError::Invalid(m));
        if self.manifest != MANIFEST_FORMAT {
            return inv(format!("manifest = {} is not supported", self.manifest));
        }
        text("name", &self.name, MAX_TITLE, false)?;
        text("description", &self.description, MAX_DESCRIPTION, true)?;
        text("publisher", &self.publisher, MAX_TITLE, true)?;
        text("license", &self.license, MAX_TITLE, true)?;
        text("homepage", &self.homepage, 512, true)?;
        let lists = [
            ("activation", self.activation.len(), MAX_LIST),
            ("capabilities", self.capabilities.len(), MAX_LIST),
            ("depends", self.depends.len(), MAX_LIST),
            ("load_after", self.load_after.len(), MAX_LIST),
            ("actions", self.actions.len(), MAX_ACTIONS),
            ("menus", self.menus.len(), MAX_LIST),
            ("status", self.status.len(), MAX_LIST),
            ("panels", self.panels.len(), MAX_LIST),
            ("settings", self.settings.len(), MAX_SETTINGS),
            ("themes", self.themes.len(), MAX_LIST),
        ];
        for (name, len, max) in lists {
            if len > max {
                return inv(format!("{name}: at most {max} entries"));
            }
        }
        match self.kind {
            PluginKind::Component => {
                if self.entry.component.is_none()
                    || self.entry.linux.is_some()
                    || self.entry.windows.is_some()
                {
                    return inv("a component names entry.component only".into());
                }
                if let Some(c) = self.capabilities.iter().find(|c| c.service_only()) {
                    return inv(format!("{} is for service plugins only", c.name()));
                }
            }
            PluginKind::Service => {
                if self.entry.component.is_some()
                    || (self.entry.linux.is_none() && self.entry.windows.is_none())
                {
                    return inv("a service names entry.linux and/or entry.windows".into());
                }
            }
        }
        for p in [
            &self.entry.component,
            &self.entry.linux,
            &self.entry.windows,
        ]
        .into_iter()
        .flatten()
        .chain(self.themes.iter().map(|t| &t.file))
        {
            relative_path(p)?;
        }
        if self.depends.contains_key(&self.id) || self.load_after.contains(&self.id) {
            return inv("a plugin cannot depend on itself".into());
        }
        let mut names = BTreeSet::new();
        for a in &self.actions {
            text("action title", &a.title, MAX_TITLE, false)?;
            if !names.insert(a.name.as_str()) {
                return inv(format!("action {:?} declared twice", a.name.as_str()));
            }
            if a.keys.len() > 4 || a.keys.iter().any(|k| k.is_empty() || k.len() > 64) {
                return inv(format!(
                    "action {:?}: at most 4 keys of 1 to 64 bytes",
                    a.name.as_str()
                ));
            }
        }
        for ev in &self.activation {
            if let ActivationEvent::Command(n) = ev
                && !names.contains(n.as_str())
            {
                return inv(format!("onCommand:{} names no declared action", n.as_str()));
            }
        }
        for m in &self.menus {
            text("menu title", &m.title, MAX_TITLE, false)?;
            let name = m
                .action
                .split_once(':')
                .map_or(m.action.as_str(), |(n, _)| n);
            if !names.contains(name) {
                return inv(format!("menu entry names unknown action {:?}", clip(name)));
            }
        }
        let mut ids = BTreeSet::new();
        for (id, title) in self
            .status
            .iter()
            .map(|s| (&s.id, &s.title))
            .chain(self.panels.iter().map(|p| (&p.id, &p.title)))
        {
            key("status or panel id", id)?;
            text("title", title, MAX_TITLE, false)?;
            if !ids.insert(id.as_str()) {
                return inv(format!("id {:?} declared twice", clip(id)));
            }
        }
        let mut keys = BTreeSet::new();
        for s in &self.settings {
            key("setting key", &s.key)?;
            text("setting title", &s.title, MAX_TITLE, false)?;
            text("setting description", &s.description, MAX_DESCRIPTION, true)?;
            text("setting default", &s.default, 1024, true)?;
            if !keys.insert(s.key.as_str()) {
                return inv(format!("setting {:?} declared twice", s.key));
            }
            if s.choices.len() > MAX_LIST || s.choices.iter().any(|c| c.len() > MAX_TITLE) {
                return inv(format!("setting {:?}: at most 64 choices", s.key));
            }
            if s.kind == SettingType::Choice
                && !s.choices.iter().any(|c| format!("{c:?}") == s.default)
            {
                return inv(format!("setting {:?}: the default is not a choice", s.key));
            }
        }
        if self.priority == Priority::Critical {
            // Accepted only for bundled plugins; checked at install, where
            // the trust level is known (spec 4.1).
        }
        Ok(())
    }

    /// The action declared with this name.
    pub fn action(&self, name: &str) -> Option<&ActionDecl> {
        self.actions.iter().find(|a| a.name.as_str() == name)
    }

    /// Capabilities requested beyond `old`'s: an update that adds any
    /// re-prompts the user (owner spec 5.6).
    pub fn new_capabilities(&self, old: &Manifest) -> Vec<Capability> {
        self.capabilities
            .iter()
            .filter(|c| !old.capabilities.contains(c))
            .cloned()
            .collect()
    }
}

fn clip_owned(s: &str, max: usize) -> String {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

/// Plain display text: bounded, no control or bidirectional-formatting
/// characters.
fn text(what: &str, s: &str, max: usize, may_be_empty: bool) -> Result<(), ManifestError> {
    if (!may_be_empty && s.trim().is_empty()) || s.chars().count() > max {
        return Err(ManifestError::Invalid(format!(
            "{what}: 1 to {max} characters"
        )));
    }
    if s.chars().any(|c| {
        (c.is_control() && c != '\n') || matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    }) {
        return Err(ManifestError::Invalid(format!("{what}: control or bidirectional characters")));
    }
    Ok(())
}

fn key(what: &str, s: &str) -> Result<(), ManifestError> {
    if s.is_empty()
        || s.len() > 32
        || !s
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
    {
        return Err(ManifestError::Invalid(format!(
            "{what} {:?}: 1 to 32 of a-z, 0-9, '_', '-'",
            clip(s)
        )));
    }
    Ok(())
}

/// A path inside the plugin directory: relative, `/`-separated, no `.`,
/// `..`, empty, hidden or drive components.
pub fn relative_path(p: &str) -> Result<(), ManifestError> {
    let ok = !p.is_empty()
        && p.len() <= 256
        && !p.contains('\\')
        && !p.contains(':')
        && p.split('/')
            .all(|c| !c.is_empty() && !c.starts_with('.') && !c.chars().any(char::is_control));
    if ok {
        Ok(())
    } else {
        Err(ManifestError::Invalid(format!(
            "path {:?} must be relative inside the plugin",
            clip(p)
        )))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const HELLO: &str = r#"
manifest = 1
id = "dev.example.hello"
name = "Hello"
version = "1.0.0"
api = "1.0.0-draft.1"
kind = "component"
activation = ["onCommand:greet"]
capabilities = ["ui.notify"]

[entry]
component = "hello.wasm"

[[actions]]
name = "greet"
title = "Say Hello"
argument = "optional"
keys = ["ctrl+alt+h"]
"#;

    #[test]
    fn parses_hello() {
        let m = Manifest::parse(HELLO.as_bytes()).unwrap();
        assert_eq!(m.id.as_str(), "dev.example.hello");
        assert_eq!(m.actions[0].argument, ArgumentKind::Optional);
        assert_eq!(m.priority, Priority::OnDemand);
    }

    #[test]
    fn rejects_rule_breaks() {
        let cases = [
            (HELLO.replace("manifest = 1", "manifest = 9"), "newer"),
            (
                HELLO.replace("onCommand:greet", "onCommand:other"),
                "unknown action",
            ),
            (HELLO.replace("hello.wasm", "../hello.wasm"), "path"),
            (
                HELLO.replace("ui.notify", "process.spawn:sh"),
                "service only",
            ),
            (format!("{HELLO}\nunknown = 1\n"), "unknown key"),
            (
                HELLO.replace("kind = \"component\"", "kind = \"service\""),
                "entry",
            ),
        ];
        for (text, why) in cases {
            assert!(Manifest::parse(text.as_bytes()).is_err(), "{why}");
        }
    }

    #[test]
    fn bounds() {
        assert!(matches!(
            Manifest::parse(&vec![b'#'; MAX_MANIFEST_BYTES + 1]),
            Err(ManifestError::TooLarge(_))
        ));
        let deep = format!("x = {}{}", "[".repeat(10_000), "]".repeat(10_000));
        assert!(matches!(
            Manifest::parse(deep.as_bytes()),
            Err(ManifestError::TooLarge(_))
        ));
        assert!(nesting_ok(
            "a = \"[[[[[[[[[[[[[[[[[[[[[[[\" # [[[[[[[[[[[[[[[[[[[[["
        ));
    }
}
