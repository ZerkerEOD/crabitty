//! The Phase 5 tables (`docs/specs/remote-sessions.md` section 21):
//! `[session]` (client side), `[sessiond]` and `[sessiond.limits]` (the
//! daemon), `[client]` (the in-terminal client), `[notify]`, `[relay]` and
//! `[tmux]`, plus the per-profile `persistent` and `monitor` keys.
//!
//! `[notify]`'s `rule`, `channel` and `trigger` arrays are kept as raw
//! TOML ([`RawTables`]) checked for shape and size only; the notify crate
//! parses them (`RuleSet::load`, given [`Notify::rules_table`]), so this
//! crate does not depend on it.
//!
//! Every limit here is checked twice: by the TOML validator (errors with
//! line and column) and by [`crate::validate`] for decoded snapshots, both
//! through the `*_error` functions of this module.

use std::borrow::Cow;
use std::collections::BTreeMap;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::units::{ByteSize, Cap, Duration};

// ================================================================ [session]

/// `[session]`: how session windows and the in-terminal client attach to
/// daemon sessions (client side). Phase 5.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Session {
    /// If nothing arrives from a session for this long, the connection
    /// counts as lost: typing pauses, a banner appears and reconnecting
    /// starts. From "5s" to "300s".
    pub lost_after: Duration,
    /// Lines of scrollback sent with each pane when you attach to a
    /// session, from 0 to 10000. Older lines are fetched when you scroll up
    /// to them.
    #[schemars(range(min = 0, max = 10_000))]
    pub snapshot_history_rows: u32,
    /// Which panes of an attached session receive output as it happens.
    /// With visible panes only, the others are brought up to date when
    /// shown, which saves bandwidth. Applies the next time you attach.
    pub subscribe: Subscribe,
    /// When the application starts, offer to reattach sessions that kept
    /// running.
    pub reattach_banner: bool,
    /// Settings for sessions on other computers reached over SSH, one entry
    /// per host alias. At most 256.
    pub host: BTreeMap<String, SessionHost>,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            lost_after: Duration::from_secs(15),
            snapshot_history_rows: 1000,
            subscribe: Subscribe::All,
            reattach_banner: true,
            host: BTreeMap::new(),
        }
    }
}

/// `session.subscribe`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Subscribe {
    /// Every pane of the session streams its output.
    #[default]
    All,
    /// Only panes that are shown stream; others are refreshed when shown.
    Visible,
}

/// `[session.host."<alias>"]`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct SessionHost {
    /// The program run on the host (`<program> sessiond --stdio`): an
    /// absolute path, a path under `~/`, or a bare name found on the
    /// remote login shell's PATH; letters, digits and `. _ / ~ + -` only.
    /// Unset: the application's own command name.
    pub remote_command: Option<String>,
    /// Attach to this host's sessions read-only (watch, never type).
    pub read_only: bool,
}

// ================================================================ [sessiond]

/// `[sessiond]`: the session daemon, read by the daemon on its own host.
/// Phase 5.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Sessiond {
    /// How a session is sized when it is shown on several screens at once.
    /// Fitting the largest screen shows smaller screens only part of it.
    /// Applies to new sessions.
    pub size_policy: SizePolicy,
    /// Stop the session daemon when it has had no sessions and
    /// no connections for this long, such as "60s", up to "24h". "0s" keeps
    /// it running.
    pub exit_when_idle: Duration,
    /// Output each pane keeps for windows and devices that reconnect, from
    /// "64KiB" to "64MiB". More lets an interrupted connection catch up
    /// without a full refresh.
    pub output_ring: ByteSize,
    /// Save each session's screen and recent scrollback to disk,
    /// unencrypted, so a session brought back after a restart shows them.
    pub persist_scrollback: bool,
    /// What happens to saved sessions after a restart, such as a reboot.
    /// Programs other than the shell cannot be brought back; a new shell
    /// starts in their place.
    pub resurrect: Resurrect,
    /// How many days a saved session stays available after a restart, from
    /// 0 to 365.
    #[schemars(range(min = 0, max = 365))]
    pub dormant_days: u32,
    /// Open new windows as sessions of the session daemon, so
    /// that their programs keep running after the window closes and you can
    /// attach to them again. Off: new windows are ordinary windows, and a
    /// profile can still turn this on for its own windows.
    pub default_persistent: bool,
    /// The name this computer shows to other devices and in notifications,
    /// up to 255 bytes. When empty, the system's host name is used.
    pub host_label: String,
    /// Tags that notification rules can match, up to 32, each 1 to 64 bytes
    /// without spaces.
    pub host_tags: Vec<String>,
    /// Run plugins alongside sessions that keep running, so plugin agents,
    /// notification channels and the audit log work while no window is
    /// open.
    pub plugins: bool,
    /// Start the session daemon when you log in.
    pub start_at_login: bool,
    /// Commands that the status bars of this computer's sessions may run
    /// here, by name, at most 8. Only a name listed here runs, with the
    /// program and arguments given here, never one sent by a device.
    /// Guests never run one.
    pub status_command: BTreeMap<String, crate::status_bar::StatusCommandDef>,
    /// Daemon-wide limits; each has a hard maximum. Applies after the
    /// daemon restarts.
    pub limits: SessiondLimits,
    /// What programs that control a session, such as scripts and
    /// AI tools, may do.
    pub control: SessiondControl,
    /// The network listener for paired devices. Phase 6.
    pub listen: crate::services::SessiondListen,
}

impl Default for Sessiond {
    fn default() -> Self {
        Self {
            size_policy: SizePolicy::Smallest,
            exit_when_idle: Duration::from_secs(60),
            output_ring: ByteSize::mib(4),
            persist_scrollback: false,
            resurrect: Resurrect::Shells,
            dormant_days: 7,
            default_persistent: true,
            host_label: String::new(),
            host_tags: Vec::new(),
            plugins: true,
            start_at_login: false,
            status_command: BTreeMap::new(),
            limits: SessiondLimits::default(),
            control: SessiondControl::default(),
            listen: crate::services::SessiondListen::default(),
        }
    }
}

/// `sessiond.size_policy`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SizePolicy {
    /// The smallest attached client: every client sees every cell.
    #[default]
    Smallest,
    /// The client that most recently typed or gained focus.
    Active,
    /// The largest attached client; smaller ones show a viewport.
    Largest,
}

/// `sessiond.resurrect`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Resurrect {
    /// Bring saved sessions back when attached, with fresh shells in place
    /// of other programs.
    #[default]
    Shells,
    /// List saved sessions; bring one back only on request.
    Ask,
    /// Discard saved sessions.
    Never,
}

/// `[sessiond.limits]`: daemon-wide limits. A new item past a limit is
/// refused with a reason; existing ones are never evicted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct SessiondLimits {
    /// The most sessions that can run at once, from 1 to 1024. A new
    /// session past the limit is refused; running ones are never closed.
    #[schemars(range(min = 1, max = 1024))]
    pub sessions: u32,
    /// The most panes in one session, parked panes included, from 1 to
    /// 1024.
    #[schemars(range(min = 1, max = 1024))]
    pub panes_per_session: u32,
    /// The most panes in all sessions together, from 1 to 4096.
    #[schemars(range(min = 1, max = 4096))]
    pub panes: u32,
    /// The most tabs in one session, from 1 to 512.
    #[schemars(range(min = 1, max = 512))]
    pub tabs_per_session: u32,
    /// The most windows and devices attached to one session at once, from 1
    /// to 64.
    #[schemars(range(min = 1, max = 64))]
    pub clients_per_session: u32,
    /// The most windows and devices connected at once, from 1 to 256.
    #[schemars(range(min = 1, max = 256))]
    pub clients: u32,
    /// The most connections still being set up at once, from 1 to 64.
    #[schemars(range(min = 1, max = 64))]
    pub pending_connections: u32,
    /// Memory for images in all sessions together, from "16MiB" to "4GiB".
    /// Images past the limit are not shown.
    pub image_budget: ByteSize,
    /// How many events per second notification rules handle, from 1 to
    /// 1000. Events past the limit are combined.
    #[schemars(range(min = 1, max = 1000))]
    pub event_rate: u32,
    /// The most programs, such as scripts and AI tools, that can control
    /// one session at once, from 1 to 32. A new one past the limit is
    /// refused; connected ones are never closed.
    #[schemars(range(min = 1, max = 32))]
    pub control_per_session: u32,
    /// The most programs that can control sessions at once, in all sessions
    /// together, from 1 to 64.
    #[schemars(range(min = 1, max = 64))]
    pub control: u32,
    /// Programs that follow the screens of panes as they change, such as
    /// an app that shows a terminal on a phone: how many at once, and how
    /// many panes each.
    pub screen_watch: ScreenWatchLimits,
}

