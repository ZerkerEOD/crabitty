//! The host thread (spec 3.1, 4.1, 4.2, 4.7, 4.8, 4.9): the manifest
//! index, contributions, activation by event and priority band, queueing
//! while activating, crash policy, idle unload, live enable and disable,
//! developer-mode reload, timers, event fan-out and the high-risk
//! indicator. It owns no `Store`: every plugin call runs on that plugin's
//! worker ([`crate::worker`]).
//!
//! The thread sleeps in `recv_timeout` until the next thing it has to do
//! (a timer, the idle band, a coalesced status update, the indicator
//! expiring, the command log while someone listens, the index and grants
//! check every [`STAMP_CHECK`]); with no plugin active it wakes only for
//! that check.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use crabitty_config::ActionRef;
use crabitty_core::action::{Category, Entry};
use crabitty_core::events::{CommandEvent, CommandLog};
use crabitty_core::layout::{PaneId, WindowId};
use crabitty_core::plugins::{
    BusEvent, ChannelOpen, CommandStart, Contributions, CoreEvent, HookReplier, HookRequest,
    Invocation, MenuContribution, MenuPlace, OutputSink, PluginDetail, PluginRequest, PluginState,
    PluginSummary, ProfileContribution, StartWhen, StartupBand, StatusIcon, StatusSegment, Tone,
    UiEvent,
};
use crabitty_plugin_api::index::{
    CachedEntry, CachedProfile, FileStamp, IndexEntry, ManifestIndex,
};
use crabitty_plugin_api::manifest::{
    ActivationEvent, HostKind, MenuLocation, Priority, StatusSide,
};
use crabitty_plugin_api::{Capability, Manifest, PluginKind};

use crate::activation::{Failure, Lifecycle};
use crate::aot::AotCache;
use crate::bindings::plugin::crabitty::plugin::events::{self as ev, Kinds};
use crate::caps::GrantSet;
use crate::ctx::INDICATOR;
use crate::env::{HostEnv, PluginShared, lock};
use crate::events::bit;
use crate::limits::{RateLimiter, STATUS_PER_SECOND};
use crate::pluginlog::PluginLog;
use crate::runtime::{Limits, Runtime};
use crate::worker::{self, Call, PreCache, WorkerEvent, WorkerMsg};

mod ext6_loop;
pub mod remote_loop;
mod view_loop;
mod window_loop;

/// Calls queued while a plugin activates (spec 4.2).
pub const MAX_PENDING: usize = 64;
/// The `idle` band starts when the core reports the UI idle
/// (`PluginBridge::ui_idle`: 500 ms without input, spec 4.1), or this long
/// after the index was read when no report comes (a shell that never
/// sends one).
pub const IDLE_BAND_DELAY: Duration = Duration::from_secs(5);
/// How often the index, grants and development directories are checked.
pub const STAMP_CHECK: Duration = Duration::from_secs(5);
/// The same in the session daemon's headless host (remote-sessions spec 22:
/// an idle daemon wakes at most once a second in total); a `+plugin
/// install` reaches a running daemon within a minute.
pub const HEADLESS_STAMP_CHECK: Duration = Duration::from_secs(60);

/// The stamp check interval of a host in `mode`.
fn stamp_check(mode: crate::bridge::HostMode) -> Duration {
    if mode.is_headless() {
        HEADLESS_STAMP_CHECK
    } else {
        STAMP_CHECK
    }
}
/// How often idle plugins are looked for.
pub const UNLOAD_CHECK: Duration = Duration::from_secs(60);
/// A compile that takes longer than this shows "Starting <plugin>…" in
/// the status area (spec 4.3).
pub const STARTING_STATUS_AFTER: Duration = Duration::from_millis(300);
/// The status item of that notice (not a valid manifest item id, so no
/// plugin can address it).
pub const STARTING_ITEM: &str = "host:starting";
/// How often the command log is drained while a plugin listens.
pub const COMMAND_POLL: Duration = Duration::from_millis(50);
/// Longest time the command log is held for a plugin that is starting and
/// may listen to commands (it holds `terminal.commands`): a service's
/// handshake deadline (5 s) and its `activate` deadline (3 s), with room.
/// Events past it, until the plugin runs, are told to it as a loss.
pub const HOLD_MAX: Duration = Duration::from_secs(10);

// What the command log keeps while held fits one plugin's empty queue,
// and a start hold lasts as long as a plugin's.
const _: () = assert!(crabitty_core::events::MAX_START_HOLD.as_secs() == HOLD_MAX.as_secs());
const _: () = assert!(
    crabitty_core::events::MAX_HELD_EVENTS <= crate::events::MAX_EVENTS
        && crabitty_core::events::MAX_HELD_BYTES <= crate::events::MAX_BYTES
);

/// A status value from `ui.set-status`, sanitised.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusValue {
    /// Text.
    pub text: String,
    /// Tooltip.
    pub tooltip: Option<String>,
    /// Click action.
    pub action: Option<ActionRef>,
    /// Tone.
    pub tone: Tone,
}

/// An icon choice from `ui2.set-status-icon` (API 1.7), sanitised: kept
/// per item and window beside the status value and independently of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusLook {
    /// The icon.
    pub icon: StatusIcon,
    /// The short text beside it (one line, at most
    /// `crabitty_core::plugin_ui::limits::STATUS_SHORT` characters).
    pub short: Option<String>,
}

/// Messages to the host thread.
#[derive(Debug)]
pub enum HostMsg {
    /// Run an action.
    RunAction {
        /// The action.
        action: ActionRef,
        /// Where from.
        context: Invocation,
    },
    /// The user used a plugin's UI.
    Ui {
        /// Plugin.
        plugin: String,
        /// What.
        event: UiEvent,
    },
    /// Something happened in the terminal.
    Core(CoreEvent),
    /// Enable or disable.
    SetEnabled {
        /// Plugin.
        plugin: String,
        /// On.
        enabled: bool,
    },
    /// "Enable again" / "Restart" after failures.
    Resume {
        /// Plugin.
        plugin: String,
    },
    /// `[plugins]` changed (live limits for the next activation,
    /// `allow_untrusted`, developer mode).
    Configure(crabitty_config::model::Plugins),
    /// The grants file changed in this process: re-read it now.
    ReloadGrants,
    /// The UI went idle (start the `idle` band now).
    UiIdle,
    /// Stop everything and end the thread.
    Shutdown(Sender<()>),
    /// A worker reports.
    Worker {
        /// Plugin.
        plugin: String,
        /// Instance generation.
        generation: u64,
        /// What.
        event: WorkerEvent,
    },
    /// `ui.set-status`.
    Status {
        /// Plugin.
        plugin: String,
        /// The sending instance's generation.
        generation: u64,
        /// Item.
        item: String,
        /// Window.
        window: Option<u64>,
        /// Content.
        status: Option<StatusValue>,
    },
    /// `ui2.set-status-icon` (API 1.7).
    StatusIcon {
        /// Plugin.
        plugin: String,
        /// The sending instance's generation.
        generation: u64,
        /// Item.
        item: String,
        /// Window.
        window: Option<u64>,
        /// The icon and its short text; `None` takes the icon away.
        look: Option<StatusLook>,
    },
    /// `palette.set-entries`.
    Palette {
        /// Plugin.
        plugin: String,
        /// The sending instance's generation.
        generation: u64,
        /// Entries.
        entries: Vec<CachedEntry>,
    },
    /// `profiles.set-profiles`.
    Profiles {
        /// Plugin.
        plugin: String,
        /// The sending instance's generation.
        generation: u64,
        /// Profiles.
        profiles: Vec<CachedProfile>,
    },
    /// `timers.start`.
    TimerStart {
        /// Plugin.
        plugin: String,
        /// The sending instance's generation.
        generation: u64,
        /// Id.
        id: u64,
        /// Delay.
        delay: Duration,
        /// Repeat.
        repeat: bool,
    },
    /// The subscription changed.
    Subscribed {
        /// Plugin.
        plugin: String,
        /// The sending instance's generation.
        generation: u64,
    },
    /// A high-risk capability was used.
    HighRisk {
        /// Plugin.
        plugin: String,
        /// The sending instance's generation.
        generation: u64,
        /// Which (the indicator names it).
        capability: String,
    },
    /// A prompt ended without answer: deliver `cancelled`.
    Cancelled {
        /// Plugin.
        plugin: String,
        /// The sending instance's generation.
        generation: u64,
        /// Prompt.
        prompt: u64,
    },
    /// The session daemon wrote (or refused) the text of a `SendText`.
    TextSent {
        /// Token.
        token: u64,
        /// `Ok` when the bytes went to the pane.
        result: Result<(), String>,
    },
    /// The UI thread opened (or failed to open) a pane for a token.
    PaneOpened {
        /// Token.
        token: u64,
        /// The pane, or why none opened.
        result: crate::env::OpenReply,
    },
    /// The UI thread answered a call about windows (plugin API 1.2).
    WindowReply {
        /// The plugin that made the call.
        plugin: String,
        /// Token.
        token: u64,
        /// The answer.
        result: Result<
            crabitty_core::plugins::windows::WindowAnswer,
            crabitty_core::plugins::windows::WindowError,
        >,
    },
    /// Something happened to a window (plugin API 1.2).
    Window(crabitty_core::plugins::windows::WindowEvent),
    /// Developer mode: reload a plugin now.
    Reload {
        /// Plugin.
        plugin: String,
    },
    /// Developer mode: load an unpacked plugin directory.
    AddDev {
        /// Directory.
        dir: PathBuf,
        /// The plugin id or why not.
        reply: Sender<Result<String, String>>,
    },
    /// A worker started (`on`) or finished compiling a component for the
    /// AOT cache.
    Compiling {
        /// Plugin.
        plugin: String,
        /// Instance generation.
        generation: u64,
        /// Started (else finished).
        on: bool,
    },
    /// Answers `true` when nothing is running or queued, else `false`
    /// once the first busy plugin finished its calls (tests repeat until
    /// `true`).
    Sync(Sender<bool>),
    /// A hook call (API 1.1, session daemon).
    Hook {
        /// The call.
        call: HookRequest,
        /// Its answer.
        reply: HookReplier,
    },
    /// A client opened a channel (daemon), or the daemon accepted one a
    /// GUI plugin opened (GUI).
    ChannelOpen(ChannelOpen),
    /// A message from a channel's client.
    ChannelData {
        /// Channel.
        chan: u64,
        /// Bytes.
        bytes: Vec<u8>,
    },
    /// The client side closed a channel.
    ChannelClose {
        /// Channel.
        chan: u64,
        /// Why (`Normal`: the client closed it; `Detached`: the client
        /// detached or was lost).
        reason: crabitty_core::plugins::ChannelEnd,
    },
    /// A channel to a host ended with why, for the opener's log
    /// (`PluginBridge::channel_failed`).
    ChannelFailed {
        /// Channel.
        chan: u64,
        /// Why, as the plugin's `closed` reason.
        reason: crabitty_core::plugins::ChannelEnd,
        /// Why, as one sentence (cleaned by the core; empty when there is
        /// none).
        why: String,
        /// Why, as a kind (`channels4.close-kind`, API 1.6).
        kind: Option<crabitty_core::plugins::ReachKind>,
    },
    /// `channels3.open-host` of an instance (GUI side): queued for the
    /// process while the instance is the slot's current one.
    OpenHost {
        /// The opening plugin.
        plugin: String,
        /// The sending instance's generation.
        generation: u64,
        /// The channel id the plugin got.
        chan: u64,
        /// SSH alias (checked); `None`: the local daemon.
        host: Option<String>,
        /// The daemon plugin serving the channel.
        serving: String,
        /// Channel name.
        name: String,
        /// `channels4.open-host-quiet` (API 1.6): the wait in
        /// milliseconds, already held to its bounds. `None`: an ordinary
        /// open.
        quiet: Option<u32>,
    },
    /// `shares.read` (API 1.6): what the host knows of the publishing
    /// plugin (`None`: not installed).
    SharePublisher {
        /// The publisher's id.
        plugin: String,
        /// The answer.
        reply: Sender<Option<crate::calls_1_6::Publisher>>,
    },
    /// What the terminal knows about the connection of a pane (API 1.6,
    /// `PluginBridge::pane_via`).
    PaneVia(crabitty_core::plugins::PaneVia),
    /// A pane `plugin` opened with command marks ended without one (API
    /// 1.6, `PluginBridge::ssh_marks_failed`).
    SshMarksFailed {
        /// The plugin that opened the pane.
        plugin: String,
        /// The pane.
        pane: u64,
        /// The alias it connected to.
        alias: String,
    },
    /// Bus events (`events2`, `onEvent:<pattern>`).
    Bus(Vec<BusEvent>),
    /// A session was created or attached (`onSession`).
    Session(u64),
    /// A command started (`terminal2` kind `command-started`).
    CommandStarted(CommandStart),
    /// `terminal2.set-recording`.
    SetRecording {
        /// Plugin.
        plugin: String,
        /// The sending instance's generation.
        generation: u64,
        /// Pane.
        pane: u64,
        /// On or off.
        on: bool,
        /// The outcome.
        reply: Sender<Result<(), crate::bindings::plugin::crabitty::plugin::types::Error>>,
    },
    /// `capture.set-capture` (API 1.3).
    SetCapture {
        /// Plugin.
        plugin: String,
        /// The sending instance's generation.
        generation: u64,
        /// On or off.
        on: bool,
        /// What is captured (clamped).
        options: crabitty_core::capture::CaptureOptions,
        /// The outcome.
        reply: Sender<Result<(), crate::bindings::plugin::crabitty::plugin::types::Error>>,
    },
    /// A pane has captured output for the pump.
    CaptureReady,
    /// A recorded pane's recording ended (the pane closed).
    RecordingEnded {
        /// Pane.
        pane: u64,
    },
    /// A notification channel call for the plugin providing `kind`.
    Notify {
        /// Kind.
        kind: String,
        /// `Call::NotifyValidate` or `Call::NotifyDeliver`.
        call: Call,
    },
    /// Views (API 1.3): a plugin's call, or a window's request.
    View(crate::view_calls::ViewMsg),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlotState {
    Idle,
    Activating,
    Active,
    Stopping,
}

/// What to do when a stopping instance has ended.
#[derive(Debug)]
enum AfterStop {
    /// Nothing.
    Nothing,
    /// Activate again (revoke, reload) with this reason.
    Reactivate(String),
}

struct Slot {
    entry: IndexEntry,
    manifest: Arc<Manifest>,
    grants: Arc<GrantSet>,
    log: Arc<PluginLog>,
    lifecycle: Lifecycle,
    state: SlotState,
    unavailable: Option<String>,
    failed: Option<String>,
    disabled: bool,
    pending: VecDeque<Call>,
    worker: Option<Sender<WorkerMsg>>,
    shared: Option<Arc<PluginShared>>,
    generation: u64,
    /// An instance whose files were replaced while it ran
    /// ([`HostLoop::reconcile`]): its generation, and whether it was
    /// starting or running (or was to start again). The slot is Stopping
    /// and holds its worker and shared state until its `Stopped` (or
    /// `Failed`) report, the only message of it that still counts.
    retiring: Option<(u64, bool)>,
    last_call: Instant,
    busy: usize,
    syncs: Vec<Sender<bool>>,
    status: BTreeMap<(String, Option<u64>), StatusValue>,
    status_limit: HashMap<String, RateLimiter>,
    status_pending: HashMap<(String, Option<u64>), (Option<StatusValue>, Instant)>,
    /// Icon choices (`ui2.set-status-icon`), by item and window; they
    /// share `status_limit` with the status values.
    status_icon: BTreeMap<(String, Option<u64>), StatusLook>,
    status_icon_pending: HashMap<(String, Option<u64>), (Option<StatusLook>, Instant)>,
    high_risk_until: Option<Instant>,
    /// The high-risk capability used last.
    high_risk_cap: Option<String>,
    after_stop: AfterStop,
    saved_state: Option<Vec<u8>>,
    dev: Option<(PathBuf, FileStamp, FileStamp)>,
    timers_in_flight: Vec<u64>,
    /// Compiling for the AOT cache since then (the "Starting" status).
    compiling_since: Option<Instant>,
    /// The "Starting" notice is published.
    starting_shown: bool,
    /// Starting since then, holding the command log for this instance
    /// (it holds `terminal.commands`): until it runs or stops.
    hold_since: Option<Instant>,
    /// Commands this plugin was not given because it was not running yet
    /// (the hold ran out, or it failed to start while others listened):
    /// told to its next instance as a loss when it runs.
    unstarted: u64,
}

impl Slot {
    fn new(entry: IndexEntry, stored: &[(Capability, u64)]) -> Self {
        let manifest = Arc::new(entry.manifest.clone());
        let grants = Arc::new(GrantSet::compute_with_times(&manifest, entry.trust, stored));
        Self {
            manifest,
            grants,
            log: Arc::new(PluginLog::default()),
            lifecycle: Lifecycle::default(),
            state: SlotState::Idle,
            unavailable: None,
            failed: None,
            disabled: !entry.enabled,
            pending: VecDeque::new(),
            worker: None,
            shared: None,
            generation: 0,
            retiring: None,
            last_call: Instant::now(),
            busy: 0,
            syncs: Vec::new(),
            status: BTreeMap::new(),
            status_limit: HashMap::new(),
            status_pending: HashMap::new(),
            status_icon: BTreeMap::new(),
            status_icon_pending: HashMap::new(),
            high_risk_until: None,
            high_risk_cap: None,
            after_stop: AfterStop::Nothing,
            saved_state: None,
            dev: None,
            timers_in_flight: Vec::new(),
            compiling_since: None,
            starting_shown: false,
            hold_since: None,
            unstarted: 0,
            entry,
        }
    }

