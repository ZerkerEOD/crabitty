//! Records and enums of the interface (mobile spec 11.2, verbatim; W0
//! added only `Clone`, `Debug` and, where the fields allow, `PartialEq`).

/// The product's naming, from the brand crate ([`crate::brand`]).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct BrandInfo {
    /// The product name.
    pub product_name: String,
    /// The reverse-DNS application id.
    pub app_id: String,
    /// The Android package.
    pub android_package: String,
    /// The credit line (About).
    pub credit_line: String,
    /// The splash credit, first line.
    pub credit_intro: String,
    /// The splash credit, second line.
    pub credit_name: String,
    /// The splash credit, third line.
    pub credit_handle: String,
    /// The pairing URI scheme.
    pub pair_uri_scheme: String,
    /// The core's version.
    pub core_version: String,
}

/// Which phone platform the core runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePlatform {
    /// Android.
    Android,
    /// iOS.
    Ios,
}

/// The core's start configuration.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct CoreConfig {
    /// The app's private files directory (`<state>`, 6.3).
    pub state_dir: String,
    /// The app's cache directory.
    pub cache_dir: String,
    /// The bundled fonts' directory (13.2).
    pub fonts_dir: String,
    /// The platform.
    pub platform: MobilePlatform,
    /// The device name sent when pairing (5.3 item 5).
    pub device_name: String,
    /// The app's version.
    pub app_version: String,
}

/// The current network (7.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum NetworkKind {
    /// No network.
    None,
    /// Wi-Fi.
    Wifi,
    /// Cellular.
    Cellular,
    /// Anything else (Ethernet, VPN-only, ...).
    Other,
}

/// The role a host gave this device.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum DeviceRole {
    /// View only.
    ReadOnly,
    /// Full access.
    ReadWrite,
    /// Full access and approvals.
    Admin,
}

/// Which routes a host may be reached by (5.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum RoutePref {
    /// Direct first, then hosted.
    Auto,
    /// Direct only.
    DirectOnly,
    /// Hosted only.
    HostedOnly,
}

/// The route a connection took.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum RouteKind {
    /// Direct TLS.
    Direct,
    /// The hosted channel.
    Hosted,
}

/// Where the device key lives (5.8).
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum HardwareLevel {
    /// Android StrongBox.
    StrongBox,
    /// Android TEE.
    Tee,
    /// The iOS Secure Enclave.
    SecureEnclave,
    /// A software key.
    Software,
}

/// Push state of a host (5.2).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum PushState {
    /// Notifications off for this host.
    Off,
    /// Registration not finished.
    Pending,
    /// Registered.
    On,
    /// Registration failed.
    Failed {
        /// Why (a fixed text).
        reason: String,
    },
}

/// One paired host (5.2).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct HostSummary {
    /// The daemon key id (32 lowercase hex digits).
    pub id: String,
    /// The daemon's name.
    pub name: String,
    /// The user's local label.
    pub label: Option<String>,
    /// The daemon key's fingerprint (`SHA256:` + 22 characters).
    pub fingerprint: String,
    /// The role this device has.
    pub role: DeviceRole,
    /// Direct endpoints.
    pub endpoints: Vec<String>,
    /// Whether a hosted route exists.
    pub hosted: bool,
    /// The route preference.
    pub route_pref: RoutePref,
    /// The broker ticket's expiry (ms).
    pub ticket_expires_ms: Option<u64>,
    /// The key changed (6.5).
    pub key_changed: bool,
    /// A daemon key rotation is in progress.
    pub rotating: bool,
    /// Push state.
    pub push: PushState,
    /// The last successful connection (ms).
    pub last_connected_ms: Option<u64>,
    /// The host refused this device as not paired (revoked or expired
    /// there; `HostAlert::Revoked` was raised): the shell shows "no longer
    /// paired" and offers pairing again or removing the host. Kept across
    /// restarts; cleared by pairing again.
    #[uniffi(default = false)]
    pub revoked: bool,
}

