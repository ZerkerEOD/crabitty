//! The plugin seam of the core (`docs/specs/plugins.md` section 9, ADR
//! 0127). No WebAssembly runtime and no plugin code lives here: the core
//! only defines what it offers to, and accepts from, a plugin host.
//!
//! - The shell creates the host (crate `crates/plugin-host`, which links
//!   the runtime) **after its first frame** and hands it to the process as a
//!   [`PluginBridge`] ([`crate::instance::ProcessState::set_plugin_bridge`]).
//!   The launcher never links the host; neither does this crate.
//! - The UI thread calls the bridge only through non-blocking methods: each
//!   one enqueues work for the host's threads and returns.
//! - The host answers with [`PluginRequest`]s, drained on the UI thread
//!   after a wake ([`PluginBridge::take_requests`]). The window turns them
//!   into notifications, status segments, prompts, panels and panes.
//! - Plugin threads read panes only through [`PaneAccess`], which the core
//!   implements with the same batched, bounded lock holds as search
//!   (daily-driver spec 5.2): a plugin can never hold a pane lock or block
//!   the UI thread.

use std::sync::Arc;

use crabitty_config::ActionRef;

use crate::action::{ActionError, Entry};
use crate::host::ConfirmRequest;
use crate::layout::{PaneId, TabId, WindowId};

pub mod windows;

/// What the core hands the host when it starts.
pub struct BridgeStart {
    /// Wakes the UI thread when requests are queued.
    pub waker: Arc<dyn crate::Waker>,
    /// Read access to panes for plugin threads.
    pub panes: Arc<dyn PaneAccess>,
    /// The audit seam (daily-driver spec 20): finished commands, with gap
    /// markers when nobody was attached.
    pub commands: Arc<crate::events::CommandLog>,
}

impl std::fmt::Debug for BridgeStart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BridgeStart").finish_non_exhaustive()
    }
}

/// Why the host did not start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BridgeError {
    /// Called before the first frame was presented (plugins spec 4.1).
    BeforeFirstFrame,
    /// `plugins.enabled = false`.
    Disabled,
    /// Anything else (shown once in a banner).
    Other(String),
}

impl std::fmt::Display for BridgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BeforeFirstFrame => f.write_str("plugins cannot start before the first frame"),
            Self::Disabled => f.write_str("plugins are disabled"),
            Self::Other(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for BridgeError {}

/// What a plugin is told when the folder it asked a pane to start in is
/// refused (followed by the folder).
pub const PANE_FOLDER_RULE: &str = "the folder must be an absolute path of a folder that exists";

/// What a plugin is told when what it asked to open went into a new
/// window: the window opens, and no pane id can be given yet. A plugin
/// that comes with the terminal knows this answer by this text.
pub const OPENED_IN_NEW_WINDOW: &str = "opened in a new window, whose pane id is not known yet";

/// Longest folder named in a refusal, in characters.
const PANE_FOLDER_SHOWN: usize = 512;

/// Why no pane opened for a [`PluginRequest::OpenPane`]: what the
/// plugin's call is told.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaneOpenError {
    /// The request cannot be carried out as asked: the folder is not an
    /// absolute path of a folder that exists. The call fails `invalid`.
    Invalid(String),
    /// Anything else, with the window's reason. The call fails `other`.
    Other(String),
}

impl PaneOpenError {
    /// The refusal of `folder`: [`PANE_FOLDER_RULE`], then the folder
    /// without control characters, cut to 512 characters.
    #[must_use]
    pub fn folder(folder: &str) -> Self {
        let shown: String = folder
            .chars()
            .filter(|c| !c.is_control())
            .take(PANE_FOLDER_SHOWN)
            .collect();
        Self::Invalid(format!("{PANE_FOLDER_RULE}: {shown}"))
    }

    /// The reason, as text.
    #[must_use]
    pub fn text(&self) -> &str {
        match self {
            Self::Invalid(m) | Self::Other(m) => m,
        }
    }
}

impl std::fmt::Display for PaneOpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.text())
    }
}

impl std::error::Error for PaneOpenError {}

/// Whether `folder` is written as an absolute path on Linux, macOS or
/// Windows (`/x`, `C:\x`, `C:/x`, `\\server\share`), whichever system this
/// process runs on: a folder of another computer is checked there, but it
/// must at least name a place from the root.
#[must_use]
pub fn folder_is_absolute_anywhere(folder: &str) -> bool {
    let b = folder.as_bytes();
    folder.starts_with('/')
        || folder.starts_with("\\\\")
        || (b.len() >= 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && matches!(b[2], b'\\' | b'/'))
}

/// The plugin host as the UI thread sees it. Every method returns at once.
pub trait PluginBridge: Send {
    /// Starts the host: reads the manifest index on a worker thread, then
    /// publishes contributions and activates `onStartupFinished` plugins by
    /// priority band. Must fail with [`BridgeError::BeforeFirstFrame`]
    /// unless [`crate::trace::first_frame_presented`].
    fn start(&mut self, start: BridgeStart) -> Result<(), BridgeError>;

    /// The current contributions (cheap: an `Arc` clone). Changes are
    /// announced with [`PluginRequest::ContributionsChanged`].
    fn contributions(&self) -> Arc<Contributions>;

    /// Runs a plugin action (activating the plugin first if needed).
    /// Errors only for an unknown or disabled plugin; the outcome of the
    /// call itself arrives later (a failing action is shown as a banner).
    fn run_action(&mut self, action: &ActionRef, context: Invocation) -> Result<(), ActionError>;

    /// The user answered a plugin's prompt or used its panel.
    fn ui_event(&mut self, plugin: &str, event: UiEvent);

    /// Something happened in the terminal. Never blocks: the host drops
    /// events nobody subscribed to and counts losses.
    fn core_event(&mut self, event: CoreEvent);

    /// Enables or disables a plugin live: disabling deactivates it, removes
    /// its contributions and closes its panels and prompts (owner spec
    /// 5.6).
    fn set_enabled(&mut self, plugin: &str, enabled: bool);

    /// Requests queued for the UI thread, oldest first.
    fn take_requests(&mut self) -> Vec<PluginRequest>;

    /// Deactivates every plugin (bounded by the call deadline) and stops
    /// the host's threads. Called before the process exits.
    fn shutdown(&mut self);

    /// The `[plugins]` settings and the `[plugin."<id>"]` tables, right
    /// after [`start`](Self::start) and after every reload that changed
    /// them (live limits, `settings.get-all`, the `settings` event). The
    /// core itself turns changes of `plugins.disabled` into
    /// [`set_enabled`](Self::set_enabled) calls and `plugins.enabled =
    /// false` into [`shutdown`](Self::shutdown). Default: ignored.
    fn configure(&mut self, config: &PluginsConfig) {
        let _ = config;
    }

    /// The outcome of a [`PluginRequest::SendText`] that carried a reply
    /// token: `Ok` once the bytes went to the pane, else why nothing was
    /// written. Default: ignored.
    fn text_sent(&mut self, token: u64, result: Result<(), String>) {
        let _ = (token, result);
    }

    /// The answer to [`PluginRequest::OpenPane`]: the pane that opened, or
    /// why none did ([`PaneOpenError::Invalid`] for a folder that is not
    /// an absolute path of a folder that exists). Default: ignored.
    fn pane_opened(&mut self, plugin: &str, token: u64, result: Result<PaneId, PaneOpenError>) {
        let _ = (plugin, token, result);
    }

    /// The calls about windows plugins made since the last drain (plugin
    /// API 1.2), each checked by the host: the plugin, the reply token and
    /// the call. They are no [`PluginRequest`]s: only a shell with windows
    /// can carry them out. Default: none.
    fn take_window_calls(&mut self) -> Vec<(String, u64, windows::WindowCall)> {
        Vec::new()
    }

    /// The answer to a call of [`PluginBridge::take_window_calls`], and to
    /// a [`PluginRequest::OpenPane`] that asked for a new window. Default:
    /// ignored.
    fn window_reply(
        &mut self,
        plugin: &str,
        token: u64,
        result: Result<windows::WindowAnswer, windows::WindowError>,
    ) {
        let _ = (plugin, token, result);
    }

    /// Something happened to a window. Never blocks. Default: ignored.
    fn window_event(&mut self, event: windows::WindowEvent) {
        let _ = event;
    }

    /// A window asks a plugin's view (plugin API 1.3, spec 25.2): `id` is
    /// unique in the process. `Some` is the answer given at once; `None`
    /// means it arrives later as [`PluginRequest::ViewAnswer`] with the same
    /// `id`. A [`ViewRequest::Closed`](crate::views::ViewRequest::Closed)
    /// is a notification and never answered. Default: "not available", at
    /// once.
    fn view_request(
        &self,
        plugin: &str,
        view: &str,
        id: u64,
        request: crate::views::ViewRequest,
    ) -> Option<crate::views::ViewAnswer> {
        let _ = (plugin, view, id);
        view_failure(&request, VIEWS_NOT_HERE)
    }

    /// The grants file changed in this process (the plugins page revoked
    /// or granted something): the host re-reads it now; a running plugin
    /// whose grants changed restarts with the new set (spec 7.2). Changes
    /// the tool makes from outside reach the host through its stamp check.
    /// Default: ignored.
    fn grants_changed(&mut self) {}

    /// The last lines of a plugin's own log, oldest first (the plugins
    /// page). Default: none.
    fn log_tail(&self, plugin: &str) -> Vec<String> {
        let _ = plugin;
        Vec::new()
    }