/// `[sessiond.limits.screen_watch]`: the connections that follow the
/// screens of panes as they change (`stream`). Counted apart from the
/// programs that control a session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ScreenWatchLimits {
    /// The most connections that follow the screens of panes at once, from
    /// 1 to 16. A new one past the limit is refused; the ones following
    /// are never ended.
    #[schemars(range(min = 1, max = 16))]
    pub connections: u32,
    /// The most panes one connection follows at once, from 1 to 256.
    #[schemars(range(min = 1, max = 256))]
    pub panes: u32,
}

impl Default for ScreenWatchLimits {
    fn default() -> Self {
        Self {
            connections: 4,
            panes: 64,
        }
    }
}

impl Default for SessiondLimits {
    fn default() -> Self {
        Self {
            sessions: 64,
            panes_per_session: 256,
            panes: 1024,
            tabs_per_session: 128,
            clients_per_session: 16,
            clients: 64,
            pending_connections: 16,
            image_budget: ByteSize::gib(1),
            event_rate: 100,
            control_per_session: 8,
            control: 16,
            screen_watch: ScreenWatchLimits::default(),
        }
    }
}

/// `[sessiond.control]`: what programs that control a session (scripts,
/// AI tools) may do. They read the panes of a session and type into
/// them through the daemon.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct SessiondControl {
    /// Let other programs, such as scripts and AI tools, read the panes
    /// of a session and type into them. When off, they are refused and the
    /// ones connected are disconnected.
    pub enabled: bool,
    /// What a program that controls a session may do: "read_screen" reads
    /// what a pane shows, "read_history" reads scrollback and the list of
    /// commands, "write" types into a pane at once, as you would. Nobody
    /// is asked before a program types. An empty list allows none of
    /// these.
    pub default_rights: Vec<ControlRight>,
    /// Keep the start of the text that programs type into panes in the
    /// access log, up to 2048 bytes of each. The log always keeps the
    /// length and a fingerprint of the text.
    pub log_text: bool,
}

impl Default for SessiondControl {
    fn default() -> Self {
        Self {
            enabled: true,
            default_rights: ControlRight::ALL.to_vec(),
            log_text: false,
        }
    }
}

/// One entry of `sessiond.control.default_rights`.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ControlRight {
    /// Read what a pane shows.
    ReadScreen,
    /// Read scrollback and the list of commands.
    ReadHistory,
    /// Type into a pane at once.
    Write,
}

impl ControlRight {
    /// Every right, in the order of the default list.
    pub const ALL: [Self; 3] = [Self::ReadScreen, Self::ReadHistory, Self::Write];

    /// The name in the file.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadScreen => "read_screen",
            Self::ReadHistory => "read_history",
            Self::Write => "write",
        }
    }

    /// The right with this name in the file.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.as_str() == name)
    }
}

// ================================================================ [client]

/// `[client]`: the in-terminal client (attaching from inside another
/// terminal). Phase 5.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Client {
    /// The key you press before a command key, such as "ctrl+b", or "none"
    /// for no prefix. Press it twice to send it to the program.
    pub prefix: String,
    /// Where the status line appears. It shows the items of the status
    /// bar's left, middle and right lists. When hidden, important notices
    /// still appear.
    pub status: StatusPosition,
    /// Let your key bindings work without the prefix key when the outer
    /// terminal reports keys precisely (Kitty keyboard protocol).
    pub direct_bindings: bool,
    /// Copy text to the clipboard as soon as you finish selecting it.
    pub copy_on_select: bool,
    /// Give the focus to the pane under the pointer when the pointer moves.
    /// While this is on, the outer terminal reports every move of the
    /// pointer.
    pub focus_follows_mouse: bool,
    /// What a bell in a pane does.
    pub bell: Bell,
    /// Show desktop notifications through the outer terminal while no
    /// application window is attached to the session.
    pub desktop_notifications: bool,
    /// Keys you press after the prefix and the actions they run, such as
    /// "d" to detach. Your entries add to or replace the built-in ones;
    /// "none" removes one. At most 256.
    pub prefix_keys: BTreeMap<String, ClientAction>,
    /// Outer-terminal capabilities: "auto" detects, true or false forces.
    pub caps: ClientCaps,
}

impl Default for Client {
    fn default() -> Self {
        Self {
            prefix: DEFAULT_PREFIX.to_owned(),
            status: StatusPosition::Bottom,
            direct_bindings: true,
            copy_on_select: true,
            focus_follows_mouse: false,
            bell: Bell::Forward,
            desktop_notifications: false,
            prefix_keys: BTreeMap::new(),
            caps: ClientCaps::default(),
        }
    }
}

/// Default `client.prefix`.
pub const DEFAULT_PREFIX: &str = "ctrl+b";

/// `client.status`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StatusPosition {
    /// The first row.
    Top,
    /// The last row.
    #[default]
    Bottom,
    /// No status line (banners still appear while they matter).
    Off,
}

/// `client.bell`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Bell {
    /// Ring the outer terminal's bell.
    #[default]
    Forward,
    /// Do nothing.
    Ignore,
}

/// `[client.caps]`: force outer-terminal capabilities on or off.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ClientCaps {
    /// Whether the outer terminal shows 24-bit colour. Detect asks the
    /// terminal; choose On or Off if detection gets it wrong.
    pub truecolor: Cap,
    /// Whether the outer terminal supports the Kitty keyboard protocol,
    /// which reports keys precisely. Detect asks the terminal; choose On or
    /// Off if detection gets it wrong.
    pub kitty_keyboard: Cap,
    /// Whether the outer terminal can show images with the Kitty graphics
    /// protocol. Detect asks the terminal; choose On or Off if detection
    /// gets it wrong.
    pub kitty_graphics: Cap,
    /// Whether the outer terminal supports links that programs mark (OSC
    /// 8). Detect asks the terminal; choose On or Off if detection gets it
    /// wrong.
    pub hyperlinks: Cap,
    /// Whether copied text can reach your clipboard through the outer
    /// terminal (OSC 52). Terminals do not report this, so Detect counts as
    /// On.
    pub osc52: Cap,
}

impl Default for ClientCaps {
    fn default() -> Self {
        Self {
            truecolor: Cap::Auto,
            kitty_keyboard: Cap::Auto,
            kitty_graphics: Cap::Auto,
            hyperlinks: Cap::Auto,
            osc52: Cap::On,
        }
    }
}

/// The in-terminal client's own action ids, accepted in
/// `[client.prefix_keys]` besides
/// [`BUILTIN_ACTION_IDS`](crate::BUILTIN_ACTION_IDS) and namespaced plugin
/// ids. Spec 9.4 names the actions; these ids are our choice where it
/// gives none. An action the window has too keeps the window's id (the
/// client also runs `detach_pane` and `session_end_all`), so it is not
/// listed here.
pub const CLIENT_ACTION_IDS: &[&str] = &[
    "detach",
    "rename_session",
    "session_picker",
    "copy_mode",
    "redraw",
    "key_help",
    "monitor_activity",
    "monitor_silence",
    "open_as_window",
    "session_programs",
    // Brings a session, a tab or a pane of the same daemon into this
    // session (a prompt for its name).
    "bring_here",
    // The History screen: the audit log's history search over the panes.
    "history",
];