/// A warning about a host (`CoreEvents::on_host_alert`).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum HostAlert {
    /// The pinned key did not match (6.5).
    KeyChanged,
    /// The ticket expires soon.
    TicketExpiring {
        /// When (ms).
        expires_ms: u64,
    },
    /// The ticket expired (7.4).
    TicketExpired,
    /// The host revoked this device.
    Revoked,
    /// Push registration failed.
    PushFailed {
        /// Why (a fixed text).
        reason: String,
    },
}

/// What a scanned or pasted text is (5.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum PairInputKind {
    /// A pairing invitation URI.
    Invitation,
    /// A sync re-join URI (`k=join`).
    SyncJoin,
    /// Anything else.
    Unknown,
}

/// The confirmation sheet's content (5.3 item 1), parsed offline.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct PairPreview {
    /// What the text is.
    pub kind: PairInputKind,
    /// The daemon's name.
    pub daemon_name: Option<String>,
    /// The daemon key's fingerprint.
    pub fingerprint: Option<String>,
    /// The role offered.
    pub role: Option<DeviceRole>,
    /// The invitation's expiry (ms).
    pub expires_ms: Option<u64>,
    /// Direct endpoints.
    pub direct: Vec<String>,
    /// Whether a hosted route is offered.
    pub hosted: bool,
    /// Whether pairing also joins theme sync (`j`).
    pub joins_sync: bool,
}

/// The fingerprint a short-code check found (5.3 item 3).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FingerprintCheck {
    /// The daemon key id to confirm with.
    pub key_id: String,
    /// Its fingerprint.
    pub fingerprint: String,
    /// The endpoint dialled.
    pub endpoint: String,
    /// The host's own name, when the check learned one before the user
    /// confirms (unauthenticated display text: sanitised, at most 64
    /// bytes). The short-code check sends nothing on its unpinned
    /// connection and the TLS handshake (raw public keys) carries no
    /// name, so it is `None` today; a pairing link or QR code shows the
    /// invitation's name through `PairPreview::daemon_name` instead.
    #[uniffi(default = None)]
    pub daemon_name: Option<String>,
}

/// One session on a host (5.4).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SessionSummary {
    /// The wire `SessionId` in hex.
    pub id: String,
    /// Name.
    pub name: String,
    /// Tabs.
    pub tabs: u32,
    /// Panes.
    pub panes: u32,
    /// Columns.
    pub cols: u16,
    /// Rows.
    pub rows: u16,
    /// Attached clients.
    pub clients: u32,
    /// Created (ms).
    pub created_ms: u64,
    /// Last attach (ms).
    pub last_attached_ms: Option<u64>,
    /// Dormant.
    pub dormant: bool,
    /// An adopted tmux session.
    pub tmux: bool,
}

/// Which session to attach to.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum AttachTarget {
    /// An existing session.
    Existing {
        /// Its id (hex).
        id: String,
    },
    /// A new session.
    New {
        /// Its name.
        name: Option<String>,
    },
}

/// How to attach.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct AttachOptions {
    /// The session.
    pub target: AttachTarget,
    /// Attach read-only even when the role allows more.
    pub read_only: bool,
    /// Follow the session's active tab and focus.
    pub follow: bool,
    /// Detach the other clients.
    pub detach_others: bool,
}

/// A terminal connection's state (5.5).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum ConnState {
    /// Connecting.
    Connecting,
    /// Live.
    Live {
        /// Over which route.
        route: RouteKind,
    },
    /// Reconnecting.
    Reconnecting {
        /// Attempt number.
        attempt: u32,
        /// Next attempt in (ms).
        next_in_ms: u64,
    },
    /// No network: reconnects paused (7.5).
    Paused,
    /// Detached (background, 5.9).
    Detached,
    /// Ended for good.
    Ended {
        /// Why.
        reason: String,
    },
}