    fn id(&self) -> &str {
        self.manifest.id.as_str()
    }

    fn summary_state(&self) -> PluginState {
        if self.disabled {
            return PluginState::Disabled;
        }
        if let Some(u) = &self.unavailable {
            return PluginState::Unavailable(u.clone());
        }
        match self.state {
            SlotState::Activating => PluginState::Activating,
            SlotState::Active => PluginState::Active,
            SlotState::Idle | SlotState::Stopping => match &self.failed {
                Some(f) => PluginState::Failed(f.clone()),
                None => PluginState::Idle,
            },
        }
    }

    fn usable(&self) -> bool {
        !self.disabled && self.unavailable.is_none()
    }
}

struct TimerEntry {
    plugin: String,
    id: u64,
    period: Option<Duration>,
}

/// Fans one pane's completed output lines out to the plugins subscribed
/// to them (the core accepts one sink per pane).
struct OutputMux {
    subs: Mutex<Vec<Arc<PluginShared>>>,
}

impl OutputSink for OutputMux {
    fn lines(&self, pane: PaneId, lines: &[String]) {
        let subs = lock(&self.subs).clone();
        let kind = bit(Kinds::OUTPUT);
        for s in subs {
            if lock(&s.subscription).wants(kind, Some(pane.0)) {
                s.push_event(
                    ev::Event::Output(ev::OutputLines {
                        pane: pane.0,
                        lines: lines.iter().map(|l| crate::events::clip_line(l)).collect(),
                    }),
                    kind,
                );
            }
        }
    }
}

/// Configuration of the host thread.
pub struct LoopConfig {
    /// Environment.
    pub env: Arc<HostEnv>,
    /// `[plugins]`.
    pub config: crabitty_config::model::Plugins,
    /// The command log (audit seam).
    pub commands: Arc<CommandLog>,
    /// Published contributions.
    pub contributions: Arc<Mutex<Arc<Contributions>>>,
    /// Plugin logs, for the plugin page.
    pub logs: Arc<Mutex<HashMap<String, Arc<PluginLog>>>>,
    /// The manifests of usable plugins, for checks outside the thread.
    pub published: Arc<remote_loop::Published>,
}

/// The host thread's state.
pub struct HostLoop {
    env: Arc<HostEnv>,
    config: crabitty_config::model::Plugins,
    commands: Arc<CommandLog>,
    contributions: Arc<Mutex<Arc<Contributions>>>,
    logs: Arc<Mutex<HashMap<String, Arc<PluginLog>>>>,
    generation: u64,
    slots: Vec<Slot>,
    runtime: Option<Runtime>,
    pre: PreCache,
    aot: AotCache,
    dirty: bool,
    index_dirty: bool,
    timers: BTreeMap<(Instant, u64), TimerEntry>,
    timer_seq: u64,
    idle_band_at: Option<Instant>,
    /// The `idle` band has been started.
    idle_band_done: bool,
    /// `start` has activated the first bands (critical, post-first-frame).
    first_band_done: bool,
    /// The core reported the UI idle.
    ui_idle: bool,
    next_unload_check: Instant,
    next_stamp_check: Instant,
    index_stamp: FileStamp,
    grants_stamp: FileStamp,
    muxes: HashMap<u64, Arc<OutputMux>>,
    /// The OS sandbox's strength, read once (no process is started).
    sandbox: Option<crate::service::SandboxSupport>,
    commands_attached: bool,
    next_command_poll: Instant,
    /// The instances (plugin, generation) the command log was held for
    /// since the last drain: what the log could not keep while held is
    /// told to them as events from before they ran.
    held_for: Vec<(String, u64)>,
    shutting_down: Option<Sender<()>>,
    /// API 1.1 state of the thread (channels, hook deadlines,
    /// recordings, the capability summary).
    pub(crate) remote: remote_loop::LoopRemote,
    /// Views (API 1.3): open views, requests out and waiting, joined
    /// invalidations.
    views: view_loop::LoopViews,
}

/// The stored consents of plugin `id`, with when each was given (seconds
/// since the epoch).
fn stored_grants(env: &HostEnv, id: &crabitty_plugin_api::PluginId) -> Vec<(Capability, u64)> {
    let path = env.layout.state.join("plugins").join("grants.toml");
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| toml::from_str::<crabitty_plugin_package::grants::Grants>(&t).ok())
        .and_then(|mut g| g.plugin.remove(id))
        .map(|list| list.into_iter().map(|g| (g.capability, g.at)).collect())
        .unwrap_or_default()
}

fn grants_file(env: &HostEnv) -> PathBuf {
    env.layout.state.join("plugins").join("grants.toml")
}

impl HostLoop {
    /// Reads the index and prepares the slots (on the host thread).
    pub fn new(cfg: LoopConfig) -> Self {
        let (index, rebuilt) = crate::indexio::load_or_rebuild(&cfg.env.layout);
        crabitty_core::trace::mark_once("plugin_index_loaded");
        let aot = AotCache::new(cfg.env.layout.aot_dir());
        // The caller attached and held the log before this thread began
        // (`CommandLog::hold_for_start`): the host owns it from here, and
        // `start` keeps it held for a plugin that may listen to commands
        // or lets it go. A log that was not handed over this way is not
        // the host's to let go: it attaches it when a plugin listens, as
        // before.
        let attached = cfg.commands.claim();
        let mut me = Self {
            env: cfg.env.clone(),
            config: cfg.config,
            commands: cfg.commands,
            contributions: cfg.contributions,
            logs: cfg.logs,
            generation: 0,
            slots: Vec::new(),
            runtime: None,
            pre: PreCache::default(),
            aot,
            dirty: true,
            index_dirty: rebuilt,
            timers: BTreeMap::new(),
            timer_seq: 0,
            idle_band_at: None,
            idle_band_done: false,
            first_band_done: false,
            ui_idle: false,
            next_unload_check: Instant::now() + UNLOAD_CHECK,
            next_stamp_check: Instant::now() + stamp_check(cfg.env.mode),
            index_stamp: FileStamp::of(&cfg.env.layout.index_file()).unwrap_or_default(),
            grants_stamp: FileStamp::of(&grants_file(&cfg.env)).unwrap_or_default(),
            muxes: HashMap::new(),
            sandbox: None,
            commands_attached: attached,
            next_command_poll: Instant::now(),
            held_for: Vec::new(),
            shutting_down: None,
            remote: remote_loop::LoopRemote::new(cfg.published.clone()),
            views: view_loop::LoopViews::default(),
        };
        me.load_index(index);
        me
    }

    fn load_index(&mut self, index: ManifestIndex) {
        for e in index.entries {
            self.add_entry(e);
        }
        self.check_availability();
    }

    fn add_entry(&mut self, e: IndexEntry) {
        let id = e.manifest.id.clone();
        let stored = stored_grants(&self.env, &id);
        let mut slot = Slot::new(e, &stored);
        if self.config.disabled.iter().any(|d| d == id.as_str()) {
            slot.disabled = true;
        }
        lock(&self.logs).insert(id.to_string(), slot.log.clone());
        self.slots.retain(|s| s.id() != id.as_str());
        self.slots.push(slot);
    }

    /// API ranges, trust policy, tiers and load order (spec 4.4, 5.3,
    /// 7.3).
    fn check_availability(&mut self) {
        let host_api = crabitty_plugin_api::version::host_api();
        let host_kind = self.env.mode.host_kind();
        for s in &mut self.slots {
            s.unavailable = None;
            if !s.manifest.runs_in(host_kind) {
                // `hosts` (remote-sessions spec 16.1): Phase 4 plugins never
                // start in a session daemon, daemon parts never in the GUI.
                s.unavailable = Some(match host_kind {
                    HostKind::Gui => "runs only in session daemons".into(),
                    HostKind::Daemon => "runs only in the application window".into(),
                });
            } else if !s.manifest.api.accepts(&host_api) {
                s.unavailable = Some(format!("needs plugin API {}", s.manifest.api));
            } else if s.entry.trust.is_untrusted() && !self.config.allow_untrusted {
                s.unavailable = Some("untrusted plugins are switched off".into());
            } else if s.manifest.kind == PluginKind::Service
                && let Some(why) = service_unavailable(s, &mut self.sandbox)
            {
                s.unavailable = Some(why);
            } else if s.manifest.priority == Priority::Critical
                && s.entry.trust != crabitty_plugin_api::TrustLevel::Bundled
            {
                s.unavailable = Some("only bundled plugins may use the critical band".into());
            }
        }
        let enabled: Vec<&Manifest> = self
            .slots
            .iter()
            .filter(|s| !s.disabled && s.unavailable.is_none())
            .map(|s| s.manifest.as_ref())
            .collect();
        let (order, problems) = crate::order::load_order(&enabled);
        let mut reasons: HashMap<String, String> = HashMap::new();
        for p in problems {
            match p {
                crate::order::OrderProblem::Missing { plugin, needs } => {
                    reasons.insert(plugin, format!("needs {needs}, which is not installed"));
                }
                crate::order::OrderProblem::Version {
                    plugin,
                    needs,
                    range,
                    found,
                } => {
                    reasons.insert(plugin, format!("needs {needs} {range}, found {found}"));
                }
                crate::order::OrderProblem::Cycle(ids) => {
                    for i in &ids {
                        reasons.insert(i.clone(), format!("dependency cycle: {}", ids.join(", ")));
                    }
                }
            }
        }
        for s in &mut self.slots {
            if s.unavailable.is_none() && !s.disabled && !order.iter().any(|o| o == s.id()) {
                s.unavailable = Some(
                    reasons
                        .remove(s.id())
                        .unwrap_or_else(|| "a plugin it needs cannot load".into()),
                );
            }
        }
        // Keep the slots in load order (unloadable ones last, by id).
        self.slots.sort_by_key(|s| {
            (
                order.iter().position(|o| o == s.id()).unwrap_or(usize::MAX),
                s.id().to_owned(),
            )
        });
        self.dirty = true;
    }

    fn slot(&mut self, id: &str) -> Option<&mut Slot> {
        self.slots.iter_mut().find(|s| s.id() == id)
    }

    fn slot_idx(&self, id: &str) -> Option<usize> {
        self.slots.iter().position(|s| s.id() == id)
    }

    /// Whether a message of instance `generation` of plugin `id` counts:
    /// only the slot's current instance is acted on (an older one was
    /// stopped or replaced).
    fn is_current(&self, id: &str, generation: u64) -> bool {
        self.slots
            .iter()
            .any(|s| s.id() == id && s.generation == generation)
    }

    /// Start: publish stubs, check the index against the plugin
    /// directories, activate `onStartupFinished` plugins of the first
    /// bands, schedule the idle band.
    pub fn start(&mut self) {
        self.publish();
        // Freshness check after publication and before activation, so a
        // plugin whose files changed since the index was written (every
        // first start after an update) is replaced while idle and started
        // below like any other.
        let mut index = self.current_index();
        let changed = crate::indexio::refresh(&self.env.layout, &mut index);
        if crate::indexio::add_new(&self.env.layout, &mut index) | changed {
            self.reconcile(index);
            self.index_dirty = true;
        }
        let mut idle_band = false;
        let ids: Vec<(String, Priority, bool)> = self
            .slots
            .iter()
            .map(|s| {
                (
                    s.id().to_owned(),
                    s.manifest.priority,
                    s.usable()
                        && s.manifest
                            .activation
                            .contains(&ActivationEvent::StartupFinished),
                )
            })
            .collect();
        for (id, prio, startup) in ids {
            if !startup {
                continue;
            }
            match prio {
                Priority::Critical | Priority::PostFirstFrame => {
                    self.activate(&id, "onStartupFinished".into(), None);
                }
                Priority::Idle => idle_band = true,
                Priority::OnDemand => {}
            }
        }
        self.first_band_done = true;
        self.dirty = true;
        // The hold its caller put on the command log ends here unless a
        // plugin that may listen to commands is starting.
        self.update_subscriptions();
        if idle_band {
            self.idle_band_at = Some(if self.ui_idle {
                Instant::now()
            } else {
                Instant::now() + IDLE_BAND_DELAY
            });
        }
        self.flush_dirty();
    }

    /// Whether the `idle` band has been started (the plugins page: an
    /// idle-band plugin that has not started yet starts in a moment).
    pub fn idle_band_done(&self) -> bool {
        self.idle_band_done
    }

    fn current_index(&self) -> ManifestIndex {
        ManifestIndex {
            api_version: crabitty_plugin_api::API_VERSION.into(),
            entries: self
                .slots
                .iter()
                .filter(|s| s.dev.is_none())
                .map(|s| s.entry.clone())
                .collect(),
        }
    }

    /// Applies a changed index: new entries added, removed ones
    /// deactivated and dropped, changed ones replaced. A changed entry
    /// whose instance runs ([`Self::replace_running`]) starts again once
    /// that instance has stopped, when its new manifest starts at start-up.
    fn reconcile(&mut self, index: ManifestIndex) {
        let ids: Vec<String> = self
            .slots
            .iter()
            .filter(|s| s.dev.is_none())
            .map(|s| s.id().to_owned())
            .collect();
        for id in &ids {
            if !index.entries.iter().any(|e| e.manifest.id.as_str() == id) {
                self.deactivate(id, AfterStop::Nothing);
                self.teardown(id);
                self.slots.retain(|s| s.id() != id);
                lock(&self.logs).remove(id);
            }
        }
        let mut replaced = Vec::new();
        for e in index.entries {
            let id = e.manifest.id.to_string();
            match self.slot_idx(&id) {
                None => self.add_entry(e),
                Some(i) => {
                    let s = &self.slots[i];
                    // Its folder too: the same files in another folder
                    // (another build of the application) are not the
                    // files this one runs from.
                    let changed = s.entry.manifest != e.manifest
                        || s.entry.entry_sha256 != e.entry_sha256
                        || s.entry.trust != e.trust
                        || s.entry.dir != e.dir;
                    if changed && s.state != SlotState::Idle {
                        let restart = self.replace_running(i, e);
                        replaced.push((id, restart));
                    } else if changed {
                        self.deactivate(&id, AfterStop::Nothing);
                        // Close its UI now: the old instance's report will
                        // carry the old generation and be ignored.
                        self.teardown(&id);
                        let log = self.slots[i].log.clone();
                        let disabled = self.slots[i].disabled;
                        let stored = stored_grants(&self.env, &e.manifest.id);
                        let mut fresh = Slot::new(e, &stored);
                        fresh.log = log;
                        fresh.disabled = disabled;
                        // The old instance's report arrives for the old
                        // generation and is ignored.
                        fresh.generation = self.slots[i].generation + 1;
                        self.slots[i] = fresh;
                    }
                }
            }
        }
        self.check_availability();
        // Whether a replaced instance is followed by a new one is decided
        // with the new manifest and availability.
        for (id, restart) in replaced {
            if let Some(s) = self.slot(&id)
                && restart
                && s.usable()
                && starts_at_startup(&s.manifest)
            {
                s.after_stop = AfterStop::Reactivate("onStartupFinished".into());
            }
        }
    }

    /// Replaces slot `i`, whose instance is starting, running or
    /// stopping, with one built from `entry`, as a developer reload does:
    /// the instance is asked to stop, its UI ends at once, and the new
    /// slot holds its worker and shared state in Stopping until its
    /// `Stopped` report, when the parts of the process are torn down. The
    /// new slot's generation is one no instance had, so nothing the old
    /// instance still sends counts, except its end ([`Slot::retiring`]).
    /// Returns whether the old instance was starting or running, or was to
    /// start again after stopping.
    fn replace_running(&mut self, i: usize, entry: IndexEntry) -> bool {
        let quitting = self.shutting_down.is_some();
        let old = &self.slots[i];
        let restart = match old.state {
            SlotState::Active | SlotState::Activating => {
                if let Some(w) = &old.worker {
                    let _ = w.send(WorkerMsg::Stop {
                        save_state: false,
                        quitting,
                    });
                }
                true
            }
            // A second change while the first replacement stops keeps what
            // the first one knew.
            SlotState::Stopping => {
                old.retiring.is_some_and(|(_, running)| running)
                    || matches!(old.after_stop, AfterStop::Reactivate(_))
            }
            SlotState::Idle => false,
        };
        let retiring = old.retiring.map_or(old.generation, |(g, _)| g);
        self.close_instance_ui(i);
        let stored = stored_grants(&self.env, &entry.manifest.id);
        let mut fresh = Slot::new(entry, &stored);
        let old = &mut self.slots[i];
        fresh.log = old.log.clone();
        fresh.disabled = old.disabled;
        fresh.worker = old.worker.take();
        fresh.shared = old.shared.take();
        // Calls waiting for an instance go to the next one (`after_stop`
        // activates for them when nothing else does).
        fresh.pending = std::mem::take(&mut old.pending);
        fresh.generation = old.generation + 1;
        fresh.retiring = Some((retiring, restart));
        fresh.state = SlotState::Stopping;
        fresh.high_risk_until = old.high_risk_until;
        fresh.high_risk_cap = old.high_risk_cap.take();
        for t in std::mem::take(&mut old.syncs) {
            let _ = t.send(false);
        }
        self.slots[i] = fresh;
        self.slots[i]
            .log
            .host("Its files changed. This version is stopping; the new one takes its place.");
        restart
    }