/// The built-in prefix keys (spec 9.4), which `[client.prefix_keys]` is
/// merged over. The only list: the in-terminal client re-exports it. In
/// the client the built-in `search` opens copy mode with its search
/// prompt. A one-character key is matched case-sensitively by the
/// character typed (`j` and `J` differ); the chord check that validates it
/// folds case only to recognise modifier and key names.
pub const DEFAULT_PREFIX_KEYS: &[(&str, &str)] = &[
    ("d", "detach"),
    ("c", "new_tab"),
    ("n", "next_tab"),
    ("p", "previous_tab"),
    ("1", "goto_tab:1"),
    ("2", "goto_tab:2"),
    ("3", "goto_tab:3"),
    ("4", "goto_tab:4"),
    ("5", "goto_tab:5"),
    ("6", "goto_tab:6"),
    ("7", "goto_tab:7"),
    ("8", "goto_tab:8"),
    ("9", "goto_tab:9"),
    ("0", "goto_tab:10"),
    ("%", "split_right"),
    ("\"", "split_down"),
    ("left", "focus_pane:left"),
    ("right", "focus_pane:right"),
    ("up", "focus_pane:up"),
    ("down", "focus_pane:down"),
    ("o", "next_pane"),
    ("ctrl+left", "resize_pane:left"),
    ("ctrl+right", "resize_pane:right"),
    ("ctrl+up", "resize_pane:up"),
    ("ctrl+down", "resize_pane:down"),
    ("z", "toggle_zoom"),
    ("x", "close_pane"),
    // The focused pane becomes a tab of its own.
    ("!", "pane_to_tab"),
    ("&", "close_tab"),
    (",", "rename_tab"),
    ("$", "rename_session"),
    ("b", "park_pane"),
    ("j", "toggle_tray"),
    ("J", "restore_parked"),
    ("M", "monitor_activity"),
    ("S", "monitor_silence"),
    ("g", "job_foreground"),
    ("[", "copy_mode"),
    ("/", "search"),
    ("s", "session_picker"),
    ("w", "open_as_window"),
    ("P", "session_programs"),
    // Free: `b` parks a pane; one-character keys are case-sensitive.
    ("B", "bring_here"),
    ("h", "history"),
    (":", "open_palette"),
    ("r", "redraw"),
    ("?", "key_help"),
];

impl Client {
    /// The prefix keys in force: [`DEFAULT_PREFIX_KEYS`] with
    /// `prefix_keys` merged over them (`"none"` removes a key).
    pub fn effective_prefix_keys(&self) -> BTreeMap<String, ClientAction> {
        let mut out: BTreeMap<String, ClientAction> = DEFAULT_PREFIX_KEYS
            .iter()
            .map(|(k, a)| ((*k).to_owned(), ClientAction((*a).to_owned())))
            .collect();
        for (k, a) in &self.prefix_keys {
            if a.as_str() == "none" {
                out.remove(k);
            } else {
                out.insert(k.clone(), a.clone());
            }
        }
        out
    }

    /// Whether the prefix is turned off (`prefix = "none"`).
    pub fn prefix_disabled(&self) -> bool {
        self.prefix == "none"
    }
}

/// A `[client.prefix_keys]` value: an action reference
/// ([`ActionRef`](crate::ActionRef) syntax) whose id may also be one of
/// [`CLIENT_ACTION_IDS`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ClientAction(String);

impl ClientAction {
    /// Parses and checks it.
    pub fn parse(s: &str) -> Result<Self, crate::ActionRefError> {
        crate::action_ref::check_action(s, CLIENT_ACTION_IDS).map(|()| Self(s.to_owned()))
    }

    /// The whole value.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The id part.
    pub fn id(&self) -> &str {
        self.0.split_once(':').map_or(&self.0, |(i, _)| i)
    }

    /// The argument after the colon, if any.
    pub fn arg(&self) -> Option<&str> {
        self.0.split_once(':').map(|(_, a)| a)
    }
}

impl TryFrom<String> for ClientAction {
    type Error = crate::ActionRefError;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::parse(&s)
    }
}

impl From<ClientAction> for String {
    fn from(a: ClientAction) -> Self {
        a.0
    }
}

impl JsonSchema for ClientAction {
    fn schema_name() -> Cow<'static, str> {
        "ClientAction".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "description": "An action id, optionally followed by `:argument`: a built-in id (see `x-builtin-actions` and `x-client-actions`) or a namespaced plugin id.",
            "maxLength": crate::MAX_ACTION_REF_BYTES,
            "pattern": "^(?:[a-z][a-z0-9_]*|[a-z0-9_-]+(?:\\.[a-z0-9_-]+)+)(?::[^\\u0000-\\u001f\\u007f]{1,200})?$",
            "x-builtin-actions": crate::BUILTIN_ACTION_IDS,
            "x-client-actions": CLIENT_ACTION_IDS,
        })
    }
}

// ================================================================ [notify]

/// `[notify]`: events and notification rules. Phase 5.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Notify {
    /// How long a command must run before its end counts as a "command
    /// finished" event for notification rules, such as "30s", up to "24h".
    /// "0s" turns these events off. Needs shell integration.
    pub long_command: Duration,
    /// Keep the standard notifications: a finished command or a bell in a
    /// pane you are not looking at, and notifications from programs, go to
    /// the desktop as the settings above say.
    pub default_rules: bool,
    /// Also record the text of each event, such as titles and matched
    /// output, in the event log. When off, the log holds only the kind and
    /// time of each event.
    pub log_text: bool,
    /// Accept notification rules and channels sent to this computer by an
    /// administrator's device. They apply after your own, and a rule of
    /// yours with the same name wins. Channel secrets are never sent.
    pub accept_managed: bool,
    /// Rules that decide which events notify you, and how. At most 256.
    #[schemars(length(max = 256))]
    pub rule: RawTables,
    /// Places notifications can be sent besides the desktop. At most 64.
    #[schemars(length(max = 64))]
    pub channel: RawTables,
    /// Text patterns in a pane's output that raise an event for
    /// notification rules. At most 32.
    #[schemars(length(max = 32))]
    pub trigger: RawTables,
}

impl Default for Notify {
    fn default() -> Self {
        Self {
            long_command: Duration::from_secs(10),
            default_rules: true,
            log_text: false,
            accept_managed: true,
            rule: RawTables::default(),
            channel: RawTables::default(),
            trigger: RawTables::default(),
        }
    }
}

impl Notify {
    /// The raw `rule`, `channel` and `trigger` arrays as one table (only
    /// the non-empty ones), the input of the notify crate's
    /// `RuleSet::load`.
    pub fn rules_table(&self) -> toml::Table {
        let mut t = toml::Table::new();
        for (key, arrays) in [
            ("rule", &self.rule),
            ("channel", &self.channel),
            ("trigger", &self.trigger),
        ] {
            if !arrays.0.is_empty() {
                t.insert(key.to_owned(), arrays.to_value());
            }
        }
        t
    }
}

/// Most `[[notify.rule]]` entries (spec 13.2).
pub const MAX_RULES: usize = 256;
/// Most `[[notify.channel]]` entries (spec 13.2).
pub const MAX_CHANNELS: usize = 64;
/// Most `[[notify.trigger]]` entries (spec 13.3).
pub const MAX_TRIGGERS: usize = 32;
/// Deepest nesting below one entry's table (`when.any[0].time_window.days`
/// is 4).
pub const RAW_MAX_DEPTH: usize = 8;
/// Most values (scalars, arrays, tables) in one entry.
pub const RAW_MAX_NODES: usize = 1024;
/// Longest string or key in an entry, in bytes.
pub const RAW_MAX_STRING_BYTES: usize = 16 * 1024;

/// An array of tables kept as raw TOML (`[[notify.rule]]` and friends).
/// Shape-checked only: each entry a table, nested at most
/// [`RAW_MAX_DEPTH`] deep, at most [`RAW_MAX_NODES`] values, strings at
/// most [`RAW_MAX_STRING_BYTES`] without NUL, floats finite.
///
/// In the startup snapshot the array is stored as TOML text (postcard
/// cannot carry untyped values) and checked again when decoded.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RawTables(pub Vec<toml::Table>);