/// One pane in the layout.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct PaneSummary {
    /// The pane id.
    pub id: u64,
    /// Title (sanitised).
    pub title: String,
    /// Columns.
    pub cols: u16,
    /// Rows.
    pub rows: u16,
    /// Focused.
    pub focused: bool,
    /// Its program exited.
    pub exited: bool,
}

/// One tab in the layout.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct TabSummary {
    /// Index.
    pub index: u32,
    /// Title.
    pub title: String,
    /// Active.
    pub active: bool,
    /// Panes.
    pub panes: Vec<PaneSummary>,
}

/// An attached session's layout.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct LayoutSummary {
    /// Session name.
    pub session_name: String,
    /// This attachment's role.
    pub role: DeviceRole,
    /// Tabs.
    pub tabs: Vec<TabSummary>,
}

/// Key modifiers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, uniffi::Record)]
pub struct Modifiers {
    /// Shift.
    pub shift: bool,
    /// Control.
    pub ctrl: bool,
    /// Alt / Option.
    pub alt: bool,
    /// Meta / Command.
    pub meta: bool,
}

/// A key.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum KeyCode {
    /// Text a key produces.
    Character {
        /// The text.
        text: String,
    },
    /// Enter.
    Enter,
    /// Tab.
    Tab,
    /// Backspace.
    Backspace,
    /// Escape.
    Escape,
    /// Space.
    Space,
    /// Up.
    Up,
    /// Down.
    Down,
    /// Left.
    Left,
    /// Right.
    Right,
    /// Home.
    Home,
    /// End.
    End,
    /// Page up.
    PageUp,
    /// Page down.
    PageDown,
    /// Insert.
    Insert,
    /// Delete.
    Delete,
    /// A function key.
    F {
        /// 1 to 24.
        n: u8,
    },
}

/// A key event (14).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct KeyEvent {
    /// The key.
    pub code: KeyCode,
    /// Modifiers.
    pub modifiers: Modifiers,
    /// Auto-repeat.
    pub repeat: bool,
    /// A release.
    pub release: bool,
    /// From a hardware keyboard.
    pub hardware: bool,
}

/// A point in surface pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, uniffi::Record)]
pub struct Point {
    /// X.
    pub x: f32,
    /// Y.
    pub y: f32,
}

/// A rectangle in surface pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, uniffi::Record)]
pub struct Rect {
    /// X.
    pub x: f32,
    /// Y.
    pub y: f32,
    /// Width.
    pub w: f32,
    /// Height.
    pub h: f32,
}

/// A link under a tap (5.5).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct LinkInfo {
    /// The full URL.
    pub url: String,
    /// Whether its scheme may be opened (`https`, `http`, `mailto`).
    pub openable: bool,
    /// An OSC 8 link (not a detected URL).
    pub explicit: bool,
}

/// What a tap did.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum TapOutcome {
    /// Nothing.
    Nothing,
    /// Show the keyboard.
    ShowKeyboard,
    /// A link: show its sheet.
    Link {
        /// The link.
        link: LinkInfo,
    },
    /// A click went to the program (mouse reporting).
    SentToProgram,
}

/// A selection handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum SelectionHandle {
    /// The start.
    Start,
    /// The end.
    End,
}

/// The selection's handles and size.
#[derive(Clone, Copy, Debug, PartialEq, uniffi::Record)]
pub struct SelectionInfo {
    /// Start handle position.
    pub start: Point,
    /// End handle position.
    pub end: Point,
    /// Selected characters.
    pub chars: u32,
}

/// What a paste did (5.5).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum PasteOutcome {
    /// Sent.
    Sent,
    /// Ask "Paste N lines?" first, then `paste_confirmed`.
    NeedsConfirm {
        /// Lines.
        lines: u32,
    },
    /// Refused.
    Refused {
        /// Why.
        reason: String,
    },
}

/// Search progress.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SearchState {
    /// Matches found so far.
    pub matches: u32,
    /// The current match (1-based; 0 when none).
    pub current: u32,
    /// The whole history was searched.
    pub complete: bool,
}