    /// "Restart" or "Enable again" after a plugin stopped (spec 4.7):
    /// clears its failure count and starts it again when it starts at
    /// start-up. Default: ignored.
    fn resume(&mut self, plugin: &str) {
        let _ = plugin;
    }

    /// The UI thread has had no input for [`UI_IDLE`] (sent at most once
    /// per window after its first frame): the host starts the `idle`
    /// priority band (spec 4.1). Default: ignored.
    fn ui_idle(&mut self) {}

    // ------------------------------------------------ API 1.1 (remote-sessions spec 16)

    /// A program ran `<launcher> hook <plugin> <hook> …` (remote-sessions
    /// spec 16.3; session daemon only). The answer goes to `reply`, at the
    /// latest when the hook's declared timeout ends; dropping it is "no
    /// decision". Default: no decision at once.
    fn hook(&mut self, call: HookRequest, reply: HookReplier) {
        let _ = call;
        reply.send(None);
    }

    /// A client opens a plugin channel (spec 6.12; session daemon only).
    /// `Err` refuses it at once (no such plugin or served channel, a
    /// read-only client on a channel that is not `observe`, a limit); after
    /// `Ok` the host answers with [`RemoteRequest::ChannelOpened`] or
    /// [`RemoteRequest::ChannelClosed`]. Default: refused.
    fn channel_open(&mut self, open: ChannelOpen) -> Result<(), String> {
        let _ = open;
        Err("plugins are not available in this process".into())
    }

    /// A message on an open channel from its client (already dropped by
    /// the caller when the client is read-only). Default: ignored.
    fn channel_data(&mut self, chan: u64, bytes: Vec<u8>) {
        let _ = (chan, bytes);
    }

    /// The client closed a channel or went away. Default: ignored.
    fn channel_close(&mut self, chan: u64) {
        let _ = chan;
    }

    /// [`channel_close`](Self::channel_close) with why it ended, for the
    /// plugin's `closed` handler: [`ChannelEnd::Detached`] when the
    /// client detached or was lost (a closed session window, a dropped
    /// connection). Default: [`channel_close`](Self::channel_close),
    /// which reports `normal`.
    fn channel_ended(&mut self, chan: u64, reason: ChannelEnd) {
        let _ = reason;
        self.channel_close(chan);
    }

    /// [`channel_ended`](Self::channel_ended) of a channel to a host
    /// ([`RemoteRequest::OpenHostChannel`]) with why, in one cleaned
    /// sentence for the opening plugin's log (it could not be reached, the
    /// daemon refused it, the connection was lost). Default:
    /// [`channel_ended`](Self::channel_ended).
    fn channel_failed(&mut self, chan: u64, reason: ChannelEnd, why: &str) {
        let _ = why;
        self.channel_ended(chan, reason);
    }

    /// [`channel_failed`](Self::channel_failed) with why as a kind too,
    /// when the connector knows one (plugin API 1.6,
    /// `channels4.close-kind`). Default:
    /// [`channel_failed`](Self::channel_failed), the kind dropped.
    fn channel_failed_kind(
        &mut self,
        chan: u64,
        reason: ChannelEnd,
        why: &str,
        kind: Option<ReachKind>,
    ) {
        let _ = kind;
        self.channel_failed(chan, reason, why);
    }

    /// What the terminal knows about the connection of a pane opened for a
    /// plugin with ssh facts ([`PluginRequest::OpenSsh`], or a contributed
    /// profile with them): told by the window or the session daemon when
    /// such a pane opens and again when its marks change (plugin API 1.6,
    /// `capture2-guest.on-pane-via`). The host keeps it until the pane
    /// closes and gives it to every plugin that captures output. Default:
    /// ignored.
    fn pane_via(&mut self, via: PaneVia) {
        let _ = via;
    }

    /// A pane opened with command marks for `plugin`
    /// ([`PluginRequest::OpenSsh`]) ended within seconds with an error
    /// and no mark (plugin API 1.6, `terminal3-guest.on-ssh-marks-failed`;
    /// delivered to `plugin` only). Default: ignored.
    fn ssh_marks_failed(&mut self, plugin: &str, pane: PaneId, alias: &str) {
        let _ = (plugin, pane, alias);
    }

    /// Bus events (spec 12) for plugins subscribed through `events2`, and
    /// for `onEvent:<pattern>` activation. Default: ignored.
    fn bus_events(&mut self, events: &[BusEvent]) {
        let _ = events;
    }

    /// A session was created or a client attached to one (activation event
    /// `onSession`; session daemon only). Default: ignored.
    fn session_activity(&mut self, session: u64) {
        let _ = session;
    }

    /// A command started (OSC 133 C) in a pane, with its command line: the
    /// `terminal2` kind `command-started`. Default: ignored.
    fn command_started(&mut self, start: CommandStart) {
        let _ = start;
    }

    /// Requests of the API 1.1 interfaces for the process (channel traffic
    /// and plugin-raised bus events), oldest first, drained like
    /// [`take_requests`](Self::take_requests) after a wake. Default: none.
    fn take_remote_requests(&mut self) -> Vec<RemoteRequest> {
        Vec::new()
    }

    /// The notification channel kinds plugins provide (spec 14.1), as a
    /// handle the delivery workers call from their own threads. Default:
    /// none.
    fn notify_kinds(&self) -> Option<Arc<dyn NotifyKinds>> {
        None
    }
}

/// A hook call for a plugin (remote-sessions spec 16.3). Everything in it
/// came from the program that ran the hook and is untrusted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookRequest {
    /// The plugin's id.
    pub plugin: String,
    /// The hook's name (the hook command's first argument after the id).
    pub hook: String,
    /// The remaining arguments (at most 16 of at most 4 KiB).
    pub args: Vec<String>,
    /// Standard input of the hook program (at most 1 MiB).
    pub payload: Vec<u8>,
    /// The pane the program names (`<P>_PANE`).
    pub pane: Option<PaneId>,
    /// The daemon found the calling process below that pane's shell.
    pub verified: bool,
}

/// Where a hook's answer goes. Dropping it without [`send`](Self::send)
/// is "no decision" (fail open).
pub struct HookReplier(Box<dyn FnOnce(Option<Vec<u8>>) + Send>);

impl HookReplier {
    /// Wraps the function that delivers the answer.
    pub fn new(f: impl FnOnce(Option<Vec<u8>>) + Send + 'static) -> Self {
        Self(Box::new(f))
    }

    /// Delivers the answer (`None`: no decision).
    pub fn send(self, reply: Option<Vec<u8>>) {
        (self.0)(reply);
    }
}

impl std::fmt::Debug for HookReplier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HookReplier")
    }
}

/// A client opens a plugin channel (remote-sessions spec 6.12).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelOpen {
    /// The channel's id (chosen by the daemon, unique while open).
    pub chan: u64,
    /// The client's id on the daemon.
    pub client: u64,
    /// The client is read-only on its session.
    pub read_only: bool,
    /// The client is an admin peer (mobile spec 9, 18.3: the agents plugin
    /// accepts permission answers only from admins). The local window is
    /// admin; the daemon passes `PeerInfo.admin` (AGENTADM).
    pub admin: bool,
    /// The daemon plugin serving it.
    pub plugin: String,
    /// The channel's declared name.
    pub name: String,
    /// What kind of connection the client came over (a served channel's
    /// `peers` admits some kinds only). A window's own opens are
    /// [`ChannelPeer::Local`].
    pub peer: ChannelPeer,
}

/// The kind of connection a channel's client came over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelPeer {
    /// The machine's own socket, the same account.
    Local,
    /// Through the SSH bridge.
    Ssh,
    /// A paired device (TLS or the broker).
    Device,
    /// Another account the owner shares sessions with: never listed in
    /// `peers`, and without plugin channels at all.
    Shared,
}

/// Why a channel closed (the `channels-guest.close-reason` cases).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelEnd {
    /// The other side closed it.
    Normal,
    /// Refused when opened.
    Refused,
    /// Not opened because the plugin that serves it is switched off,
    /// suspended or could not be started: a rule did not refuse it, there
    /// is nobody to answer. A plugin hears it as a refusal.
    NotRunning,
    /// The plugin's instance stopped.
    PluginGone,
    /// A limit (credit, size, count).
    Limit,
    /// The client detached or was lost.
    Detached,
}

/// Why a channel to a host closed or could not be opened, as a kind (plugin
/// API 1.6, `channels4.reach-kind`). The names (`as_str`) are those of the
/// plugin API and of the session transport's own kind: the connector
/// converts by name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReachKind {
    /// The host did not answer, refused, is not known by name, or the time
    /// ran out.
    Offline,
    /// The host wants a sign-in that is not given without asking.
    NeedsSignIn,
    /// The host's key is not known yet.
    HostKeyUnknown,
    /// The host's key is not the one known for it.
    HostKeyChanged,
    /// The terminal's program is not installed there.
    NoProgram,
    /// The terminal there is too old.
    TooOld,
    /// The daemon there does not run the serving plugin.
    NoPlugin,
    /// The daemon there refused the channel.
    Refused,
    /// Anything else.
    Other,
}

impl ReachKind {
    /// Every kind, in the plugin API's order.
    pub const ALL: [Self; 9] = [
        Self::Offline,
        Self::NeedsSignIn,
        Self::HostKeyUnknown,
        Self::HostKeyChanged,
        Self::NoProgram,
        Self::TooOld,
        Self::NoPlugin,
        Self::Refused,
        Self::Other,
    ];