    /// Ends what the user sees of slot `i`'s instance at once (panels,
    /// prompts, first-use questions, timers, event subscriptions, status
    /// items); the rest goes with [`Self::teardown`] when it has stopped.
    fn close_instance_ui(&mut self, i: usize) {
        let id = self.slots[i].id().to_owned();
        if let Some(sh) = self.slots[i].shared.clone() {
            for p in lock(&sh.panels).drain() {
                self.env.requests.push(PluginRequest::ClosePanel {
                    plugin: id.clone(),
                    panel: p,
                });
            }
            for (p, _) in lock(&sh.prompts).drain() {
                self.env.requests.push(PluginRequest::ClosePrompt {
                    plugin: id.clone(),
                    prompt: p,
                });
            }
            for (_, tx) in lock(&sh.pending_confirms).drain() {
                let _ = tx.send(false);
            }
            lock(&sh.timers).clear();
            *lock(&sh.subscription) = Default::default();
            lock(&sh.events).clear();
            lock(&sh.ext.capture).clear();
        }
        let s = &mut self.slots[i];
        s.status.clear();
        s.status_pending.clear();
        s.status_icon.clear();
        s.status_icon_pending.clear();
        s.compiling_since = None;
        s.starting_shown = false;
        s.timers_in_flight.clear();
        self.timers.retain(|_, t| t.plugin != id);
        self.views_end(&id, view_loop::End::Replaced);
        self.update_subscriptions();
        self.dirty = true;
    }

    fn ensure_runtime(&mut self) -> Result<(), String> {
        if self.runtime.is_none() {
            self.runtime = Some(Runtime::for_mode(self.env.mode).map_err(|e| e.to_string())?);
        }
        Ok(())
    }

    /// Activates a plugin (instance on a new worker).
    fn activate(&mut self, id: &str, reason: String, restored: Option<Vec<u8>>) {
        let Some(i) = self.slot_idx(id) else { return };
        {
            let s = &self.slots[i];
            if !s.usable() || s.state != SlotState::Idle {
                return;
            }
            if s.lifecycle.suspended {
                return;
            }
        }
        if self.slots[i].manifest.kind == PluginKind::Service {
            // No engine: a service is a process (spec 8).
            self.activate_service(i, reason, restored);
            return;
        }
        if let Err(e) = self.ensure_runtime() {
            let s = &mut self.slots[i];
            s.log.host(&e);
            self.env.requests.push(PluginRequest::Problem {
                plugin: id.to_owned(),
                message: format!("could not start: {e}"),
            });
            return;
        }
        let rt = self.runtime.as_ref().expect("runtime");
        let linker = match rt.linker() {
            Ok(l) => l,
            Err(e) => {
                self.env.requests.push(PluginRequest::Problem {
                    plugin: id.to_owned(),
                    message: format!("could not start: {e}"),
                });
                return;
            }
        };
        let engine = rt.engine().clone();
        let ticker = rt.ticker().clone();
        let s = &mut self.slots[i];
        let limits = Limits::from_config(&self.config, &s.manifest.limits);
        // A generation no earlier instance of this slot had.
        s.generation += 1;
        let shared = Arc::new(PluginShared::new(
            s.manifest.clone(),
            s.entry.trust,
            s.grants.clone(),
            s.log.clone(),
            limits,
            s.generation,
            self.env.clone(),
        ));
        let (tx, rx) = worker::channel();
        *lock(&shared.worker) = Some(tx.clone());
        let Some(component) = crate::indexio::entry_file(&s.entry.dir, &s.manifest) else {
            s.unavailable = Some("no component entry".into());
            self.dirty = true;
            return;
        };
        let spec = worker::Spec {
            shared: shared.clone(),
            engine,
            linker,
            ticker,
            component,
            sha256: s.entry.entry_sha256,
            aot: self.aot.clone(),
            compiler: self.env.services.compiler.clone(),
            pre: self.pre.clone(),
            reason,
            restored,
            generation: s.generation,
        };
        if let Err(e) = worker::spawn(spec, rx) {
            s.log.host(&format!("cannot start a worker thread: {e}"));
            return;
        }
        s.shared = Some(shared);
        s.worker = Some(tx);
        s.state = SlotState::Activating;
        s.failed = None;
        s.last_call = Instant::now();
        self.dirty = true;
        self.begin_hold(i);
    }

    /// Starts a service plugin's worker (its process starts on that
    /// thread, never on this one).
    fn activate_service(&mut self, i: usize, reason: String, restored: Option<Vec<u8>>) {
        let s = &mut self.slots[i];
        let limits = Limits::from_config(&self.config, &s.manifest.limits);
        // A generation no earlier instance of this slot had.
        s.generation += 1;
        let shared = Arc::new(PluginShared::new(
            s.manifest.clone(),
            s.entry.trust,
            s.grants.clone(),
            s.log.clone(),
            limits,
            s.generation,
            self.env.clone(),
        ));
        let Some(program) = crate::indexio::entry_file(&s.entry.dir, &s.manifest) else {
            s.unavailable = Some("no executable for this platform".into());
            self.dirty = true;
            return;
        };
        // What `own-program.open` starts in a pane: never a path the
        // plugin names.
        let _ = shared.program.set(program.clone());
        let (tx, rx) = worker::channel();
        *lock(&shared.worker) = Some(tx.clone());
        let spec = crate::service_worker::ServiceSpec {
            shared: shared.clone(),
            dir: s.entry.dir.clone(),
            program,
            reason,
            restored,
            generation: s.generation,
            options: self.env.services.service.clone(),
            tx: tx.clone(),
        };
        if let Err(e) = crate::service_worker::spawn(spec, rx) {
            s.log.host(&format!("cannot start a worker thread: {e}"));
            return;
        }
        s.shared = Some(shared);
        s.worker = Some(tx);
        s.state = SlotState::Activating;
        s.failed = None;
        s.last_call = Instant::now();
        self.dirty = true;
        self.begin_hold(i);
    }

    /// Slot `i` starts an instance that may listen to commands (it holds
    /// `terminal.commands`, or is asked at first use): the command log is
    /// attached and held from now until the instance runs or stops (at
    /// most [`HOLD_MAX`]), so the commands its panes run meanwhile reach
    /// it whole and in order (within the log's held bounds,
    /// `crabitty_core::events::MAX_HELD_EVENTS` and `MAX_HELD_BYTES`).
    fn begin_hold(&mut self, i: usize) {
        let s = &mut self.slots[i];
        if s.state != SlotState::Activating
            || matches!(
                s.grants.check(&Capability::TerminalCommands),
                crate::caps::Check::Denied(_)
            )
        {
            return;
        }
        s.hold_since = Some(Instant::now());
        let key = (s.id().to_owned(), s.generation);
        if !self.held_for.contains(&key) {
            self.held_for.push(key);
        }
        self.update_subscriptions();
    }

    /// How long the log may be held: [`HOLD_MAX`], or the capture's
    /// [`WAIT`](crabitty_core::capture::WAIT) while a running instance
    /// captures output (its output waits that long for a command's
    /// `begin`).
    fn hold_limit(&self) -> Duration {
        let capturing = self.slots.iter().any(|s| {
            s.state == SlotState::Active && self.remote.capture.asked(s.id(), s.generation)
        });
        if capturing {
            crabitty_core::capture::WAIT
        } else {
            HOLD_MAX
        }
    }

    /// Whether the command log is held now: an instance that may listen
    /// to commands is starting, within the hold's limit.
    fn holding(&self, now: Instant) -> bool {
        let limit = self.hold_limit();
        self.slots.iter().any(|s| {
            s.state == SlotState::Activating
                && s.retiring.is_none()
                && s.hold_since
                    .is_some_and(|t| now.saturating_duration_since(t) < limit)
        })
    }

    /// Sets the command log's hold as [`Self::holding`] says (only while it
    /// is attached; detaching ends a hold).
    fn sync_hold(&mut self, now: Instant) {
        if self.commands_attached {
            let on = self.holding(now);
            if on != self.commands.is_held() {
                self.commands.hold(on);
                if !on {
                    self.next_command_poll = now;
                }
            }
        }
    }

    /// Asks an active instance to end.
    fn deactivate(&mut self, id: &str, after: AfterStop) {
        let quitting = self.shutting_down.is_some();
        let Some(s) = self.slot(id) else { return };
        match s.state {
            SlotState::Active | SlotState::Activating => {
                if let Some(w) = &s.worker {
                    let _ = w.send(WorkerMsg::Stop {
                        save_state: false,
                        quitting,
                    });
                }
                s.state = SlotState::Stopping;
                s.after_stop = after;
                s.pending.clear();
            }
            SlotState::Stopping => s.after_stop = after,
            SlotState::Idle => {
                if let AfterStop::Reactivate(r) = after {
                    let restored = s.saved_state.take();
                    let id = id.to_owned();
                    self.activate(&id, r, restored);
                }
            }
        }
    }

    /// Closes what an instance left open (panels, prompts, timers,
    /// subscriptions, status items) and forgets the instance.
    fn teardown(&mut self, id: &str) {
        let Some(i) = self.slot_idx(id) else { return };
        let s = &mut self.slots[i];
        s.worker = None;
        s.busy = 0;
        s.hold_since = None;
        s.timers_in_flight.clear();
        // Its items leave the tab bar with it (a stopped, failed or
        // unloaded plugin shows nothing there).
        s.status.clear();
        s.status_pending.clear();
        s.status_icon.clear();
        s.status_icon_pending.clear();
        if let Some(sh) = s.shared.take() {
            *lock(&sh.worker) = None;
            for p in lock(&sh.panels).drain() {
                self.env.requests.push(PluginRequest::ClosePanel {
                    plugin: id.to_owned(),
                    panel: p,
                });
            }
            for (p, _) in lock(&sh.prompts).drain() {
                self.env.requests.push(PluginRequest::ClosePrompt {
                    plugin: id.to_owned(),
                    prompt: p,
                });
            }
            for (_, tx) in lock(&sh.pending_confirms).drain() {
                let _ = tx.send(false);
            }
            lock(&sh.timers).clear();
            *lock(&sh.subscription) = Default::default();
            lock(&sh.events).clear();
            lock(&sh.ext.capture).clear();
            self.remote.teardown_instance(&self.env, id, &sh);
        }
        let syncs = std::mem::take(&mut s.syncs);
        for t in syncs {
            let _ = t.send(false);
        }
        self.timers.retain(|_, t| t.plugin != id);
        self.views_end(id, view_loop::End::Stopped);
        self.update_subscriptions();
        self.dirty = true;
    }

    fn handle_failure(&mut self, id: &str, failure: Failure) {
        let Some(i) = self.slot_idx(id) else { return };
        // It failed to start while the command log was held for it: the
        // commands held go to whoever else listens, not to it.
        let held =
            self.slots[i].hold_since.is_some() && self.slots[i].state == SlotState::Activating;
        let pending = if held {
            self.commands.pending_commands()
        } else {
            0
        };
        let suspended = {
            let s = &mut self.slots[i];
            s.log.host(&failure.message());
            let susp = s.lifecycle.record_failure(Instant::now());
            s.state = SlotState::Idle;
            s.failed = Some(failure.message());
            if susp {
                s.failed = Some(format!(
                    "{} (stopped {} times in {} minutes; suspended for this session)",
                    failure.message(),
                    crate::activation::MAX_CRASHES,
                    crate::activation::CRASH_WINDOW.as_secs() / 60
                ));
            }
            s.pending.clear();
            susp
        };
        let message = self.slots[i].failed.clone().unwrap_or_default();
        let _ = suspended;
        self.views_end(id, view_loop::End::Failed(&failure));
        self.teardown(id);
        // Still attached: others listen and are given what was held, so
        // the plugin is told of it when it runs. Detached: the log counts
        // them, and its next instance gets that gap.
        if self.commands_attached {
            self.slots[i].unstarted += pending;
        }
        self.env.requests.push(PluginRequest::Problem {
            plugin: id.to_owned(),
            message,
        });
    }

    /// Sends or queues a call (activating the plugin when idle).
    fn call(&mut self, id: &str, call: Call, reason: Option<String>) {
        let Some(i) = self.slot_idx(id) else { return };
        let s = &mut self.slots[i];
        if !s.usable() {
            return;
        }
        if s.lifecycle.suspended {
            self.env.requests.push(PluginRequest::Problem {
                plugin: id.to_owned(),
                message: "is suspended after repeated failures; enable it again on the plugin page"
                    .into(),
            });
            return;
        }
        match s.state {
            SlotState::Active => {
                if let Some(w) = &s.worker {
                    s.busy += 1;
                    s.last_call = Instant::now();
                    let _ = w.send(WorkerMsg::Call(call));
                }
            }
            // Timer ticks and UI answers belong to an instance; with none
            // running there is nothing to deliver them to.
            SlotState::Idle | SlotState::Stopping if reason.is_none() => {}
            SlotState::Activating | SlotState::Stopping | SlotState::Idle => {
                if s.pending.len() >= MAX_PENDING {
                    let message = match &call {
                        Call::Action { name, .. } => not_run(
                            &action_title(&s.manifest, name),
                            "the plugin is still starting. Try again in a moment.",
                        ),
                        _ => "It is still starting and could not take a request. Try again in a moment."
                            .to_owned(),
                    };
                    self.env.requests.push(PluginRequest::Refused {
                        plugin: id.to_owned(),
                        message,
                    });
                    return;
                }
                s.pending.push_back(call);
                if s.state == SlotState::Idle
                    && let Some(r) = reason
                {
                    self.activate(id, r, None);
                } else if s.state == SlotState::Stopping {
                    s.after_stop =
                        AfterStop::Reactivate(reason.unwrap_or_else(|| "onCommand".into()));
                }
            }
        }
    }

    fn run_action(&mut self, action: ActionRef, context: Invocation) {
        if let Some((plugin, view)) = crabitty_core::plugins::view_action_target(&action) {
            let (plugin, view) = (plugin.to_owned(), view.to_owned());
            self.view_open_by_user(&plugin, &view, context);
            return;
        }
        let Some((plugin, name)) = crabitty_plugin_api::id::split_action(action.id()) else {
            return;
        };
        let id = plugin.as_str().to_owned();
        let Some(i) = self.slot_idx(&id) else { return };
        let s = &self.slots[i];
        let Some(decl) = s.manifest.action(name.as_str()) else {
            self.env.requests.push(PluginRequest::Refused {
                plugin: id,
                message: format!(
                    "There is no action called \u{201c}{}\u{201d}.",
                    crate::sanitize::line(name.as_str(), 64)
                ),
            });
            return;
        };
        use crabitty_plugin_api::manifest::ArgumentKind;
        let arg = action.arg().map(str::to_owned);
        let why = match (decl.argument, &arg) {
            (ArgumentKind::None, Some(_)) => Some("it takes no argument."),
            (ArgumentKind::Required, None) => Some("it needs an argument."),
            _ => None,
        };
        if let Some(why) = why {
            self.env.requests.push(PluginRequest::Refused {
                plugin: id,
                message: not_run(&action_title(&s.manifest, name.as_str()), why),
            });
            return;
        }
        let reason = format!("onCommand:{}", name.as_str());
        self.call(
            &id,
            Call::Action {
                name: name.as_str().to_owned(),
                argument: arg,
                context,
            },
            Some(reason),
        );
    }

    fn ui(&mut self, plugin: &str, event: UiEvent) {
        let Some(i) = self.slot_idx(plugin) else {
            return;
        };
        let Some(sh) = self.slots[i].shared.clone() else {
            return;
        };
        // First-use answers go to the waiting host call.
        if let UiEvent::Confirmed(p, yes) = &event
            && let Some(tx) = lock(&sh.pending_confirms).remove(p)
        {
            let _ = tx.send(*yes);
            return;
        }
        if let UiEvent::Cancelled(p) = &event
            && let Some(tx) = lock(&sh.pending_confirms).remove(p)
        {
            let _ = tx.send(false);
            return;
        }
        // Askpass answers go to the waiting program, never to the plugin.
        if let UiEvent::Text(p, text) = &event
            && let Some(tx) = lock(&sh.pending_secrets).remove(p)
        {
            let _ = tx.send(Some(text.clone()));
            return;
        }
        if let UiEvent::Cancelled(p) = &event
            && let Some(tx) = lock(&sh.pending_secrets).remove(p)
        {
            let _ = tx.send(None);
            return;
        }
        let mut handle = None;
        match &event {
            UiEvent::Confirmed(p, _)
            | UiEvent::Text(p, _)
            | UiEvent::Picked(p, _)
            | UiEvent::Cancelled(p) => {
                if lock(&sh.prompts).remove(p).is_none() {
                    return;
                }
            }
            UiEvent::FileChosen(p, path) => {
                if lock(&sh.prompts).remove(p).is_none() {
                    return;
                }
                let h = self.env.next_id();
                lock(&sh.files).insert(h, path.clone());
                handle = Some(h);
            }
            UiEvent::PanelClosed(panel) => {
                if !lock(&sh.panels).remove(panel) {
                    return;
                }
            }
            UiEvent::Button { panel, .. }
            | UiEvent::Row { panel, .. }
            | UiEvent::Submitted { panel, .. } => {
                if !lock(&sh.panels).contains(panel) {
                    return;
                }
            }
        }
        self.call(plugin, Call::Ui(event, handle), None);
    }