/// A confirm request from the daemon (5.5).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct PromptInfo {
    /// Its id.
    pub id: u64,
    /// Title.
    pub title: String,
    /// Detail.
    pub detail: String,
    /// The accept button's label.
    pub accept: String,
}

/// An OSC 52 clipboard write by a program (5.5), under the policies Ask
/// and Allow (only the shell can write the platform clipboard). With
/// `allowed` false (Ask) the shell asks the user and answers with
/// `TerminalSession::allow_clipboard`, one request at a time; with
/// `allowed` true (Allow) it writes the text at once and answers nothing.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct ClipboardRequest {
    /// The text.
    pub text: String,
    /// The policy is Allow: write without asking.
    pub allowed: bool,
}

/// What programs' clipboard writes do (5.8).
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum Osc52Policy {
    /// Ask each time.
    Ask,
    /// Allow.
    Allow,
    /// Never.
    Never,
}

/// A key of the on-screen key row (5.5).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum KeyRowItem {
    /// Escape.
    Esc,
    /// Tab.
    Tab,
    /// Sticky Control.
    Ctrl,
    /// Sticky Alt.
    Alt,
    /// Up.
    Up,
    /// Down.
    Down,
    /// Left.
    Left,
    /// Right.
    Right,
    /// Home.
    Home,
    /// End.
    End,
    /// Page up.
    PageUp,
    /// Page down.
    PageDown,
    /// The F1 to F12 page.
    FunctionPage,
    /// Paste.
    Paste,
    /// Hide the keyboard.
    HideKeyboard,
    /// A text key.
    Text {
        /// The text.
        text: String,
    },
}

/// Where a theme comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum ThemeSource {
    /// Bundled.
    Bundled,
    /// Theme sync (10).
    Synced,
}

/// A terminal theme.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct ThemeInfo {
    /// Name.
    pub name: String,
    /// Source.
    pub source: ThemeSource,
}

/// The relay's push information (18.5: `GET /v1/push/providers` and
/// `GET /v1/push/vapid` at the configured relay), so the shells never
/// fetch it themselves.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct RelayPushInfo {
    /// The providers the relay has enabled (`apns`, `fcm`, `webpush`,
    /// ...); `None` when the relay predates the route (it may still accept
    /// a registration).
    pub providers: Option<Vec<String>>,
    /// The relay's VAPID public key (base64url of 65 bytes), when it has
    /// one.
    pub vapid_key: Option<String>,
}

/// The settings of 5.8 (the relay credential is never here).
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct Settings {
    /// The relay URL, redacted.
    pub relay_url_redacted: Option<String>,
    /// The sync URL, redacted.
    pub sync_url_redacted: Option<String>,
    /// Terminal theme.
    pub theme: String,
    /// Font size (points).
    pub font_size: f32,
    /// Block cursor.
    pub cursor_block: bool,
    /// The key row.
    pub key_row: Vec<KeyRowItem>,
    /// Hide content in the app switcher and screenshots.
    pub secure_screen: bool,
    /// App lock.
    pub app_lock: bool,
    /// App lock timeout (s).
    pub app_lock_after_s: u32,
    /// Notification details on the lock screen.
    pub lockscreen_details: bool,
    /// Clear copied text after 2 minutes.
    pub clipboard_clear: bool,
    /// Programs' clipboard writes.
    pub osc52: Osc52Policy,
    /// Notifications on.
    pub push_enabled: bool,
    /// This device's name.
    pub device_name: String,
    /// "Read new output" (14.4): the shell has the screen reader announce
    /// new output (`TerminalSession::visible_text`); off by default.
    pub read_new_output: bool,
}

/// A push provider (8.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum PushProvider {
    /// APNs.
    Apns,
    /// FCM.
    Fcm,
    /// Web Push (UnifiedPush with RFC 8291).
    WebPush,
    /// Plain RFC 8030 (tests).
    UnifiedPush,
    /// The relay's test provider.
    Fake,
}

