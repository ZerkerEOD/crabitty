//! State shared between the host thread, the plugin workers and the UI
//! thread's [`crate::PluginHost`].

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crabitty_core::plugins::windows::{WindowAnswer, WindowCall, WindowError};
use crabitty_core::plugins::{PaneAccess, PluginRequest};
use crabitty_plugin_api::{Manifest, TrustLevel};
use crabitty_plugin_package::store::Layout;

use crate::bindings::plugin::crabitty::plugin::events::Event;
use crate::caps::GrantSet;
use crate::events::EventQueue;
use crate::hostloop::HostMsg;
use crate::limits::{RateLimiter, UI_CALLS_PER_SECOND};
use crate::net::InFlight;
use crate::pluginlog::PluginLog;
use crate::runtime::Limits;
use crate::seams::{
    CapabilityLog, ClipboardSource, Compiler, DefaultSettings, NetTransport, NoCapabilityLog,
    NoClipboard, NoCompiler, NoSecrets, Resolver, SecretStore, SettingsSource, SystemResolver,
    ToolCompiler, UnavailableTransport,
};
use crate::storage::Storage;
use crate::worker::WorkerMsg;

/// The answer to a plugin's `terminal.open`: the pane, or why none opened
/// (`Invalid`: the folder; `Other`: the window's reason).
pub type OpenReply = Result<u64, crabitty_core::plugins::PaneOpenError>;

/// Locks a mutex, recovering from poisoning (a panicking plugin call must
/// not take the host down with it).
pub fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the host uses from the rest of the application (see
/// [`crate::seams`]). Every field has a safe default.
#[derive(Clone)]
pub struct HostServices {
    /// Capability-use log.
    pub capability_log: Arc<dyn CapabilityLog>,
    /// OS keychain.
    pub secrets: Arc<dyn SecretStore>,
    /// Clipboard reads.
    pub clipboard: Arc<dyn ClipboardSource>,
    /// The user's plugin settings.
    pub settings: Arc<dyn SettingsSource>,
    /// HTTPS for `net.fetch`.
    pub net: Arc<dyn NetTransport>,
    /// Name resolution for `net.fetch`.
    pub resolver: Arc<dyn Resolver>,
    /// The AOT compiler.
    pub compiler: Arc<dyn Compiler>,
    /// How service plugins are started and what their broker sees.
    pub service: ServiceOptions,
}

/// Service plugins (spec 8): where the launcher and the askpass helper
/// are, and what the broker resolves `~`, programs and the runtime
/// directory to. The defaults are this machine's; tests point them into a
/// fixture tree.
#[derive(Clone, Debug)]
pub struct ServiceOptions {
    /// The plugin tool (`sandbox-exec` launcher, askpass helper); default:
    /// next to the running executable. Without it service plugins cannot
    /// start.
    pub tool: Option<PathBuf>,
    /// The home directory `~` expands to (default: `HOME`).
    pub home: Option<PathBuf>,
    /// Where brokered programs are looked up (default: the platform's
    /// fixed directories).
    pub program_dirs: Option<Vec<PathBuf>>,
    /// The runtime directory for askpass endpoints and ssh control
    /// sockets (default: `$XDG_RUNTIME_DIR/<dir>`).
    pub runtime_dir: Option<PathBuf>,
    /// Hand the user's agent socket to programs of plugins granted
    /// `agent.sock` (default true; tests turn it off).
    pub agent: bool,
    /// Supervision timing.
    pub timing: crate::service::Timing,
}

impl Default for ServiceOptions {
    fn default() -> Self {
        Self {
            tool: ToolCompiler::beside_current_exe().map(|c| c.tool),
            home: None,
            program_dirs: None,
            runtime_dir: None,
            agent: true,
            timing: crate::service::Timing::default(),
        }
    }
}

impl std::fmt::Debug for HostServices {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostServices").finish_non_exhaustive()
    }
}

impl Default for HostServices {
    fn default() -> Self {
        Self {
            capability_log: Arc::new(NoCapabilityLog),
            secrets: Arc::new(NoSecrets),
            clipboard: Arc::new(NoClipboard),
            settings: Arc::new(DefaultSettings),
            net: Arc::new(UnavailableTransport),
            resolver: Arc::new(SystemResolver),
            compiler: match ToolCompiler::beside_current_exe() {
                Some(c) => Arc::new(c),
                None => Arc::new(NoCompiler),
            },
            service: ServiceOptions::default(),
        }
    }
}