    fn core_event(&mut self, event: CoreEvent) {
        if let CoreEvent::UriOpened(uri) = &event {
            self.uri_opened(uri);
            return;
        }
        if let CoreEvent::PaneClosed(p) = &event {
            for s in &self.slots {
                if let Some(sh) = &s.shared {
                    lock(&sh.owned_panes).remove(&p.0);
                }
            }
            if self.muxes.remove(&p.0).is_some() {
                self.env.panes.subscribe_output(*p, None);
            }
            self.remote.vias.forget(p.0);
        }
        let Some((kind, pane)) = crate::events::kind_of(&event) else {
            return;
        };
        // onEvent activation.
        let trigger = match kind {
            k if k == Kinds::PANES => Some("panes"),
            k if k == Kinds::BELL => Some("bell"),
            _ => None,
        };
        if let Some(t) = trigger {
            let ids: Vec<String> = self
                .slots
                .iter()
                .filter(|s| {
                    s.usable()
                        && s.state == SlotState::Idle
                        && s.manifest
                            .activation
                            .contains(&ActivationEvent::Event(t.into()))
                })
                .map(|s| s.id().to_owned())
                .collect();
            for id in ids {
                self.activate(&id, format!("onEvent:{t}"), None);
            }
        }
        let kbit = bit(kind);
        let snapshot = if matches!(event, CoreEvent::PaneOpened { .. }) {
            self.env.panes.panes()
        } else {
            Vec::new()
        };
        for s in &self.slots {
            let Some(sh) = &s.shared else { continue };
            if !lock(&sh.subscription).wants(kbit, pane) {
                continue;
            }
            let e = match &event {
                CoreEvent::PaneOpened { window, tab, pane } => {
                    let own = lock(&sh.owned_panes).contains(&pane.0);
                    let info = snapshot
                        .iter()
                        .find(|p| p.pane == *pane)
                        .cloned()
                        .map(|p| crate::ctx::pane_info(p, own))
                        .unwrap_or(
                            crate::bindings::plugin::crabitty::plugin::terminal::PaneInfo {
                                id: pane.0,
                                tab: tab.0,
                                window: window.0,
                                title: String::new(),
                                cwd: None,
                                foreground: None,
                                profile: None,
                                rows: 0,
                                cols: 0,
                                focused: false,
                                integrated: false,
                                opened_by_caller: own,
                            },
                        );
                    ev::Event::PaneOpened(info)
                }
                CoreEvent::PaneClosed(p) => ev::Event::PaneClosed(p.0),
                CoreEvent::PaneFocused(p) => ev::Event::PaneFocused(p.0),
                CoreEvent::TitleChanged(p, t) => ev::Event::TitleChanged((p.0, t.clone())),
                CoreEvent::CwdChanged(p, c) => ev::Event::CwdChanged((p.0, c.clone())),
                CoreEvent::Bell(p) => ev::Event::Bell(p.0),
                CoreEvent::ConfigReloaded => ev::Event::SettingsChanged,
                CoreEvent::Appearance(d) => ev::Event::AppearanceChanged(*d),
                CoreEvent::UriOpened(_) => continue,
            };
            sh.push_event(e, kbit);
        }
        if matches!(event, CoreEvent::PaneOpened { .. }) {
            self.update_subscriptions();
        }
    }

    /// A link whose scheme a plugin registered (`onUri:<scheme>`) was
    /// opened: the URI goes to the first usable plugin (in load order)
    /// that registered the scheme, activating it if needed (spec 4.2).
    fn uri_opened(&mut self, uri: &str) {
        let Some(scheme) = uri_scheme(uri) else {
            return;
        };
        if uri.len() > MAX_URI || uri.chars().any(char::is_control) {
            return;
        }
        let id = self
            .slots
            .iter()
            .find(|s| {
                s.usable()
                    && s.manifest
                        .activation
                        .contains(&ActivationEvent::Uri(scheme.clone()))
            })
            .map(|s| s.id().to_owned());
        if let Some(id) = id {
            self.call(
                &id,
                Call::Uri(uri.to_owned()),
                Some(format!("onUri:{scheme}")),
            );
        }
    }

    /// Output subscriptions per pane and the command log attachment.
    fn update_subscriptions(&mut self) {
        let out = bit(Kinds::OUTPUT);
        let cmd = bit(Kinds::COMMANDS);
        let subscribers: Vec<Arc<PluginShared>> =
            self.slots.iter().filter_map(|s| s.shared.clone()).collect();
        let wants_output: Vec<&Arc<PluginShared>> = subscribers
            .iter()
            .filter(|s| lock(&s.subscription).kinds & out != 0)
            .collect();
        let panes: Vec<u64> = if wants_output.is_empty() {
            Vec::new()
        } else {
            self.env.panes.panes().iter().map(|p| p.pane.0).collect()
        };
        let mut keep = Vec::new();
        for p in panes {
            let subs: Vec<Arc<PluginShared>> = wants_output
                .iter()
                .filter(|s| lock(&s.subscription).wants(out, Some(p)))
                .map(|s| (*s).clone())
                .collect();
            if subs.is_empty() {
                continue;
            }
            keep.push(p);
            match self.muxes.get(&p) {
                Some(m) => *lock(&m.subs) = subs,
                None => {
                    let m = Arc::new(OutputMux {
                        subs: Mutex::new(subs),
                    });
                    self.env
                        .panes
                        .subscribe_output(PaneId(p), Some(m.clone() as Arc<dyn OutputSink>));
                    self.muxes.insert(p, m);
                }
            }
        }
        let gone: Vec<u64> = self
            .muxes
            .keys()
            .filter(|p| !keep.contains(p))
            .copied()
            .collect();
        for p in gone {
            self.muxes.remove(&p);
            self.env.panes.subscribe_output(PaneId(p), None);
        }
        let starting = self
            .slots
            .iter()
            .any(|s| s.state == SlotState::Activating && s.hold_since.is_some());
        let attach = subscribers
            .iter()
            .any(|s| lock(&s.subscription).kinds & cmd != 0)
            || self.remote.capture.is_on()
            || starting;
        if attach != self.commands_attached {
            if attach {
                self.commands.attach();
                self.next_command_poll = Instant::now();
            } else {
                // A gap is recorded from now on (spec 9.5).
                self.commands.detach();
                self.held_for.clear();
            }
            self.commands_attached = attach;
        }
        self.sync_hold(Instant::now());
        self.refresh_recordings();
    }

    fn poll_commands(&mut self) {
        if !self.commands_attached {
            return;
        }
        // Held for an instance that is starting: kept for it.
        self.sync_hold(Instant::now());
        if self.commands.is_held() {
            return;
        }
        // API 1.3 `begin`, `elevated`, `end` (`remote_loop::deliver_capture`).
        let capture = self.commands.drain_capture();
        self.deliver_capture(capture);
        // What the log could not keep while held was told to them.
        if !self
            .slots
            .iter()
            .any(|s| s.state == SlotState::Activating && s.hold_since.is_some())
        {
            self.held_for.clear();
        }
        let events = self.commands.drain();
        if events.is_empty() {
            return;
        }
        // An instance still starting after the hold ran out is not given
        // these: it is told how many commands when it runs.
        let commands: u64 = events
            .iter()
            .map(|e| match e {
                CommandEvent::Finished(_) => 1,
                CommandEvent::Gap { missed } => *missed,
            })
            .sum();
        for s in &mut self.slots {
            if s.state == SlotState::Activating && s.hold_since.is_some() {
                s.unstarted = s.unstarted.saturating_add(commands);
            }
        }
        let cmd = bit(Kinds::COMMANDS);
        for s in &self.slots {
            let Some(sh) = &s.shared else { continue };
            for e in &events {
                match e {
                    CommandEvent::Gap { missed } if sh.ext.detailed_loss() => {
                        // The core counted them while the plugin was not
                        // listening (`detailed-loss`).
                        sh.ext.push_loss(
                            cmd,
                            *missed,
                            crabitty_plugin_rpc::remote::LossReason::PluginInactive,
                        );
                    }
                    CommandEvent::Gap { missed } => lock(&sh.events).add_lost(*missed, cmd),
                    CommandEvent::Finished(r) => {
                        if !lock(&sh.subscription).wants(cmd, Some(r.pane.0)) {
                            continue;
                        }
                        let ms = |t: SystemTime| {
                            t.duration_since(SystemTime::UNIX_EPOCH)
                                .map_or(0, |d| d.as_millis() as u64)
                        };
                        let started = r.output_started.map(|s| {
                            ms(r.finished_at
                                .checked_sub(r.finished.saturating_duration_since(s))
                                .unwrap_or(r.finished_at))
                        });
                        sh.push_event(
                            ev::Event::CommandFinished(ev::Command {
                                pane: r.pane.0,
                                tab: r.tab.0,
                                window: r.window.0,
                                command_line: r.command.clone(),
                                cwd: r.cwd.clone(),
                                exit_code: r.exit_code,
                                started,
                                finished: ms(r.finished_at),
                                duration_ms: r.duration.map(|d| d.as_millis() as u64),
                            }),
                            cmd,
                        );
                    }
                }
            }
            sh.nudge();
        }
    }

    fn set_enabled(&mut self, id: &str, enabled: bool) {
        let Some(i) = self.slot_idx(id) else { return };
        if self.slots[i].disabled == !enabled {
            return;
        }
        self.slots[i].disabled = !enabled;
        self.slots[i].entry.enabled = enabled;
        self.index_dirty = true;
        if enabled {
            self.check_availability();
            let s = self.slot(id).expect("slot");
            let stopping = s.state == SlotState::Stopping;
            if s.usable()
                && s.manifest
                    .activation
                    .contains(&ActivationEvent::StartupFinished)
            {
                if stopping {
                    // Enabled again before the instance of the disable has
                    // stopped (a service gets up to its grace period):
                    // activate once it has, instead of dropping it.
                    self.slots[i].after_stop = AfterStop::Reactivate("onStartupFinished".into());
                } else {
                    self.activate(id, "onStartupFinished".into(), None);
                }
            }
        } else {
            self.deactivate(id, AfterStop::Nothing);
            // Close its UI at once, without waiting for `deactivate`.
            if let Some(sh) = self.slots[i].shared.clone() {
                for p in lock(&sh.panels).drain() {
                    self.env.requests.push(PluginRequest::ClosePanel {
                        plugin: id.to_owned(),
                        panel: p,
                    });
                }
                for (p, _) in lock(&sh.prompts).drain() {
                    self.env.requests.push(PluginRequest::ClosePrompt {
                        plugin: id.to_owned(),
                        prompt: p,
                    });
                }
                lock(&sh.timers).clear();
                *lock(&sh.subscription) = Default::default();
            }
            self.slots[i].status.clear();
            self.slots[i].status_icon.clear();
            self.slots[i].status_icon_pending.clear();
            self.timers.retain(|_, t| t.plugin != id);
            self.views_end(id, view_loop::End::SwitchedOff);
            self.update_subscriptions();
            self.check_availability();
        }
        self.dirty = true;
    }

    fn worker_event(&mut self, id: &str, generation: u64, event: WorkerEvent) {
        let Some(i) = self.slot_idx(id) else { return };
        if self.slots[i].retiring.is_some_and(|(g, _)| g == generation) {
            // An instance replaced while it ran: only its end counts. Its
            // process parts go now; its saved state does not reach the new
            // version, and a failure while stopping is not counted.
            if matches!(event, WorkerEvent::Stopped(_) | WorkerEvent::Failed(_)) {
                let s = &mut self.slots[i];
                s.retiring = None;
                s.state = SlotState::Idle;
                s.saved_state = None;
                self.teardown(id);
                self.after_stop(id);
            }
            return;
        }
        if !self.is_current(id, generation) {
            return;
        }
        match event {
            WorkerEvent::Activated { us } => {
                crabitty_core::trace::mark_with(
                    "plugin_activated",
                    &[
                        crabitty_core::trace::Field::Int("us", us as i64),
                        crabitty_core::trace::Field::Int("ms", (us / 1000) as i64),
                    ],
                );
                let s = &mut self.slots[i];
                s.log.host(&format!("activated in {us} µs"));
                if s.state == SlotState::Stopping {
                    return;
                }
                s.state = SlotState::Active;
                s.lifecycle.last_used = Some(Instant::now());
                s.hold_since = None;
                // Commands it was not given while it was not running yet:
                // one loss, with that reason.
                let unstarted = std::mem::take(&mut s.unstarted);
                if unstarted > 0
                    && let Some(sh) = &s.shared
                {
                    let cmd = bit(Kinds::COMMANDS);
                    if sh.ext.detailed_loss() {
                        sh.ext.push_loss(
                            cmd,
                            unstarted,
                            crabitty_plugin_rpc::remote::LossReason::PluginInactive,
                        );
                    } else {
                        lock(&sh.events).add_lost(unstarted, cmd);
                    }
                    sh.nudge();
                }
                let pending: Vec<Call> = s.pending.drain(..).collect();
                for c in pending {
                    if let Some(w) = &s.worker {
                        s.busy += 1;
                        let _ = w.send(WorkerMsg::Call(c));
                    }
                }
                if s.busy == 0 {
                    for t in std::mem::take(&mut s.syncs) {
                        let _ = t.send(false);
                    }
                }
                self.dirty = true;
                // The hold for it ends: what was kept goes out at once.
                self.update_subscriptions();
                self.next_command_poll = Instant::now();
                self.window_started(id);
                self.views_pump(id);
            }
            WorkerEvent::Failed(f) => {
                let stopping = self.slots[i].state == SlotState::Stopping;
                if stopping {
                    // It was going away anyway.
                    self.slots[i].state = SlotState::Idle;
                    self.teardown(id);
                    self.after_stop(id);
                } else {
                    self.handle_failure(id, f);
                }
            }
            WorkerEvent::Done { call, error } => {
                let s = &mut self.slots[i];
                s.busy = s.busy.saturating_sub(1);
                s.last_call = Instant::now();
                if let Call::Timer(t) = &call {
                    s.timers_in_flight.retain(|x| x != t);
                }
                let what = match &call {
                    Call::Action { name, .. } => Some(name.clone()),
                    Call::Uri(_) => Some("opening a link".to_owned()),
                    _ => None,
                };
                if let (Some(e), Some(name)) = (error, what) {
                    s.log.host(&format!("{name} failed: {e}"));
                    // The plugin answered: it refused or could not do what
                    // was asked, and it is still running.
                    let message = match &call {
                        Call::Action { name, .. } => not_run(&action_title(&s.manifest, name), &e),
                        _ => format!("The link did not open: {}", e.trim()),
                    };
                    self.env.requests.push(PluginRequest::Refused {
                        plugin: id.to_owned(),
                        message,
                    });
                }
                let s = &mut self.slots[i];
                if s.busy == 0 {
                    for t in std::mem::take(&mut s.syncs) {
                        let _ = t.send(false);
                    }
                }
            }
            WorkerEvent::Stopped(state) => {
                self.slots[i].state = SlotState::Idle;
                self.slots[i].saved_state = state;
                self.teardown(id);
                self.after_stop(id);
            }
            WorkerEvent::View {
                id: request,
                answer,
            } => self.view_answered(id, request, answer),
        }
    }

    fn after_stop(&mut self, id: &str) {
        let Some(i) = self.slot_idx(id) else { return };
        let after = std::mem::replace(&mut self.slots[i].after_stop, AfterStop::Nothing);
        match after {
            AfterStop::Nothing => {
                if !self.slots[i].pending.is_empty() && self.shutting_down.is_none() {
                    self.activate(id, "onCommand".into(), None);
                }
            }
            AfterStop::Reactivate(reason) => {
                let restored = self.slots[i].saved_state.take();
                self.activate(id, reason, restored);
            }
        }
        self.views_pump(id);
        if let Some(t) = &self.shutting_down
            && self
                .slots
                .iter()
                .all(|s| matches!(s.state, SlotState::Idle))
        {
            let _ = t.send(());
        }
    }

    fn status(&mut self, id: &str, item: String, window: Option<u64>, status: Option<StatusValue>) {
        let now = Instant::now();
        let Some(s) = self.slot(id) else { return };
        // An instance that has been torn down keeps its generation until
        // the next one starts: what it sent after its end is dropped.
        if s.shared.is_none() {
            return;
        }
        let lim = s
            .status_limit
            .entry(item.clone())
            .or_insert_with(|| RateLimiter::new(STATUS_PER_SECOND));
        if lim.allow_at(now) {
            s.status_pending.remove(&(item.clone(), window));
            match status {
                Some(v) => {
                    s.status.insert((item, window), v);
                }
                None => {
                    s.status.remove(&(item, window));
                }
            }
            self.dirty = true;
        } else {
            let at = now + lim.wait_at(now);
            s.status_pending.insert((item, window), (status, at));
        }
    }

    /// An icon choice (`ui2.set-status-icon`): kept as a status value is,
    /// counted by the same limiter of the item, so the two calls together
    /// make at most [`STATUS_PER_SECOND`] updates a second per item; extra
    /// ones wait and the newest of each is applied.
    fn status_icon(
        &mut self,
        id: &str,
        item: String,
        window: Option<u64>,
        look: Option<StatusLook>,
    ) {
        let now = Instant::now();
        let Some(s) = self.slot(id) else { return };
        if s.shared.is_none() {
            return;
        }
        let lim = s
            .status_limit
            .entry(item.clone())
            .or_insert_with(|| RateLimiter::new(STATUS_PER_SECOND));
        if lim.allow_at(now) {
            s.status_icon_pending.remove(&(item.clone(), window));
            match look {
                Some(v) => {
                    s.status_icon.insert((item, window), v);
                }
                None => {
                    s.status_icon.remove(&(item, window));
                }
            }
            self.dirty = true;
        } else {
            let at = now + lim.wait_at(now);
            s.status_icon_pending.insert((item, window), (look, at));
        }
    }