impl RawTables {
    /// The entries.
    pub fn entries(&self) -> &[toml::Table] {
        &self.0
    }

    /// As a TOML array of tables.
    pub fn to_value(&self) -> toml::Value {
        toml::Value::Array(self.0.iter().cloned().map(toml::Value::Table).collect())
    }

    /// Checks every entry's shape.
    pub(crate) fn check(&self, max_items: usize) -> Result<(), String> {
        if self.0.len() > max_items {
            return Err(format!("at most {max_items} entries are allowed"));
        }
        for t in &self.0 {
            let mut nodes = 0;
            check_raw_table(t, 1, &mut nodes)?;
        }
        Ok(())
    }
}

/// Checks one raw table at `depth` (the entry itself is depth 1).
pub(crate) fn check_raw_table(
    t: &toml::Table,
    depth: usize,
    nodes: &mut usize,
) -> Result<(), String> {
    for (k, v) in t {
        if k.len() > RAW_MAX_STRING_BYTES || k.contains('\0') {
            return Err("a key is too long or contains NUL".into());
        }
        check_raw_value(v, depth, nodes)?;
    }
    Ok(())
}

/// Checks one raw value found at `depth` (bounded recursion).
fn check_raw_value(v: &toml::Value, depth: usize, nodes: &mut usize) -> Result<(), String> {
    *nodes += 1;
    if *nodes > RAW_MAX_NODES {
        return Err(format!("an entry holds at most {RAW_MAX_NODES} values"));
    }
    match v {
        toml::Value::String(s) => raw_string_error(s).map_or(Ok(()), Err),
        toml::Value::Float(f) if !f.is_finite() => Err("a number must be finite".into()),
        toml::Value::Integer(_)
        | toml::Value::Float(_)
        | toml::Value::Boolean(_)
        | toml::Value::Datetime(_) => Ok(()),
        toml::Value::Array(items) => {
            if depth >= RAW_MAX_DEPTH {
                return Err(nesting());
            }
            items
                .iter()
                .try_for_each(|x| check_raw_value(x, depth + 1, nodes))
        }
        toml::Value::Table(t) => {
            if depth >= RAW_MAX_DEPTH {
                return Err(nesting());
            }
            check_raw_table(t, depth + 1, nodes)
        }
    }
}

pub(crate) fn nesting() -> String {
    format!("values are nested at most {RAW_MAX_DEPTH} deep")
}

pub(crate) fn raw_string_error(s: &str) -> Option<String> {
    if s.len() > RAW_MAX_STRING_BYTES {
        Some(format!("a string is at most {RAW_MAX_STRING_BYTES} bytes"))
    } else if s.contains('\0') {
        Some("a string must not contain NUL".into())
    } else {
        None
    }
}

/// One item of the snapshot form of [`RawTables`]: the values in pre-order,
/// a container followed by its items (a table's as key, value pairs). A
/// flat list, so decoding hostile bytes never recurses.
#[derive(Serialize, Deserialize)]
enum Flat {
    Str(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    Datetime(String),
    Array(u32),
    Table(u32),
    Key(String),
}

fn flatten_table(t: &toml::Table, out: &mut Vec<Flat>) {
    out.push(Flat::Table(u32::try_from(t.len()).unwrap_or(u32::MAX)));
    for (k, v) in t {
        out.push(Flat::Key(k.clone()));
        flatten_value(v, out);
    }
}

fn flatten_value(v: &toml::Value, out: &mut Vec<Flat>) {
    match v {
        toml::Value::String(s) => out.push(Flat::Str(s.clone())),
        toml::Value::Integer(i) => out.push(Flat::Int(*i)),
        toml::Value::Float(f) => out.push(Flat::Float(*f)),
        toml::Value::Boolean(b) => out.push(Flat::Bool(*b)),
        toml::Value::Datetime(d) => out.push(Flat::Datetime(d.to_string())),
        toml::Value::Array(a) => {
            out.push(Flat::Array(u32::try_from(a.len()).unwrap_or(u32::MAX)));
            for x in a {
                flatten_value(x, out);
            }
        }
        toml::Value::Table(t) => flatten_table(t, out),
    }
}

/// An open container while rebuilding.
enum Open {
    Array(Vec<toml::Value>, u32),
    Table(toml::Table, u32, Option<String>),
}

impl Open {
    fn remaining(&self) -> u32 {
        match self {
            Self::Array(_, n) | Self::Table(_, n, _) => *n,
        }
    }

    fn close(self) -> toml::Value {
        match self {
            Self::Array(a, _) => toml::Value::Array(a),
            Self::Table(t, _, _) => toml::Value::Table(t),
        }
    }
}

/// Rebuilds the entries from the flat form, iteratively; nesting deeper
/// than [`RAW_MAX_DEPTH`] or a malformed list is an error.
fn unflatten(items: Vec<Flat>) -> Result<Vec<toml::Table>, String> {
    let bad = |why: &str| Err(format!("malformed raw tables: {why}"));
    let mut out = Vec::new();
    let mut stack: Vec<Open> = Vec::new();
    let mut items = items.into_iter();
    loop {
        // Close every finished container.
        while stack.last().is_some_and(|o| o.remaining() == 0) {
            let Some(done) = stack.pop() else { break };
            let v = done.close();
            match stack.last_mut() {
                None => match v {
                    toml::Value::Table(t) => out.push(t),
                    _ => return bad("an entry is not a table"),
                },
                Some(Open::Array(a, n)) => {
                    a.push(v);
                    *n -= 1;
                }
                Some(Open::Table(t, n, key)) => {
                    let Some(k) = key.take() else {
                        return bad("a value without a key");
                    };
                    t.insert(k, v);
                    *n -= 1;
                }
            }
        }
        let Some(item) = items.next() else { break };
        let in_table_without_key = matches!(stack.last(), Some(Open::Table(_, _, None)));
        let value = match item {
            Flat::Key(k) if in_table_without_key => {
                if let Some(Open::Table(_, _, key)) = stack.last_mut() {
                    *key = Some(k);
                }
                continue;
            }
            _ if in_table_without_key => return bad("a value without a key"),
            Flat::Key(_) => return bad("a key outside a table"),
            Flat::Table(n) => {
                if stack.len() >= RAW_MAX_DEPTH {
                    return Err(nesting());
                }
                stack.push(Open::Table(toml::Table::new(), n, None));
                continue;
            }
            _ if stack.is_empty() => return bad("an entry is not a table"),
            Flat::Array(n) => {
                if stack.len() >= RAW_MAX_DEPTH {
                    return Err(nesting());
                }
                stack.push(Open::Array(Vec::new(), n));
                continue;
            }
            Flat::Str(s) => toml::Value::String(s),
            Flat::Int(i) => toml::Value::Integer(i),
            Flat::Float(f) => toml::Value::Float(f),
            Flat::Bool(b) => toml::Value::Boolean(b),
            Flat::Datetime(d) => match d.parse() {
                Ok(d) => toml::Value::Datetime(d),
                Err(_) => return bad("an invalid date-time"),
            },
        };
        match stack.last_mut() {
            Some(Open::Array(a, n)) => {
                a.push(value);
                *n -= 1;
            }
            Some(Open::Table(t, n, key)) => {
                let Some(k) = key.take() else {
                    return bad("a value without a key");
                };
                t.insert(k, value);
                *n -= 1;
            }
            None => return bad("an entry is not a table"),
        }
    }
    if stack.is_empty() {
        Ok(out)
    } else {
        bad("truncated")
    }
}

impl Serialize for RawTables {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if s.is_human_readable() {
            self.0.serialize(s)
        } else {
            let mut flat = Vec::new();
            for t in &self.0 {
                flatten_table(t, &mut flat);
            }
            flat.serialize(s)
        }
    }
}