    /// The plugin API's name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Offline => "offline",
            Self::NeedsSignIn => "needs-sign-in",
            Self::HostKeyUnknown => "host-key-unknown",
            Self::HostKeyChanged => "host-key-changed",
            Self::NoProgram => "no-program",
            Self::TooOld => "too-old",
            Self::NoPlugin => "no-plugin",
            Self::Refused => "refused",
            Self::Other => "other",
        }
    }

    /// The kind with this name.
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == name)
    }
}

/// What the terminal knows about the connection of one pane
/// ([`PluginBridge::pane_via`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneVia {
    /// The pane.
    pub pane: PaneId,
    /// The connection as the plugin asked for it, checked and cleaned.
    pub launch: crate::remote_launch::RemoteLaunch,
    /// What became of the command marks.
    pub marks: crate::remote_launch::ViaMarks,
}

/// What the API 1.1 interfaces ask of the process
/// ([`PluginBridge::take_remote_requests`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteRequest {
    /// The plugin accepted a channel a client opened.
    ChannelOpened {
        /// Channel.
        chan: u64,
    },
    /// A message for the channel's client (at most 64 KiB; plugin output,
    /// untrusted for the client).
    ChannelData {
        /// Channel.
        chan: u64,
        /// Bytes.
        bytes: Vec<u8>,
    },
    /// The channel is closed on the plugin's side.
    ChannelClosed {
        /// Channel.
        chan: u64,
        /// Why.
        reason: ChannelEnd,
    },
    /// A GUI plugin opens a daemon plugin's channel in an attached session
    /// (`channels.open`, already checked against its manifest): the core
    /// opens it through the session's link and reports back with
    /// [`PluginBridge::channel_data`] and
    /// [`PluginBridge::channel_close`]; the host delivers `opened` with the
    /// first [`RemoteRequest::ChannelOpened`] the core echoes.
    OpenRemoteChannel {
        /// The channel id the GUI plugin got.
        chan: u64,
        /// The opening plugin.
        opener: String,
        /// Session (`sessions.list-sessions` id).
        session: u64,
        /// The daemon plugin.
        plugin: String,
        /// Channel name.
        name: String,
    },
    /// A GUI plugin opens a daemon plugin's channel on a connection that
    /// attaches no session (`channels3.open-host`, already checked against
    /// its manifest, the alias against the SSH alias rule, and the
    /// instance's generation): the process opens it through the session
    /// connector and reports back as for
    /// [`RemoteRequest::OpenRemoteChannel`], a failure with
    /// [`PluginBridge::channel_failed`].
    OpenHostChannel {
        /// The channel id the GUI plugin got.
        chan: u64,
        /// The opening plugin.
        opener: String,
        /// SSH alias as the plugin gave it; `None`: the local daemon.
        host: Option<String>,
        /// The daemon plugin.
        plugin: String,
        /// Channel name.
        name: String,
        /// `channels4.open-host-quiet` (plugin API 1.6): no question to
        /// the person (no password, passphrase or host key window), and
        /// the open is given up after this many milliseconds (1000 to
        /// 30000). `None`: an ordinary open.
        quiet: Option<u32>,
    },
    /// A plugin raised a bus event (`events2.emit`): the core raises it on
    /// its bus. The data's every field is marked untrusted.
    Emit {
        /// Plugin id (the event's `origin` is `plugin:<id>`).
        plugin: String,
        /// Event id (ULID).
        id: String,
        /// Type `plugin:<id>/<name>`.
        event_type: String,
        /// The JSON object the plugin gave (at most 4 KiB, validated).
        data_json: String,
        /// Wall clock, ms since the Unix epoch.
        time_ms: u64,
    },
}

/// A bus event as plugins receive it (`events2-guest.bus-event`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BusEvent {
    /// Id (ULID).
    pub id: String,
    /// Type (`command.finished`, `plugin:<id>/<name>`).
    pub event_type: String,
    /// Wall clock, ms since the Unix epoch.
    pub time_ms: u64,
    /// `daemon`, `client`, `relay` or `plugin:<id>`.
    pub origin: String,
    /// The spec 12.1 envelope (at most 64 KiB).
    pub envelope_json: String,
}

/// A command started (OSC 133 C) in a pane (`terminal2` kind
/// `command-started`). Program-side data, untrusted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandStart {
    /// Window (in the daemon: the session).
    pub window: WindowId,
    /// Tab.
    pub tab: TabId,
    /// Pane.
    pub pane: PaneId,
    /// The command line between OSC 133 B and C (at most 4 KiB).
    pub command_line: Option<String>,
    /// OSC 7 directory.
    pub cwd: Option<String>,
    /// Wall clock at C.
    pub started_at: std::time::SystemTime,
    /// Who and where (API 1.3 capture `begin`).
    pub facts: crate::instance::CommandFacts,
}

/// A command was seen running with other rights (API 1.3 capture
/// `elevated`). A claim from the system's process table: logged and shown
/// only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandElevated {
    /// The command ([`crate::instance::CommandFacts::capture`]).
    pub capture: u64,
    /// Its pane.
    pub pane: PaneId,
    /// `root`, `user:<name>`, `requested` or `root-shell`.
    pub how: String,
    /// The program that changed the user, when known.
    pub by: Option<String>,
}

/// One capture event of a command (API 1.3 `capture-guest`). `Begin`,
/// `Elevated` and `End` are queued in the process's command log
/// ([`crate::events::CommandLog::push_capture`]) in the order they
/// happened; the host turns them into `on-capture-events` for plugins that
/// hold `terminal.commands`. The others carry output and come from a
/// pane's capture ([`crate::capture::PaneCapture::take`]), for plugins
/// that hold `terminal.capture` and asked for it. Output is program data:
/// untrusted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureEvent {
    /// A command started (its capture id is in `facts`).
    Begin(Box<CommandStart>),
    /// It was seen running with other rights (each stronger mark once).
    Elevated(CommandElevated),
    /// It ended: finished, superseded or with its pane.
    End(Box<crate::instance::CommandRecord>),
    /// Output bytes of a command or a slice, at most
    /// [`crate::capture::MAX_DATA_BYTES`].
    Data {
        /// The command or slice.
        capture: u64,
        /// Its pane.
        pane: PaneId,
        /// Milliseconds since its output started.
        ms: u32,
        /// The bytes as the program wrote them.
        bytes: Vec<u8>,
    },
    /// Bytes not kept between head and tail.
    Cut {
        /// The command or slice.
        capture: u64,
        /// Its pane.
        pane: PaneId,
        /// How many.
        skipped: u64,
        /// The colour state where what follows starts (at most
        /// [`crate::capture::MAX_SGR_BYTES`]).
        sgr: Vec<u8>,
    },
    /// A full-screen program ran and was kept as a marker.
    Fullscreen {
        /// The command or slice.
        capture: u64,
        /// Its pane.
        pane: PaneId,
        /// How long.
        ms: u64,
        /// How many bytes it wrote.
        bytes: u64,
    },
    /// The pane's size changed.
    Resize {
        /// The command or slice.
        capture: u64,
        /// Its pane.
        pane: PaneId,
        /// Columns.
        cols: u16,
        /// Rows.
        rows: u16,
    },
    /// A slice of a pane without shell integration opened.
    Slice {
        /// Its id (from the capture id counter).
        capture: u64,
        /// Its pane.
        pane: PaneId,
        /// When its output started.
        started: std::time::SystemTime,
        /// Columns.
        cols: u16,
        /// Rows.
        rows: u16,
    },
    /// A slice closed.
    SliceEnd {
        /// Its id.
        capture: u64,
        /// Its pane.
        pane: PaneId,
        /// When.
        finished: std::time::SystemTime,
        /// Every byte of it, kept or not.
        total: u64,
    },
    /// Output that could not be kept at all: a gap.
    Lost {
        /// The pane.
        pane: PaneId,
        /// The command or slice, when known.
        capture: Option<u64>,
        /// How many bytes.
        bytes: u64,
    },
}

/// How a window reaches the session daemon that runs a pane
/// (`sessions3.service-link`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceLink {
    /// This computer's own service, of the account the window runs as.
    ThisService,
    /// A service on another computer (SSH, a paired computer, the broker).
    OtherComputer,
    /// Another account's service on this computer (`attach --of`).
    OtherAccount,
}

/// A session pane in the ids of the service that runs it
/// (`sessions3.service-pane`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServicePane {
    /// The session's id in the service.
    pub session: u64,
    /// The pane's id in the service.
    pub pane: u64,
    /// How the window reaches the service.
    pub link: ServiceLink,
    /// The window is attached read-only.
    pub read_only: bool,
    /// The session mirrors a tmux session the service adopted.
    pub tmux: bool,
}

/// The folder a pane reported, as [`PaneAccess::pane_folder`] answers it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaneFolder {
    /// A folder that exists on this computer, of a pane that runs on it
    /// under this account.
    Here(std::path::PathBuf),
    /// The pane reported none, or it is not known (yet) where it runs.
    Unknown,
    /// The pane runs on another computer or under another account, the
    /// folder it reported names another computer, or there is no such
    /// folder on this one.
    Elsewhere,
}

/// Where a pane runs (`sessions3.place`), as [`PaneAccess::pane_place`]
/// answers it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanePlace {
    /// In this process: a pane of an ordinary window.
    Here,
    /// In a session of a session daemon.
    Session(ServicePane),
    /// A session pane whose ids in the service are not known (yet): the
    /// window's link has not said, or cannot.
    Unknown,
}