    fn flush_status(&mut self, now: Instant) {
        for s in &mut self.slots {
            let due: Vec<(String, Option<u64>)> = s
                .status_icon_pending
                .iter()
                .filter(|(_, (_, at))| *at <= now)
                .map(|(k, _)| k.clone())
                .collect();
            for k in due {
                if let Some((v, _)) = s.status_icon_pending.remove(&k) {
                    if let Some(l) = s.status_limit.get_mut(&k.0) {
                        let _ = l.allow_at(now);
                    }
                    match v {
                        Some(v) => {
                            s.status_icon.insert(k, v);
                        }
                        None => {
                            s.status_icon.remove(&k);
                        }
                    }
                    self.dirty = true;
                }
            }
        }
        for s in &mut self.slots {
            let due: Vec<(String, Option<u64>)> = s
                .status_pending
                .iter()
                .filter(|(_, (_, at))| *at <= now)
                .map(|(k, _)| k.clone())
                .collect();
            for k in due {
                if let Some((v, _)) = s.status_pending.remove(&k) {
                    if let Some(l) = s.status_limit.get_mut(&k.0) {
                        let _ = l.allow_at(now);
                    }
                    match v {
                        Some(v) => {
                            s.status.insert(k, v);
                        }
                        None => {
                            s.status.remove(&k);
                        }
                    }
                    self.dirty = true;
                }
            }
        }
    }

    fn fire_timers(&mut self, now: Instant) {
        while let Some((&(at, seq), _)) = self.timers.iter().next() {
            if at > now {
                break;
            }
            let t = self.timers.remove(&(at, seq)).expect("timer");
            let Some(i) = self.slot_idx(&t.plugin) else {
                continue;
            };
            let Some(sh) = self.slots[i].shared.clone() else {
                continue;
            };
            if !lock(&sh.timers).contains(&t.id) {
                continue;
            }
            if let Some(p) = t.period {
                self.timer_seq += 1;
                self.timers.insert(
                    (now + p, self.timer_seq),
                    TimerEntry {
                        plugin: t.plugin.clone(),
                        id: t.id,
                        period: Some(p),
                    },
                );
            } else {
                lock(&sh.timers).remove(&t.id);
            }
            // A slow plugin does not pile up ticks of one timer.
            if self.slots[i].timers_in_flight.contains(&t.id) {
                continue;
            }
            self.slots[i].timers_in_flight.push(t.id);
            self.call(&t.plugin, Call::Timer(t.id), None);
        }
    }

    fn unload_idle(&mut self, now: Instant) {
        let idle: Vec<String> = self
            .slots
            .iter()
            .filter(|s| {
                s.state == SlotState::Active
                    && s.busy == 0
                    && now.saturating_duration_since(s.last_call) >= crate::activation::IDLE_UNLOAD
                    && s.shared.as_ref().is_some_and(|sh| !sh.pinned())
                    && !self.views.pins(s.id())
            })
            .map(|s| s.id().to_owned())
            .collect();
        for id in idle {
            if let Some(s) = self.slot(&id) {
                s.log.host("unloaded after 10 minutes without use");
            }
            self.deactivate(&id, AfterStop::Nothing);
        }
    }

    fn check_stamps(&mut self) {
        let idx = FileStamp::of(&self.env.layout.index_file()).unwrap_or_default();
        if idx != self.index_stamp {
            self.index_stamp = idx;
            if let Ok(mut index) = ManifestIndex::read(&self.env.layout.index_file()) {
                // Another process wrote it, and that may be another build
                // of the application (a session daemon from before an
                // update beside a newer window, or the other way round):
                // its bundled entries name its own folder. This build
                // keeps to its own; nothing is written back for that.
                crate::indexio::refresh(&self.env.layout, &mut index);
                crate::indexio::add_new(&self.env.layout, &mut index);
                self.reconcile(index);
            }
        }
        let g = FileStamp::of(&grants_file(&self.env)).unwrap_or_default();
        if g != self.grants_stamp {
            self.grants_stamp = g;
            self.reload_grants();
        }
        // Developer directories.
        let dev: Vec<(String, PathBuf, FileStamp, FileStamp)> = self
            .slots
            .iter()
            .filter_map(|s| {
                s.dev
                    .as_ref()
                    .map(|(d, a, b)| (s.id().to_owned(), d.clone(), *a, *b))
            })
            .collect();
        for (id, dir, toml, wasm) in dev {
            let t = FileStamp::of(&dir.join("plugin.toml")).unwrap_or_default();
            let w = self
                .slot(&id)
                .and_then(|s| crate::indexio::entry_file(&dir, &s.manifest))
                .and_then(|p| FileStamp::of(&p).ok())
                .unwrap_or_default();
            if t != toml || w != wasm {
                self.reload(&id);
            }
        }
    }

    /// Grants changed on disk (revoke, install consent): recompute; a
    /// running plugin whose grants changed is deactivated and activated
    /// again with the new set (spec 7.2).
    fn reload_grants(&mut self) {
        let mut restart = Vec::new();
        for s in &mut self.slots {
            let stored = stored_grants(&self.env, &s.manifest.id);
            let fresh = GrantSet::compute_with_times(&s.manifest, s.entry.trust, &stored);
            if fresh.granted() != s.grants.granted() {
                s.grants = Arc::new(fresh);
                if matches!(s.state, SlotState::Active | SlotState::Activating) {
                    restart.push(s.id().to_owned());
                }
            }
        }
        for id in restart {
            self.deactivate(&id, AfterStop::Reactivate("onStartupFinished".into()));
        }
    }

    /// Developer mode (spec 4.9): `save-state`, deactivate, re-read,
    /// recompile, activate with the state.
    fn reload(&mut self, id: &str) {
        let Some(i) = self.slot_idx(id) else { return };
        let Some((dir, _, _)) = self.slots[i].dev.clone() else {
            return;
        };
        let entry = match crate::indexio::scan_dir(&dir, crabitty_plugin_api::TrustLevel::Unsigned)
        {
            Ok(e) => e,
            Err(e) => {
                self.slots[i].log.host(&format!("reload: {e}"));
                return;
            }
        };
        if entry.manifest.id.as_str() != id {
            self.slots[i]
                .log
                .host("reload: the plugin id changed; add the directory again");
            return;
        }
        let was = self.slots[i].state;
        let running = matches!(
            was,
            SlotState::Active | SlotState::Activating | SlotState::Stopping
        );
        if running
            && was != SlotState::Stopping
            && let Some(w) = &self.slots[i].worker
        {
            let _ = w.send(WorkerMsg::Stop {
                save_state: was == SlotState::Active,
                quitting: false,
            });
        }
        let log = self.slots[i].log.clone();
        let generation = self.slots[i].generation;
        let stamps = dev_stamps(&dir, &entry.manifest);
        let mut fresh = Slot::new(entry, &[]);
        fresh.log = log;
        fresh.dev = Some((dir, stamps.0, stamps.1));
        fresh.worker = self.slots[i].worker.take();
        fresh.shared = self.slots[i].shared.take();
        fresh.generation = generation;
        if running {
            // The old instance's `Stopped` (same generation) brings the
            // saved state; the new code is activated with it.
            fresh.state = SlotState::Stopping;
            fresh.after_stop = AfterStop::Reactivate("onStartupFinished".into());
        }
        self.slots[i] = fresh;
        self.slots[i].log.host("reloading (developer mode)");
        self.check_availability();
    }

    fn add_dev(&mut self, dir: PathBuf) -> Result<String, String> {
        if !self.config.developer_mode {
            return Err("developer mode is off (plugins.developer_mode)".into());
        }
        let dir = dir.canonicalize().map_err(|e| e.to_string())?;
        let entry = crate::indexio::scan_dir(&dir, crabitty_plugin_api::TrustLevel::Unsigned)?;
        let id = entry.manifest.id.to_string();
        if self
            .slots
            .iter()
            .any(|s| s.id() == id && s.entry.trust == crabitty_plugin_api::TrustLevel::Bundled)
        {
            return Err("bundled plugins cannot be replaced in developer mode".into());
        }
        let stamps = dev_stamps(&dir, &entry.manifest);
        self.install_dev(dir, stamps, entry);
        Ok(id)
    }

    /// Puts a development copy in place of its plugin. A slot whose
    /// instance is starting, running or stopping is replaced as
    /// [`Self::reconcile`] does ([`Self::replace_running`]), so that
    /// instance is torn down when it reports its end and the copy starts
    /// only then; an idle or missing slot is replaced at once.
    fn install_dev(&mut self, dir: PathBuf, stamps: (FileStamp, FileStamp), entry: IndexEntry) {
        let id = entry.manifest.id.to_string();
        let startup = entry
            .manifest
            .activation
            .contains(&ActivationEvent::StartupFinished);
        let running = self
            .slot_idx(&id)
            .filter(|&i| self.slots[i].state != SlotState::Idle);
        if let Some(i) = running {
            self.replace_running(i, entry);
            let s = &mut self.slots[i];
            s.dev = Some((dir, stamps.0, stamps.1));
            s.log
                .host("loaded from a development directory (unsigned, dev)");
            self.check_availability();
            if let Some(s) = self.slot(&id)
                && startup
                && s.usable()
            {
                s.after_stop = AfterStop::Reactivate("onStartupFinished".into());
            }
            return;
        }
        self.add_entry(entry);
        if let Some(s) = self.slot(&id) {
            s.dev = Some((dir, stamps.0, stamps.1));
            s.log
                .host("loaded from a development directory (unsigned, dev)");
        }
        self.check_availability();
        if startup {
            self.activate(&id, "onStartupFinished".into(), None);
        }
    }

    /// Builds and publishes the contributions.
    fn publish(&mut self) {
        self.generation += 1;
        let now = Instant::now();
        let mut c = Contributions {
            generation: self.generation,
            ..Default::default()
        };
        for s in &self.slots {
            let id = s.id();
            c.plugins.push(PluginSummary {
                id: id.to_owned(),
                name: s.manifest.name.clone(),
                version: s.manifest.version.to_string(),
                trust: s.entry.trust.label(),
                untrusted: s.entry.trust.is_untrusted(),
                state: s.summary_state(),
                high_risk_active: s.high_risk_until.is_some_and(|t| t > now),
                high_risk_capability: s
                    .high_risk_until
                    .is_some_and(|t| t > now)
                    .then(|| s.high_risk_cap.clone())
                    .flatten(),
            });
            c.details.push(self.detail(s));
            // Settings of every installed plugin, switched on or not, and
            // whether it runs in this host or not (the plugins page).
            if !s.manifest.settings.is_empty() {
                c.settings
                    .push(crate::activation::settings_page(&s.manifest));
            }
            if !s.usable() {
                continue;
            }
            for a in &s.manifest.actions {
                let Ok(r) = ActionRef::parse(&format!("{id}.{}", a.name.as_str())) else {
                    continue;
                };
                if a.palette {
                    let mut e = Entry::new(r.clone(), a.title.clone(), Category::Plugin);
                    e.keywords = s.manifest.name.clone().into();
                    c.palette.push(e);
                }
                for k in &a.keys {
                    c.keybinds.push((k.clone(), r.clone()));
                }
            }
            for v in &s.manifest.views {
                c.palette.extend(crabitty_core::plugins::view_palette_entry(
                    id,
                    &s.manifest.name,
                    &v.id,
                    &v.title,
                ));
            }
            for p in &s.entry.palette {
                let text = match &p.argument {
                    Some(arg) => format!("{id}.{}:{arg}", p.action),
                    None => format!("{id}.{}", p.action),
                };
                if let Ok(r) = ActionRef::parse(&text) {
                    let mut e = Entry::new(r, p.title.clone(), Category::Plugin);
                    e.keywords = format!("{} {}", s.manifest.name, p.keywords).into();
                    c.palette.push(e);
                }
            }
            for m in &s.manifest.menus {
                let Ok(r) = ActionRef::parse(&format!("{id}.{}", m.action)) else {
                    continue;
                };
                c.menus.push(MenuContribution {
                    place: match m.location {
                        MenuLocation::Context => MenuPlace::Context,
                        MenuLocation::Tab => MenuPlace::Tab,
                        MenuLocation::NewTab => MenuPlace::NewTab,
                    },
                    label: m.title.clone(),
                    action: r,
                    plugin: id.to_owned(),
                });
            }
            if s.starting_shown {
                c.status.push(StatusSegment {
                    plugin: id.to_owned(),
                    item: STARTING_ITEM.to_owned(),
                    window: None,
                    text: format!("Starting {}\u{2026}", s.manifest.name),
                    tooltip: Some("Preparing the plugin for its first run".into()),
                    action: None,
                    tone: Tone::Normal,
                    right: true,
                    priority: i16::MAX,
                    icon: None,
                    short: None,
                });
            }
            for ((item, window), v) in &s.status {
                let Some(decl) = s.manifest.status.iter().find(|d| d.id == *item) else {
                    continue;
                };
                // The choice for this window, else the one for every
                // window (API 1.7); a plugin that never chose shows words.
                let look = s
                    .status_icon
                    .get(&(item.clone(), *window))
                    .or_else(|| s.status_icon.get(&(item.clone(), None)));
                c.status.push(StatusSegment {
                    plugin: id.to_owned(),
                    item: item.clone(),
                    window: window.map(WindowId),
                    text: v.text.clone(),
                    tooltip: v.tooltip.clone(),
                    action: v.action.clone(),
                    tone: v.tone,
                    right: matches!(decl.side, StatusSide::Right),
                    priority: decl.priority,
                    icon: look.map(|l| l.icon),
                    short: look.and_then(|l| l.short.clone()),
                });
            }
            for a in &s.manifest.activation {
                if let ActivationEvent::Uri(scheme) = a {
                    let scheme = scheme.to_ascii_lowercase();
                    if !crabitty_core::links::BUILT_IN_SCHEMES.contains(&scheme.as_str())
                        && !c.uri_schemes.contains(&scheme)
                    {
                        c.uri_schemes.push(scheme);
                    }
                }
            }
            for p in &s.entry.profiles {
                // Kept from an earlier run: the rule of `set-profiles`
                // holds for it too.
                if p.ssh.is_none() && !crate::ctx::may_start(s.entry.trust, &p.argv, &p.env) {
                    continue;
                }
                c.profiles.push(ProfileContribution {
                    id: format!("{id}/{}", p.name),
                    title: format!("{}: {}", s.manifest.name, p.name),
                    argv: p.argv.clone(),
                    cwd: p.cwd.clone(),
                    env: p.env.clone(),
                    theme: p.theme.clone(),
                    keywords: p.keywords.clone(),
                    ssh: p
                        .ssh
                        .as_ref()
                        .and_then(|x| crate::calls_1_6::launch_of_cached(x, id)),
                });
            }
        }
        *lock(&self.contributions) = Arc::new(c);
        self.publish_manifests();
        self.env.requests.push(PluginRequest::ContributionsChanged);
    }

    /// What the plugins page says about slot `s` besides its summary.
    fn detail(&self, s: &Slot) -> PluginDetail {
        let m = &s.manifest;
        let mut problems = Vec::new();
        let part_of = m.part_of.as_ref().and_then(|named| {
            let Some(whole) = self.slots.iter().find(|o| o.manifest.id == *named) else {
                problems.push("Says it belongs to another plugin that is not installed.".into());
                return None;
            };
            let name = crabitty_core::plugin_ui::sanitize_line(
                &whole.manifest.name,
                crabitty_core::plugin_ui::limits::NAME,
            );
            if whole.entry.trust != s.entry.trust {
                problems.push(format!(
                    "Says it belongs to {name}, which is not installed with the same trust."
                ));
                None
            } else if whole.manifest.part_of.is_some() {
                problems.push(format!(
                    "Says it belongs to {name}, which is itself part of another plugin."
                ));
                None
            } else {
                Some(named.to_string())
            }
        });
        let mut starts: Vec<StartWhen> = Vec::new();
        for a in &m.activation {
            let w = match a {
                ActivationEvent::StartupFinished => continue,
                ActivationEvent::Command(_) => StartWhen::Command,
                ActivationEvent::View(_) => StartWhen::View,
                ActivationEvent::Uri(scheme) => StartWhen::Uri(scheme.to_ascii_lowercase()),
                ActivationEvent::Event(kind) => StartWhen::Event(kind.clone()),
                ActivationEvent::BusEvent(_) => StartWhen::BusEvent,
                ActivationEvent::NotifyKind(_) => StartWhen::NotifyKind,
                ActivationEvent::Hook(_) => StartWhen::Hook,
                ActivationEvent::Channel(_) => StartWhen::Channel,
                ActivationEvent::Session => StartWhen::Session,
            };
            if !starts.contains(&w) {
                starts.push(w);
            }
        }
        let at_startup = if !m.activation.contains(&ActivationEvent::StartupFinished) {
            StartupBand::NotAtStartup
        } else {
            match m.priority {
                Priority::Critical | Priority::PostFirstFrame => StartupBand::FirstFrame,
                Priority::Idle => StartupBand::Idle,
                Priority::OnDemand => StartupBand::OnDemand,
            }
        };
        let ran_this_session = s.lifecycle.last_used.is_some();
        let startup_pending = s.usable()
            && s.failed.is_none()
            && !s.lifecycle.suspended
            && match s.state {
                SlotState::Idle => {
                    !ran_this_session
                        && match at_startup {
                            StartupBand::FirstFrame => !self.first_band_done,
                            StartupBand::Idle => !self.idle_band_done,
                            StartupBand::NotAtStartup | StartupBand::OnDemand => false,
                        }
                }
                SlotState::Stopping => matches!(s.after_stop, AfterStop::Reactivate(_)),
                SlotState::Activating | SlotState::Active => false,
            };
        PluginDetail {
            id: s.id().to_owned(),
            part_of,
            gui: m.runs_in(HostKind::Gui),
            daemon: m.runs_in(HostKind::Daemon),
            starts,
            at_startup,
            ran_this_session,
            startup_pending,
            permissions: s.grants.permissions(s.entry.trust),
            problems,
        }
    }