impl<'de> Deserialize<'de> for RawTables {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        if d.is_human_readable() {
            Vec::<toml::Table>::deserialize(d).map(Self)
        } else {
            let flat = Vec::<Flat>::deserialize(d)?;
            unflatten(flat).map(Self).map_err(D::Error::custom)
        }
    }
}

impl JsonSchema for RawTables {
    fn schema_name() -> Cow<'static, str> {
        "RawTables".into()
    }

    fn inline_schema() -> bool {
        true
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "array",
            "items": { "type": "object" }
        })
    }
}

// ================================================================ [relay]

/// `[relay]`: the self-hosted relay that alerts you when this host goes
/// silent (dead-man's switch). Phase 5.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Relay {
    /// Address of your relay server, which alerts you when this computer
    /// stops reporting in. It starts with "https://"; "http://" works only
    /// for this computer, or for a private network when allowed below. When
    /// empty, no request is ever made to a relay.
    pub url: String,
    /// How often this computer tells the relay that it is running, from
    /// "1s" to "1h". Relays usually need at least "10s".
    pub interval: Duration,
    /// How long the relay waits without a report before it alerts you: at
    /// least twice the report interval, at most "24h".
    pub deadline: Duration,
    /// Also alert when reporting stops normally, for example when this
    /// computer restarts for updates.
    pub alert_on_clean_stop: bool,
    /// Allow an unencrypted "http://" relay address on a private or
    /// link-local network, for a relay without a trusted certificate. The
    /// enrolment token and the reports then cross that network unencrypted.
    pub allow_http_private: bool,
}

/// `Debug` masks a user name or password in `url` (the validator refuses
/// one, so this only matters for a value built in code).
impl std::fmt::Debug for Relay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Relay")
            .field("url", &crate::services::redact_url(&self.url))
            .field("interval", &self.interval)
            .field("deadline", &self.deadline)
            .field("alert_on_clean_stop", &self.alert_on_clean_stop)
            .field("allow_http_private", &self.allow_http_private)
            .finish()
    }
}

impl Default for Relay {
    fn default() -> Self {
        Self {
            url: String::new(),
            interval: Duration::from_secs(60),
            deadline: Duration::from_secs(180),
            alert_on_clean_stop: false,
            allow_http_private: false,
        }
    }
}

// ================================================================ [tmux]

/// `[tmux]`: tmux control mode on the daemon's host. Phase 5.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Tmux {
    /// The tmux program to use: a name found on PATH, or a full path.
    pub path: String,
    /// Names of tmux sessions to show and use like your own sessions, or
    /// "*" for all. At most 64.
    pub adopt: Vec<String>,
    /// When a tmux pane's output falls this far behind, tmux pauses it and
    /// the pane is redrawn from a fresh copy, from "1s" to "1h" in whole
    /// seconds.
    pub pause_after: Duration,
}

impl Default for Tmux {
    fn default() -> Self {
        Self {
            path: "tmux".to_owned(),
            adopt: Vec::new(),
            pause_after: Duration::from_secs(5),
        }
    }
}

// ================================================================ profiles

/// A profile's `monitor`: activity and silence monitoring for the panes it
/// opens. Phase 5.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ProfileMonitor {
    /// Raise an "activity" event when a quiet pane prints again.
    pub activity: bool,
    /// Raise a "silence" event when a pane prints nothing for this many
    /// seconds, 0 to 86400; 0 turns it off.
    #[schemars(range(min = 0, max = 86_400))]
    pub silence: u32,
}

// ================================================================ checks

/// Most `[session.host."<alias>"]` tables.
pub const MAX_HOSTS: usize = 256;
/// Longest `remote_command`, in bytes.
pub const MAX_REMOTE_COMMAND_BYTES: usize = 1024;
/// Most `[client.prefix_keys]` entries.
pub const MAX_PREFIX_KEYS: usize = 256;
/// Longest key chord, in bytes (the core's chord parser's limit).
pub const MAX_CHORD_BYTES: usize = 64;
/// Most `sessiond.host_tags`.
pub const MAX_HOST_TAGS: usize = 32;
/// Longest host tag, in bytes.
pub const MAX_HOST_TAG_BYTES: usize = 64;
/// Most `sessiond.control.default_rights` (one of each right).
pub const MAX_CONTROL_RIGHTS: usize = ControlRight::ALL.len();
/// Longest `sessiond.host_label`, in bytes (the protocol's cap).
pub const MAX_HOST_LABEL_BYTES: usize = 255;
/// Most `tmux.adopt` entries.
pub const MAX_ADOPT: usize = 64;
/// Longest tmux session name in `tmux.adopt`, in bytes (the protocol's
/// name cap).
pub const MAX_TMUX_NAME_BYTES: usize = 64;
/// Longest `relay.url`, in bytes.
pub const MAX_URL_BYTES: usize = 2048;
/// Longest `tmux.path`, in bytes.
pub const MAX_PATH_BYTES: usize = 4096;

/// Why `alias` is not a usable SSH host alias (spec 7.2's rule, a
/// whitelist; the session transport's `validate_alias` and the SSH
/// manager's `alias::validate` apply the same rule): 1 to 255 bytes of
/// `[user@]host`, each part `[A-Za-z0-9][A-Za-z0-9._-]*`, or a host
/// `[<IPv6 address>]`. Everything else (shell syntax, `%`, `+`, `:`
/// outside brackets, white space, control and non-ASCII characters) is
/// refused: `ssh` may pass the host to a local shell through `%h` in a
/// `ProxyCommand` (CVE-2023-51385 class).
pub fn ssh_alias_error(alias: &str) -> Option<String> {
    fn word(w: &str) -> Option<String> {
        let mut chars = w.chars();
        match chars.next() {
            None => Some("an SSH host alias has an empty user or host around `@`".into()),
            Some(c) if !c.is_ascii_alphanumeric() => {
                Some("the user and host of an SSH host alias start with a letter or digit".into())
            }
            Some(_) if chars.any(|c| !(c.is_ascii_alphanumeric() || "._-".contains(c))) => Some(
                "an SSH host alias holds only letters, digits, `.`, `_`, `-` and one `@` \
                 (or a bracketed IPv6 address)"
                    .into(),
            ),
            Some(_) => None,
        }
    }
    if alias.is_empty() || alias.len() > 255 {
        return Some("an SSH host alias is 1 to 255 bytes".into());
    }
    if alias.starts_with('-') {
        return Some("an SSH host alias must not start with `-`".into());
    }
    let (user, host) = match alias.split_once('@') {
        Some((u, h)) => (Some(u), h),
        None => (None, alias),
    };
    if let Some(e) = user.and_then(word) {
        return Some(e);
    }
    if let Some(inner) = host.strip_prefix('[') {
        let ok = inner
            .strip_suffix(']')
            .is_some_and(|v| v.parse::<std::net::Ipv6Addr>().is_ok());
        return (!ok).then(|| "a bracketed SSH host must be exactly an IPv6 address".into());
    }
    word(host)
}

/// Why `cmd` is not a usable `remote_command` (spec 7.2: an absolute path,
/// a path under `~/`, or a bare name, of `[A-Za-z0-9._/~+-]` only).
pub fn remote_command_error(cmd: &str) -> Option<String> {
    let charset = cmd
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'~' | b'+' | b'-'));
    if cmd.is_empty() || cmd.len() > MAX_REMOTE_COMMAND_BYTES {
        Some(format!(
            "`remote_command` is 1 to {MAX_REMOTE_COMMAND_BYTES} bytes"
        ))
    } else if !charset {
        Some("`remote_command` may contain only letters, digits and `. _ / ~ + -`".into())
    } else if !(cmd.starts_with('/')
        || cmd.starts_with("~/")
        || (!cmd.contains('/') && !cmd.starts_with(['-', '~', '.'])))
    {
        Some(
            "`remote_command` must be an absolute path, a path under `~/`, or a bare command name"
                .into(),
        )
    } else {
        None
    }
}