/// The ids in the service of a session window's panes, and how the window
/// reaches that service ([`crate::session::SessionLink::service_place`]).
/// Called on plugin threads: it must not block.
pub trait ServicePlace: Send + Sync {
    /// The session's and `pane`'s ids in the service, and the link; `None`
    /// when not known.
    fn place(&self, pane: PaneId) -> Option<(ServiceLink, u64, u64)>;
}

/// A session as plugins see it (`sessions.session-info`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionSnapshot {
    /// Session id.
    pub id: u64,
    /// Name (untrusted).
    pub name: String,
    /// The host's label.
    pub host: String,
    /// Wall clock of creation, ms since the Unix epoch.
    pub created_ms: u64,
    /// Its panes in tab order, parked panes last.
    pub panes: Vec<PaneId>,
    /// Clients attached now.
    pub clients: u32,
}

/// One delivery to a plugin's notification channel kind (spec 14.3).
#[derive(Clone, PartialEq, Eq)]
pub struct NotifyDelivery {
    /// The event's id (the same on every retry).
    pub event_id: String,
    /// The configured channel's name.
    pub channel: String,
    /// Its kind (a `[[channel_kind]]` of some plugin).
    pub kind: String,
    /// `[notify.channel.options]` as a JSON object.
    pub options_json: String,
    /// The channel's secret, resolved by the core (never logged).
    pub secret: Option<String>,
    /// The rendered text.
    pub text: String,
    /// The spec 12.1 envelope.
    pub envelope_json: String,
    /// 1 for the first attempt.
    pub attempt: u32,
    /// The channel's `allow_private` exception: this exact host may
    /// resolve to private addresses for the network broker during this
    /// delivery only (spec 14.1).
    pub allow_private_host: Option<String>,
    /// The channel's own endpoint, admitted for this delivery only even
    /// when the plugin's manifest does not list it (spec 14.1, owner
    /// question 32): one capability string naming exactly one endpoint,
    /// `net:<scheme>://<host>:<port>/*` or `net.connect:<host>:<port>`,
    /// computed by the core from the channel's options.
    pub endpoint_grant: Option<String>,
}

impl std::fmt::Debug for NotifyDelivery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NotifyDelivery")
            .field("event_id", &self.event_id)
            .field("channel", &self.channel)
            .field("kind", &self.kind)
            .field("attempt", &self.attempt)
            .finish_non_exhaustive()
    }
}

/// Why a delivery failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotifyFailure {
    /// Retry with backoff.
    pub retryable: bool,
    /// For the event log (never the secret).
    pub message: String,
}

/// The notification channel kinds of the process's plugins (spec 14.1).
/// Called from delivery worker threads; every call blocks at most about
/// [`NOTIFY_DEADLINE`].
pub trait NotifyKinds: Send + Sync {
    /// Every declared kind with its plugin: (kind, plugin id).
    fn kinds(&self) -> Vec<(String, String)>;
    /// The plugin's `validate` for a kind.
    fn validate(&self, kind: &str, options_json: &str) -> Result<(), String>;
    /// The plugin's `deliver`: the receipt, or why not.
    fn deliver(&self, d: NotifyDelivery) -> Result<Option<String>, NotifyFailure>;
}

/// Deadline of one `notify-channel` call (spec 14.3: 10 s).
pub const NOTIFY_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

/// How long the UI must go without input before the `idle` band starts
/// (spec 4.1: 500 ms, our choice).
pub const UI_IDLE: std::time::Duration = std::time::Duration::from_millis(500);

/// Where an action or event came from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Invocation {
    /// Window.
    pub window: Option<WindowId>,
    /// Focused pane.
    pub pane: Option<PaneId>,
}

/// Everything the enabled plugins contribute, as the UI shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Contributions {
    /// Bumped on every change.
    pub generation: u64,
    /// Palette entries: one per declared action (stubs until activation)
    /// plus dynamic entries, with [`crate::action::Category::Plugin`].
    pub palette: Vec<Entry>,
    /// Default key bindings: (chord, action), merged under the user's
    /// `[keybinds]`; a chord already bound by a built-in or the user is
    /// skipped and reported on the plugin page.
    pub keybinds: Vec<(String, ActionRef)>,
    /// Menu entries.
    pub menus: Vec<MenuContribution>,
    /// Status segments with their current content.
    pub status: Vec<StatusSegment>,
    /// Profiles (`<plugin-id>/<name>`).
    pub profiles: Vec<ProfileContribution>,
    /// One summary per installed plugin (the plugin page and the palette).
    pub plugins: Vec<PluginSummary>,
    /// One detail per installed plugin, in the order of `plugins`: where
    /// and when it starts, its permissions and its parts (the plugins
    /// page).
    pub details: Vec<PluginDetail>,
    /// Settings pages: one per installed plugin that declares
    /// `[[settings]]` (spec 9.5), switched on or off, usable in this
    /// process or not, from the manifest index, before activation.
    pub settings: Vec<PluginSettingsPage>,
    /// URI schemes enabled plugins registered with `onUri:<scheme>`
    /// (lowercase, without the built-in `http`, `https`, `mailto`, `file`,
    /// `ftp`): links with them go to the plugin after the link policy.
    pub uri_schemes: Vec<String>,
}

/// One plugin's settings page (spec 9.5), generated from its manifest's
/// `[[settings]]`; the values live in `[plugin."<id>"]` of the user's
/// config file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginSettingsPage {
    /// Plugin id.
    pub plugin: String,
    /// Plugin name (the page title).
    pub name: String,
    /// The declared settings, in manifest order.
    pub settings: Vec<PluginSetting>,
}

/// One declared setting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginSetting {
    /// Key (`[a-z0-9_]`, at most 32 bytes).
    pub key: String,
    /// Row title.
    pub title: String,
    /// Help text.
    pub description: String,
    /// Type.
    pub kind: PluginSettingKind,
    /// Default, as TOML text of the type (`true`, `5`, `"x"`).
    pub default: String,
}

/// The type of a declared setting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PluginSettingKind {
    /// `true` / `false`.
    Bool,
    /// An integer in `min..=max`.
    Integer {
        /// Minimum.
        min: i64,
        /// Maximum.
        max: i64,
    },
    /// A string.
    String,
    /// One of these values, each with the words the settings card shows
    /// (value, label).
    Choice(Vec<(String, String)>),
    /// A list of strings.
    StringList,
}

impl PluginSetting {
    /// Whether `value` fits this setting's type, range and choices.
    pub fn accepts(&self, value: &PluginValue) -> bool {
        match (&self.kind, value) {
            (PluginSettingKind::Bool, PluginValue::Bool(_)) => true,
            (PluginSettingKind::Integer { min, max }, PluginValue::Integer(i)) => {
                (*min..=*max).contains(i)
            }
            (PluginSettingKind::String, PluginValue::String(_)) => true,
            (PluginSettingKind::Choice(c), PluginValue::String(s)) => c.iter().any(|(v, _)| v == s),
            (PluginSettingKind::StringList, PluginValue::StringList(_)) => true,
            _ => false,
        }
    }

    /// The declared default as a value (`None` when the manifest's text
    /// does not parse as the type; the host's manifest check prevents it).
    pub fn default_value(&self) -> Option<PluginValue> {
        PluginValue::parse_toml_text(&self.default).filter(|v| self.accepts(v))
    }
}

pub use crabitty_config::plugin::{PluginTable, PluginValue};

/// A plugin's settings in force: every declared key with the value from
/// `[plugin."<id>"]` when it fits the declaration, else the default; and
/// one problem line per value that did not fit (shown on the plugin's page;
/// keys the manifest does not declare are kept in the file and ignored).
/// This is what `settings.get-all` returns to the plugin.
pub fn effective_settings(
    page: &PluginSettingsPage,
    table: Option<&PluginTable>,
) -> (Vec<(String, PluginValue)>, Vec<String>) {
    let mut values = Vec::with_capacity(page.settings.len());
    let mut problems = Vec::new();
    for s in &page.settings {
        let configured = table.and_then(|t| t.get(&s.key));
        let value = match configured {
            Some(v) if s.accepts(v) => Some(v.clone()),
            Some(v) => {
                problems.push(format!(
                    "{}: {} does not fit; using the default",
                    s.key,
                    v.to_toml_text()
                ));
                s.default_value()
            }
            None => s.default_value(),
        };
        if let Some(v) = value {
            values.push((s.key.clone(), v));
        }
    }
    (values, problems)
}

/// The `[plugins]` settings and every `[plugin."<id>"]` table, as the core
/// hands them to the host at start and after every reload
/// ([`PluginBridge::configure`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PluginsConfig {
    /// `[plugins]`.
    pub plugins: crabitty_config::model::Plugins,
    /// `[plugin."<id>"]` tables.
    pub tables: std::collections::BTreeMap<String, PluginTable>,
}

impl PluginsConfig {
    /// From a configuration.
    pub fn of(config: &crabitty_config::Config) -> Self {
        Self {
            plugins: config.plugins.clone(),
            tables: config.plugin.clone(),
        }
    }
}

