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
//!
//! API 1.1 (remote-sessions spec 16) adds `hosts` (`["gui"]` by default,
//! `["daemon"]` or both), `[[hook]]`, `[[channel]]`, `[[channel_kind]]` and
//! the activation events `onHook:`, `onChannel:`, `onNotifyKind:`,
//! `onEvent:<pattern>` and `onSession`. A 1.0 manifest parses unchanged.
//!
//! Settings sync (supporter-services spec 11.5) adds `sync`: at most
//! [`MAX_SYNC_FILES`] files inside the plugin's data directory that travel
//! with the user's synced settings ([`sync_path`] says which paths are
//! accepted). A manifest without it parses unchanged.
//!
//! API 1.3 adds `[[views]]` (tabs the host draws from the plugin's answers;
//! a view needs the capability `ui.view`) and `part_of` (this plugin is a
//! part of another one, shown with it). A manifest without them parses
//! unchanged.
//!
//! API 1.6 adds `[[share]]`: a file this plugin publishes for another
//! plugin, or another plugin's file it reads (`shares.read`), at most
//! [`MAX_SHARES`] entries. A manifest without it parses unchanged.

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
    /// `onView:<id>`: the user opened one of its panels from a menu, or
    /// one of its views (API 1.3).
    View(String),
    /// `onUri:<scheme>`: a link with this scheme was opened.
    Uri(String),
    /// `onEvent:<kind>`: an event of a subscribed kind exists
    /// (`commands`, `panes`, `bell`).
    Event(String),
    /// `onHook:<name>` (API 1.1): a program ran one of its declared hooks
    /// (session daemon only).
    Hook(String),
    /// `onChannel:<name>` (API 1.1): a client opened one of the channels
    /// it serves (session daemon only).
    Channel(String),
    /// `onNotifyKind:<kind>` (API 1.1): a notification rule routes to a
    /// channel of one of its declared kinds.
    NotifyKind(String),
    /// `onEvent:<pattern>` (API 1.1) with a bus pattern (`crate::bus`)
    /// rather than one of the three 1.0 kinds: a bus event of a matching
    /// type was raised. Needs an `events.read` grant covering the pattern.
    BusEvent(String),
    /// `onSession` (API 1.1): a session was created or attached.
    Session,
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
        if s == "onSession" {
            return Ok(Self::Session);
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
            "onEvent" if crate::bus::valid_pattern(arg) => Ok(Self::BusEvent(arg.to_owned())),
            "onHook" if key_ok(arg) => Ok(Self::Hook(arg.to_owned())),
            "onChannel" if key_ok(arg) => Ok(Self::Channel(arg.to_owned())),
            "onNotifyKind" if key_ok(arg) => Ok(Self::NotifyKind(arg.to_owned())),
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
            Self::Event(e) | Self::BusEvent(e) => write!(f, "onEvent:{e}"),
            Self::Hook(h) => write!(f, "onHook:{h}"),
            Self::Channel(c) => write!(f, "onChannel:{c}"),
            Self::NotifyKind(k) => write!(f, "onNotifyKind:{k}"),
            Self::Session => f.write_str("onSession"),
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
    /// Service tier, macOS (Apple silicon): the executable, relative.
    pub macos: Option<String>,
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

/// Most `[[share]]` entries (API 1.6).
pub const MAX_SHARES: usize = 4;
/// Longest share name, in bytes.
pub const MAX_SHARE_NAME: usize = 32;

/// A file one plugin publishes for another (`[[share]]`, API 1.6). Without
/// `plugin`: a file this plugin publishes, `shared/<name>` of its own data
/// folder. With `plugin`: that plugin's file of this name, which this
/// plugin reads (`shares.read`). Only plugins that come with the terminal
/// may use either; that is checked where the trust level is known.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShareDecl {
    /// Name (`[a-z0-9-]`, 1 to [`MAX_SHARE_NAME`] bytes): the file's name
    /// under `shared/`.
    pub name: String,
    /// The publishing plugin, for a share this plugin reads.
    #[serde(default)]
    pub plugin: Option<PluginId>,
}

/// Whether `name` is a share name: `[a-z0-9-]`, 1 to [`MAX_SHARE_NAME`]
/// bytes, not starting with `-`. Such a name is a plain file name on every
/// system (no separator, no dot, no device name: those have letters only
/// and are refused below).
pub fn share_name_ok(name: &str) -> bool {
    (1..=MAX_SHARE_NAME).contains(&name.len())
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !WINDOWS_DEVICE_NAMES.contains(&name)
}

/// A contributed view (API 1.3): a tab of a terminal window that the host
/// draws from the plugin's answers (`views.open-view`, `views-guest`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewDecl {
    /// Id used by `views.open-view` and `onView:` (the rule of panel ids;
    /// unique across status items, panels and views).
    pub id: String,
    /// The tab's title.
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
    /// Choice values, each with the words the settings card shows for it.
    #[serde(default)]
    pub choices: Vec<SettingChoice>,
}

/// One value of a choice setting. In a manifest it is written as a string
/// (the value is its own label) or as a table `{ value = "keep", label =
/// "Everything it drew" }`. The label is cleaned of control and
/// bidirectional-formatting characters and cut to [`MAX_TITLE`]
/// characters; an empty label is the value. The value keeps the rules of
/// a choice (the default names one; at most [`MAX_TITLE`] bytes).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SettingChoice {
    /// The value written in the config file.
    pub value: String,
    /// What the settings card shows.
    pub label: String,
}

impl SettingChoice {
    /// A choice whose label is cleaned and bounded (see the type).
    #[must_use]
    pub fn new(value: String, label: &str) -> Self {
        let label: String = label
            .chars()
            .filter(|c| !is_hidden_char(*c))
            .take(MAX_TITLE)
            .collect();
        let label = label.trim();
        let label = if label.is_empty() {
            value.clone()
        } else {
            label.to_owned()
        };
        Self { value, label }
    }
}

impl<'de> Deserialize<'de> for SettingChoice {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Table {
            value: String,
            label: String,
        }
        struct Written;
        impl<'de> serde::de::Visitor<'de> for Written {
            type Value = Table;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a string or a table { value, label }")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Table, E> {
                Ok(Table {
                    value: v.to_owned(),
                    label: v.to_owned(),
                })
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, m: A) -> Result<Table, A::Error> {
                Table::deserialize(serde::de::value::MapAccessDeserializer::new(m))
            }
        }
        // A manifest (TOML) takes either form; the index (a binary
        // encoding without self-description) holds the table.
        let t = if d.is_human_readable() {
            d.deserialize_any(Written)?
        } else {
            Table::deserialize(d)?
        };
        Ok(Self::new(t.value, &t.label))
    }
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