/// Key names a chord may end in besides one character (the core's chord
/// parser accepts the same names).
const NAMED_KEYS: &[&str] = &[
    "plus",
    "minus",
    "space",
    "escape",
    "esc",
    "enter",
    "return",
    "tab",
    "backspace",
    "insert",
    "delete",
    "left",
    "right",
    "up",
    "down",
    "page_up",
    "page_down",
    "home",
    "end",
    "caps_lock",
    "scroll_lock",
    "num_lock",
    "print_screen",
    "pause",
    "menu",
    "kp_add",
    "kp_subtract",
    "kp_multiply",
    "kp_divide",
    "kp_enter",
    "kp_decimal",
];

fn named_key(name: &str) -> bool {
    NAMED_KEYS.contains(&name)
        || name
            .strip_prefix("kp_")
            .and_then(|d| d.parse::<u8>().ok())
            .is_some_and(|d| d <= 9)
        || (name.len() <= 3
            && name
                .strip_prefix('f')
                .and_then(|f| f.parse::<u8>().ok())
                .is_some_and(|f| (1..=35).contains(&f)))
}

/// Why `chord` is not a key chord: modifiers (`ctrl`, `control`, `shift`,
/// `alt`, `super`, each at most once) then one key (one character, or a
/// named key such as `left`, `page_up`, `f5`), joined by `+`, case
/// insensitive (the `[keybinds]` syntax).
pub fn chord_error(chord: &str) -> Option<String> {
    let bad = || {
        Some(
            "a key chord is modifiers (ctrl, shift, alt, super) and one key joined by `+`, \
             like \"ctrl+b\" or \"ctrl+left\""
                .to_owned(),
        )
    };
    let lower = chord.trim().to_lowercase();
    if lower.is_empty() || lower.len() > MAX_CHORD_BYTES || chord.len() > MAX_CHORD_BYTES {
        return bad();
    }
    let (mods, key) = if let Some(head) = lower.strip_suffix("++") {
        (head, "+")
    } else {
        match lower.rsplit_once('+') {
            Some((m, k)) => (m, k),
            None => ("", lower.as_str()),
        }
    };
    let mut seen = 0u8;
    if !mods.is_empty() {
        for m in mods.split('+') {
            let bit = match m.trim() {
                "ctrl" | "control" => 1,
                "shift" => 2,
                "alt" => 4,
                "super" => 8,
                _ => return bad(),
            };
            if seen & bit != 0 {
                return bad();
            }
            seen |= bit;
        }
    }
    let key = key.trim();
    let mut chars = key.chars();
    let ok = match (chars.next(), chars.next()) {
        (Some(c), None) => !c.is_control() && !c.is_whitespace(),
        _ => named_key(key),
    };
    if ok { None } else { bad() }
}

/// Why `prefix` is not a usable `client.prefix` (a chord, or `"none"`).
pub fn prefix_error(prefix: &str) -> Option<String> {
    if prefix == "none" {
        None
    } else {
        chord_error(prefix).map(|e| format!("{e}, or \"none\""))
    }
}

/// Why `tag` is not a usable host tag (1 to 64 bytes, no white space or
/// control characters).
pub fn host_tag_error(tag: &str) -> Option<String> {
    if tag.is_empty() || tag.len() > MAX_HOST_TAG_BYTES {
        Some(format!("a host tag is 1 to {MAX_HOST_TAG_BYTES} bytes"))
    } else if tag.chars().any(|c| c.is_whitespace() || c.is_control()) {
        Some("a host tag must not contain white space or control characters".into())
    } else {
        None
    }
}

/// Why `name` is not a right of `sessiond.control.default_rights`.
pub fn control_right_error(name: &str) -> Option<String> {
    if ControlRight::from_name(name).is_some() {
        None
    } else if name == "write_ask" {
        Some("\"write_ask\" is gone: programs type without asking now; use \"write\"".into())
    } else {
        Some("a right is \"read_screen\", \"read_history\" or \"write\"".into())
    }
}

/// Why `rights` as a whole is unusable (too many entries, or one listed
/// more than once).
pub fn control_rights_error(rights: &[ControlRight]) -> Option<String> {
    if rights.len() > MAX_CONTROL_RIGHTS {
        return Some(format!("at most {MAX_CONTROL_RIGHTS} rights can be listed"));
    }
    for (i, right) in rights.iter().enumerate() {
        if rights.iter().take(i).any(|earlier| earlier == right) {
            return Some(format!("\"{}\" is listed more than once", right.as_str()));
        }
    }
    None
}

/// Why `label` is not a usable host label (at most 255 bytes, no control
/// characters).
pub fn host_label_error(label: &str) -> Option<String> {
    if label.len() > MAX_HOST_LABEL_BYTES {
        Some(format!(
            "the host label is at most {MAX_HOST_LABEL_BYTES} bytes"
        ))
    } else if label.chars().any(char::is_control) {
        Some("the host label must not contain control characters".into())
    } else {
        None
    }
}

/// Why `name` is not a usable `tmux.adopt` entry (`"*"`, or a session name
/// of 1 to 64 bytes without control characters).
pub fn tmux_name_error(name: &str) -> Option<String> {
    if name == "*" {
        None
    } else if name.is_empty() || name.len() > MAX_TMUX_NAME_BYTES {
        Some(format!(
            "a tmux session name is 1 to {MAX_TMUX_NAME_BYTES} bytes, or \"*\" for all"
        ))
    } else if name.chars().any(char::is_control) {
        Some("a tmux session name must not contain control characters".into())
    } else {
        None
    }
}

/// Why `adopt` as a whole is unusable (too many entries, or `"*"` mixed
/// with names).
pub fn adopt_error(adopt: &[String]) -> Option<String> {
    if adopt.len() > MAX_ADOPT {
        Some(format!("at most {MAX_ADOPT} tmux sessions can be adopted"))
    } else if adopt.len() > 1 && adopt.iter().any(|a| a == "*") {
        Some("\"*\" adopts every session and must be the only entry".into())
    } else {
        adopt.iter().find_map(|a| tmux_name_error(a))
    }
}

/// Why `path` is not a usable `tmux.path` (1 to 4096 bytes, no control
/// characters).
pub fn program_path_error(path: &str) -> Option<String> {
    if path.is_empty() || path.len() > MAX_PATH_BYTES {
        Some(format!("the program is 1 to {MAX_PATH_BYTES} bytes"))
    } else if path.chars().any(char::is_control) {
        Some("the program must not contain control characters".into())
    } else {
        None
    }
}

/// Why `url` is not a usable `relay.url`: empty, or `https://` or
/// `http://`, a host (with an optional port) and an optional path; no user
/// name, query or fragment; printable ASCII; at most 2048 bytes. Whether a
/// plain `http` address is allowed depends on where it resolves and is
/// checked by the daemon (spec 15.4).
pub fn relay_url_error(url: &str) -> Option<String> {
    if url.is_empty() {
        return None;
    }
    let bad = |why: &str| Some(format!("`relay.url` {why}"));
    if url.len() > MAX_URL_BYTES {
        return bad(&format!("is at most {MAX_URL_BYTES} bytes"));
    }
    if !url.bytes().all(|b| b.is_ascii_graphic()) {
        return bad("must be printable ASCII without spaces");
    }
    let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    else {
        return bad("must start with https:// or http://");
    };
    if rest.contains(['?', '#']) {
        return bad("must not have a query or fragment");
    }
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return bad("has no host");
    }
    if authority.contains('@') {
        return bad("must not contain a user name");
    }
    None
}