/// Requests for the UI thread, with the waker that tells it to drain them.
pub struct RequestQueue {
    queue: Mutex<Vec<PluginRequest>>,
    /// Calls about windows (plugin API 1.2), with the plugin and the token
    /// the answer comes back with (`PluginBridge::take_window_calls`).
    windows: Mutex<Vec<(String, u64, WindowCall)>>,
    waker: Mutex<Option<Arc<dyn crabitty_core::Waker>>>,
}

impl std::fmt::Debug for RequestQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RequestQueue")
            .field("queued", &lock(&self.queue).len())
            .finish_non_exhaustive()
    }
}

/// Most requests queued for the UI thread; beyond, the oldest
/// non-essential ones are dropped (a plugin flooding the UI).
pub const MAX_REQUESTS: usize = 4096;

/// Most calls about windows waiting for the UI thread.
pub const MAX_WINDOW_CALLS: usize = 256;

impl Default for RequestQueue {
    fn default() -> Self {
        Self {
            queue: Mutex::new(Vec::new()),
            windows: Mutex::new(Vec::new()),
            waker: Mutex::new(None),
        }
    }
}

impl RequestQueue {
    /// Sets the waker (at start).
    pub fn set_waker(&self, w: Arc<dyn crabitty_core::Waker>) {
        *lock(&self.waker) = Some(w);
    }

    /// Queues a request and wakes the UI thread.
    ///
    /// A `ContributionsChanged` already waiting is not queued twice, but
    /// the UI thread is still woken: a window compares the contributions'
    /// generation before it drains the queue, so the waiting request may
    /// belong to contributions it has already read, and the window drops
    /// it. Without the wake, an idle window would keep showing the older
    /// contributions until something else woke it (found by the bundled
    /// smoke scenario: a status segment missing for 60 s).
    pub fn push(&self, r: PluginRequest) {
        {
            let mut q = lock(&self.queue);
            let coalesced = matches!(r, PluginRequest::ContributionsChanged)
                && q.iter()
                    .any(|x| matches!(x, PluginRequest::ContributionsChanged));
            if !coalesced {
                if q.len() >= MAX_REQUESTS {
                    return;
                }
                q.push(r);
            }
        }
        if let Some(w) = lock(&self.waker).as_ref() {
            w.wake();
        }
    }

    /// Wakes the UI thread (or the daemon's actor) without queueing.
    pub fn wake(&self) {
        if let Some(w) = lock(&self.waker).as_ref() {
            w.wake();
        }
    }

    /// Everything queued, oldest first.
    pub fn take(&self) -> Vec<PluginRequest> {
        std::mem::take(&mut *lock(&self.queue))
    }

    /// Queues a call about windows and wakes the UI thread. `false`: too
    /// many are waiting, nothing was queued.
    pub fn push_window(&self, plugin: &str, token: u64, call: WindowCall) -> bool {
        {
            let mut q = lock(&self.windows);
            if q.len() >= MAX_WINDOW_CALLS {
                return false;
            }
            q.push((plugin.to_owned(), token, call));
        }
        self.wake();
        true
    }

    /// The calls about windows that wait, oldest first.
    pub fn take_windows(&self) -> Vec<(String, u64, WindowCall)> {
        std::mem::take(&mut *lock(&self.windows))
    }
}

/// Process-wide host state reachable from every thread.
pub struct HostEnv {
    /// Requests for the UI thread.
    pub requests: Arc<RequestQueue>,
    /// Panes.
    pub panes: Arc<dyn PaneAccess>,
    /// Services.
    pub services: HostServices,
    /// The host thread.
    pub tx: Sender<HostMsg>,
    /// Ids: prompts, panes-open tokens, timers, file handles.
    next_id: AtomicU64,
    /// Replies to `OpenPane` requests, by token: the pane, or why none
    /// opened.
    pub open_replies: Mutex<HashMap<u64, Sender<OpenReply>>>,
    /// The outcomes of `SendText` requests the session daemon answers, by
    /// token.
    pub send_replies: Mutex<HashMap<u64, Sender<Result<(), String>>>>,
    /// Answers to calls about windows (plugin API 1.2), by token.
    pub window_replies: Mutex<HashMap<u64, Sender<Result<WindowAnswer, WindowError>>>>,
    /// The settings folder and the home folder the layouts are found
    /// with, when not those of the process's environment (tests).
    pub layout_folders: Mutex<Option<(std::path::PathBuf, std::path::PathBuf)>>,
    /// Questions the host itself asked about the windows of the last run,
    /// by token: the plugin that is told the answer.
    pub restore_asks: Mutex<HashMap<u64, String>>,
    /// Directories.
    pub layout: Layout,
    /// GUI or session daemon.
    pub mode: crate::bridge::HostMode,
    /// The process run (`capture.run-info`; `HostOptions::run`).
    pub run: u64,
    /// Uses and refusals of high-risk capabilities since the last
    /// `capability-summary` (API 1.1).
    pub tally: Arc<crate::remote::Tally>,
    /// Requests of the API 1.1 interfaces for the process
    /// (`PluginBridge::take_remote_requests`).
    pub remote: Arc<crate::remote::RemoteQueue>,
}