/// A reload applied to a running host, the same step in the window
/// process and in the session daemon: every id that
/// left `plugins.disabled` is switched on, every id that joined it is
/// switched off (each once, in id order), then the host gets `after`
/// ([`PluginBridge::configure`]). Calls exactly these, also when nothing
/// changed: the caller decides whether a reload changed anything, and
/// whether a host runs at all (`plugins.enabled`).
pub fn apply_reload(bridge: &mut dyn PluginBridge, before: &PluginsConfig, after: &PluginsConfig) {
    use std::collections::BTreeSet;
    let was: BTreeSet<&str> = before.plugins.disabled.iter().map(String::as_str).collect();
    let now: BTreeSet<&str> = after.plugins.disabled.iter().map(String::as_str).collect();
    for id in was.difference(&now) {
        bridge.set_enabled(id, true);
    }
    for id in now.difference(&was) {
        bridge.set_enabled(id, false);
    }
    bridge.configure(after);
}

/// Creates the plugin host. The GUI executable installs one with
/// [`set_bridge_factory`] before its first window; the core calls it after
/// the first frame was presented, only when `plugins.enabled` is true, so
/// no plugin crate is touched before then (plugins spec 4.1). A process
/// without a factory (tests, the launcher) never runs plugins.
pub trait BridgeFactory: Send + Sync {
    /// A host for this process, not started.
    fn create(&self, config: &PluginsConfig) -> Box<dyn PluginBridge>;
}

static FACTORY: std::sync::Mutex<Option<Arc<dyn BridgeFactory>>> = std::sync::Mutex::new(None);

/// Installs the process's [`BridgeFactory`] (replacing any earlier one).
pub fn set_bridge_factory(factory: Arc<dyn BridgeFactory>) {
    *FACTORY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(factory);
}

/// The installed [`BridgeFactory`], if any.
pub fn bridge_factory() -> Option<Arc<dyn BridgeFactory>> {
    FACTORY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Where the plugin store lives: the application's directories, resolved
/// in one place for the GUI, the tool and the store (plugins spec 7.6).
pub use crabitty_config::dirs::AppDirs as PluginDirs;

/// Menu location of a contribution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuPlace {
    /// Terminal context menu.
    Context,
    /// Tab menu.
    Tab,
    /// New-tab menu.
    NewTab,
}

/// A contributed menu entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuContribution {
    /// Where.
    pub place: MenuPlace,
    /// Label (the shell appends nothing; the plugin's name is in the
    /// submenu the shell groups plugin entries under).
    pub label: String,
    /// What runs.
    pub action: ActionRef,
    /// Owning plugin.
    pub plugin: String,
}

/// Tone of a status segment or banner.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tone {
    /// Normal.
    #[default]
    Normal,
    /// Accent.
    Accent,
    /// Warning.
    Warning,
    /// Error.
    Error,
}

/// A status segment (renderer-drawn in the chrome; daily-driver spec 20:
/// `ChromeModel` gains status segments).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusSegment {
    /// Owning plugin.
    pub plugin: String,
    /// Item id from the manifest.
    pub item: String,
    /// `None` = every window.
    pub window: Option<WindowId>,
    /// Text (at most 48 characters, sanitised by the host).
    pub text: String,
    /// Tooltip.
    pub tooltip: Option<String>,
    /// Run on click.
    pub action: Option<ActionRef>,
    /// Tone.
    pub tone: Tone,
    /// Right side (else left).
    pub right: bool,
    /// Order within the side.
    pub priority: i16,
    /// The icon the plugin named for the item, when it named one.
    pub icon: Option<StatusIcon>,
    /// The short text shown beside the icon where icons stand for words
    /// (a count, a word or two); `None` shows the icon alone there.
    pub short: Option<String>,
}

/// The icons a plugin may name for a status item: a fixed list, drawn by
/// the renderer. A plugin never supplies a picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StatusIcon {
    /// A check mark.
    Check,
    /// A cross.
    Cross,
    /// A robot's head.
    Robot,
    /// A shield.
    Shield,
    /// A recording dot.
    Record,
    /// A plug.
    Plug,
    /// Two people.
    People,
    /// A padlock.
    Lock,
    /// An attention triangle.
    Alert,
    /// A bell.
    Bell,
    /// A magnifier.
    Search,
    /// A line with a fork: a branch (named through `ui3` only).
    Branch,
}

/// A contributed profile (`docs/specs/plugins.md` 9.4; the
/// `ProfileProvider` seam of daily-driver spec 20).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileContribution {
    /// `<plugin-id>/<name>`, the value of `new_tab:<profile>`.
    pub id: String,
    /// Display name (`<plugin name>: <name>`).
    pub title: String,
    /// Program and arguments (validated by the host against the plugin's
    /// `pane.open:` list; never run through a shell).
    pub argv: Vec<String>,
    /// Starting directory.
    pub cwd: Option<String>,
    /// Extra environment.
    pub env: Vec<(String, String)>,
    /// Theme.
    pub theme: Option<String>,
    /// Palette keywords.
    pub keywords: String,
    /// The connection of a profile contributed with ssh facts (plugin API
    /// 1.6, `profiles2`): `argv` is then its plain form, and a window
    /// that knows the facts opens it as [`PluginRequest::OpenSsh`] opens a
    /// pane.
    pub ssh: Option<crate::remote_launch::RemoteLaunch>,
}

/// Lifecycle state shown on the plugin page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PluginState {
    /// Installed, enabled, not running (stubs only).
    Idle,
    /// Activating.
    Activating,
    /// Running.
    Active,
    /// Disabled by the user.
    Disabled,
    /// Stopped after a trap, timeout or limit; the reason.
    Failed(String),
    /// Will not load (incompatible API, missing dependency, sandbox
    /// unavailable); the reason.
    Unavailable(String),
}

/// One installed plugin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginSummary {
    /// Id.
    pub id: String,
    /// Name.
    pub name: String,
    /// Version.
    pub version: String,
    /// Trust label (`bundled`, `trusted`, ...).
    pub trust: &'static str,
    /// Untrusted badge.
    pub untrusted: bool,
    /// State.
    pub state: PluginState,
    /// A high-risk capability (`scrollback.read`, `pty.write`,
    /// `terminal.commands`) was used in the last 10 seconds: the chrome
    /// shows the indicator (owner spec 5.6).
    pub high_risk_active: bool,
    /// The high-risk capability used last while `high_risk_active`
    /// (`scrollback.read`, ...): the indicator names it.
    pub high_risk_capability: Option<String>,
}

/// What the plugins page says about one installed plugin beside its
/// [`PluginSummary`]: its parts, where it may run, what starts it and the
/// permissions it holds. Built by the host from the manifest, the trust
/// level, the computed grants and the lifecycle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginDetail {
    /// Id.
    pub id: String,
    /// The plugin this one is a part of (its card holds this one): set
    /// only when that plugin is installed with the same trust level and
    /// is not itself a part.
    pub part_of: Option<String>,
    /// Its manifest lets it run in the window's plugin host.
    pub gui: bool,
    /// Its manifest lets it run in the session daemon.
    pub daemon: bool,
    /// What starts it besides start-up, without duplicates, in manifest
    /// order.
    pub starts: Vec<StartWhen>,
    /// Whether, and in which band, it starts at start-up.
    pub at_startup: StartupBand,
    /// An instance of it finished starting in this process.
    pub ran_this_session: bool,
    /// It starts at start-up and its band has not started yet (or it is
    /// stopping and starts again when it has stopped).
    pub startup_pending: bool,
    /// The permissions it holds or is asked for, in manifest order.
    pub permissions: Vec<Permission>,
    /// Problems the host found with it, as sentences.
    pub problems: Vec<String>,
}

/// One thing that starts a plugin (an activation event other than
/// start-up), with nothing a plugin wrote that would be shown except a
/// link scheme.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StartWhen {
    /// One of its commands is used.
    Command,
    /// One of its windows or views is opened.
    View,
    /// A link of this scheme is opened (lowercase).
    Uri(String),
    /// A terminal event of this kind: `commands`, `panes` or `bell`.
    Event(String),
    /// An event of the event bus it listens for.
    BusEvent,
    /// A notification is sent through one of its channel kinds.
    NotifyKind,
    /// A program it works with calls one of its hooks.
    Hook,
    /// Another part of it opens one of its channels.
    Channel,
    /// A session starts or is attached.
    Session,
}

/// Whether, and when, a plugin starts at start-up.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StartupBand {
    /// It does not start at start-up.
    #[default]
    NotAtStartup,
    /// Right after the first frame.
    FirstFrame,
    /// When the window has been idle for a moment after start.
    Idle,
    /// Only on its other events (`on-demand`).
    OnDemand,
}

/// One permission of a plugin, as the plugins page lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Permission {
    /// The capability as the manifest writes it. The page turns it into
    /// a sentence with its own wording and shows the code only in a
    /// tooltip.
    pub capability: String,
    /// How it was given.
    pub how: PermissionHow,
    /// It can be revoked on the page.
    pub revocable: bool,
}

/// How a plugin came to hold a permission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermissionHow {
    /// A bundled plugin's declaration.
    Bundled,
    /// Its declaration (low risk) at another trust level.
    Declared,
    /// The person's consent, stored; when, in milliseconds since the Unix
    /// epoch, if known.
    Stored {
        /// When.
        at_ms: Option<u64>,
    },
    /// It is asked the first time it is used in a session.
    AsksFirst,
    /// Asked and allowed this session.
    AllowedThisSession,
    /// Asked and refused this session.
    RefusedThisSession,
}