/// A push token from the shell (8.2).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct PushRegistration {
    /// Provider.
    pub provider: PushProvider,
    /// Token.
    pub token: String,
}

/// The Web Push public keys (8.4), base64url.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct WebPushKeys {
    /// The 65-byte P-256 point.
    pub p256dh: String,
    /// The 16-byte auth secret.
    pub auth: String,
}

/// What `renew_tickets` did (7.4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, uniffi::Record)]
pub struct RenewReport {
    /// Renewed.
    pub renewed: u32,
    /// Failed.
    pub failed: u32,
    /// Already expired.
    pub expired: u32,
}

/// Theme sync status (10).
#[derive(Clone, Debug, Default, PartialEq, Eq, uniffi::Record)]
pub struct SyncInfo {
    /// Joined.
    pub joined: bool,
    /// The last round (ms).
    pub last_round_ms: Option<u64>,
    /// Synced themes.
    pub themes: u32,
    /// The last error (a fixed text).
    pub error: Option<String>,
}

/// Log levels of `CoreEvents::on_log`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum LogLevel {
    /// Error.
    Error,
    /// Warning.
    Warn,
    /// Information.
    Info,
    /// Debug.
    Debug,
}

/// An agent session's state (9).
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum AgentState {
    /// Working.
    Working,
    /// Waiting for input.
    Waiting,
    /// Needs attention.
    Attention,
    /// Finished.
    Finished,
    /// Ended.
    Ended,
    /// Unknown.
    Unknown,
}

/// Which part of the agents list a session belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum AgentGroup {
    /// A program runs the agent now: listed first, newest first.
    Running,
    /// The agent stopped: listed after the running ones, newest first.
    Recent,
    /// The host's agents plugin does not tell whether agents run (an
    /// older plugin): every session in one list, in the plugin's order.
    All,
}

/// One agent session.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct AgentSession {
    /// Id.
    pub id: String,
    /// The agent.
    pub agent: String,
    /// Title.
    pub title: String,
    /// Working directory.
    pub cwd: String,
    /// State.
    pub state: AgentState,
    /// Read-only.
    pub read_only: bool,
    /// Last update (ms).
    pub updated_ms: u64,
    /// Where it is listed (sessions come running first, then recent).
    pub group: AgentGroup,
    /// Running outside the host's sessions (another terminal): shown
    /// with `pid`, never resumed while it runs.
    pub outside: bool,
    /// The process id of an agent running outside, when known.
    pub pid: Option<u32>,
    /// The name of the session the agent runs in (sanitised).
    pub session_name: Option<String>,
    /// The tab of that session it runs in, counted from 1.
    pub tab: Option<u32>,
}

/// A transcript entry's kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum TranscriptKind {
    /// Text.
    Text,
    /// A tool call.
    ToolCall,
    /// A tool result.
    ToolResult,
    /// Thinking.
    Thinking,
}

/// One transcript entry.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct TranscriptEntry {
    /// Role.
    pub role: String,
    /// Kind.
    pub kind: TranscriptKind,
    /// Text (sanitised).
    pub text: String,
    /// Time (ms).
    pub time_ms: u64,
}

/// A pending permission request (9).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct PermissionRequest {
    /// Id.
    pub id: String,
    /// The agent session.
    pub agent_session: String,
    /// The tool.
    pub tool: String,
    /// Its input, summarised.
    pub input_summary: String,
    /// Expiry (ms).
    pub expires_ms: u64,
    /// Whether this device may answer (admin).
    pub can_answer: bool,
}

/// How a permission request ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum PermissionOutcome {
    /// Allowed.
    Allow,
    /// Denied.
    Deny,
    /// Timed out.
    Timeout,
    /// No admin watcher.
    NoWatcher,
    /// Anything else.
    Other,
}

/// Where the app was (5.9).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct LastView {
    /// Host.
    pub host: String,
    /// Session.
    pub session: String,
    /// Pane.
    pub pane: Option<u64>,
}