impl std::fmt::Debug for HostEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostEnv").finish_non_exhaustive()
    }
}

impl HostEnv {
    /// A new environment.
    pub fn new(
        requests: Arc<RequestQueue>,
        panes: Arc<dyn PaneAccess>,
        services: HostServices,
        tx: Sender<HostMsg>,
        layout: Layout,
    ) -> Self {
        let mode = crate::bridge::HostMode::Gui;
        let tally = Arc::new(crate::remote::Tally::default());
        let mut services = services;
        services.capability_log = Arc::new(crate::remote::TallyLog {
            inner: services.capability_log.clone(),
            tally: tally.clone(),
        });
        Self {
            tally,
            remote: Arc::new(crate::remote::RemoteQueue::default()),
            requests,
            panes,
            services,
            tx,
            next_id: AtomicU64::new(1),
            open_replies: Mutex::new(HashMap::new()),
            send_replies: Mutex::new(HashMap::new()),
            window_replies: Mutex::new(HashMap::new()),
            layout_folders: Mutex::new(None),
            restore_asks: Mutex::new(HashMap::new()),
            layout,
            mode,
            run: crabitty_core::instance::process_run(),
        }
    }

    /// A fresh id (process-unique).
    pub fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }
}

/// A plugin's subscription.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Subscription {
    /// [`crate::events::bit`] kinds.
    pub kinds: u8,
    /// Pane filter for pane-scoped kinds (`None` = all).
    pub panes: Option<Vec<u64>>,
}

impl Subscription {
    /// Whether an event of `kind` about `pane` is wanted.
    pub fn wants(&self, kind: u8, pane: Option<u64>) -> bool {
        if self.kinds & kind == 0 {
            return false;
        }
        match (&self.panes, pane) {
            (Some(list), Some(p)) => list.contains(&p),
            _ => true,
        }
    }
}

/// One active plugin instance's state shared by its worker (host calls),
/// the host thread and pane IO threads (output lines). Created at each
/// activation, dropped with the instance.
pub struct PluginShared {
    /// Id.
    pub id: String,
    /// Name.
    pub name: String,
    /// Manifest.
    pub manifest: Arc<Manifest>,
    /// Trust.
    pub trust: TrustLevel,
    /// Grants (kept by the host thread across instances: first-use
    /// answers last the session).
    pub grants: Arc<GrantSet>,
    /// Its own log (kept across instances).
    pub log: Arc<PluginLog>,
    /// Limits for this instance.
    pub limits: Limits,
    /// This instance's generation: no earlier instance of the plugin's
    /// slot had it. Every message the instance sends the host thread
    /// carries it, and the host thread drops one whose generation is not
    /// the slot's current one.
    pub generation: u64,
    /// The environment.
    pub env: Arc<HostEnv>,
    /// UI and log call limiter.
    pub ui_limiter: Mutex<RateLimiter>,
    /// Storage.
    pub storage: Mutex<Storage>,
    /// File handles from file dialogs.
    pub files: Mutex<HashMap<u64, PathBuf>>,
    /// Panes this plugin opened.
    pub owned_panes: Mutex<HashSet<u64>>,
    /// Open prompts: prompt id → window, and whether it is a file dialog.
    pub prompts: Mutex<HashMap<u64, (Option<u64>, bool)>>,
    /// Open panels.
    pub panels: Mutex<HashSet<String>>,
    /// Running timers.
    pub timers: Mutex<HashSet<u64>>,
    /// Event subscription.
    pub subscription: Mutex<Subscription>,
    /// Queued events.
    pub events: Mutex<EventQueue<Event>>,
    /// The worker's queue (for event nudges).
    pub worker: Mutex<Option<Sender<WorkerMsg>>>,
    /// A nudge is on its way to the worker.
    pub nudged: AtomicBool,
    /// `net.fetch` in flight.
    pub net_in_flight: InFlight,
    /// First-use prompts waiting for the user: prompt id → answer.
    pub pending_confirms: Mutex<HashMap<u64, Sender<bool>>>,
    /// Askpass text prompts of brokered programs waiting for the user:
    /// prompt id → answer (`None` = cancelled). The answer goes to the
    /// program, never to the plugin.
    pub pending_secrets: Mutex<HashMap<u64, Sender<Option<String>>>>,
    /// Last high-risk use reported to the host thread.
    pub last_high_risk: Mutex<Option<Instant>>,
    /// State of the API 1.1 interfaces (bus subscription, hooks, channels,
    /// `terminal2`).
    pub ext: crate::remote::ExtState,
    /// The program a service plugin runs as, found from its manifest: what
    /// `own-program.open` (API 1.8) starts in a pane. Set by the host
    /// thread before the plugin starts; never set for a component.
    pub program: std::sync::OnceLock<PathBuf>,
    /// `git.pane-state` (API 1.8): its limits and what reads a folder.
    pub git: crate::calls_1_8::GitCalls,
}