/// The checks of the Phase 5 tables on a resolved configuration (for
/// [`crate::validate`]).
pub(crate) fn validate(c: &crate::Config) -> Result<(), String> {
    use crate::keys::{duration_range, int_range, size_range};
    let int = |path: &str, v: u32| {
        let (min, max) = int_range(path);
        if (min..=max).contains(&i64::from(v)) {
            Ok(())
        } else {
            Err(format!(
                "`{path}` must be between {min} and {max}, found {v}"
            ))
        }
    };
    let dur = |path: &str, v: Duration| {
        let (min, max) = duration_range(path);
        if (min..=max).contains(&v.as_millis()) {
            Ok(())
        } else {
            Err(format!("`{path}` is out of range"))
        }
    };
    let size = |path: &str, v: ByteSize| {
        let (min, max) = size_range(path);
        if (min..=max).contains(&v.as_bytes()) {
            Ok(())
        } else {
            Err(format!("`{path}` is out of range"))
        }
    };
    let fail = |e: Option<String>| e.map_or(Ok(()), Err);

    dur("session.lost_after", c.session.lost_after)?;
    int(
        "session.snapshot_history_rows",
        c.session.snapshot_history_rows,
    )?;
    if c.session.host.len() > MAX_HOSTS {
        return Err(format!("at most {MAX_HOSTS} `session.host` tables"));
    }
    for (alias, h) in &c.session.host {
        fail(ssh_alias_error(alias))?;
        if let Some(cmd) = &h.remote_command {
            fail(remote_command_error(cmd))?;
        }
    }

    let s = &c.sessiond;
    dur("sessiond.exit_when_idle", s.exit_when_idle)?;
    size("sessiond.output_ring", s.output_ring)?;
    int("sessiond.dormant_days", s.dormant_days)?;
    fail(host_label_error(&s.host_label))?;
    if s.host_tags.len() > MAX_HOST_TAGS {
        return Err(format!("at most {MAX_HOST_TAGS} `sessiond.host_tags`"));
    }
    for t in &s.host_tags {
        fail(host_tag_error(t))?;
    }
    let l = &s.limits;
    for (path, v) in [
        ("sessiond.limits.sessions", l.sessions),
        ("sessiond.limits.panes_per_session", l.panes_per_session),
        ("sessiond.limits.panes", l.panes),
        ("sessiond.limits.tabs_per_session", l.tabs_per_session),
        ("sessiond.limits.clients_per_session", l.clients_per_session),
        ("sessiond.limits.clients", l.clients),
        ("sessiond.limits.pending_connections", l.pending_connections),
        ("sessiond.limits.event_rate", l.event_rate),
        ("sessiond.limits.control_per_session", l.control_per_session),
        ("sessiond.limits.control", l.control),
        (
            "sessiond.limits.screen_watch.connections",
            l.screen_watch.connections,
        ),
        ("sessiond.limits.screen_watch.panes", l.screen_watch.panes),
    ] {
        int(path, v)?;
    }
    size("sessiond.limits.image_budget", l.image_budget)?;
    fail(
        control_rights_error(&s.control.default_rights)
            .map(|e| format!("`sessiond.control.default_rights`: {e}")),
    )?;

    fail(prefix_error(&c.client.prefix))?;
    if c.client.prefix_keys.len() > MAX_PREFIX_KEYS {
        return Err(format!("at most {MAX_PREFIX_KEYS} `client.prefix_keys`"));
    }
    for (k, a) in &c.client.prefix_keys {
        fail(chord_error(k))?;
        ClientAction::parse(a.as_str()).map_err(|e| e.to_string())?;
    }

    dur("notify.long_command", c.notify.long_command)?;
    for (path, arrays, max) in [
        ("notify.rule", &c.notify.rule, MAX_RULES),
        ("notify.channel", &c.notify.channel, MAX_CHANNELS),
        ("notify.trigger", &c.notify.trigger, MAX_TRIGGERS),
    ] {
        arrays.check(max).map_err(|e| format!("`{path}`: {e}"))?;
    }

    fail(relay_url_error(&c.relay.url))?;
    dur("relay.interval", c.relay.interval)?;
    dur("relay.deadline", c.relay.deadline)?;
    fail(relay_deadline_error(&c.relay))?;

    fail(program_path_error(&c.tmux.path))?;
    fail(adopt_error(&c.tmux.adopt))?;
    dur("tmux.pause_after", c.tmux.pause_after)?;
    Ok(())
}

/// Why the relay's deadline does not fit its interval (spec 15.4: at least
/// twice the interval).
pub fn relay_deadline_error(r: &Relay) -> Option<String> {
    (r.deadline.as_millis() < r.interval.as_millis().saturating_mul(2)).then(|| {
        format!(
            "`relay.deadline` ({}) must be at least twice `relay.interval` ({})",
            r.deadline, r.interval
        )
    })
}