    fn flush_dirty(&mut self) {
        if self.dirty {
            self.dirty = false;
            self.publish();
        }
        if self.index_dirty {
            self.index_dirty = false;
            let index = self.current_index();
            if crate::indexio::write(&self.env.layout, &index).is_ok() {
                self.index_stamp = FileStamp::of(&self.env.layout.index_file()).unwrap_or_default();
            }
        }
    }

    fn next_wake(&self, now: Instant) -> Instant {
        let mut t = self.next_stamp_check;
        if let Some((&(at, _), _)) = self.timers.iter().next() {
            t = t.min(at);
        }
        if let Some(i) = self.idle_band_at {
            t = t.min(i);
        }
        if self.slots.iter().any(|s| s.state == SlotState::Active) {
            t = t.min(self.next_unload_check);
        }
        for s in &self.slots {
            for (_, at) in s.status_pending.values() {
                t = t.min(*at);
            }
            for (_, at) in s.status_icon_pending.values() {
                t = t.min(*at);
            }
            if let Some(h) = s.high_risk_until
                && h > now
            {
                t = t.min(h);
            }
            if let Some(c) = s.compiling_since {
                let show = c + STARTING_STATUS_AFTER;
                if show > now {
                    t = t.min(show);
                }
            }
        }
        if self.commands_attached {
            t = t.min(self.next_command_poll);
        }
        if let Some(r) = self.remote_wake() {
            t = t.min(r);
        }
        if let Some(v) = self.views.next_due() {
            t = t.min(v);
        }
        t
    }

    fn tick(&mut self, now: Instant) {
        self.fire_timers(now);
        self.flush_status(now);
        if self.idle_band_at.is_some_and(|t| t <= now) {
            self.idle_band_at = None;
            self.idle_band_done = true;
            self.dirty = true;
            let ids: Vec<String> = self
                .slots
                .iter()
                .filter(|s| {
                    s.usable()
                        && s.manifest.priority == Priority::Idle
                        && s.manifest
                            .activation
                            .contains(&ActivationEvent::StartupFinished)
                })
                .map(|s| s.id().to_owned())
                .collect();
            for id in ids {
                self.activate(&id, "onStartupFinished".into(), None);
            }
        }
        for s in &mut self.slots {
            if s.high_risk_until.is_some_and(|t| t <= now) {
                s.high_risk_until = None;
                self.dirty = true;
            }
            // The "Starting" notice appears once the compile has run long
            // enough (published when due; the publish checks the time).
            if !s.starting_shown
                && s.compiling_since
                    .is_some_and(|c| now.saturating_duration_since(c) >= STARTING_STATUS_AFTER)
            {
                s.starting_shown = true;
                self.dirty = true;
            }
        }
        if now >= self.next_unload_check {
            self.next_unload_check = now + UNLOAD_CHECK;
            self.unload_idle(now);
        }
        if self.commands_attached && now >= self.next_command_poll {
            self.next_command_poll = now + COMMAND_POLL;
            self.poll_commands();
        }
        if now >= self.next_stamp_check {
            self.next_stamp_check = now + stamp_check(self.env.mode);
            self.check_stamps();
        }
        self.remote_tick(now);
        self.views_tick(now);
    }