/// Where a plugin runs (remote-sessions spec 16.1, manifest `hosts`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostKind {
    /// The GUI's plugin host (the default, so 1.0 plugins never start in
    /// session daemons).
    Gui,
    /// The session daemon's headless plugin host.
    Daemon,
}

fn default_hosts() -> Vec<HostKind> {
    vec![HostKind::Gui]
}

/// Default `timeout_s` of a `[[hook]]`.
pub const DEFAULT_HOOK_TIMEOUT_S: u32 = 30;
/// Largest `timeout_s` of a `[[hook]]` (remote-sessions spec 16.2).
pub const MAX_HOOK_TIMEOUT_S: u32 = 600;
/// Most `[[hook]]`, `[[channel]]` and `[[channel_kind]]` entries each.
pub const MAX_REMOTE_DECLS: usize = 16;
/// Most options of one `[[channel_kind]]`.
pub const MAX_CHANNEL_OPTIONS: usize = 32;
/// Channel kinds built into the core (remote-sessions spec 14.1; `push`
/// since supporter-services spec 10.3); a plugin cannot declare them.
pub const BUILTIN_CHANNEL_KINDS: &[&str] = &["desktop", "log", "test", "push"];

/// Most files a plugin declares for settings sync (`sync`;
/// supporter-services spec 11.5).
pub const MAX_SYNC_FILES: usize = 8;
/// Largest file the sync agent carries for a plugin, in bytes (spec 11.5;
/// enforced where the file is read and applied).
pub const MAX_SYNC_FILE_BYTES: u64 = 1 << 20;
/// Longest `sync` path, in bytes.
pub const MAX_SYNC_PATH_BYTES: usize = 128;
/// Most components of a `sync` path.
pub const MAX_SYNC_PATH_DEPTH: usize = 4;

fn default_hook_timeout() -> u32 {
    DEFAULT_HOOK_TIMEOUT_S
}

fn default_schema() -> u32 {
    1
}

/// A hook programs may call (`[[hook]]`; remote-sessions spec 16.3): `<launcher>
/// hook <plugin-id> <name> [ARGS...]` reaches `hooks-guest.on-hook`.
/// Session daemon only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookDecl {
    /// Name (`[a-z0-9_-]`, 1 to 32 bytes): the hook command's first argument.
    pub name: String,
    /// How long the hook command waits for the plugin's reply, 1 to 600
    /// seconds (default 30); then it exits with no decision.
    #[serde(default = "default_hook_timeout")]
    pub timeout_s: u32,
}

/// Whether read-only clients may use a channel (remote-sessions spec 6.12).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelReadOnly {
    /// Read-only clients cannot open it (the default).
    #[default]
    Deny,
    /// Read-only clients may open it and receive; what they send is dropped.
    Observe,
}

/// A plugin channel (`[[channel]]`; remote-sessions spec 6.12). Without
/// `plugin`: a channel this plugin serves in the session daemon. With
/// `plugin`: a channel of that daemon plugin which this plugin opens from the
/// GUI (`channels.open`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelDecl {
    /// Name (`[a-z0-9_-]`, 1 to 32 bytes).
    pub name: String,
    /// Version of the message schema the plugin speaks (1 to 65535,
    /// default 1); informational for the other side.
    #[serde(default = "default_schema")]
    pub schema: u32,
    /// For a served channel: whether read-only clients may observe it.
    #[serde(default)]
    pub readonly: ChannelReadOnly,
    /// For a channel this plugin opens: the daemon plugin serving it.
    #[serde(default)]
    pub plugin: Option<PluginId>,
    /// For a served channel: the kinds of peer that may open it (`None`:
    /// every kind). The session daemon refuses any other kind before the
    /// plugin hears of the channel.
    #[serde(default)]
    pub peers: Option<Vec<ChannelPeerKind>>,
}

/// A kind of peer a served channel may be opened by (`[[channel]] peers`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelPeerKind {
    /// A client on the machine's own socket (the same account).
    Local,
    /// A client through the SSH bridge.
    Ssh,
    /// A paired device (TLS or the broker).
    Device,
}

impl ChannelDecl {
    /// Whether a peer of `kind` may open this served channel.
    pub fn admits(&self, kind: ChannelPeerKind) -> bool {
        self.peers.as_ref().is_none_or(|p| p.contains(&kind))
    }

    /// The sentence a refused peer is given: "Only a connection from this
    /// machine or over ssh can open this." (the words follow the list).
    pub fn peers_sentence(&self) -> String {
        let words: Vec<&str> = self
            .peers
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|k| match k {
                ChannelPeerKind::Local => "from this machine",
                ChannelPeerKind::Ssh => "over ssh",
                ChannelPeerKind::Device => "from a paired device",
            })
            .collect();
        if words.is_empty() {
            return "No connection can open this.".to_owned();
        }
        let list = match words.split_last() {
            Some((last, [])) => (*last).to_owned(),
            Some((last, rest)) => format!("{} or {last}", rest.join(", ")),
            None => String::new(),
        };
        format!("Only a connection {list} can open this.")
    }
}

/// One option of a channel kind, shown on the settings screen; the plugin's
/// `notify-channel.validate` is the authority.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelOptionDecl {
    /// Key in `[notify.channel.options]` (`[a-z0-9_-]`, 1 to 32 bytes).
    pub key: String,
    /// Type.
    #[serde(rename = "type")]
    pub kind: SettingType,
    /// Row title.
    pub title: String,
    /// Help text.
    #[serde(default)]
    pub description: String,
    /// Must be set.
    #[serde(default)]
    pub required: bool,
    /// Choice values.
    #[serde(default)]
    pub choices: Vec<String>,
}