/// Something the terminal did, for plugin events and activation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoreEvent {
    /// A pane opened.
    PaneOpened {
        /// Window.
        window: WindowId,
        /// Tab.
        tab: TabId,
        /// Pane.
        pane: PaneId,
    },
    /// A pane closed.
    PaneClosed(PaneId),
    /// Focus moved to a pane.
    PaneFocused(PaneId),
    /// A pane's title changed.
    TitleChanged(PaneId, String),
    /// A pane's OSC 7 directory changed.
    CwdChanged(PaneId, String),
    /// BEL.
    Bell(PaneId),
    /// The configuration was reloaded (plugin settings may have changed).
    ConfigReloaded,
    /// Light/dark appearance changed (`true` = dark).
    Appearance(bool),
    /// A link with a scheme no built-in handles was opened (`onUri:`).
    UriOpened(String),
}

/// What the user did in a plugin's UI (mirrors the WIT `ui-event`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UiEvent {
    /// A confirm prompt was answered.
    Confirmed(u64, bool),
    /// A text prompt was answered.
    Text(u64, String),
    /// A pick prompt was answered (item id).
    Picked(u64, String),
    /// A prompt or file dialog was dismissed.
    Cancelled(u64),
    /// A panel button.
    Button {
        /// Panel.
        panel: String,
        /// Button id.
        button: String,
    },
    /// A list row was activated.
    Row {
        /// Panel.
        panel: String,
        /// Row id.
        row: String,
        /// Row action id (empty for Enter or double-click).
        action: String,
    },
    /// A form was submitted.
    Submitted {
        /// Panel.
        panel: String,
        /// Button id.
        button: String,
        /// Field values.
        values: Vec<(String, String)>,
    },
    /// The user closed a panel.
    PanelClosed(String),
    /// A file dialog answered (prompt id, the chosen path; the host turns
    /// it into a handle for the plugin).
    FileChosen(u64, std::path::PathBuf),
}

/// A request from the host to the UI thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PluginRequest {
    /// Contributions changed: re-read [`PluginBridge::contributions`] and
    /// refresh the palette registry, keymap, menus, status and profiles.
    ContributionsChanged,
    /// A desktop notification through the core's policy and rate limits
    /// (the body ends with "from <plugin name>").
    Notify {
        /// Plugin.
        plugin: String,
        /// Title.
        title: String,
        /// Body.
        body: String,
        /// 0 low, 1 normal, 2 critical.
        urgency: u8,
    },
    /// A yes/no prompt (answered with [`UiEvent::Confirmed`]).
    Confirm {
        /// Plugin.
        plugin: String,
        /// Prompt id.
        prompt: u64,
        /// Window.
        window: Option<WindowId>,
        /// Question.
        request: ConfirmRequest,
    },
    /// A one-line text prompt in the palette's prompt line.
    TextPrompt {
        /// Plugin.
        plugin: String,
        /// Prompt id.
        prompt: u64,
        /// Window.
        window: Option<WindowId>,
        /// Label.
        label: String,
        /// Initial text.
        initial: String,
        /// Do not echo.
        secret: bool,
    },
    /// A pick prompt in the palette: (item id, title, detail, keywords).
    Pick {
        /// Plugin.
        plugin: String,
        /// Prompt id.
        prompt: u64,
        /// Window.
        window: Option<WindowId>,
        /// Items.
        items: Vec<(String, String, Option<String>, String)>,
    },
    /// Close a prompt.
    ClosePrompt {
        /// Plugin.
        plugin: String,
        /// Prompt id.
        prompt: u64,
    },
    /// Open or replace a panel window.
    ShowPanel(PanelModel),
    /// Close a panel window.
    ClosePanel {
        /// Plugin.
        plugin: String,
        /// Panel id.
        panel: String,
    },
    /// Open a plugin's declared view as a tab, or bring its tab to the
    /// front (plugin API 1.3).
    OpenView {
        /// Plugin.
        plugin: String,
        /// View id (declared in the manifest).
        view: String,
        /// The tab's title: the manifest's.
        title: String,
        /// The window named by the plugin (else the focused one).
        window: Option<WindowId>,
        /// Where the view starts.
        start: crate::views::ViewStart,
    },
    /// Close a view's tabs.
    CloseView {
        /// Plugin.
        plugin: String,
        /// View id.
        view: String,
    },
    /// What a view shows changed: its tabs ask again (`source` `None`:
    /// everything, else what shows that source).
    InvalidateView {
        /// Plugin.
        plugin: String,
        /// View id.
        view: String,
        /// The source that changed.
        source: Option<String>,
    },
    /// The plugin's answer to [`PluginBridge::view_request`] `id`, as the
    /// plugin gave it: the window's `crate::views` clamps and cleans it.
    ViewAnswer {
        /// Plugin.
        plugin: String,
        /// View id.
        view: String,
        /// The request's id.
        id: u64,
        /// The answer.
        answer: crate::views::ViewAnswer,
    },
    /// Ask for a file (answered with [`UiEvent::FileChosen`]).
    ChooseFile {
        /// Plugin.
        plugin: String,
        /// Prompt id.
        prompt: u64,
        /// Save (else open).
        save: bool,
        /// Dialog title.
        title: String,
        /// Suggested file name.
        suggested: Option<String>,
    },
    /// Open a pane (validated by the host: profile or allow-listed argv).
    OpenPane {
        /// Plugin.
        plugin: String,
        /// Reply token (the host learns the pane id from the reply).
        token: u64,
        /// Profile.
        profile: Option<String>,
        /// Explicit argv.
        argv: Option<Vec<String>>,
        /// The folder the program starts in. Given, it is used or the
        /// open is refused ([`PaneOpenError::Invalid`]): never another
        /// folder. The window checks it where its panes run.
        cwd: Option<String>,
        /// Window.
        window: Option<WindowId>,
        /// 0 tab, 1 split right, 2 split down, 3 window.
        placement: u8,
        /// The program is the plugin's own (`own-program.open`): `argv[0]`
        /// is a path of this computer. It is never handed to a session
        /// that runs elsewhere (another computer, another account, tmux):
        /// a window showing one opens a new window of this computer for it.
        own: bool,
    },
    /// Open a pane that connects with ssh (`terminal3.open-ssh`, plugin
    /// API 1.6; checked by the host: the capability, the alias, the texts,
    /// marks only for bundled plugins). Answered like
    /// [`PluginRequest::OpenPane`], with [`PluginBridge::pane_opened`] and
    /// the same token. The window or the daemon builds the program and its
    /// arguments.
    OpenSsh {
        /// Plugin.
        plugin: String,
        /// Reply token.
        token: u64,
        /// The connection.
        launch: crate::remote_launch::RemoteLaunch,
        /// Window.
        window: Option<WindowId>,
        /// 0 tab, 1 split right, 2 split down, 3 window.
        placement: u8,
    },
    /// Focus a pane.
    Focus(PaneId),
    /// Type or paste into a pane (`pty.write`, checked by the host).
    SendText {
        /// The plugin that writes (set by the host, never by the plugin).
        plugin: String,
        /// Pane.
        pane: PaneId,
        /// Text (at most 64 KiB).
        text: String,
        /// Paste (bracketed when enabled) rather than typed.
        paste: bool,
        /// The session daemon's host waits for the outcome under this
        /// token (answered with [`PluginBridge::text_sent`]); `None`: the
        /// write is made as it comes and nobody waits.
        reply: Option<u64>,
    },
    /// Put text on the clipboard.
    SetClipboard(String),
    /// A plugin stopped or misbehaved: show a banner with "Restart" and
    /// "Disable" (spec 4.7).
    Problem {
        /// Plugin.
        plugin: String,
        /// What happened, plain text.
        message: String,
    },
    /// A running plugin did not carry out a request (an action it refused
    /// or that failed, an action it does not have, a wrong argument): show
    /// the sentence after the plugin's name. The plugin did not stop.
    Refused {
        /// Plugin.
        plugin: String,
        /// What was not done and why, plain text, as whole sentences.
        message: String,
    },
}

/// The action of the palette entry that opens a plugin's view:
/// `plugin_view.open:<plugin id>/<view id>`. A namespaced id of two words,
/// which no plugin action has (a plugin id has at least three parts).
pub const OPEN_VIEW_ACTION: &str = "plugin_view.open";

/// The answer a bridge without views gives ([`PluginBridge::view_request`]).
pub const VIEWS_NOT_HERE: &str = "Views are not available here.";

/// The palette entry that opens view `view` of `plugin` (titled `title`,
/// found by the plugin's name too). `None` when the ids do not fit an
/// action argument.
#[must_use]
pub fn view_palette_entry(plugin: &str, name: &str, view: &str, title: &str) -> Option<Entry> {
    let action = ActionRef::parse(&format!("{OPEN_VIEW_ACTION}:{plugin}/{view}")).ok()?;
    let mut e = Entry::new(action, title.to_owned(), crate::action::Category::Plugin);
    e.keywords = name.to_owned().into();
    Some(e)
}

/// The plugin and view a [`view_palette_entry`]'s action opens.
#[must_use]
pub fn view_action_target(action: &ActionRef) -> Option<(&str, &str)> {
    if action.id() != OPEN_VIEW_ACTION {
        return None;
    }
    action
        .arg()?
        .split_once('/')
        .filter(|(p, v)| !p.is_empty() && !v.is_empty())
}

/// The answer that fails `request` with the sentence `why`; `None` for
/// [`ViewRequest::Closed`](crate::views::ViewRequest::Closed), which is
/// never answered.
#[must_use]
pub fn view_failure(
    request: &crate::views::ViewRequest,
    why: &str,
) -> Option<crate::views::ViewAnswer> {
    use crate::views::{ViewAnswer as A, ViewRequest as R};
    let e = why.to_owned();
    Some(match request {
        R::Search { .. } => A::Hits(Err(e)),
        R::Timeline { .. } => A::Page(Err(e)),
        R::Details { .. } => A::Details(Err(e)),
        R::Action { .. } => A::Done(Err(e)),
        R::Closed => return None,
    })
}