    fn handle(&mut self, msg: HostMsg) -> bool {
        match msg {
            HostMsg::RunAction { action, context } => self.run_action(action, context),
            HostMsg::Ui { plugin, event } => self.ui(&plugin, event),
            HostMsg::Core(e) => {
                if matches!(e, CoreEvent::ConfigReloaded) {
                    self.next_stamp_check = Instant::now();
                }
                self.core_event(e);
            }
            HostMsg::SetEnabled { plugin, enabled } => self.set_enabled(&plugin, enabled),
            HostMsg::Configure(config) => self.config = config,
            HostMsg::UiIdle => {
                self.ui_idle = true;
                if self.idle_band_at.is_some() {
                    self.idle_band_at = Some(Instant::now());
                }
            }
            HostMsg::ReloadGrants => {
                self.grants_stamp = FileStamp::of(&grants_file(&self.env)).unwrap_or_default();
                self.reload_grants();
                // The store changed in this process (a revoke, an install
                // from the plugins page): look at the index now too.
                self.next_stamp_check = Instant::now();
            }
            HostMsg::Resume { plugin } => {
                if let Some(s) = self.slot(&plugin) {
                    s.lifecycle.resume();
                    s.failed = None;
                    let startup = s
                        .manifest
                        .activation
                        .contains(&ActivationEvent::StartupFinished);
                    self.dirty = true;
                    if startup {
                        self.activate(&plugin, "onStartupFinished".into(), None);
                    }
                }
            }
            HostMsg::Shutdown(reply) => {
                self.shutting_down = Some(reply.clone());
                let ids: Vec<String> = self.slots.iter().map(|s| s.id().to_owned()).collect();
                for id in &ids {
                    self.deactivate(id, AfterStop::Nothing);
                }
                if self.commands_attached {
                    self.commands.detach();
                    self.commands_attached = false;
                }
                self.index_dirty = true;
                self.flush_dirty();
                if self.slots.iter().all(|s| s.state == SlotState::Idle) {
                    let _ = reply.send(());
                }
                return false;
            }
            HostMsg::Worker {
                plugin,
                generation,
                event,
            } => self.worker_event(&plugin, generation, event),
            // Messages of an instance count only while it is the slot's
            // current one: an older instance's are dropped.
            HostMsg::Status {
                plugin,
                generation,
                item,
                window,
                status,
            } => {
                if self.is_current(&plugin, generation) {
                    self.status(&plugin, item, window, status);
                }
            }
            HostMsg::StatusIcon {
                plugin,
                generation,
                item,
                window,
                look,
            } => {
                if self.is_current(&plugin, generation) {
                    self.status_icon(&plugin, item, window, look);
                }
            }
            HostMsg::Palette {
                plugin,
                generation,
                entries,
            } => {
                if self.is_current(&plugin, generation)
                    && let Some(s) = self.slot(&plugin)
                {
                    s.entry.palette = entries;
                    self.dirty = true;
                    self.index_dirty = true;
                }
            }
            HostMsg::Profiles {
                plugin,
                generation,
                profiles,
            } => {
                if self.is_current(&plugin, generation)
                    && let Some(s) = self.slot(&plugin)
                {
                    s.entry.profiles = profiles;
                    self.dirty = true;
                    self.index_dirty = true;
                }
            }
            HostMsg::TimerStart {
                plugin,
                generation,
                id,
                delay,
                repeat,
            } => {
                if !self.is_current(&plugin, generation) {
                    return true;
                }
                self.timer_seq += 1;
                self.timers.insert(
                    (Instant::now() + delay, self.timer_seq),
                    TimerEntry {
                        plugin,
                        id,
                        period: repeat.then_some(delay),
                    },
                );
            }
            HostMsg::Subscribed { plugin, generation } => {
                if self.is_current(&plugin, generation) {
                    self.update_subscriptions();
                }
            }
            HostMsg::HighRisk {
                plugin,
                generation,
                capability,
            } => {
                let mut changed = false;
                if self.is_current(&plugin, generation)
                    && let Some(s) = self.slot(&plugin)
                {
                    let was = s.high_risk_until.is_some_and(|t| t > Instant::now());
                    s.high_risk_until = Some(Instant::now() + INDICATOR);
                    changed = !was || s.high_risk_cap.as_deref() != Some(capability.as_str());
                    s.high_risk_cap = Some(capability);
                }
                if changed {
                    self.dirty = true;
                }
            }
            HostMsg::Cancelled {
                plugin,
                generation,
                prompt,
            } => {
                if self.is_current(&plugin, generation) {
                    self.call(&plugin, Call::Ui(UiEvent::Cancelled(prompt), None), None);
                }
            }
            HostMsg::PaneOpened { token, result } => {
                if let Some(tx) = lock(&self.env.open_replies).remove(&token) {
                    let _ = tx.send(result);
                }
            }
            HostMsg::TextSent { token, result } => {
                if let Some(tx) = lock(&self.env.send_replies).remove(&token) {
                    let _ = tx.send(result);
                }
            }
            HostMsg::WindowReply {
                plugin,
                token,
                result,
            } => self.window_reply(&plugin, token, result),
            HostMsg::Window(event) => self.window_event(event),
            HostMsg::Compiling {
                plugin,
                generation,
                on,
            } => {
                if self.is_current(&plugin, generation)
                    && let Some(s) = self.slot(&plugin)
                {
                    s.compiling_since = on.then(Instant::now);
                    if std::mem::take(&mut s.starting_shown) {
                        self.dirty = true;
                    }
                }
            }
            HostMsg::Reload { plugin } => self.reload(&plugin),
            HostMsg::AddDev { dir, reply } => {
                let r = self.add_dev(dir);
                // The caller may run its actions at once.
                self.flush_dirty();
                let _ = reply.send(r);
            }
            HostMsg::Sync(reply) => {
                // What the caller waits for includes published state.
                self.flush_dirty();
                let busy: Vec<usize> = self
                    .slots
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| {
                        s.busy > 0 || !s.pending.is_empty() || s.state == SlotState::Activating
                    })
                    .map(|(i, _)| i)
                    .collect();
                match busy.first() {
                    None => {
                        let _ = reply.send(true);
                    }
                    Some(&i) => self.slots[i].syncs.push(reply),
                }
            }
            HostMsg::Hook { call, reply } => self.hook(call, reply),
            HostMsg::ChannelOpen(o) => self.channel_opened(o),
            HostMsg::ChannelData { chan, bytes } => self.channel_data(chan, bytes),
            HostMsg::ChannelClose { chan, reason } => self.channel_closed(chan, reason),
            HostMsg::ChannelFailed {
                chan,
                reason,
                why,
                kind,
            } => {
                self.channel_failed(chan, reason, &why, kind);
            }
            HostMsg::OpenHost {
                plugin,
                generation,
                chan,
                host,
                serving,
                name,
                quiet,
            } => {
                if self.is_current(&plugin, generation) {
                    self.open_host(&plugin, chan, host, serving, name, quiet);
                }
            }
            HostMsg::SharePublisher { plugin, reply } => {
                let _ = reply.send(self.share_publisher(&plugin));
            }
            HostMsg::PaneVia(via) => self.pane_via(via),
            HostMsg::SshMarksFailed {
                plugin,
                pane,
                alias,
            } => self.ssh_marks_failed(&plugin, pane, &alias),
            HostMsg::Bus(events) => self.bus(events),
            HostMsg::Session(s) => self.session_activity(s),
            HostMsg::CommandStarted(c) => self.command_started(c),
            HostMsg::SetRecording {
                plugin,
                generation,
                pane,
                on,
                reply,
            } => {
                // An instance that is gone cannot leave a recording behind
                // that nobody turns off.
                let r = if self.is_current(&plugin, generation) {
                    self.set_recording(&plugin, pane, on)
                } else {
                    Err(crate::bindings::plugin::crabitty::plugin::types::Error::Gone)
                };
                let _ = reply.send(r);
            }
            HostMsg::RecordingEnded { pane } => self.recording_ended(pane),
            HostMsg::SetCapture {
                plugin,
                generation,
                on,
                options,
                reply,
            } => {
                let r = if self.is_current(&plugin, generation) {
                    self.set_capture(&plugin, generation, on, options);
                    Ok(())
                } else {
                    Err(crate::bindings::plugin::crabitty::plugin::types::Error::Gone)
                };
                let _ = reply.send(r);
            }
            HostMsg::CaptureReady => self.pump_capture(Instant::now()),
            HostMsg::Notify { kind, call } => self.notify(&kind, call),
            HostMsg::View(m) => self.view_msg(m),
        }
        true
    }

    /// Runs the thread until shutdown.
    pub fn run(mut self, rx: Receiver<HostMsg>) {
        self.start();
        let mut running = true;
        loop {
            let now = Instant::now();
            let wake = self.next_wake(now);
            let msg = rx.recv_timeout(wake.saturating_duration_since(now));
            match msg {
                Ok(m) => {
                    running &= self.handle(m);
                    // Handle everything already queued before publishing.
                    while let Ok(m) = rx.try_recv() {
                        running &= self.handle(m);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            self.tick(Instant::now());
            self.flush_dirty();
            if !running {
                // Wait for the workers' `deactivate` (bounded).
                let end =
                    Instant::now() + crate::runtime::LIFECYCLE_TIMEOUT + Duration::from_millis(500);
                while self.slots.iter().any(|s| s.state != SlotState::Idle) {
                    let left = end.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    match rx.recv_timeout(left) {
                        Ok(HostMsg::Worker {
                            plugin,
                            generation,
                            event,
                        }) => self.worker_event(&plugin, generation, event),
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
                if let Some(t) = self.shutting_down.take() {
                    let _ = t.send(());
                }
                return;
            }
        }
    }
}

/// Longest URI delivered to `on-uri`.
pub const MAX_URI: usize = 2048;

/// The lowercase scheme of `uri` (`ssh` in `ssh://host`), if it has a
/// valid one (RFC 3986: a letter, then letters, digits, `+`, `-`, `.`).
pub fn uri_scheme(uri: &str) -> Option<String> {
    let (scheme, _) = uri.split_once(':')?;
    let mut chars = scheme.chars();
    let first = chars.next()?;
    (first.is_ascii_alphabetic()
        && scheme.len() <= 32
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
    .then(|| scheme.to_ascii_lowercase())
}

/// Why a service plugin cannot run here (spec 8.4), if it cannot. Reads
/// the sandbox's strength once, from files (no process is started).
fn service_unavailable(
    s: &Slot,
    sandbox: &mut Option<crate::service::SandboxSupport>,
) -> Option<String> {
    if !cfg!(any(target_os = "linux", target_os = "macos", windows)) {
        return Some("service plugins are not supported on this platform yet".into());
    }
    if crate::indexio::entry_file(&s.entry.dir, &s.manifest).is_none() {
        return Some("no executable for this platform".into());
    }
    if s.entry.trust.is_untrusted() {
        // `Unknown`: the files cannot decide (securityfs unreadable, as in
        // containers and Flatpak); the start itself asks the kernel, and
        // the launcher refuses without Landlock and seccomp (spec 8.4).
        let support = sandbox.get_or_insert_with(|| {
            crate::service::SandboxSupport::probe_files()
                .unwrap_or(crate::service::SandboxSupport::Unknown)
        });
        if *support != crate::service::SandboxSupport::Unknown && !support.allows_untrusted() {
            return Some("needs Landlock, which this system does not provide".into());
        }
    }
    None
}

/// An action's palette title without the plugin's name (or the start of
/// it) in front: "Audit Log: Record This Pane" of the plugin "Audit Log"
/// is "Record This Pane", "SSH: Connect to…" of "SSH Manager" is "Connect
/// to…". For a sentence shown after the plugin's name; the action's name
/// when the manifest declares no such action.
fn action_title(m: &Manifest, name: &str) -> String {
    let title = m.action(name).map_or(name, |a| a.title.as_str());
    let short = title
        .split_once(": ")
        .filter(|(front, rest)| {
            !front.is_empty() && m.name.starts_with(front) && !rest.trim().is_empty()
        })
        .map_or(title, |(_, rest)| rest.trim_start());
    crate::sanitize::line(short, 128)
}

/// "<action> did not run: <why>": a request a running plugin refused or
/// could not carry out. The plugin's own words follow unchanged.
fn not_run(title: &str, why: &str) -> String {
    match why.trim() {
        "" => format!("{title} did not run."),
        w => format!("{title} did not run: {w}"),
    }
}

/// Whether a plugin starts at start-up: `onStartupFinished` in a band
/// that the start activates (`on-demand` never starts at start).
fn starts_at_startup(m: &Manifest) -> bool {
    m.activation.contains(&ActivationEvent::StartupFinished) && m.priority != Priority::OnDemand
}

fn dev_stamps(dir: &std::path::Path, m: &Manifest) -> (FileStamp, FileStamp) {
    (
        FileStamp::of(&dir.join("plugin.toml")).unwrap_or_default(),
        crate::indexio::entry_file(dir, m)
            .and_then(|p| FileStamp::of(&p).ok())
            .unwrap_or_default(),
    )
}

#[cfg(test)]
mod refused_tests {
    use super::*;

    fn manifest() -> Manifest {
        let text = "manifest = 1\nid = \"dev.example.words\"\nname = \"Audit Log\"\n\
                    version = \"1.0.0\"\napi = \"1.0\"\nkind = \"component\"\n\
                    [entry]\ncomponent = \"x.wasm\"\n\
                    [[actions]]\nname = \"record\"\ntitle = \"Audit Log: Record This Pane (on/off)\"\n\
                    [[actions]]\nname = \"show\"\ntitle = \"Audit Log\"\n\
                    [[actions]]\nname = \"other\"\ntitle = \"Something Else\"\n\
                    [[actions]]\nname = \"short\"\ntitle = \"Audit: Verify\"\n\
                    [[actions]]\nname = \"else\"\ntitle = \"SSH: Connect\"\n";
        Manifest::parse(text.as_bytes()).unwrap()
    }

    /// A refused action is named by its title without the plugin's name,
    /// which the banner puts in front: it never reads as a plugin that
    /// stopped.
    #[test]
    fn a_refused_action_says_what_did_not_run_and_why() {
        let m = manifest();
        assert_eq!(
            not_run(
                &action_title(&m, "record"),
                "This pane belongs to a session on another computer."
            ),
            "Record This Pane (on/off) did not run: This pane belongs to a session on another computer."
        );
        assert_eq!(action_title(&m, "show"), "Audit Log");
        assert_eq!(action_title(&m, "other"), "Something Else");
        assert_eq!(action_title(&m, "short"), "Verify", "the start of the name");
        assert_eq!(action_title(&m, "else"), "SSH: Connect", "another name");
        assert_eq!(action_title(&m, "gone"), "gone");
        // The plugin's own words follow unchanged.
        assert_eq!(
            not_run("Export", "denied: files.write"),
            "Export did not run: denied: files.write"
        );
        assert_eq!(not_run("Export", "  "), "Export did not run.");
    }
}

#[cfg(test)]
mod stamp_tests {
    use super::*;

    /// An idle daemon's host checks its stamps once a minute (spec 22's
    /// wake-up budget); the GUI's keeps 5 s.
    #[test]
    fn the_daemons_host_checks_stamps_less_often() {
        assert_eq!(stamp_check(crate::bridge::HostMode::Gui), STAMP_CHECK);
        assert_eq!(
            stamp_check(crate::bridge::HostMode::Headless),
            HEADLESS_STAMP_CHECK
        );
    }
}

#[cfg(test)]
mod generation_tests {
    use std::sync::mpsc::Receiver;

    use crabitty_core::layout::{PaneId, TabId, WindowId};
    use crabitty_core::plugins::{
        OutputSink, PaneAccess, PaneAccessError, PaneSnapshot, RecordSink,
    };
    use crabitty_plugin_api::TrustLevel;
    use crabitty_plugin_package::store::Layout;

    use super::*;
    use crate::bindings::plugin::crabitty::plugin::types::Error;
    use crate::env::{HostServices, RequestQueue};

    const ID: &str = "dev.example.gen";
    /// The instance that runs.
    const CURRENT: u64 = 3;
    /// An instance before it.
    const OLD: u64 = 1;

    /// One pane; counts output and recording subscriptions.
    #[derive(Default)]
    struct Panes {
        outputs: Mutex<Vec<bool>>,
        records: Mutex<Vec<bool>>,
    }

    impl PaneAccess for Panes {
        fn panes(&self) -> Vec<PaneSnapshot> {
            vec![PaneSnapshot {
                pane: PaneId(7),
                tab: TabId(1),
                window: WindowId(1),
                title: String::new(),
                cwd: None,
                foreground: None,
                profile: None,
                rows: 24,
                cols: 80,
                focused: false,
                integrated: false,
            }]
        }
        fn read_rows(
            &self,
            _: PaneId,
            _: u32,
            _: u32,
            _: usize,
        ) -> Result<Vec<String>, PaneAccessError> {
            Ok(Vec::new())
        }
        fn subscribe_output(&self, _: PaneId, sink: Option<Arc<dyn OutputSink>>) -> bool {
            lock(&self.outputs).push(sink.is_some());
            true
        }
        fn record_output(&self, _: PaneId, sink: Option<Arc<dyn RecordSink>>) -> bool {
            lock(&self.records).push(sink.is_some());
            true
        }
    }

    /// A host with plugin [`ID`] running as instance [`CURRENT`] on a
    /// worker queue the test reads.
    fn host(panes: Arc<Panes>) -> (HostLoop, Receiver<WorkerMsg>, Arc<PluginShared>) {
        let (tx, _rx) = std::sync::mpsc::channel();
        let dir = std::env::temp_dir().join(format!(
            "plugin-generation-test-{}-nonexistent",
            std::process::id()
        ));
        let env = HostEnv::new(
            Arc::new(RequestQueue::default()),
            panes,
            HostServices::default(),
            tx,
            Layout {
                data: dir.join("d"),
                state: dir.join("s"),
                cache: dir.join("c"),
                config: dir.join("cfg"),
                bundled: None,
            },
        );
        let mut h = HostLoop::new(LoopConfig {
            env: Arc::new(env),
            config: crabitty_config::model::Plugins::default(),
            commands: Arc::new(CommandLog::new()),
            contributions: Arc::default(),
            logs: Arc::default(),
            published: Arc::default(),
        });
        let text = format!(
            "manifest = 1\nid = \"{ID}\"\nname = \"G\"\nversion = \"1.0.0\"\n\
             api = \"1.0.0-draft.1\"\nkind = \"component\"\n\
             capabilities = [\"ui.status\", \"profiles\"]\n\
             [entry]\ncomponent = \"x.wasm\"\n\
             [[status]]\nid = \"s\"\ntitle = \"S\"\n"
        );
        h.add_entry(IndexEntry {
            manifest: Manifest::parse(text.as_bytes()).unwrap(),
            trust: TrustLevel::Bundled,
            enabled: true,
            dir: "/nonexistent/plugin".into(),
            manifest_stamp: FileStamp::default(),
            entry_sha256: [0; 32],
            palette: Vec::new(),
            profiles: Vec::new(),
        });
        h.check_availability();
        let i = h.slot_idx(ID).unwrap();
        let env = h.env.clone();
        let s = &mut h.slots[i];
        let sh = Arc::new(PluginShared::new(
            s.manifest.clone(),
            TrustLevel::Bundled,
            s.grants.clone(),
            s.log.clone(),
            Limits::default(),
            CURRENT,
            env,
        ));
        let (wtx, wrx) = worker::channel();
        s.generation = CURRENT;
        s.shared = Some(sh.clone());
        s.worker = Some(wtx);
        s.state = SlotState::Active;
        (h, wrx, sh)
    }

    fn slot(h: &HostLoop) -> &Slot {
        &h.slots[h.slot_idx(ID).unwrap()]
    }

    fn status(generation: u64) -> HostMsg {
        HostMsg::Status {
            plugin: ID.into(),
            generation,
            item: "s".into(),
            window: None,
            status: Some(StatusValue {
                text: "on".into(),
                tooltip: None,
                action: None,
                tone: Tone::Normal,
            }),
        }
    }

    fn palette(generation: u64) -> HostMsg {
        HostMsg::Palette {
            plugin: ID.into(),
            generation,
            entries: vec![CachedEntry {
                action: "a".into(),
                argument: None,
                title: "A".into(),
                keywords: String::new(),
            }],
        }
    }

    fn profiles(generation: u64) -> HostMsg {
        HostMsg::Profiles {
            plugin: ID.into(),
            generation,
            profiles: vec![CachedProfile {
                name: "p".into(),
                argv: vec!["sh".into()],
                cwd: None,
                env: Vec::new(),
                keywords: String::new(),
                theme: None,
                ssh: None,
            }],
        }
    }

    fn timer(generation: u64) -> HostMsg {
        HostMsg::TimerStart {
            plugin: ID.into(),
            generation,
            id: 1,
            delay: Duration::from_secs(60),
            repeat: false,
        }
    }

    fn high_risk(generation: u64) -> HostMsg {
        HostMsg::HighRisk {
            plugin: ID.into(),
            generation,
            capability: "pty.write".into(),
        }
    }

    fn cancelled(generation: u64) -> HostMsg {
        HostMsg::Cancelled {
            plugin: ID.into(),
            generation,
            prompt: 5,
        }
    }

    fn subscribed(generation: u64) -> HostMsg {
        HostMsg::Subscribed {
            plugin: ID.into(),
            generation,
        }
    }

    fn recording(generation: u64) -> (HostMsg, Receiver<Result<(), Error>>) {
        let (tx, rx) = std::sync::mpsc::channel();
        (
            HostMsg::SetRecording {
                plugin: ID.into(),
                generation,
                pane: 7,
                on: true,
                reply: tx,
            },
            rx,
        )
    }

    fn compiling(generation: u64) -> HostMsg {
        HostMsg::Compiling {
            plugin: ID.into(),
            generation,
            on: true,
        }
    }

    fn done(generation: u64) -> HostMsg {
        HostMsg::Worker {
            plugin: ID.into(),
            generation,
            event: WorkerEvent::Done {
                call: Call::Timer(9),
                error: None,
            },
        }
    }

    /// Each kind of message an instance sends: one of an older instance
    /// changes nothing, the same from the current instance is acted on
    /// (so the drop is the generation's doing).
    #[test]
    fn messages_of_an_old_generation_are_dropped() {
        let panes = Arc::new(Panes::default());
        let (mut h, worker, sh) = host(panes.clone());

        h.handle(status(OLD));
        h.flush_status(Instant::now());
        assert!(slot(&h).status.is_empty(), "status");
        h.handle(status(CURRENT));
        assert_eq!(slot(&h).status.len(), 1, "status");

        h.handle(palette(OLD));
        assert!(slot(&h).entry.palette.is_empty(), "palette");
        h.handle(palette(CURRENT));
        assert_eq!(slot(&h).entry.palette.len(), 1, "palette");

        h.handle(profiles(OLD));
        assert!(slot(&h).entry.profiles.is_empty(), "profiles");
        h.handle(profiles(CURRENT));
        assert_eq!(slot(&h).entry.profiles.len(), 1, "profiles");

        h.handle(timer(OLD));
        assert!(h.timers.is_empty(), "timer");
        h.handle(timer(CURRENT));
        assert_eq!(h.timers.len(), 1, "timer");

        h.handle(high_risk(OLD));
        assert!(slot(&h).high_risk_until.is_none(), "high risk");
        h.handle(high_risk(CURRENT));
        assert!(slot(&h).high_risk_until.is_some(), "high risk");

        h.handle(cancelled(OLD));
        assert!(worker.try_recv().is_err(), "cancelled");
        h.handle(cancelled(CURRENT));
        assert!(
            matches!(
                worker.try_recv(),
                Ok(WorkerMsg::Call(Call::Ui(UiEvent::Cancelled(5), None)))
            ),
            "cancelled"
        );

        // A subscription to output: the host subscribes the pane when the
        // current instance says its subscription changed.
        lock(&sh.subscription).kinds = bit(Kinds::OUTPUT);
        h.handle(subscribed(OLD));
        assert!(lock(&panes.outputs).is_empty(), "subscribed");
        h.handle(subscribed(CURRENT));
        assert_eq!(*lock(&panes.outputs), [true], "subscribed");

        // A refused recording answers "gone" and starts nothing.
        let (msg, reply) = recording(OLD);
        h.handle(msg);
        assert!(
            matches!(reply.try_recv(), Ok(Err(Error::Gone))),
            "recording"
        );
        assert!(lock(&panes.records).is_empty(), "recording");
        let (msg, reply) = recording(CURRENT);
        h.handle(msg);
        assert!(matches!(reply.try_recv(), Ok(Ok(()))), "recording");
        assert_eq!(*lock(&panes.records), [true], "recording");

        // Already checked before: one rule for all.
        h.handle(compiling(OLD));
        assert!(slot(&h).compiling_since.is_none(), "compiling");
        h.handle(compiling(CURRENT));
        assert!(slot(&h).compiling_since.is_some(), "compiling");

        let i = h.slot_idx(ID).unwrap();
        h.slots[i].busy = 1;
        h.handle(done(OLD));
        assert_eq!(slot(&h).busy, 1, "worker");
        h.handle(done(CURRENT));
        assert_eq!(slot(&h).busy, 0, "worker");
    }

    /// Broken, this shows a plugin whose index entry names another folder
    /// with the very same files (the application updated into another
    /// folder, or a second copy of it) kept running from the old folder:
    /// the slot must be replaced so that it runs from the entry's folder.
    #[test]
    fn the_same_plugin_in_another_folder_replaces_the_slot() {
        let (mut h, worker, _sh) = host(Arc::new(Panes::default()));
        h.handle(status(CURRENT));
        let mut moved = slot(&h).entry.clone();
        let old_dir = moved.dir.clone();
        moved.dir = old_dir.join("of-the-new-build");
        h.reconcile(ManifestIndex {
            api_version: crabitty_plugin_api::API_VERSION.into(),
            entries: vec![moved.clone()],
        });
        assert!(
            matches!(worker.try_recv(), Ok(WorkerMsg::Stop { .. })),
            "the instance of the old folder is asked to stop"
        );
        let s = slot(&h);
        assert_eq!(s.entry.dir, moved.dir);
        assert_eq!(s.generation, CURRENT + 1);
        // The same entry again changes nothing.
        h.reconcile(ManifestIndex {
            api_version: crabitty_plugin_api::API_VERSION.into(),
            entries: vec![moved],
        });
        assert_eq!(slot(&h).generation, CURRENT + 1);
    }

    /// A slot replaced while its instance runs is Stopping, holds the old
    /// instance and a generation no instance had; the decision to start
    /// again follows the newest manifest and the switch, and a second
    /// change keeps what the first one knew.
    #[test]
    fn a_replaced_running_slot_waits_for_its_instance_to_stop() {
        let (mut h, worker, sh) = host(Arc::new(Panes::default()));
        h.handle(status(CURRENT));
        let base = slot(&h).entry.clone();
        let entry = |version: &str, startup: bool| {
            let mut e = base.clone();
            e.manifest.version = version.parse().unwrap();
            if startup {
                e.manifest.activation = vec![ActivationEvent::StartupFinished];
                e.manifest.priority = Priority::PostFirstFrame;
            } else {
                e.manifest.activation.clear();
            }
            e
        };
        // A new version that does not start at start-up.
        let lazy = entry("1.1.0", false);
        let startup = entry("1.2.0", true);
        h.reconcile(ManifestIndex {
            api_version: crabitty_plugin_api::API_VERSION.into(),
            entries: vec![lazy],
        });
        assert!(matches!(
            worker.try_recv(),
            Ok(WorkerMsg::Stop {
                save_state: false,
                ..
            })
        ));
        let s = slot(&h);
        assert_eq!(s.state, SlotState::Stopping);
        assert_eq!(s.retiring, Some((CURRENT, true)));
        assert_eq!(s.generation, CURRENT + 1);
        assert!(s.status.is_empty(), "its UI ended at once");
        assert!(matches!(s.after_stop, AfterStop::Nothing));
        assert!(
            s.shared.as_ref().is_some_and(|x| Arc::ptr_eq(x, &sh)),
            "the old instance is kept until it stops"
        );
        // A second change, now starting at start-up, while it stops.
        h.reconcile(ManifestIndex {
            api_version: crabitty_plugin_api::API_VERSION.into(),
            entries: vec![startup],
        });
        let s = slot(&h);
        assert_eq!(s.retiring, Some((CURRENT, true)));
        assert_eq!(s.generation, CURRENT + 2);
        assert!(matches!(&s.after_stop, AfterStop::Reactivate(r) if r == "onStartupFinished"));
        // Switched off meanwhile: nothing follows the stop.
        h.set_enabled(ID, false);
        assert!(matches!(slot(&h).after_stop, AfterStop::Nothing));
        // The old instance's own messages other than its end do nothing.
        h.handle(status(CURRENT));
        assert!(slot(&h).status.is_empty());
        // Its end: the slot is idle, off, and forgets it.
        h.handle(HostMsg::Worker {
            plugin: ID.into(),
            generation: CURRENT,
            event: WorkerEvent::Stopped(Some(b"old".to_vec())),
        });
        let s = slot(&h);
        assert_eq!(s.state, SlotState::Idle);
        assert_eq!(s.retiring, None);
        assert!(s.saved_state.is_none(), "no state crosses versions");
        assert!(s.shared.is_none() && s.worker.is_none());
        assert_eq!(s.summary_state(), PluginState::Disabled);
    }

    /// An installed plugin `id` at `trust`; `top` and `tables` are more
    /// manifest text before and after `[entry]`.
    fn entry(id: &str, trust: TrustLevel, top: &str, tables: &str) -> IndexEntry {
        let text = format!(
            "manifest = 1\nid = \"{id}\"\nname = \"N {id}\"\nversion = \"1.0.0\"\n\
             api = \"1.0.0-draft.1\"\nkind = \"component\"\n{top}\n\
             [entry]\ncomponent = \"x.wasm\"\n{tables}"
        );
        IndexEntry {
            manifest: Manifest::parse(text.as_bytes()).unwrap(),
            trust,
            enabled: true,
            dir: "/nonexistent/plugin".into(),
            manifest_stamp: FileStamp::default(),
            entry_sha256: [0; 32],
            palette: Vec::new(),
            profiles: Vec::new(),
        }
    }

    fn published(h: &mut HostLoop) -> Arc<Contributions> {
        h.publish();
        lock(&h.contributions).clone()
    }

    fn detail_of<'a>(c: &'a Contributions, id: &str) -> &'a PluginDetail {
        c.details.iter().find(|d| d.id == id).expect(id)
    }

    /// A part is a part only of a plugin installed at its own trust level;
    /// otherwise it stands alone and says why.
    #[test]
    fn a_part_of_another_trust_is_not_a_part() {
        let (mut h, _worker, _sh) = host(Arc::new(Panes::default()));
        h.config.allow_untrusted = true;
        h.add_entry(entry("dev.example.whole", TrustLevel::Bundled, "", ""));
        let part = "part_of = \"dev.example.whole\"";
        h.add_entry(entry("dev.example.same", TrustLevel::Bundled, part, ""));
        h.add_entry(entry("dev.example.other", TrustLevel::Unsigned, part, ""));
        h.add_entry(entry(
            "dev.example.lost",
            TrustLevel::Bundled,
            "part_of = \"dev.example.gone\"",
            "",
        ));
        h.check_availability();
        let c = published(&mut h);
        assert_eq!(c.details.len(), c.plugins.len());
        let same = detail_of(&c, "dev.example.same");
        assert_eq!(same.part_of.as_deref(), Some("dev.example.whole"));
        assert!(same.problems.is_empty());
        let other = detail_of(&c, "dev.example.other");
        assert_eq!(other.part_of, None);
        assert_eq!(
            other.problems,
            ["Says it belongs to N dev.example.whole, which is not installed with the same trust."]
        );
        let lost = detail_of(&c, "dev.example.lost");
        assert_eq!(lost.part_of, None);
        assert_eq!(
            lost.problems,
            ["Says it belongs to another plugin that is not installed."]
        );
        assert_eq!(detail_of(&c, "dev.example.whole").part_of, None);
    }

    /// Parts do not nest: a part of a part stands alone.
    #[test]
    fn a_part_of_a_part_is_not_a_part() {
        let (mut h, _worker, _sh) = host(Arc::new(Panes::default()));
        h.add_entry(entry("dev.example.whole", TrustLevel::Bundled, "", ""));
        h.add_entry(entry(
            "dev.example.middle",
            TrustLevel::Bundled,
            "part_of = \"dev.example.whole\"",
            "",
        ));
        h.add_entry(entry(
            "dev.example.leaf",
            TrustLevel::Bundled,
            "part_of = \"dev.example.middle\"",
            "",
        ));
        h.check_availability();
        let c = published(&mut h);
        assert_eq!(
            detail_of(&c, "dev.example.middle").part_of.as_deref(),
            Some("dev.example.whole")
        );
        let leaf = detail_of(&c, "dev.example.leaf");
        assert_eq!(leaf.part_of, None);
        assert_eq!(
            leaf.problems,
            ["Says it belongs to N dev.example.middle, which is itself part of another plugin."]
        );
    }

    /// Every installed plugin publishes its settings and its details,
    /// whether it is switched off or runs only in the session daemon.
    #[test]
    fn every_installed_plugin_publishes_its_settings_and_details() {
        let (mut h, _worker, _sh) = host(Arc::new(Panes::default()));
        let setting = "[[settings]]\nkey = \"k\"\ntype = \"bool\"\ndefault = \"true\"\n\
                       title = \"K\"\n";
        h.add_entry(entry(
            "dev.example.daemon",
            TrustLevel::Bundled,
            "hosts = [\"daemon\"]\nactivation = [\"onSession\", \"onHook:x\"]\n\
             capabilities = [\"terminal.info\"]\n",
            &format!("{setting}[[hook]]\nname = \"x\"\n"),
        ));
        h.config.disabled = vec!["dev.example.off".into()];
        h.add_entry(entry(
            "dev.example.off",
            TrustLevel::Bundled,
            "activation = [\"onStartupFinished\", \"onCommand:go\", \"onCommand:go\"]\n\
             priority = \"idle\"\n",
            &format!("{setting}[[actions]]\nname = \"go\"\ntitle = \"Go\"\n"),
        ));
        h.add_entry(entry(
            "dev.example.both",
            TrustLevel::Bundled,
            "hosts = [\"gui\", \"daemon\"]\nactivation = [\"onStartupFinished\"]\n\
             priority = \"post-first-frame\"\n",
            "",
        ));
        h.check_availability();
        let c = published(&mut h);
        let mut with_settings: Vec<&str> = c.settings.iter().map(|p| p.plugin.as_str()).collect();
        with_settings.sort_unstable();
        assert_eq!(with_settings, ["dev.example.daemon", "dev.example.off"]);
        let daemon = detail_of(&c, "dev.example.daemon");
        assert!(!daemon.gui && daemon.daemon);
        assert_eq!(daemon.starts, [StartWhen::Session, StartWhen::Hook]);
        assert_eq!(daemon.at_startup, StartupBand::NotAtStartup);
        assert_eq!(daemon.permissions.len(), 1);
        assert_eq!(daemon.permissions[0].capability, "terminal.info");
        assert_eq!(
            daemon.permissions[0].how,
            crabitty_core::plugins::PermissionHow::Bundled
        );
        let off = detail_of(&c, "dev.example.off");
        assert_eq!(off.starts, [StartWhen::Command], "duplicates dropped");
        assert_eq!(off.at_startup, StartupBand::Idle);
        assert!(!off.startup_pending, "switched off: nothing starts");
        // Before `start` ran its first bands, a first-frame plugin starts in
        // a moment; after, it does not wait for that any more.
        let both = detail_of(&c, "dev.example.both");
        assert!(both.gui && both.daemon);
        assert_eq!(both.at_startup, StartupBand::FirstFrame);
        assert!(both.startup_pending);
        assert!(!both.ran_this_session);
        h.first_band_done = true;
        let c = published(&mut h);
        assert!(!detail_of(&c, "dev.example.both").startup_pending);
    }

    /// A plugin that stops, fails or is unloaded takes its status items
    /// with it, and nothing its ended instance sends puts one back.
    #[test]
    fn status_items_go_when_a_plugin_stops() {
        let (mut h, _worker, _sh) = host(Arc::new(Panes::default()));
        h.handle(status(CURRENT));
        assert_eq!(slot(&h).status.len(), 1);
        let i = h.slot_idx(ID).unwrap();
        h.slots[i].state = SlotState::Stopping;
        h.handle(HostMsg::Worker {
            plugin: ID.into(),
            generation: CURRENT,
            event: WorkerEvent::Stopped(None),
        });
        assert_eq!(slot(&h).state, SlotState::Idle);
        assert!(slot(&h).status.is_empty(), "stopped");
        // A late item of the same instance after its end.
        h.handle(status(CURRENT));
        h.flush_status(Instant::now() + Duration::from_secs(5));
        assert!(slot(&h).status.is_empty(), "after its end");
        assert!(
            !published(&mut h).status.iter().any(|s| s.plugin == ID),
            "nothing in the tab bar"
        );

        // A failure.
        let (mut h, _worker, _sh) = host(Arc::new(Panes::default()));
        h.handle(status(CURRENT));
        h.handle(HostMsg::Worker {
            plugin: ID.into(),
            generation: CURRENT,
            event: WorkerEvent::Failed(Failure::Trap("boom".into())),
        });
        assert!(slot(&h).status.is_empty(), "failed");
    }

    /// A development copy added over a running plugin waits for the old
    /// instance to stop; that instance is torn down when it reports, and
    /// the copy starts then when it starts at start-up.
    #[test]
    fn adding_a_development_copy_over_a_running_plugin_waits_for_it_to_stop() {
        let (mut h, worker, sh) = host(Arc::new(Panes::default()));
        h.config.allow_untrusted = true;
        h.handle(status(CURRENT));
        let base = slot(&h).entry.clone();
        let copy = |startup: bool| {
            let mut e = base.clone();
            e.trust = TrustLevel::Unsigned;
            e.manifest.version = "1.1.0".parse().unwrap();
            if startup {
                e.manifest.activation = vec![ActivationEvent::StartupFinished];
                e.manifest.priority = Priority::PostFirstFrame;
            }
            e
        };
        let stamps = (FileStamp::default(), FileStamp::default());
        h.install_dev("/nonexistent/dev".into(), stamps, copy(true));
        assert!(matches!(worker.try_recv(), Ok(WorkerMsg::Stop { .. })));
        let s = slot(&h);
        assert_eq!(s.state, SlotState::Stopping);
        assert_eq!(s.retiring, Some((CURRENT, true)));
        assert_eq!(s.generation, CURRENT + 1, "a generation no instance had");
        assert!(s.dev.is_some());
        assert!(s.status.is_empty(), "its UI ended at once");
        assert!(s.shared.as_ref().is_some_and(|x| Arc::ptr_eq(x, &sh)));
        assert!(matches!(&s.after_stop, AfterStop::Reactivate(r) if r == "onStartupFinished"));
        // A second copy that does not start at start-up, while it stops.
        h.install_dev("/nonexistent/dev".into(), stamps, copy(false));
        let s = slot(&h);
        assert_eq!(s.retiring, Some((CURRENT, true)));
        assert!(matches!(s.after_stop, AfterStop::Nothing));
        // The old instance's end is acted on: torn down, idle.
        h.handle(HostMsg::Worker {
            plugin: ID.into(),
            generation: CURRENT,
            event: WorkerEvent::Stopped(None),
        });
        let s = slot(&h);
        assert_eq!(s.state, SlotState::Idle);
        assert_eq!(s.retiring, None);
        assert!(s.shared.is_none() && s.worker.is_none(), "torn down");
    }

    /// The host records when it has started the `idle` band.
    #[test]
    fn the_idle_band_is_recorded_when_it_starts() {
        let (mut h, _worker, _sh) = host(Arc::new(Panes::default()));
        let now = Instant::now();
        h.idle_band_at = Some(now + Duration::from_secs(60));
        h.tick(now);
        assert!(!h.idle_band_done());
        h.idle_band_at = Some(now);
        h.tick(now);
        assert!(h.idle_band_done());
    }

    fn icon(generation: u64, window: Option<u64>, look: Option<StatusLook>) -> HostMsg {
        HostMsg::StatusIcon {
            plugin: ID.into(),
            generation,
            item: "s".into(),
            window,
            look,
        }
    }

    fn robot(short: &str) -> Option<StatusLook> {
        Some(StatusLook {
            icon: StatusIcon::Robot,
            short: Some(short.into()),
        })
    }

    fn status_in(window: Option<u64>, text: Option<&str>) -> HostMsg {
        HostMsg::Status {
            plugin: ID.into(),
            generation: CURRENT,
            item: "s".into(),
            window,
            status: text.map(|t| StatusValue {
                text: t.into(),
                tooltip: None,
                action: None,
                tone: Tone::Normal,
            }),
        }
    }

    /// The icon and short text of the plugin's segments, by window.
    fn looks(h: &mut HostLoop) -> Vec<(Option<WindowId>, Option<StatusIcon>, Option<String>)> {
        h.flush_status(Instant::now() + Duration::from_secs(5));
        published(h)
            .status
            .iter()
            .filter(|s| s.plugin == ID)
            .map(|s| (s.window, s.icon, s.short.clone()))
            .collect()
    }

    /// Broken, a value for a window that closed would stay in every later
    /// set of segments, one more with every window opened.
    #[test]
    fn a_closed_windows_status_goes_with_it() {
        use crabitty_core::plugins::windows::WindowEvent;
        let (mut h, _worker, _sh) = host(Arc::new(Panes::default()));
        for w in [1, 2] {
            h.handle(status_in(Some(w), Some("main")));
            h.handle(icon(CURRENT, Some(w), robot("main")));
        }
        assert_eq!(looks(&mut h).len(), 2);
        h.handle(HostMsg::Window(WindowEvent::Closed(WindowId(1))));
        let left = looks(&mut h);
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].0, Some(WindowId(2)));
        assert_eq!(slot(&h).status_icon.len(), 1);
    }

    /// Broken, a profile kept from before (its program a path, which a
    /// plugin that does not come with the terminal may no longer name)
    /// would stay in the new-tab menu until the plugin ran again.
    #[test]
    fn a_kept_profile_with_a_path_is_offered_for_bundled_plugins_only() {
        let kept = |argv0: &str| CachedProfile {
            name: "p".into(),
            argv: vec![argv0.into()],
            cwd: None,
            env: Vec::new(),
            keywords: String::new(),
            theme: None,
            ssh: None,
        };
        for (trust, path_offered) in [
            (TrustLevel::Bundled, true),
            (TrustLevel::Trusted, false),
            (TrustLevel::Unsigned, false),
        ] {
            let (mut h, _worker, _sh) = host(Arc::new(Panes::default()));
            let i = h.slot_idx(ID).unwrap();
            h.slots[i].entry.trust = trust;
            for (argv0, offered) in [("sh", true), ("/tmp/x/sh", path_offered)] {
                h.slots[i].entry.profiles = vec![kept(argv0)];
                let c = published(&mut h);
                assert_eq!(!c.profiles.is_empty(), offered, "{trust:?} {argv0}");
            }
        }
    }

    /// Broken, the segment the core receives would not carry the icon and
    /// the short text the plugin chose, `none` would not take them away,
    /// or a plugin that never chose (an older plugin) would get an icon.
    #[test]
    fn the_segment_carries_the_chosen_icon_and_short_text() {
        let (mut h, _worker, _sh) = host(Arc::new(Panes::default()));
        h.handle(status(CURRENT));
        assert_eq!(looks(&mut h), [(None, None, None)], "words only");
        h.handle(icon(CURRENT, None, robot("15")));
        assert_eq!(
            looks(&mut h),
            [(None, Some(StatusIcon::Robot), Some("15".into()))]
        );
        h.handle(icon(CURRENT, None, None));
        assert_eq!(looks(&mut h), [(None, None, None)], "taken away");
    }

    /// Broken, the order of the two calls would matter, clearing the
    /// status would forget the icon, or an icon without a status value
    /// would show a pill.
    #[test]
    fn the_choice_is_kept_beside_the_status_value() {
        let (mut h, _worker, _sh) = host(Arc::new(Panes::default()));
        // Icon first: nothing shows until there is a status value.
        h.handle(icon(CURRENT, None, robot("3")));
        assert!(looks(&mut h).is_empty(), "no pill without a value");
        h.handle(status(CURRENT));
        assert_eq!(
            looks(&mut h),
            [(None, Some(StatusIcon::Robot), Some("3".into()))]
        );
        // Cleared and set again: the choice is still there.
        h.handle(status_in(None, None));
        assert!(looks(&mut h).is_empty(), "hidden");
        h.handle(status_in(None, Some("again")));
        assert_eq!(
            looks(&mut h),
            [(None, Some(StatusIcon::Robot), Some("3".into()))]
        );
    }

    /// Broken, a choice for one window would not apply to that window's
    /// value, or would leak into another window's.
    #[test]
    fn a_choice_for_one_window_comes_before_the_one_for_every_window() {
        let (mut h, _worker, _sh) = host(Arc::new(Panes::default()));
        h.handle(status_in(Some(1), Some("one")));
        h.handle(status_in(Some(2), Some("two")));
        h.handle(icon(CURRENT, None, robot("all")));
        h.handle(icon(
            CURRENT,
            Some(2),
            Some(StatusLook {
                icon: StatusIcon::Bell,
                short: None,
            }),
        ));
        let mut l = looks(&mut h);
        l.sort_by_key(|(w, _, _)| w.map(|w| w.0));
        assert_eq!(
            l,
            [
                (
                    Some(WindowId(1)),
                    Some(StatusIcon::Robot),
                    Some("all".into())
                ),
                (Some(WindowId(2)), Some(StatusIcon::Bell), None),
            ]
        );
    }

    /// Broken, an ended plugin's icon choice would survive into its next
    /// instance, or an old instance's choice would be taken.
    #[test]
    fn the_choice_is_forgotten_when_the_plugin_stops() {
        let (mut h, _worker, _sh) = host(Arc::new(Panes::default()));
        h.handle(icon(OLD, None, robot("old")));
        h.flush_status(Instant::now() + Duration::from_secs(5));
        assert!(slot(&h).status_icon.is_empty(), "an old instance's");
        h.handle(status(CURRENT));
        h.handle(icon(CURRENT, None, robot("1")));
        assert_eq!(slot(&h).status_icon.len(), 1);
        let i = h.slot_idx(ID).unwrap();
        h.slots[i].state = SlotState::Stopping;
        h.handle(HostMsg::Worker {
            plugin: ID.into(),
            generation: CURRENT,
            event: WorkerEvent::Stopped(None),
        });
        assert!(slot(&h).status_icon.is_empty(), "stopped");
        h.handle(icon(CURRENT, None, robot("late")));
        h.flush_status(Instant::now() + Duration::from_secs(5));
        assert!(slot(&h).status_icon.is_empty(), "after its end");
    }

    /// Broken, the icon call would not count against the item's limit of
    /// updates (the two calls share it), or a limited choice would be
    /// lost instead of shown when the limit allows.
    #[test]
    fn the_icon_call_shares_the_items_limit() {
        let (mut h, _worker, _sh) = host(Arc::new(Panes::default()));
        h.handle(status(CURRENT));
        // One update a second, already used: the next call waits.
        let i = h.slot_idx(ID).unwrap();
        let mut lim = RateLimiter::new(1);
        assert!(lim.allow_at(Instant::now()));
        h.slots[i].status_limit.insert("s".into(), lim);
        h.handle(icon(CURRENT, None, robot("9")));
        assert!(slot(&h).status_icon.is_empty(), "applied over the limit");
        assert_eq!(slot(&h).status_icon_pending.len(), 1);
        assert!(h.next_wake(Instant::now()) <= Instant::now() + Duration::from_secs(1));
        assert_eq!(
            looks(&mut h),
            [(None, Some(StatusIcon::Robot), Some("9".into()))],
            "shown once the limit allows"
        );
        assert!(slot(&h).status_icon_pending.is_empty());
    }
}