/// Why a profile's `monitor` is out of range.
pub(crate) fn monitor_error(m: &ProfileMonitor) -> Option<String> {
    (m.silence > 86_400).then(|| "a profile's `monitor.silence` must be between 0 and 86400".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The alias cases, `(alias, accepted)`. Keep this table identical to
    /// the copies in `crates/session-transport/src/ssh.rs` and
    /// `plugins/ssh-manager/src/alias.rs` (same rule).
    const ALIAS_CASES: &[(&str, bool)] = &[
        ("host", true),
        ("my-host.example.org", true),
        ("host_1", true),
        ("1host", true),
        ("a", true),
        ("10.0.0.1", true),
        ("user@host", true),
        ("[::1]", true),
        ("[fe80::1]", true),
        ("user@[2001:db8::1]", true),
        ("", false),
        ("a;id", false),
        ("a|b", false),
        ("a&b", false),
        ("$(id)", false),
        ("a`id`", false),
        ("`id`", false),
        ("a b", false),
        ("a\tb", false),
        ("a\nb", false),
        ("-oProxyCommand=x", false),
        ("-F/dev/null", false),
        ("a'b", false),
        ("a\"b", false),
        ("a\\b", false),
        ("a/b", false),
        ("*", false),
        ("a*", false),
        ("?", false),
        ("a?", false),
        ("~", false),
        ("~a", false),
        ("%h", false),
        ("a%", false),
        ("a%h", false),
        ("fe80::1%eth0", false),
        ("[fe80::1%eth0]", false),
        ("a+b", false),
        ("a#b", false),
        ("a=b", false),
        ("a,b", false),
        ("!a", false),
        ("a<b", false),
        ("a>b", false),
        ("a(b)", false),
        ("a{b}", false),
        ("h\u{e4}", false),
        ("\u{e4}", false),
        ("a\u{ff1b}id", false),
        ("a\u{a0}b", false),
        ("a\0b", false),
        ("a\u{1b}b", false),
        ("a\u{7f}", false),
        ("a\rb", false),
        ("::1", false),
        ("a:b", false),
        ("[::1", false),
        ("[zz::1]", false),
        ("[::1]x", false),
        ("[::1]:22", false),
        ("[]", false),
        ("[host]", false),
        ("[1.2.3.4]", false),
        ("@host", false),
        ("user@", false),
        ("@", false),
        ("a@b@c", false),
        ("-user@host", false),
        ("user@-host", false),
        (".host", false),
        ("_host", false),
        ("-host", false),
        ("user@.host", false),
        ("_user@host", false),
    ];

    #[test]
    fn aliases() {
        for &(alias, ok) in ALIAS_CASES {
            assert_eq!(ssh_alias_error(alias).is_none(), ok, "{alias:?}");
        }
        assert!(ssh_alias_error(&"a".repeat(256)).is_some());
        assert!(ssh_alias_error(&"a".repeat(255)).is_none());
    }

    #[test]
    fn remote_commands() {
        for ok in ["~/.local/bin/myterm", "/usr/bin/x", "x", "x-1.2+b"] {
            assert_eq!(remote_command_error(ok), None, "{ok}");
        }
        for bad in [
            "",
            "x; rm -rf /",
            "$(id)",
            "a b",
            "bin/x",
            "-x",
            "~x",
            "./x",
            "..",
            "x`id`",
            "x|y",
            "x\ny",
        ] {
            assert!(remote_command_error(bad).is_some(), "{bad:?}");
        }
    }

    #[test]
    fn chords() {
        for ok in [
            "ctrl+b",
            "Ctrl+B",
            "ctrl+a",
            "alt+x",
            "ctrl+left",
            "left",
            "%",
            "\"",
            "J",
            "$",
            "f12",
            "ctrl++",
            "super+shift+page_up",
            "kp_5",
            "ctrl+space",
        ] {
            assert_eq!(chord_error(ok), None, "{ok}");
        }
        for bad in [
            "",
            "ctrl+",
            "ctrl+ctrl+b",
            "hyper+b",
            "ctrl+nope",
            "f36",
            "f0",
            "ctrl+\u{7}",
            "+",
            " ",
        ] {
            assert!(chord_error(bad).is_some(), "{bad:?}");
        }
        assert!(chord_error(&format!("ctrl+{}", "x".repeat(70))).is_some());
        assert_eq!(prefix_error("none"), None);
        assert!(prefix_error("nonsense").is_some());
    }

    #[test]
    fn default_prefix_keys_are_valid_and_unique() {
        let mut seen = std::collections::BTreeSet::new();
        for (k, a) in DEFAULT_PREFIX_KEYS {
            assert_eq!(chord_error(k), None, "{k}");
            assert!(ClientAction::parse(a).is_ok(), "{a}");
            assert!(seen.insert(*k), "duplicate {k}");
        }
        // Every client-only id is used by a default key.
        for id in CLIENT_ACTION_IDS {
            assert!(
                DEFAULT_PREFIX_KEYS
                    .iter()
                    .any(|(_, a)| a.split(':').next() == Some(id)),
                "{id}"
            );
            assert!(
                !crate::BUILTIN_ACTION_IDS.contains(id),
                "{id} is also a built-in action"
            );
        }
    }

    #[test]
    fn effective_prefix_keys_merge() {
        let mut c = Client::default();
        c.prefix_keys
            .insert("d".into(), ClientAction::parse("none").unwrap());
        c.prefix_keys
            .insert("y".into(), ClientAction::parse("detach").unwrap());
        c.prefix_keys
            .insert("c".into(), ClientAction::parse("new_tab:work").unwrap());
        let k = c.effective_prefix_keys();
        assert!(!k.contains_key("d"));
        assert_eq!(k["y"].as_str(), "detach");
        assert_eq!(k["c"].as_str(), "new_tab:work");
        assert_eq!(k["z"].as_str(), "toggle_zoom");
        assert_eq!(k.len(), DEFAULT_PREFIX_KEYS.len());
        assert!(!c.prefix_disabled());
    }

    #[test]
    fn urls() {
        for ok in [
            "",
            "https://relay.example",
            "https://relay.example:8443/base",
            "http://127.0.0.1:8787",
            "http://[::1]:8787/",
        ] {
            assert_eq!(relay_url_error(ok), None, "{ok}");
        }
        for bad in [
            "relay.example",
            "ftp://x",
            "https://",
            "https:///x",
            "https://u:p@x",
            "https://x/?a=1",
            "https://x/#f",
            "https://x y",
            "https://é.example",
        ] {
            assert!(relay_url_error(bad).is_some(), "{bad:?}");
        }
    }

    #[test]
    fn adopt_lists() {
        assert_eq!(adopt_error(&[]), None);
        assert_eq!(adopt_error(&["*".into()]), None);
        assert_eq!(adopt_error(&["main".into(), "work 2".into()]), None);
        assert!(adopt_error(&["*".into(), "main".into()]).is_some());
        assert!(adopt_error(&[String::new()]).is_some());
        assert!(adopt_error(&vec!["a".to_owned(); 65]).is_some());
    }

    #[test]
    fn raw_tables_round_trip_through_the_snapshot_form() {
        let t: toml::Table = toml::from_str(
            r#"
            name = "x"
            events = ["command.*"]
            when.any = [{ session_focused = false }, { idle_minutes_gte = 10 }]
            when.none = [{ time_window = { from = "22:00", to = "07:00", days = ["mon"] } }]
            cooldown = "2m"
            at = 1979-05-27T07:32:00Z
            ratio = 0.5
            "#,
        )
        .unwrap();
        let raw = RawTables(vec![t.clone(), toml::Table::new()]);
        assert_eq!(raw.check(MAX_RULES), Ok(()));
        let bytes = postcard::to_stdvec(&raw).unwrap();
        assert_eq!(postcard::from_bytes::<RawTables>(&bytes).unwrap(), raw);
        let empty = postcard::to_stdvec(&RawTables::default()).unwrap();
        assert_eq!(empty, [0]);
        assert_eq!(
            postcard::from_bytes::<RawTables>(&empty).unwrap(),
            RawTables::default()
        );
        let malformed: Vec<Vec<Flat>> = vec![
            vec![Flat::Int(1)],
            vec![Flat::Array(0)],
            vec![Flat::Table(1)],
            vec![Flat::Table(1), Flat::Int(1)],
            vec![Flat::Table(1), Flat::Key("a".into()), Flat::Key("b".into())],
            vec![Flat::Key("a".into())],
            vec![
                Flat::Table(1),
                Flat::Key("a".into()),
                Flat::Datetime("nope".into()),
            ],
            vec![Flat::Table(u32::MAX)],
        ];
        for (i, flat) in malformed.into_iter().enumerate() {
            let b = postcard::to_stdvec(&flat).unwrap();
            assert!(postcard::from_bytes::<RawTables>(&b).is_err(), "case {i}");
        }
        // Nesting past the limit is refused while decoding, without
        // recursion, however deep the input claims to be.
        let mut deep = vec![Flat::Table(1)];
        for _ in 0..100_000 {
            deep.push(Flat::Key("a".into()));
            deep.push(Flat::Table(1));
        }
        let b = postcard::to_stdvec(&deep).unwrap();
        assert!(postcard::from_bytes::<RawTables>(&b).is_err());
        let flat: Vec<Flat> = postcard::from_bytes(&b).unwrap();
        assert_eq!(unflatten(flat).unwrap_err(), nesting());
        // Exactly at the limit decodes.
        let mut ok = vec![Flat::Table(1)];
        for _ in 1..RAW_MAX_DEPTH {
            ok.push(Flat::Key("a".into()));
            ok.push(Flat::Table(1));
        }
        ok.push(Flat::Key("x".into()));
        ok.push(Flat::Bool(true));
        let b = postcard::to_stdvec(&ok).unwrap();
        let raw = postcard::from_bytes::<RawTables>(&b).unwrap();
        assert_eq!(raw.check(1), Ok(()));
    }

    #[test]
    fn raw_shape_limits() {
        // Depth: an entry nested one level too deep.
        let mut v = toml::Value::Integer(1);
        for _ in 0..RAW_MAX_DEPTH {
            v = toml::Value::Array(vec![v]);
        }
        let mut t = toml::Table::new();
        t.insert("deep".into(), v);
        assert!(RawTables(vec![t]).check(1).unwrap_err().contains("nested"));
        // Nodes.
        let mut t = toml::Table::new();
        t.insert(
            "many".into(),
            toml::Value::Array(vec![toml::Value::Boolean(true); RAW_MAX_NODES]),
        );
        assert!(RawTables(vec![t]).check(1).is_err());
        // Count, NUL, NaN.
        assert!(RawTables(vec![toml::Table::new(); 3]).check(2).is_err());
        let mut t = toml::Table::new();
        t.insert("s".into(), toml::Value::String("a\0".into()));
        assert!(RawTables(vec![t]).check(1).is_err());
        let mut t = toml::Table::new();
        t.insert("f".into(), toml::Value::Float(f64::NAN));
        assert!(RawTables(vec![t]).check(1).is_err());
    }

    #[test]
    fn rules_table_holds_only_non_empty_arrays() {
        let mut n = Notify::default();
        assert!(n.rules_table().is_empty());
        n.channel = RawTables(vec![toml::Table::new()]);
        let t = n.rules_table();
        assert_eq!(t.len(), 1);
        assert!(t["channel"].as_array().is_some_and(|a| a.len() == 1));
    }

    #[test]
    fn relay_deadline_rule() {
        let mut r = Relay::default();
        assert_eq!(relay_deadline_error(&r), None);
        r.deadline = Duration::from_secs(119);
        assert!(relay_deadline_error(&r).unwrap().contains("twice"));
        r.deadline = Duration::from_secs(120);
        assert_eq!(relay_deadline_error(&r), None);
    }
}