/// A panel (a native window per platform, rendered from this model like
/// the settings screen; plugins spec 6.6).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PanelModel {
    /// Plugin.
    pub plugin: String,
    /// Panel id from the manifest.
    pub panel: String,
    /// Title (the shell adds the plugin's name).
    pub title: String,
    /// Window it belongs to (`None` = the focused one).
    pub window: Option<WindowId>,
    /// Content.
    pub content: PanelContent,
    /// Buttons: (id, label, tone).
    pub buttons: Vec<(String, String, Tone)>,
}

/// What a panel shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PanelContent {
    /// Plain text in the terminal font.
    Text(String),
    /// A filterable list.
    List {
        /// Rows.
        rows: Vec<PanelRow>,
        /// Row actions: (id, label, tone).
        row_actions: Vec<(String, String, Tone)>,
    },
    /// A form, built from the settings screen's widgets.
    Form(Vec<FormField>),
}

/// A list row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PanelRow {
    /// Id.
    pub id: String,
    /// Title.
    pub title: String,
    /// Detail.
    pub detail: Option<String>,
    /// Group heading.
    pub group: Option<String>,
    /// Badges.
    pub badges: Vec<String>,
    /// Tone.
    pub tone: Tone,
}

/// A form field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormField {
    /// Id.
    pub id: String,
    /// Label.
    pub label: String,
    /// Help text.
    pub help: Option<String>,
    /// Widget.
    pub kind: FieldKind,
    /// Value as text.
    pub value: String,
    /// Validation message.
    pub error: Option<String>,
}

/// Form widgets (the settings screen's `Widget` kinds).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FieldKind {
    /// One line; `true` = secret.
    Text(bool),
    /// Several lines.
    Multiline,
    /// On/off.
    Toggle,
    /// Integer in range.
    Integer(i64, i64),
    /// One of (value, label).
    Choice(Vec<(String, String)>),
}

/// A pane as plugin threads see it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneSnapshot {
    /// Pane.
    pub pane: PaneId,
    /// Tab.
    pub tab: TabId,
    /// Window.
    pub window: WindowId,
    /// Title.
    pub title: String,
    /// OSC 7 directory.
    pub cwd: Option<String>,
    /// Foreground process basename.
    pub foreground: Option<String>,
    /// Profile.
    pub profile: Option<String>,
    /// Rows.
    pub rows: u16,
    /// Columns.
    pub cols: u16,
    /// Focused.
    pub focused: bool,
    /// Shell integration active.
    pub integrated: bool,
}

/// Why a pane read failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaneAccessError {
    /// The pane closed.
    Gone,
    /// Over a size limit.
    TooLarge,
    /// Not implemented in the skeleton.
    NotImplemented,
}

/// Completed output lines of a pane, delivered from its IO thread.
pub trait OutputSink: Send + Sync {
    /// New completed lines. Must not block; a full queue drops and counts.
    fn lines(&self, pane: PaneId, lines: &[String]);

    /// `count` completed rows the pane's IO thread skipped without reading
    /// them (a burst larger than one delivery), to be counted as lost like
    /// lines the sink drops. Default: ignored.
    fn lost(&self, pane: PaneId, count: u64) {
        let _ = (pane, count);
    }
}

/// Read access to panes for plugin threads (implemented by the core over
/// its window registry; plugins spec 9.2).
pub trait PaneAccess: Send + Sync {
    /// Every open pane.
    fn panes(&self) -> Vec<PaneSnapshot>;

    /// Text of `count` rows starting `start` rows above the bottom of the
    /// screen, at most `max_bytes` in total. Takes the pane's lock in
    /// bounded batches, never for longer than search does.
    fn read_rows(
        &self,
        pane: PaneId,
        start: u32,
        count: u32,
        max_bytes: usize,
    ) -> Result<Vec<String>, PaneAccessError>;

    /// Starts (or with `None` stops) completed-line delivery for a pane.
    /// The pane's IO thread checks one atomic flag per read when nobody
    /// listens, so an unsubscribed pane pays nothing. `false` when not
    /// supported.
    fn subscribe_output(&self, pane: PaneId, sink: Option<Arc<dyn OutputSink>>) -> bool {
        let _ = (pane, sink);
        false
    }

    /// Starts (with a hub) or stops capture of command output for a pane
    /// (API 1.3 `capture.set-capture`, plugins spec 26): the pane's reader
    /// thread keeps its output in the pane's [`crate::capture::PaneCapture`],
    /// which the host's pump drains. Attaching again to the same hub
    /// returns the capture as it is. `None` when not supported, the pane
    /// is gone, or it is not this host's to capture (a session window's
    /// pane: the daemon captures it).
    fn capture_output(
        &self,
        pane: PaneId,
        hub: Option<&Arc<crate::capture::CaptureHub>>,
    ) -> Option<Arc<crate::capture::PaneCapture>> {
        let _ = (pane, hub);
        None
    }

    /// Starts (or with `None` stops) raw output recording for a pane the
    /// user switched recording on (the audit seam, spec 6.5 `recording`
    /// and 9.5): the pane's IO thread hands every chunk of program output,
    /// before parsing, to `sink` with its running byte offset. Never
    /// input. `false` when not supported or the pane is gone.
    fn record_output(&self, pane: PaneId, sink: Option<Arc<dyn RecordSink>>) -> bool {
        let _ = (pane, sink);
        false
    }

    /// The sessions of this process (the session daemon's; in the GUI the
    /// sessions it is attached to), for `sessions.list-sessions` and
    /// `pane-info2`. Default: none (a GUI without sessions).
    fn sessions(&self) -> Vec<SessionSnapshot> {
        Vec::new()
    }

    /// The windows of this process (plugin API 1.2). Default: none (the
    /// session daemon has no windows).
    fn windows(&self) -> Vec<windows::WindowSnapshot> {
        Vec::new()
    }

    /// The process id of a pane's program on its host, for `pane-info2`
    /// (`terminal.processes`) and hook pane verification. Default: unknown.
    fn pane_pid(&self, pane: PaneId) -> Option<u32> {
        let _ = pane;
        None
    }

    /// The host label of a session pane (`pane-info2`); `None` for a local
    /// pane. Default: none.
    fn host_label(&self) -> Option<String> {
        None
    }

    /// Where `pane` runs (`sessions3.pane-place`); `None` when there is no
    /// such pane. Default: [`PanePlace::Here`] for a pane no session holds,
    /// [`PanePlace::Unknown`] for one a session holds (an implementation
    /// that knows the service's ids answers itself: the GUI's registry, the
    /// session daemon).
    fn pane_place(&self, pane: PaneId) -> Option<PanePlace> {
        if self.sessions().iter().any(|s| s.panes.contains(&pane)) {
            return Some(PanePlace::Unknown);
        }
        self.panes()
            .iter()
            .any(|p| p.pane == pane)
            .then_some(PanePlace::Here)
    }

    /// The folder `pane` last reported, when it is one of this computer;
    /// `None` when there is no such pane. A pane that runs `ssh` is a pane
    /// of this computer whose report names another one, which only the
    /// report's host part tells, so an implementation that does not keep
    /// that part answers [`PaneFolder::Unknown`], the default. Called on
    /// plugin threads: it may look at the folder on disk.
    fn pane_folder(&self, pane: PaneId) -> Option<PaneFolder> {
        self.pane_place(pane).map(|_| PaneFolder::Unknown)
    }

    /// Whether plugins may write to `pane` (`pty.write`): not to a pane of
    /// a read-only session attachment (remote-sessions spec 7.3, 10.1).
    /// Default: every pane.
    fn writable(&self, pane: PaneId) -> bool {
        let _ = pane;
        true
    }

    /// Rows of `pane` that `plugin` read with one `read-rows` call, one
    /// line each. Called by the host after the rows were read and before
    /// the plugin gets them. The session daemon sums them for its access
    /// log and the plugin's limits; it must not block. Default: nothing.
    fn rows_read(&self, plugin: &str, pane: PaneId, rows: &[String]) {
        let _ = (plugin, pane, rows);
    }
}

/// Told by panes' reader threads that captured output is ready
/// (`crate::capture`); the plugin host's pump implements it. Must not
/// block.
pub trait CaptureSink: Send + Sync {
    /// A pane has output or a closed segment for the pump.
    fn ready(&self) {}
}

/// Raw output of a recorded pane (the audit seam). Every method has a
/// no-op default, so a host implements only what it uses.
pub trait RecordSink: Send + Sync {
    /// Program output bytes starting at `offset` (bytes recorded so far in
    /// this recording). Must not block; drop and count when full.
    fn bytes(&self, pane: PaneId, offset: u64, data: &[u8]) {
        let _ = (pane, offset, data);
    }

    /// The recording ended (unsubscribed, or the pane closed) after
    /// `total` bytes.
    fn ended(&self, pane: PaneId, total: u64) {
        let _ = (pane, total);
    }

    /// The recorded pane changed size (asciicast `r` events; `terminal2`
    /// kind `recording-resized`), in order with its bytes.
    fn resized(&self, pane: PaneId, rows: u16, cols: u16) {
        let _ = (pane, rows, cols);
    }
}