impl std::fmt::Debug for PluginShared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginShared")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl PluginShared {
    /// A new instance's state.
    pub fn new(
        manifest: Arc<Manifest>,
        trust: TrustLevel,
        grants: Arc<GrantSet>,
        log: Arc<PluginLog>,
        limits: Limits,
        generation: u64,
        env: Arc<HostEnv>,
    ) -> Self {
        let id = manifest.id.to_string();
        let storage = Storage::new(env.data_dir(&manifest.id));
        Self {
            name: manifest.name.clone(),
            id,
            manifest,
            trust,
            grants,
            log,
            limits,
            generation,
            env,
            ui_limiter: Mutex::new(RateLimiter::new(UI_CALLS_PER_SECOND)),
            storage: Mutex::new(storage),
            files: Mutex::new(HashMap::new()),
            owned_panes: Mutex::new(HashSet::new()),
            prompts: Mutex::new(HashMap::new()),
            panels: Mutex::new(HashSet::new()),
            timers: Mutex::new(HashSet::new()),
            subscription: Mutex::new(Subscription::default()),
            events: Mutex::new(EventQueue::default()),
            worker: Mutex::new(None),
            nudged: AtomicBool::new(false),
            net_in_flight: InFlight::default(),
            pending_confirms: Mutex::new(HashMap::new()),
            pending_secrets: Mutex::new(HashMap::new()),
            last_high_risk: Mutex::new(None),
            ext: crate::remote::ExtState::default(),
            program: std::sync::OnceLock::new(),
            git: crate::calls_1_8::GitCalls::default(),
        }
    }

    /// Queues an event of `kind` and nudges the worker (never blocks on
    /// the plugin).
    pub fn push_event(&self, event: Event, kind: u8) {
        let size = crate::events::size_of(&event);
        lock(&self.events).push_kind(event, size, kind);
        self.nudge();
    }

    /// Tells the worker events are waiting (once until it drains them).
    pub fn nudge(&self) {
        if !self.nudged.swap(true, Ordering::AcqRel)
            && let Some(w) = lock(&self.worker).as_ref()
        {
            let _ = w.send(WorkerMsg::Events);
        }
    }

    /// Whether anything keeps the plugin loaded (spec 4.2: subscriptions,
    /// timers, prompts, panels).
    pub fn pinned(&self) -> bool {
        lock(&self.subscription).kinds != 0
            || self.ext.pinned()
            || !lock(&self.timers).is_empty()
            || !lock(&self.prompts).is_empty()
            || !lock(&self.panels).is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Count(AtomicU64);

    impl crabitty_core::Waker for Count {
        fn wake(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn a_coalesced_contributions_change_still_wakes_the_ui() {
        let q = RequestQueue::default();
        let w = Arc::new(Count(AtomicU64::new(0)));
        q.set_waker(w.clone());
        q.push(PluginRequest::ContributionsChanged);
        q.push(PluginRequest::ContributionsChanged);
        assert_eq!(q.take().len(), 1, "queued once");
        assert_eq!(w.0.load(Ordering::SeqCst), 2, "woken for each change");
    }
}