/// A notification channel kind this plugin delivers (`[[channel_kind]]`;
/// remote-sessions spec 14.1).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelKindDecl {
    /// The kind (`ntfy`, `slack`; `[a-z0-9_-]`, 1 to 32 bytes; not a
    /// built-in kind).
    pub id: String,
    /// Shown in the settings screen.
    pub title: String,
    /// Its options.
    #[serde(default)]
    pub options: Vec<ChannelOptionDecl>,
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
    /// Where it runs (API 1.1; default `["gui"]`).
    pub hosts: Vec<HostKind>,
    /// Hooks (`[[hook]]`, API 1.1).
    pub hooks: Vec<HookDecl>,
    /// Plugin channels (`[[channel]]`, API 1.1).
    pub channels: Vec<ChannelDecl>,
    /// Notification channel kinds (`[[channel_kind]]`, API 1.1).
    pub channel_kinds: Vec<ChannelKindDecl>,
    /// Files in the plugin's data directory that settings sync carries
    /// (`sync = ["hosts.toml"]`; supporter-services spec 11.5): relative
    /// paths, at most [`MAX_SYNC_FILES`], each accepted by [`sync_path`].
    pub sync: Vec<String>,
    /// Views (`[[views]]`, API 1.3).
    pub views: Vec<ViewDecl>,
    /// The plugin this one is a part of (`part_of`, API 1.3): a
    /// well-formed id other than this plugin's own. Nothing else is checked
    /// here; the Plugins page shows a part in the card of the plugin it
    /// names when that plugin is installed with the same trust.
    pub part_of: Option<PluginId>,
    /// Files published for, or read from, another plugin (`[[share]]`,
    /// API 1.6).
    pub shares: Vec<ShareDecl>,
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
    #[serde(default = "default_hosts")]
    hosts: Vec<HostKind>,
    #[serde(default, rename = "hook")]
    hooks: Vec<HookDecl>,
    #[serde(default, rename = "channel")]
    channels: Vec<ChannelDecl>,
    #[serde(default, rename = "channel_kind")]
    channel_kinds: Vec<ChannelKindDecl>,
    #[serde(default)]
    sync: Vec<String>,
    #[serde(default)]
    views: Vec<ViewDecl>,
    #[serde(default)]
    part_of: Option<PluginId>,
    #[serde(default, rename = "share")]
    shares: Vec<ShareDecl>,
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
            hosts: raw.hosts,
            hooks: raw.hooks,
            channels: raw.channels,
            channel_kinds: raw.channel_kinds,
            sync: raw.sync,
            views: raw.views,
            part_of: raw.part_of,
            shares: raw.shares,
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
            ("views", self.views.len(), MAX_LIST),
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
                    || self.entry.macos.is_some()
                {
                    return inv("a component names entry.component only".into());
                }
                if let Some(c) = self.capabilities.iter().find(|c| c.service_only()) {
                    return inv(format!("{} is for service plugins only", c.name()));
                }
            }
            PluginKind::Service => {
                if self.entry.component.is_some()
                    || (self.entry.linux.is_none()
                        && self.entry.windows.is_none()
                        && self.entry.macos.is_none())
                {
                    return inv(
                        "a service names at least one of entry.linux, entry.windows and entry.macos"
                            .into(),
                    );
                }
            }
        }
        for p in [
            &self.entry.component,
            &self.entry.linux,
            &self.entry.windows,
            &self.entry.macos,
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
            .chain(self.views.iter().map(|v| (&v.id, &v.title)))
        {
            key("status, panel or view id", id)?;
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
            if s.choices.len() > MAX_LIST || s.choices.iter().any(|c| c.value.len() > MAX_TITLE) {
                return inv(format!("setting {:?}: at most 64 choices", s.key));
            }
            if s.kind == SettingType::Choice
                && !s
                    .choices
                    .iter()
                    .any(|c| format!("{:?}", c.value) == s.default)
            {
                return inv(format!("setting {:?}: the default is not a choice", s.key));
            }
        }
        if self.priority == Priority::Critical {
            // Accepted only for bundled plugins; checked at install, where
            // the trust level is known (spec 4.1).
        }
        self.validate_api_1_1()?;
        self.validate_api_1_3()?;
        self.validate_api_1_6()?;
        self.validate_sync()
    }

    /// The API 1.3 fields: a view needs `ui.view`; `part_of` names another
    /// plugin. (Ids and titles of views are checked with the panels'.)
    fn validate_api_1_3(&self) -> Result<(), ManifestError> {
        if !self.views.is_empty() && !self.capabilities.contains(&Capability::UiView) {
            return Err(ManifestError::Invalid(
                "[[views]] needs the capability ui.view".into(),
            ));
        }
        if self.part_of.as_ref() == Some(&self.id) {
            return Err(ManifestError::Invalid(
                "part_of names the plugin itself".into(),
            ));
        }
        Ok(())
    }

    /// The view declared with this id.
    pub fn view(&self, id: &str) -> Option<&ViewDecl> {
        self.views.iter().find(|v| v.id == id)
    }

    /// The API 1.6 fields: at most [`MAX_SHARES`] `[[share]]` entries, each
    /// with a share name, none declared twice, none read from the plugin
    /// itself.
    fn validate_api_1_6(&self) -> Result<(), ManifestError> {
        let inv = |m: String| Err(ManifestError::Invalid(m));
        if self.shares.len() > MAX_SHARES {
            return inv(format!("share: at most {MAX_SHARES} entries"));
        }
        let mut seen = BTreeSet::new();
        for d in &self.shares {
            if !share_name_ok(&d.name) {
                return inv(format!(
                    "share name {:?}: 1 to {MAX_SHARE_NAME} of a-z, 0-9, '-'",
                    clip(&d.name)
                ));
            }
            if d.plugin.as_ref() == Some(&self.id) {
                return inv(format!(
                    "share {:?}: plugin names the plugin itself (leave it out to publish)",
                    d.name
                ));
            }
            if !seen.insert((d.plugin.as_ref().map(PluginId::as_str), d.name.as_str())) {
                return inv(format!("share {:?} declared twice", d.name));
            }
        }
        Ok(())
    }

    /// Whether this plugin publishes the share `name` (`[[share]]` without
    /// `plugin`).
    pub fn publishes_share(&self, name: &str) -> bool {
        self.shares
            .iter()
            .any(|d| d.plugin.is_none() && d.name == name)
    }

    /// Whether this plugin reads the share `name` of plugin `plugin`
    /// (`[[share]]` with `plugin`).
    pub fn reads_share(&self, plugin: &str, name: &str) -> bool {
        self.shares
            .iter()
            .any(|d| d.name == name && d.plugin.as_ref().is_some_and(|p| p.as_str() == plugin))
    }

    /// `sync` (supporter-services spec 11.5): at most [`MAX_SYNC_FILES`]
    /// distinct paths (compared without case, as on Windows), each a
    /// [`sync_path`].
    fn validate_sync(&self) -> Result<(), ManifestError> {
        if self.sync.len() > MAX_SYNC_FILES {
            return Err(ManifestError::Invalid(format!(
                "sync: at most {MAX_SYNC_FILES} files"
            )));
        }
        let mut seen = BTreeSet::new();
        for p in &self.sync {
            sync_path(p)?;
            if !seen.insert(p.to_ascii_lowercase()) {
                return Err(ManifestError::Invalid(format!(
                    "sync: {:?} is listed twice",
                    clip(p)
                )));
            }
        }
        Ok(())
    }

    /// The API 1.1 fields (remote-sessions spec 16): `hosts`, `[[hook]]`,
    /// `[[channel]]`, `[[channel_kind]]` and the activation events that
    /// name them.
    fn validate_api_1_1(&self) -> Result<(), ManifestError> {
        let inv = |m: String| Err(ManifestError::Invalid(m));
        if self.hosts.is_empty() || self.hosts.len() > 2 {
            return inv("hosts: one or both of \"gui\" and \"daemon\"".into());
        }
        if self.hosts.len() == 2 && self.hosts[0] == self.hosts[1] {
            return inv("hosts: a host is listed twice".into());
        }
        let daemon = self.runs_in(HostKind::Daemon);
        let gui = self.runs_in(HostKind::Gui);
        for (name, len) in [
            ("hook", self.hooks.len()),
            ("channel", self.channels.len()),
            ("channel_kind", self.channel_kinds.len()),
        ] {
            if len > MAX_REMOTE_DECLS {
                return inv(format!("{name}: at most {MAX_REMOTE_DECLS} entries"));
            }
        }
        let mut hooks = BTreeSet::new();
        for h in &self.hooks {
            key("hook name", &h.name)?;
            if !hooks.insert(h.name.as_str()) {
                return inv(format!("hook {:?} declared twice", h.name));
            }
            if h.timeout_s == 0 || h.timeout_s > MAX_HOOK_TIMEOUT_S {
                return inv(format!(
                    "hook {:?}: timeout_s 1 to {MAX_HOOK_TIMEOUT_S}",
                    h.name
                ));
            }
        }
        if !self.hooks.is_empty() && !daemon {
            return inv("[[hook]] needs hosts to include \"daemon\"".into());
        }
        let mut served = BTreeSet::new();
        let mut opened = BTreeSet::new();
        for c in &self.channels {
            key("channel name", &c.name)?;
            if c.schema == 0 || c.schema > 65_535 {
                return inv(format!("channel {:?}: schema 1 to 65535", c.name));
            }
            if let Some(p) = &c.peers {
                let mut seen = BTreeSet::new();
                if c.plugin.is_some() {
                    return inv(format!(
                        "channel {:?}: peers applies to channels this plugin serves",
                        c.name
                    ));
                }
                if p.is_empty() || !p.iter().all(|k| seen.insert(*k)) {
                    return inv(format!(
                        "channel {:?}: peers lists \"local\", \"ssh\" or \"device\", each once",
                        c.name
                    ));
                }
            }
            match &c.plugin {
                None => {
                    if !daemon {
                        return inv(format!(
                            "channel {:?} is served in the session daemon: hosts must \
                             include \"daemon\"",
                            c.name
                        ));
                    }
                    if !served.insert(c.name.as_str()) {
                        return inv(format!("channel {:?} declared twice", c.name));
                    }
                }
                Some(p) => {
                    if !gui {
                        return inv(format!(
                            "channel {:?} of {} is opened from the GUI: hosts must include \
                             \"gui\"",
                            c.name,
                            p.as_str()
                        ));
                    }
                    if c.readonly != ChannelReadOnly::Deny {
                        return inv(format!(
                            "channel {:?}: readonly applies to channels this plugin serves",
                            c.name
                        ));
                    }
                    if !opened.insert((p.as_str(), c.name.as_str())) {
                        return inv(format!("channel {:?} declared twice", c.name));
                    }
                }
            }
        }
        let mut kinds = BTreeSet::new();
        for k in &self.channel_kinds {
            key("channel kind", &k.id)?;
            text("channel kind title", &k.title, MAX_TITLE, false)?;
            if BUILTIN_CHANNEL_KINDS.contains(&k.id.as_str()) {
                return inv(format!("channel kind {:?} is built in", k.id));
            }
            if !kinds.insert(k.id.as_str()) {
                return inv(format!("channel kind {:?} declared twice", k.id));
            }
            if k.options.len() > MAX_CHANNEL_OPTIONS {
                return inv(format!(
                    "channel kind {:?}: at most {MAX_CHANNEL_OPTIONS} options",
                    k.id
                ));
            }
            let mut keys = BTreeSet::new();
            for o in &k.options {
                key("channel option key", &o.key)?;
                text("channel option title", &o.title, MAX_TITLE, false)?;
                text(
                    "channel option description",
                    &o.description,
                    MAX_DESCRIPTION,
                    true,
                )?;
                if !keys.insert(o.key.as_str()) {
                    return inv(format!("channel kind {:?}: option {:?} twice", k.id, o.key));
                }
                if o.choices.len() > MAX_LIST
                    || o.choices
                        .iter()
                        .any(|c| text("choice", c, MAX_TITLE, false).is_err())
                {
                    return inv(format!(
                        "channel kind {:?}: option {:?}: at most 64 choices of 1 to 128 \
                         characters",
                        k.id, o.key
                    ));
                }
                if (o.kind == SettingType::Choice) == o.choices.is_empty() {
                    return inv(format!(
                        "channel kind {:?}: option {:?}: choices go with type \"choice\" only",
                        k.id, o.key
                    ));
                }
            }
        }
        for ev in &self.activation {
            match ev {
                ActivationEvent::Hook(h) if !hooks.contains(h.as_str()) => {
                    return inv(format!("onHook:{h} names no declared hook"));
                }
                ActivationEvent::Channel(c) if !served.contains(c.as_str()) => {
                    return inv(format!("onChannel:{c} names no channel this plugin serves"));
                }
                ActivationEvent::NotifyKind(k) if !kinds.contains(k.as_str()) => {
                    return inv(format!("onNotifyKind:{k} names no declared channel kind"));
                }
                ActivationEvent::BusEvent(p)
                    if !self.capabilities.iter().any(|c| c.admits_events(p)) =>
                {
                    return inv(format!(
                        "onEvent:{p} is not covered by an events.read capability"
                    ));
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Whether the plugin runs in this kind of host (`hosts`).
    pub fn runs_in(&self, host: HostKind) -> bool {
        self.hosts.contains(&host)
    }

    /// The `[[hook]]` with this name.
    pub fn hook(&self, name: &str) -> Option<&HookDecl> {
        self.hooks.iter().find(|h| h.name == name)
    }

    /// The channel with this name this plugin serves in the daemon.
    pub fn served_channel(&self, name: &str) -> Option<&ChannelDecl> {
        self.channels
            .iter()
            .find(|c| c.plugin.is_none() && c.name == name)
    }

    /// Whether this plugin may open channel `name` of daemon plugin
    /// `plugin` from the GUI (`channels.open`).
    pub fn may_open_channel(&self, plugin: &str, name: &str) -> bool {
        self.channels
            .iter()
            .any(|c| c.name == name && c.plugin.as_ref().is_some_and(|p| p.as_str() == plugin))
    }

    /// The `[[channel_kind]]` with this id.
    pub fn channel_kind(&self, id: &str) -> Option<&ChannelKindDecl> {
        self.channel_kinds.iter().find(|k| k.id == id)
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

/// A control character (a line feed too: a label is one line) or a
/// bidirectional-formatting one.
fn is_hidden_char(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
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

fn key_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 32
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn key(what: &str, s: &str) -> Result<(), ManifestError> {
    if !key_ok(s) {
        return Err(ManifestError::Invalid(format!(
            "{what} {:?}: 1 to 32 of a-z, 0-9, '_', '-'",
            clip(s)
        )));
    }
    Ok(())
}

/// Device names Windows reserves in every directory, with or without an
/// extension (`nul.toml` names the device too).
const WINDOWS_DEVICE_NAMES: &[&str] = &[
    "con", "prn", "aux", "nul", "conin$", "conout$", "com0", "com1", "com2", "com3", "com4",
    "com5", "com6", "com7", "com8", "com9", "lpt0", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6",
    "lpt7", "lpt8", "lpt9",
];

/// A file a plugin may declare for settings sync (supporter-services spec
/// 11.5), inside the plugin's data directory: relative and `/`-separated,
/// 1 to [`MAX_SYNC_PATH_BYTES`] bytes in at most [`MAX_SYNC_PATH_DEPTH`]
/// components; each component 1 to 64 of `A-Z a-z 0-9 . _ -`, not
/// starting with `.` (no `.`, `..` or hidden names), not ending with `.`
/// and with no two dots in a row anywhere (`a..b` is refused too, so that
/// "no `..`" holds for the whole string and not only for whole
/// components); no Windows device name (`con`, `nul.toml`, `com1`). So no
/// absolute path, drive, backslash, traversal, empty component or control
/// character can name a file outside the data directory on any platform.
pub fn sync_path(p: &str) -> Result<(), ManifestError> {
    let component_ok = |c: &str| {
        let stem = c.split('.').next().unwrap_or(c).to_ascii_lowercase();
        !c.is_empty()
            && c.len() <= 64
            && !c.starts_with('.')
            && !c.ends_with('.')
            && !c.contains("..")
            && c.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            && !WINDOWS_DEVICE_NAMES.contains(&stem.as_str())
    };
    let ok = !p.is_empty()
        && p.len() <= MAX_SYNC_PATH_BYTES
        && p.split('/').count() <= MAX_SYNC_PATH_DEPTH
        && p.split('/').all(component_ok);
    if ok {
        Ok(())
    } else {
        Err(ManifestError::Invalid(format!(
            "sync: {:?} must be a relative path inside the plugin's data directory \
             (letters, digits, '.', '_', '-'; no '..', hidden or device names)",
            clip(p)
        )))
    }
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

    /// A choice setting's values written plainly and as tables with words.
    pub(crate) fn with_choices(choices: &str) -> String {
        format!(
            "{HELLO}\n[[settings]]\nkey = \"mode\"\ntype = \"choice\"\ndefault = \"\\\"marker\\\"\"\n\
             title = \"Mode\"\nchoices = {choices}\n"
        )
    }

    /// A choice is a string (its own label) or a table with a label; an
    /// old manifest parses unchanged.
    #[test]
    fn choices_take_labels() {
        let m = Manifest::parse(with_choices(r#"["marker", "keep"]"#).as_bytes()).unwrap();
        let c = &m.settings[0].choices;
        assert_eq!(c[0], SettingChoice::new("marker".into(), "marker"));
        assert_eq!((c[1].value.as_str(), c[1].label.as_str()), ("keep", "keep"));
        let m = Manifest::parse(
            with_choices(
                r#"[{ value = "marker", label = "Only how long it ran" }, "keep", { value = "all", label = "" }]"#,
            )
            .as_bytes(),
        )
        .unwrap();
        let c: Vec<(&str, &str)> = m.settings[0]
            .choices
            .iter()
            .map(|c| (c.value.as_str(), c.label.as_str()))
            .collect();
        assert_eq!(
            c,
            [
                ("marker", "Only how long it ran"),
                ("keep", "keep"),
                ("all", "all")
            ]
        );
    }

    /// A label is cleaned of control and bidirectional-formatting
    /// characters and cut to the title's length; a value keeps its rules.
    #[test]
    fn choice_labels_are_cleaned_and_bounded() {
        let long = "x".repeat(MAX_TITLE + 50);
        let text = with_choices(&format!(
            r#"[{{ value = "marker", label = "Only\u001b[31m how\u202e long\n" }}, {{ value = "keep", label = "{long}" }}]"#
        ));
        let m = Manifest::parse(text.as_bytes()).unwrap();
        let c = &m.settings[0].choices;
        assert_eq!(c[0].label, "Only[31m how long");
        assert_eq!(c[1].label.chars().count(), MAX_TITLE);
        // Values: the default names one, none is over the title's length,
        // a table needs both fields and no others.
        for bad in [
            r#"["keep"]"#.to_owned(),
            format!(r#"["marker", "{long}"]"#),
            r#"["marker", { value = "keep" }]"#.to_owned(),
            r#"["marker", { value = "keep", label = "K", hint = "h" }]"#.to_owned(),
            r#"["marker", 5]"#.to_owned(),
        ] {
            assert!(
                Manifest::parse(with_choices(&bad).as_bytes()).is_err(),
                "{bad}"
            );
        }
    }

    /// A daemon-side plugin using every API 1.1 declaration.
    pub(crate) const AGENTS: &str = r#"
manifest = 1
id = "dev.example.agents"
name = "Agents"
version = "0.1.0"
api = "1.0.0-draft.1"
kind = "service"
hosts = ["daemon"]
activation = ["onHook:claude", "onChannel:agents", "onSession", "onEvent:plugin:dev.example.agents/*", "onNotifyKind:ntfy"]
capabilities = ["terminal.info", "terminal.processes", "events.emit", "events.read:plugin:dev.example.agents/*", "net.connect:smtp.example.com:587"]

[entry]
linux = "bin/agents"

[[hook]]
name = "claude"
timeout_s = 600

[[hook]]
name = "codex"

[[channel]]
name = "agents"
schema = 1
readonly = "observe"

[[channel_kind]]
id = "ntfy"
title = "ntfy"

[[channel_kind.options]]
key = "topic"
type = "string"
title = "Topic"
required = true

[[channel_kind.options]]
key = "priority"
type = "choice"
title = "Priority"
choices = ["low", "default", "high"]
"#;

    const AGENTS_UI: &str = r#"
manifest = 1
id = "dev.example.agents-ui"
name = "Agents UI"
version = "0.1.0"
api = "1.0.0-draft.1"
kind = "component"
hosts = ["gui"]

[entry]
component = "ui.wasm"

[[channel]]
name = "agents"
plugin = "dev.example.agents"
"#;

    #[test]
    fn api_1_1_declarations() {
        let m = Manifest::parse(AGENTS.as_bytes()).unwrap();
        assert_eq!(m.hosts, vec![HostKind::Daemon]);
        assert!(m.runs_in(HostKind::Daemon) && !m.runs_in(HostKind::Gui));
        assert_eq!(m.hook("claude").unwrap().timeout_s, 600);
        assert_eq!(m.hook("codex").unwrap().timeout_s, DEFAULT_HOOK_TIMEOUT_S);
        assert_eq!(
            m.served_channel("agents").unwrap().readonly,
            ChannelReadOnly::Observe
        );
        let k = m.channel_kind("ntfy").unwrap();
        assert_eq!(k.options.len(), 2);
        assert!(k.options[0].required);
        assert!(m.activation.contains(&ActivationEvent::Session));
        assert!(m.activation.contains(&ActivationEvent::BusEvent(
            "plugin:dev.example.agents/*".into()
        )));
        let ui = Manifest::parse(AGENTS_UI.as_bytes()).unwrap();
        assert!(ui.may_open_channel("dev.example.agents", "agents"));
        assert!(!ui.may_open_channel("dev.example.other", "agents"));
        assert!(ui.served_channel("agents").is_none());
        // A 1.0 manifest: the GUI only, nothing declared.
        let hello = Manifest::parse(HELLO.as_bytes()).unwrap();
        assert_eq!(hello.hosts, vec![HostKind::Gui]);
        assert!(hello.hooks.is_empty() && hello.channels.is_empty());
        // Activation events print as they parse.
        for a in &m.activation {
            assert_eq!(ActivationEvent::parse(&a.to_string()).as_ref(), Ok(a));
        }
        // The 1.0 `onEvent:` kinds keep their meaning.
        assert_eq!(
            ActivationEvent::parse("onEvent:commands"),
            Ok(ActivationEvent::Event("commands".into()))
        );
    }

    /// `peers` on a served channel: which kinds may open it, and the
    /// sentence a refused one gets; without the key every kind may.
    #[test]
    fn a_channel_with_peers_admits_only_its_kinds() {
        let m = Manifest::parse(AGENTS.as_bytes()).unwrap();
        let c = m.served_channel("agents").unwrap();
        assert!(c.peers.is_none());
        for k in [
            ChannelPeerKind::Local,
            ChannelPeerKind::Ssh,
            ChannelPeerKind::Device,
        ] {
            assert!(c.admits(k));
        }
        let text = AGENTS.replace(
            "readonly = \"observe\"",
            "readonly = \"observe\"\npeers = [\"local\", \"ssh\"]",
        );
        let m = Manifest::parse(text.as_bytes()).unwrap();
        let c = m.served_channel("agents").unwrap();
        assert!(c.admits(ChannelPeerKind::Local) && c.admits(ChannelPeerKind::Ssh));
        assert!(!c.admits(ChannelPeerKind::Device));
        assert_eq!(
            c.peers_sentence(),
            "Only a connection from this machine or over ssh can open this."
        );
    }

    #[test]
    fn peers_unknown_word_is_an_error() {
        let with = |v: &str| {
            AGENTS.replace(
                "readonly = \"observe\"",
                &format!("readonly = \"observe\"\npeers = {v}"),
            )
        };
        for v in [
            "[\"local\", \"phone\"]",
            "[\"Local\"]",
            "[]",
            "[\"ssh\", \"ssh\"]",
            "\"ssh\"",
            "[1]",
        ] {
            assert!(Manifest::parse(with(v).as_bytes()).is_err(), "{v}");
        }
        // Only on a channel this plugin serves.
        let ui = AGENTS_UI.replace(
            "plugin = \"dev.example.agents\"",
            "plugin = \"dev.example.agents\"\npeers = [\"local\"]",
        );
        assert!(Manifest::parse(ui.as_bytes()).is_err());
    }

    /// The `hosts` field and the declarations under hostile input: every
    /// case is refused with an error, never accepted or a panic.
    #[test]
    fn api_1_1_hostile_cases() {
        let hosts = |v: &str| AGENTS.replace("hosts = [\"daemon\"]", &format!("hosts = {v}"));
        let cases: Vec<(String, &str)> = vec![
            (hosts("[]"), "empty hosts"),
            (hosts("[\"daemon\", \"daemon\"]"), "duplicate host"),
            (hosts("[\"daemon\", \"gui\", \"daemon\"]"), "three hosts"),
            (hosts("[\"Daemon\"]"), "case"),
            (hosts("[\"cloud\"]"), "unknown host"),
            (hosts("[\"daemon\\u0000\"]"), "NUL"),
            (hosts("[\"daemon \"]"), "space"),
            (hosts("\"daemon\""), "not a list"),
            (hosts("[1]"), "integer"),
            (hosts("[[\"daemon\"]]"), "nested list"),
            (hosts("{ daemon = true }"), "table"),
            (
                hosts("[\"gui\"]"),
                "hooks and served channels without the daemon",
            ),
            (
                AGENTS.replace("timeout_s = 600", "timeout_s = 601"),
                "hook timeout",
            ),
            (
                AGENTS.replace("timeout_s = 600", "timeout_s = 0"),
                "zero timeout",
            ),
            (
                AGENTS.replace("timeout_s = 600", "timeout_s = -1"),
                "negative timeout",
            ),
            (
                AGENTS.replace("name = \"codex\"", "name = \"claude\""),
                "hook twice",
            ),
            (
                AGENTS.replace("name = \"codex\"", "name = \"Codex\""),
                "hook name",
            ),
            (
                AGENTS.replace("onHook:claude", "onHook:other"),
                "undeclared hook",
            ),
            (
                AGENTS.replace("onChannel:agents", "onChannel:other"),
                "undeclared channel",
            ),
            (
                AGENTS.replace("onNotifyKind:ntfy", "onNotifyKind:slack"),
                "undeclared kind",
            ),
            (
                AGENTS.replace("onEvent:plugin:dev.example.agents/*", "onEvent:command.*"),
                "uncovered bus event",
            ),
            (AGENTS.replace("onSession", "onSession:x"), "onSession arg"),
            (AGENTS.replace("schema = 1", "schema = 0"), "schema"),
            (
                AGENTS.replace("readonly = \"observe\"", "readonly = \"all\""),
                "readonly",
            ),
            (
                AGENTS.replace("id = \"ntfy\"", "id = \"desktop\""),
                "built-in kind",
            ),
            (
                AGENTS.replace("title = \"ntfy\"", "title = \"a\u{202e}b\""),
                "bidi title",
            ),
            (
                AGENTS.replace("choices = [\"low\", \"default\", \"high\"]", "choices = []"),
                "choice without choices",
            ),
            (
                AGENTS.replace("type = \"string\"", "type = \"string\"\nchoices = [\"a\"]"),
                "choices on a string",
            ),
            (
                format!("{AGENTS}\n[[hook]]\nname = \"x\"\nunknown = 1\n"),
                "unknown key",
            ),
            (
                AGENTS
                    .replace("kind = \"service\"", "kind = \"component\"")
                    .replace("linux = \"bin/agents\"", "component = \"a.wasm\""),
                "net.connect in a component",
            ),
            (
                AGENTS_UI.replace("hosts = [\"gui\"]", "hosts = [\"daemon\"]"),
                "opening a channel without the GUI",
            ),
            (
                AGENTS_UI.replace("plugin = \"dev.example.agents\"", "plugin = \"x\""),
                "bad plugin id",
            ),
            (
                format!("{AGENTS_UI}readonly = \"observe\"\n"),
                "readonly on an opened channel",
            ),
            (
                format!(
                    "{AGENTS_UI}\n[[channel]]\nname = \"agents\"\nplugin = \"dev.example.agents\"\n"
                ),
                "opened channel twice",
            ),
        ];
        for (text, why) in cases {
            assert!(Manifest::parse(text.as_bytes()).is_err(), "{why}: accepted");
        }
        let many = format!(
            "{AGENTS}{}",
            (0..=MAX_REMOTE_DECLS)
                .map(|i| format!("\n[[hook]]\nname = \"h{i}\"\n"))
                .collect::<String>()
        );
        assert!(Manifest::parse(many.as_bytes()).is_err(), "too many hooks");
        // Both hosts in either order are fine.
        for v in ["[\"gui\", \"daemon\"]", "[\"daemon\", \"gui\"]"] {
            Manifest::parse(hosts(v).as_bytes()).unwrap();
        }
    }

    /// HELLO with `ui.view` granted and two views, one of them its
    /// activation event.
    fn with_views(views: &str) -> String {
        HELLO
            .replace(
                "capabilities = [\"ui.notify\"]",
                "capabilities = [\"ui.notify\", \"ui.view\"]",
            )
            .replace(
                "activation = [\"onCommand:greet\"]",
                "activation = [\"onCommand:greet\", \"onView:history\"]",
            )
            + views
    }

    #[test]
    fn views_parse_and_need_ui_view() {
        let two = "\n[[views]]\nid = \"history\"\ntitle = \"History\"\n\n[[views]]\nid = \
                   \"search-all\"\ntitle = \"Search everything\"\n";
        let m = Manifest::parse(with_views(two).as_bytes()).unwrap();
        assert_eq!(m.views.len(), 2);
        assert_eq!(m.view("history").unwrap().title, "History");
        assert_eq!(m.view("search-all").unwrap().title, "Search everything");
        assert!(m.view("other").is_none());
        assert!(
            m.activation
                .contains(&ActivationEvent::View("history".into()))
        );
        // A manifest without views has none.
        assert!(Manifest::parse(HELLO.as_bytes()).unwrap().views.is_empty());
        // Without the capability, refused.
        let text = with_views(two).replace(", \"ui.view\"", "");
        let e = Manifest::parse(text.as_bytes()).unwrap_err();
        assert!(e.to_string().contains("ui.view"), "{e}");
        // Ids and titles follow the panel rules; unknown keys are refused.
        for bad in [
            "\n[[views]]\nid = \"History\"\ntitle = \"H\"\n",
            "\n[[views]]\nid = \"a.b\"\ntitle = \"H\"\n",
            "\n[[views]]\nid = \"\"\ntitle = \"H\"\n",
            "\n[[views]]\nid = \"h\"\ntitle = \"\"\n",
            "\n[[views]]\nid = \"h\"\ntitle = \"a\\u202eb\"\n",
            "\n[[views]]\nid = \"h\"\n",
            "\n[[views]]\nid = \"h\"\ntitle = \"H\"\nicon = \"x\"\n",
        ] {
            assert!(
                Manifest::parse(with_views(bad).as_bytes()).is_err(),
                "{bad}"
            );
        }
        let many: String = (0..=MAX_LIST)
            .map(|i| format!("\n[[views]]\nid = \"v{i}\"\ntitle = \"V\"\n"))
            .collect();
        assert!(Manifest::parse(with_views(&many).as_bytes()).is_err());
    }

    #[test]
    fn view_and_panel_ids_do_not_collide() {
        let view = "\n[[views]]\nid = \"history\"\ntitle = \"History\"\n";
        for other in [
            "\n[[panels]]\nid = \"history\"\ntitle = \"Panel\"\n",
            "\n[[status]]\nid = \"history\"\ntitle = \"Status\"\n",
            "\n[[views]]\nid = \"history\"\ntitle = \"Again\"\n",
        ] {
            let e = Manifest::parse(with_views(&format!("{view}{other}")).as_bytes()).unwrap_err();
            assert!(e.to_string().contains("declared twice"), "{other}: {e}");
        }
        // Different ids live side by side.
        let ok = format!("{view}\n[[panels]]\nid = \"filter\"\ntitle = \"Filter\"\n");
        let m = Manifest::parse(with_views(&ok).as_bytes()).unwrap();
        assert_eq!((m.views.len(), m.panels.len()), (1, 1));
    }

    #[test]
    fn part_of_parses_and_rejects_itself() {
        let with = |v: &str| {
            HELLO.replace(
                "kind = \"component\"\n",
                &format!("kind = \"component\"\npart_of = {v}\n"),
            )
        };
        assert_eq!(Manifest::parse(HELLO.as_bytes()).unwrap().part_of, None);
        let m = Manifest::parse(with("\"dev.example.agents\"").as_bytes()).unwrap();
        assert_eq!(
            m.part_of.as_ref().map(PluginId::as_str),
            Some("dev.example.agents")
        );
        let e = Manifest::parse(with("\"dev.example.hello\"").as_bytes()).unwrap_err();
        assert!(e.to_string().contains("itself"), "{e}");
        for bad in [
            "\"x\"",
            "\"Dev.Example.X\"",
            "\"\"",
            "1",
            "[\"dev.example.a\"]",
        ] {
            assert!(Manifest::parse(with(bad).as_bytes()).is_err(), "{bad}");
        }
    }

    /// The manifest of a plugin with the `[[share]]` entries `shares`.
    fn with_shares(shares: &str) -> String {
        format!("{HELLO}\n{shares}")
    }

    /// Broken, this shows a publisher's or a reader's `[[share]]` refused,
    /// or the two told apart wrongly: the host would then serve a file to
    /// a plugin that never declared it, or refuse one that did.
    #[test]
    fn share_entries_parse_and_name_their_side() {
        let m = Manifest::parse(
            with_shares(
                "[[share]]\nname = \"search-hosts\"\n\n[[share]]\nname = \"search-hosts\"\n\
                 plugin = \"dev.example.ssh\"\n",
            )
            .as_bytes(),
        )
        .unwrap();
        assert_eq!(m.shares.len(), 2);
        assert!(m.publishes_share("search-hosts"));
        assert!(!m.publishes_share("other"));
        assert!(m.reads_share("dev.example.ssh", "search-hosts"));
        assert!(!m.reads_share("dev.example.other", "search-hosts"));
        assert!(!m.reads_share("dev.example.ssh", "other"));
        // A manifest without the key declares none.
        let m = Manifest::parse(HELLO.as_bytes()).unwrap();
        assert!(m.shares.is_empty());
        assert!(!m.publishes_share("search-hosts"));
    }

    /// Broken, this shows a share name that is not a plain file name
    /// accepted (it is joined to a folder: a separator, a dot or a device
    /// name would leave it or open a device), more than four entries, an
    /// entry twice, a plugin reading its own share, or an unknown key.
    #[test]
    fn share_entries_are_refused_with_a_reason() {
        let bad = [
            ("[[share]]\nname = \"\"\n", "share name"),
            ("[[share]]\nname = \"a/b\"\n", "share name"),
            ("[[share]]\nname = \"..\"\n", "share name"),
            ("[[share]]\nname = \"a.b\"\n", "share name"),
            ("[[share]]\nname = \"Hosts\"\n", "share name"),
            ("[[share]]\nname = \"a_b\"\n", "share name"),
            ("[[share]]\nname = \"-x\"\n", "share name"),
            ("[[share]]\nname = \"nul\"\n", "share name"),
            ("[[share]]\nname = \"com1\"\n", "share name"),
            (
                "[[share]]\nname = \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"\n",
                "share name",
            ),
            (
                "[[share]]\nname = \"x\"\n[[share]]\nname = \"x\"\n",
                "declared twice",
            ),
            (
                "[[share]]\nname = \"x\"\nplugin = \"dev.example.hello\"\n",
                "itself",
            ),
            (
                "[[share]]\nname = \"a\"\n[[share]]\nname = \"b\"\n[[share]]\nname = \"c\"\n\
                 [[share]]\nname = \"d\"\n[[share]]\nname = \"e\"\n",
                "at most 4",
            ),
        ];
        for (text, why) in bad {
            let e = Manifest::parse(with_shares(text).as_bytes()).unwrap_err();
            assert!(e.to_string().contains(why), "{text:?}: {e}");
        }
        // Structural errors are syntax errors.
        for text in [
            "[[share]]\nname = \"x\"\npath = \"y\"\n",
            "[[share]]\nplugin = \"dev.example.ssh\"\n",
            "[[share]]\nname = \"x\"\nplugin = \"X\"\n",
            "[share]\nname = \"x\"\n",
        ] {
            assert!(
                matches!(
                    Manifest::parse(with_shares(text).as_bytes()),
                    Err(ManifestError::Syntax(_))
                ),
                "{text:?}"
            );
        }
        // Exactly four, the same name from two publishers, and a name of
        // 32 bytes are fine.
        let ok = "[[share]]\nname = \"a\"\n[[share]]\nname = \"a\"\nplugin = \"dev.example.x\"\n\
                  [[share]]\nname = \"a\"\nplugin = \"dev.example.y\"\n\
                  [[share]]\nname = \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"\n";
        assert_eq!(
            Manifest::parse(with_shares(ok).as_bytes())
                .unwrap()
                .shares
                .len(),
            MAX_SHARES
        );
    }
}