/// Most lines a [`BoundedOutput`] holds (plugins spec 4.6: 1024 events).
pub const OUTPUT_QUEUE_LINES: usize = 1024;
/// Most bytes a [`BoundedOutput`] holds (spec 4.6: 1 MiB).
pub const OUTPUT_QUEUE_BYTES: usize = 1 << 20;
/// Longest line delivered (spec 6.5: 4 KiB; longer lines are clipped at a
/// character boundary).
pub const OUTPUT_LINE_BYTES: usize = 4096;

/// A bounded [`OutputSink`]: pane IO threads push completed lines and never
/// block; when the queue holds [`OUTPUT_QUEUE_LINES`] lines or
/// [`OUTPUT_QUEUE_BYTES`] bytes, new lines are dropped and counted; the
/// consumer drains a batch and the count of lines lost since the last
/// drain (the WIT `lost` event).
#[derive(Debug, Default)]
pub struct BoundedOutput {
    inner: std::sync::Mutex<OutputQueue>,
}

#[derive(Debug, Default)]
struct OutputQueue {
    lines: std::collections::VecDeque<(PaneId, String)>,
    bytes: usize,
    lost: u64,
}

impl BoundedOutput {
    /// Empty.
    pub fn new() -> Self {
        Self::default()
    }

    /// At most `max` lines, oldest first, and the number of lines dropped
    /// since the previous drain.
    pub fn drain(&self, max: usize) -> (Vec<(PaneId, String)>, u64) {
        let mut q = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let n = max.min(q.lines.len());
        let out: Vec<_> = q.lines.drain(..n).collect();
        q.bytes -= out.iter().map(|(_, l)| l.len()).sum::<usize>();
        (out, std::mem::take(&mut q.lost))
    }

    /// Lines queued now.
    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .lines
            .len()
    }

    /// Whether nothing is queued.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl OutputSink for BoundedOutput {
    fn lines(&self, pane: PaneId, lines: &[String]) {
        let mut q = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for l in lines {
            let len = l.len().min(OUTPUT_LINE_BYTES);
            if q.lines.len() >= OUTPUT_QUEUE_LINES || q.bytes + len > OUTPUT_QUEUE_BYTES {
                q.lost += 1;
                continue;
            }
            q.bytes += len;
            q.lines.push_back((pane, clip_to(l, OUTPUT_LINE_BYTES)));
        }
    }

    fn lost(&self, _pane: PaneId, count: u64) {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .lost += count;
    }
}

/// `s` clipped to at most `max` bytes at a character boundary.
pub fn clip_to(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

/// The skeleton's [`PaneAccess`]: no panes.
#[derive(Debug, Default)]
pub struct NoPanes;

impl PaneAccess for NoPanes {
    fn panes(&self) -> Vec<PaneSnapshot> {
        Vec::new()
    }
    fn read_rows(
        &self,
        _: PaneId,
        _: u32,
        _: u32,
        _: usize,
    ) -> Result<Vec<String>, PaneAccessError> {
        Err(PaneAccessError::NotImplemented)
    }
}

/// A bridge that has no plugins (multiple-instance tests, `plugins.enabled
/// = false`, and every shell until the host is integrated).
#[derive(Debug, Default)]
pub struct NullBridge {
    contributions: Arc<Contributions>,
}

impl PluginBridge for NullBridge {
    fn start(&mut self, _start: BridgeStart) -> Result<(), BridgeError> {
        if crate::trace::first_frame_presented() {
            Ok(())
        } else {
            Err(BridgeError::BeforeFirstFrame)
        }
    }
    fn contributions(&self) -> Arc<Contributions> {
        self.contributions.clone()
    }
    fn run_action(&mut self, action: &ActionRef, _context: Invocation) -> Result<(), ActionError> {
        Err(ActionError::Unknown(action.id().to_owned()))
    }
    fn ui_event(&mut self, _plugin: &str, _event: UiEvent) {}
    fn core_event(&mut self, _event: CoreEvent) {}
    fn set_enabled(&mut self, _plugin: &str, _enabled: bool) {}
    fn take_requests(&mut self) -> Vec<PluginRequest> {
        Vec::new()
    }
    fn shutdown(&mut self) {}
}

/// What plugins see of a session window's session (set by the window's
/// owner with `TerminalWindow::set_plugin_session`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginSession {
    /// Session name (untrusted: the daemon's).
    pub name: String,
    /// The host's label (the daemon's), or the SSH alias.
    pub host: String,
    /// The attachment is read-only.
    pub read_only: bool,
    /// Creation time, ms since the Unix epoch (0: unknown).
    pub created_ms: u64,
    /// Clients attached (0: unknown).
    pub clients: u32,
}

impl PluginSession {
    /// From the link's [`SessionInfoView`] (creation time and client count
    /// unknown; fill them from a `SessionInfo` when the window has one).
    pub fn from_info(info: &crate::session::SessionInfoView) -> Self {
        let host = if info.host.is_empty() {
            info.alias.clone().unwrap_or_default()
        } else {
            info.host.clone()
        };
        Self {
            name: info.name.clone(),
            host,
            read_only: info.role != crate::session::Role::ReadWrite,
            created_ms: 0,
            clients: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Broken, a plugin would be told a refusal without the folder, or
    /// with a line break or escape a person then reads, or a folder of a
    /// remote computer written for another system would be refused here.
    #[test]
    fn a_refused_folder_is_named_cleanly_and_absolute_paths_of_every_system_pass() {
        let e = PaneOpenError::folder("/gone/x\n\u{1b}[31m");
        assert_eq!(
            e,
            PaneOpenError::Invalid(format!("{PANE_FOLDER_RULE}: /gone/x[31m"))
        );
        assert_eq!(e.to_string(), e.text());
        let long = format!("/{}", "a".repeat(2000));
        assert_eq!(
            PaneOpenError::folder(&long).text().chars().count(),
            PANE_FOLDER_RULE.chars().count() + 2 + PANE_FOLDER_SHOWN
        );
        for ok in ["/home/u", "C:\\Users\\u", "d:/src", "\\\\server\\share\\x"] {
            assert!(folder_is_absolute_anywhere(ok), "{ok}");
        }
        for bad in ["", "src", "./x", "~/x", "C:", "C:x", "1:\\x", "\\x"] {
            assert!(!folder_is_absolute_anywhere(bad), "{bad}");
        }
    }

    #[test]
    fn bounded_output_drops_and_counts() {
        let q = BoundedOutput::new();
        let p = PaneId(1);
        let lines: Vec<String> = (0..OUTPUT_QUEUE_LINES + 3).map(|i| i.to_string()).collect();
        q.lines(p, &lines);
        q.lost(p, 2);
        let (got, lost) = q.drain(10);
        assert_eq!(got.len(), 10);
        assert_eq!(lost, 5);
        assert_eq!(q.drain(usize::MAX).0.len(), OUTPUT_QUEUE_LINES - 10);
        assert_eq!(q.drain(1), (Vec::new(), 0));
        // Byte bound, and lines clipped to 4 KiB at a character boundary.
        let big = "é".repeat(OUTPUT_LINE_BYTES);
        q.lines(p, &vec![big; 300]);
        let (got, lost) = q.drain(usize::MAX);
        assert!(got.iter().all(|(_, l)| l.len() <= OUTPUT_LINE_BYTES));
        assert_eq!(got.len(), OUTPUT_QUEUE_BYTES / OUTPUT_LINE_BYTES);
        assert_eq!(lost, 300 - got.len() as u64);
    }

    #[test]
    fn effective_settings_fall_back_to_defaults() {
        let page = PluginSettingsPage {
            plugin: "com.example.x".into(),
            name: "X".into(),
            settings: vec![
                PluginSetting {
                    key: "n".into(),
                    title: "N".into(),
                    description: String::new(),
                    kind: PluginSettingKind::Integer { min: 1, max: 9 },
                    default: "3".into(),
                },
                PluginSetting {
                    key: "mode".into(),
                    title: "Mode".into(),
                    description: String::new(),
                    kind: PluginSettingKind::Choice(vec![
                        ("a".into(), "A".into()),
                        ("b".into(), "B".into()),
                    ]),
                    default: "\"a\"".into(),
                },
            ],
        };
        let mut t = PluginTable::default();
        t.0.insert("n".into(), PluginValue::Integer(42));
        t.0.insert("mode".into(), PluginValue::String("b".into()));
        t.0.insert("undeclared".into(), PluginValue::Bool(true));
        let (values, problems) = effective_settings(&page, Some(&t));
        assert_eq!(
            values,
            [
                ("n".to_owned(), PluginValue::Integer(3)),
                ("mode".to_owned(), PluginValue::String("b".into()))
            ]
        );
        assert_eq!(problems.len(), 1, "{problems:?}");
        let (values, _) = effective_settings(&page, None);
        assert_eq!(values[0].1, PluginValue::Integer(3));
    }

    /// Broken, this shows the core's kinds out of step with the plugin
    /// API's nine names (the connector converts by name, so a kind would
    /// arrive as another or as nothing).
    #[test]
    fn reach_kinds_are_the_plugin_apis_nine_names() {
        let names: Vec<&str> = ReachKind::ALL.iter().map(|k| k.as_str()).collect();
        assert_eq!(
            names,
            [
                "offline",
                "needs-sign-in",
                "host-key-unknown",
                "host-key-changed",
                "no-program",
                "too-old",
                "no-plugin",
                "refused",
                "other"
            ]
        );
        for k in ReachKind::ALL {
            assert_eq!(ReachKind::parse(k.as_str()), Some(k));
        }
        assert_eq!(ReachKind::parse("Offline"), None);
    }
}
