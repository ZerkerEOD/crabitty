//! What the windows of a process share about plugins besides the host
//! itself (`docs/specs/plugins.md` 4.1, 4.8, 9.1, 9.2): starting the host
//! after the first frame, live `[plugins]` changes, the pane registry
//! plugin threads read, and routing host requests to the window they are
//! for.
//!
//! - **Start.** The first window wake after the shell recorded
//!   `first_frame_presented` (or the shell's explicit call,
//!   `TerminalWindow::first_frame_presented`) asks the process's
//!   [`BridgeFactory`] for a host when `plugins.enabled`, installs it with
//!   [`ProcessState::set_plugin_bridge`] and starts it with this process's
//!   waker, pane registry and command log. Never before: the first frame
//!   is never delayed by plugins. A process without a factory (tests, a
//!   build without plugins) never starts one.
//! - **Live config.** Every reload compares `[plugins]` and the
//!   `[plugin."<id>"]` tables with what the host last saw:
//!   `plugins.enabled = false` shuts the host down (contributions vanish),
//!   `true` starts it again, `plugins.disabled` changes become
//!   [`PluginBridge::set_enabled`](crate::plugins::PluginBridge::set_enabled)
//!   calls, and anything else a
//!   [`configure`](crate::plugins::PluginBridge::configure).
//! - **Typed echo.** `plugins.hide_typed_echo` sets the process-wide
//!   switch of [`crate::echo`] when the host first starts and at every
//!   reload, before anything else (the switch protects every plugin, so
//!   it applies whether plugins run or not).
//! - **Requests.** The host queues requests for the UI thread and wakes
//!   every window. The first window to wake drains them and files each
//!   under the window it is for: the window it names, else the window of
//!   the pane it names, else the most recently focused window; other
//!   windows are woken to take theirs. A view's answer goes to the window
//!   that asked (by its process-unique id), a view's close and
//!   invalidation to every window.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::Waker;
use crate::instance::{CommandLog, ProcessState};
use crate::layout::WindowId;
use crate::pane_access::PaneRegistry;
use crate::plugins::{
    BridgeError, BridgeFactory, BridgeStart, ChannelEnd, ChannelOpen, Contributions, PluginRequest,
    PluginsConfig, RemoteRequest,
};
use crate::session::{ChannelCloseCause, ChannelLink, ChannelUpdate, SessionConnector};

/// Most requests waiting for one window (our choice; the host rate-limits
/// UI calls far below this).
const MAX_INBOX: usize = 1024;

/// Most view requests whose answer is awaited, process-wide (our choice;
/// the host answers each one, so this bounds only a host that stopped).
const MAX_VIEW_ASKS: usize = 4096;

/// The windows' wakers, shared with the waker the host holds.
type Wakers = Arc<Mutex<HashMap<WindowId, Arc<dyn Waker>>>>;

/// Wakes every window of the process (the host's waker).
struct FanOut(Wakers);

impl Waker for FanOut {
    fn wake(&self) {
        let wakers: Vec<Arc<dyn Waker>> = lock(&self.0).values().cloned().collect();
        for w in wakers {
            w.wake();
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Per-process plugin state (see the module docs).
#[derive(Default)]
pub(crate) struct PluginRuntime {
    panes: Arc<PaneRegistry>,
    wakers: Wakers,
    state: Mutex<State>,
    /// Bumped whenever the host is installed or removed.
    epoch: AtomicU64,
    /// Channels to a host without an attached session.
    hosts: Mutex<HostChannels>,
}

/// Channels plugins opened with `channels3.open-host` (remote-sessions spec
/// 29): the process owns them, not a window.
#[derive(Default)]
struct HostChannels {
    /// The host's channel id → its link.
    chans: HashMap<u64, HostChan>,
    /// The host epoch the channels belong to.
    epoch: u64,
    /// A connector for this process only (tests); else the global one.
    connector: Option<Arc<dyn SessionConnector>>,
    /// Messages dropped (before `opened`, too large).
    dropped: u64,
}

struct HostChan {
    link: Box<dyn ChannelLink>,
    opened: bool,
    /// The daemon plugin and the channel's name (the `opened` event).
    plugin: String,
    name: String,
}

#[derive(Default)]
struct State {
    /// Start was attempted (after the first frame).
    tried: bool,
    commands: Option<Arc<CommandLog>>,
    /// What the host was last configured with.
    seen: Option<PluginsConfig>,
    inbox: HashMap<WindowId, Vec<PluginRequest>>,
    /// Windows, most recently focused last.
    focus: Vec<WindowId>,
    /// A factory for this process only (tests); else the global one.
    factory: Option<Arc<dyn BridgeFactory>>,
    /// View requests awaiting an answer: the window that asked.
    view_asks: BTreeMap<u64, WindowId>,
    /// The last view request id given out.
    view_seq: u64,
}

impl std::fmt::Debug for PluginRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginRuntime")
            .field("epoch", &self.epoch.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl PluginRuntime {
    pub(crate) fn panes(&self) -> Arc<PaneRegistry> {
        self.panes.clone()
    }

    pub(crate) fn bridge_changed(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
        FanOut(self.wakers.clone()).wake();
    }

    pub(crate) fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }
}

impl ProcessState {
    /// Uses `factory` to create this process's plugin host instead of the
    /// one installed with
    /// [`set_bridge_factory`](crate::plugins::set_bridge_factory) (tests,
    /// embedders).
    pub fn set_plugin_factory(&self, factory: Arc<dyn BridgeFactory>) {
        lock(&self.plugin_rt().state).factory = Some(factory);
    }

    /// A window joins: it is woken for plugin requests and may receive
    /// them.
    pub(crate) fn plugin_window_opened(&self, id: WindowId, waker: Arc<dyn Waker>) {
        lock(&self.plugin_rt().wakers).insert(id, waker);
        let mut st = lock(&self.plugin_rt().state);
        st.focus.retain(|w| *w != id);
        st.focus.insert(0, id);
    }

    /// A window closed: its requests are dropped, its panes leave the
    /// registry.
    pub(crate) fn plugin_window_closed(&self, id: WindowId) {
        lock(&self.plugin_rt().wakers).remove(&id);
        {
            let mut st = lock(&self.plugin_rt().state);
            st.inbox.remove(&id);
            st.focus.retain(|w| *w != id);
            st.view_asks.retain(|_, w| *w != id);
        }
        self.plugin_rt().panes.remove_window(id);
    }

    /// A window got keyboard focus (requests without a window go there).
    pub(crate) fn plugin_window_focused(&self, id: WindowId) {
        let mut st = lock(&self.plugin_rt().state);
        st.focus.retain(|w| *w != id);
        st.focus.push(id);
    }

    /// Starts the plugin host once per process, after the first frame was
    /// presented (spec 4.1). Returns a banner text when it failed.
    pub(crate) fn start_plugins(
        &self,
        config: &crabitty_config::Config,
        commands: Arc<CommandLog>,
    ) -> Option<String> {
        if !crate::trace::first_frame_presented() {
            return None;
        }
        let cfg = PluginsConfig::of(config);
        {
            let mut st = lock(&self.plugin_rt().state);
            if st.tried {
                return None;
            }
            // Once, with the configuration the host starts with; every
            // later change comes through `plugins_reconfigure`.
            crate::echo::set_hidden(cfg.plugins.hide_typed_echo);
            st.tried = true;
            st.commands = Some(commands);
            st.seen = Some(cfg.clone());
        }
        if !cfg.plugins.enabled {
            return None;
        }
        self.create_and_start(&cfg)
    }

    fn create_and_start(&self, cfg: &PluginsConfig) -> Option<String> {
        if self.has_plugin_bridge() {
            return None;
        }
        let (factory, commands) = {
            let st = lock(&self.plugin_rt().state);
            (
                st.factory.clone().or_else(crate::plugins::bridge_factory),
                st.commands.clone(),
            )
        };
        let factory = factory?;
        let mut bridge = factory.create(cfg);
        let commands = commands.unwrap_or_default();
        // As the session daemon does: a pane's command before the host's
        // thread has started a plugin that listens to commands is kept
        // for it (the host claims the log, or lets it go).
        commands.hold_for_start(std::time::Instant::now() + crate::events::MAX_START_HOLD);
        let start = BridgeStart {
            waker: Arc::new(FanOut(self.plugin_rt().wakers.clone())),
            panes: self.plugin_rt().panes.clone(),
            commands: commands.clone(),
        };
        match bridge.start(start) {
            Ok(()) => {
                bridge.configure(cfg);
                self.set_plugin_bridge(bridge);
                None
            }
            Err(e) => {
                commands.cancel_start_hold();
                match e {
                    BridgeError::Disabled | BridgeError::BeforeFirstFrame => None,
                    BridgeError::Other(m) => Some(format!("Plugins did not start: {m}")),
                }
            }
        }
    }

    /// A reload: applies `[plugins]` and `[plugin."<id>"]` changes to the
    /// host live (spec 4.8, 9.3). Returns a banner text when a restart of
    /// the host failed.
    pub(crate) fn plugins_reconfigure(&self, config: &crabitty_config::Config) -> Option<String> {
        let cfg = PluginsConfig::of(config);
        // At once, whether or not plugins run or anything else changed.
        crate::echo::set_hidden(cfg.plugins.hide_typed_echo);
        let prev = {
            let mut st = lock(&self.plugin_rt().state);
            if !st.tried || st.seen.as_ref() == Some(&cfg) {
                if !st.tried {
                    st.seen = Some(cfg);
                }
                return None;
            }
            st.seen.replace(cfg.clone())
        };
        let running = self.has_plugin_bridge();
        if !cfg.plugins.enabled {
            if running {
                self.clear_plugin_bridge();
            }
            return None;
        }
        if !running {
            return self.create_and_start(&cfg);
        }
        let before = prev.unwrap_or_default();
        self.with_plugin_bridge(|b| crate::plugins::apply_reload(b, &before, &cfg));
        None
    }

    /// The host's contributions and the key that changes whenever they
    /// do: `(host epoch, contributions generation)`. `None` without a host.
    pub(crate) fn plugin_contributions(&self) -> (u64, Option<Arc<Contributions>>) {
        let epoch = self.plugin_rt().epoch();
        (epoch, self.with_plugin_bridge(|b| b.contributions()))
    }

    /// A process-unique id for a view request of `window`; when `answered`
    /// (every request but `Closed`), its answer is filed under `window`.
    pub(crate) fn plugin_view_id(&self, window: WindowId, answered: bool) -> u64 {
        let mut st = lock(&self.plugin_rt().state);
        st.view_seq += 1;
        let id = st.view_seq;
        if answered {
            if st.view_asks.len() >= MAX_VIEW_ASKS {
                st.view_asks.pop_first();
            }
            st.view_asks.insert(id, window);
        }
        id
    }

    /// View request `id` was answered at once (no answer will be filed).
    pub(crate) fn plugin_view_answered(&self, id: u64) {
        lock(&self.plugin_rt().state).view_asks.remove(&id);
    }

    /// The requests for `window`: drains the host, files every request
    /// under its window (see the module docs), wakes the other windows
    /// that got some, and returns this window's.
    pub(crate) fn plugin_requests(&self, window: WindowId) -> Vec<PluginRequest> {
        let drained = self
            .with_plugin_bridge(|b| b.take_requests())
            .unwrap_or_default();
        let rt = self.plugin_rt();
        let mut wake = HashSet::new();
        let mine = {
            let known: HashSet<WindowId> = lock(&rt.wakers).keys().copied().collect();
            let mut st = lock(&rt.state);
            if !drained.is_empty() {
                let default = st
                    .focus
                    .iter()
                    .rev()
                    .copied()
                    .find(|w| known.contains(w))
                    .unwrap_or(window);
                let pick = |w: Option<WindowId>| w.filter(|w| known.contains(w)).unwrap_or(default);
                for r in drained {
                    let target = match &r {
                        PluginRequest::ContributionsChanged => {
                            // Every window compares generations itself.
                            wake.extend(known.iter().copied().filter(|w| *w != window));
                            continue;
                        }
                        PluginRequest::Confirm { window, .. }
                        | PluginRequest::TextPrompt { window, .. }
                        | PluginRequest::Pick { window, .. }
                        | PluginRequest::OpenPane { window, .. }
                        | PluginRequest::OpenSsh { window, .. } => pick(*window),
                        PluginRequest::ShowPanel(m) => pick(m.window),
                        PluginRequest::OpenView { window, .. } => pick(*window),
                        // The window that asked; none when it closed.
                        PluginRequest::ViewAnswer { id, .. } => {
                            match st.view_asks.remove(id).filter(|w| known.contains(w)) {
                                Some(w) => w,
                                None => continue,
                            }
                        }
                        // Any window may show the view.
                        PluginRequest::CloseView { .. } | PluginRequest::InvalidateView { .. } => {
                            for w in known.iter().copied().filter(|w| *w != window) {
                                let inbox = st.inbox.entry(w).or_default();
                                if inbox.len() < MAX_INBOX {
                                    inbox.push(r.clone());
                                }
                                wake.insert(w);
                            }
                            window
                        }
                        PluginRequest::Focus(p) | PluginRequest::SendText { pane: p, .. } => {
                            pick(rt.panes.window_of(*p))
                        }
                        _ => default,
                    };
                    let inbox = st.inbox.entry(target).or_default();
                    if inbox.len() < MAX_INBOX {
                        inbox.push(r);
                    }
                    if target != window {
                        wake.insert(target);
                    }
                }
            }
            st.inbox.remove(&window).unwrap_or_default()
        };
        if !wake.is_empty() {
            let wakers: Vec<Arc<dyn Waker>> = {
                let w = lock(&rt.wakers);
                wake.iter().filter_map(|id| w.get(id).cloned()).collect()
            };
            for w in wakers {
                w.wake();
            }
        }
        mine
    }
}

// ------------------------------------------------- channels to a host

/// Largest channel message passed on (remote-sessions spec 6.12).
const MAX_HOST_MESSAGE: usize = 64 * 1024;

/// What a poll hands the plugin host, outside the table's lock.
enum Deliver {
    Open(ChannelOpen),
    Data(u64, Vec<u8>),
    End(
        u64,
        ChannelEnd,
        Option<String>,
        Option<crate::plugins::ReachKind>,
    ),
}

/// Longest sentence handed to the host for a channel to a host
/// (`channels3.close-detail` gives at most this many characters).
const MAX_SENTENCE: usize = 256;

/// Why a channel to a host failed or was lost, as the host gets it: one
/// cleaned sentence (the connector's words name the host).
fn failure_sentence(reason: &str) -> String {
    crate::notify::sanitize(reason, MAX_SENTENCE)
}

impl HostChannels {
    /// The host was replaced or removed: the old one's channel ids mean
    /// nothing now; their links close without telling it.
    fn follow_epoch(&mut self, epoch: u64) {
        if self.epoch != epoch {
            self.epoch = epoch;
            for (_, c) in self.chans.drain() {
                c.link.close();
            }
        }
    }
}

impl ProcessState {
    /// Uses `connector` for this process's channels to a host instead of
    /// the installed session connector (tests, embedders).
    pub fn set_host_channel_connector(&self, connector: Arc<dyn SessionConnector>) {
        lock(&self.plugin_rt().hosts).connector = Some(connector);
    }

    /// Channels to a host open now (tests, diagnostics).
    pub fn host_channels(&self) -> usize {
        lock(&self.plugin_rt().hosts).chans.len()
    }

    /// Messages of channels to a host dropped (sent before `opened`, over
    /// 64 KiB) since the process started.
    pub fn host_channel_drops(&self) -> u64 {
        lock(&self.plugin_rt().hosts).dropped
    }

    /// Takes the requests about channels to a host out of `drained` and
    /// carries them out (remote-sessions spec 29.2): an open goes to the
    /// session connector, data and closes to the channel's link. The rest
    /// is left for the windows' routing.
    pub(crate) fn host_channel_requests(&self, drained: &mut Vec<RemoteRequest>) {
        let rt = self.plugin_rt();
        // An open the connector refused at once: its sentence, and whether
        // it was a quiet open (that one is answered with a kind too).
        let mut refused: Vec<(u64, String, bool)> = Vec::new();
        {
            let mut h = lock(&rt.hosts);
            h.follow_epoch(rt.epoch());
            let mut rest = Vec::with_capacity(drained.len());
            for r in drained.drain(..) {
                match r {
                    RemoteRequest::OpenHostChannel {
                        chan,
                        host,
                        plugin,
                        name,
                        quiet,
                        ..
                    } => {
                        if h.chans.contains_key(&chan) {
                            // The host's ids are unique while open: a
                            // repeat is not opened twice.
                            continue;
                        }
                        let connector = h
                            .connector
                            .clone()
                            .or_else(crate::instance::session_connector);
                        let waker: Arc<dyn Waker> = Arc::new(FanOut(rt.wakers.clone()));
                        let link = match (connector, quiet, host.as_deref()) {
                            (Some(c), Some(ms), Some(alias)) => {
                                c.open_channel_quiet(alias, &plugin, &name, ms, waker)
                            }
                            (Some(c), _, host) => c.open_channel(host, &plugin, &name, waker),
                            (None, ..) => Err("sessions are not available in this build".into()),
                        };
                        match link {
                            Ok(link) => {
                                h.chans.insert(
                                    chan,
                                    HostChan {
                                        link,
                                        opened: false,
                                        plugin,
                                        name,
                                    },
                                );
                            }
                            Err(why) => {
                                let quiet = quiet.is_some() && host.is_some();
                                refused.push((chan, failure_sentence(&why), quiet));
                            }
                        }
                    }
                    RemoteRequest::ChannelData { chan, bytes } if h.chans.contains_key(&chan) => {
                        let ok = h.chans.get(&chan).is_some_and(|c| c.opened)
                            && bytes.len() <= MAX_HOST_MESSAGE;
                        match h.chans.get(&chan) {
                            Some(c) if ok => c.link.send(bytes),
                            _ => h.dropped += 1,
                        }
                    }
                    RemoteRequest::ChannelClosed { chan, .. } if h.chans.contains_key(&chan) => {
                        // The plugin closed it or its instance stopped.
                        if let Some(c) = h.chans.remove(&chan) {
                            c.link.close();
                        }
                    }
                    other => rest.push(other),
                }
            }
            *drained = rest;
        }
        if !refused.is_empty() {
            self.with_plugin_bridge(|b| {
                for (chan, why, quiet) in &refused {
                    if *quiet {
                        // `channels4.close-kind` has an answer for every
                        // quiet open that ends.
                        b.channel_failed_kind(
                            *chan,
                            ChannelEnd::Refused,
                            why,
                            Some(crate::plugins::ReachKind::Other),
                        );
                    } else {
                        b.channel_failed(*chan, ChannelEnd::Refused, why);
                    }
                }
            });
        }
    }

    /// Hands what the links of channels to a host reported to the plugin
    /// host: `opened` (a channel no plugin takes is closed again), data,
    /// and the end, with the sentence for the plugin's log when it was
    /// never opened or its connection was lost.
    pub(crate) fn host_channel_poll(&self) {
        let rt = self.plugin_rt();
        let mut out = Vec::new();
        {
            let mut h = lock(&rt.hosts);
            h.follow_epoch(rt.epoch());
            if h.chans.is_empty() {
                return;
            }
            let ids: Vec<u64> = h.chans.keys().copied().collect();
            for id in ids {
                let updates = match h.chans.get(&id) {
                    Some(c) => c.link.take_updates(),
                    None => continue,
                };
                for u in updates {
                    let Some(c) = h.chans.get_mut(&id) else { break };
                    match u {
                        ChannelUpdate::Opened if !c.opened => {
                            c.opened = true;
                            out.push(Deliver::Open(ChannelOpen {
                                chan: id,
                                client: 0,
                                read_only: false,
                                // The window's own connection to its user's
                                // daemon is an admin peer (mobile spec 9).
                                admin: true,
                                plugin: c.plugin.clone(),
                                name: c.name.clone(),
                                peer: crate::plugins::ChannelPeer::Local,
                            }));
                        }
                        ChannelUpdate::Opened => {}
                        ChannelUpdate::Data(b) if c.opened && b.len() <= MAX_HOST_MESSAGE => {
                            out.push(Deliver::Data(id, b));
                        }
                        ChannelUpdate::Data(_) => h.dropped += 1,
                        ChannelUpdate::Closed {
                            cause,
                            reason,
                            kind,
                        } => {
                            let opened = c.opened;
                            let why = (!opened || cause == ChannelCloseCause::LinkEnded)
                                .then(|| failure_sentence(&reason));
                            h.chans.remove(&id);
                            out.push(Deliver::End(id, cause.plugin_end(opened), why, kind));
                            break;
                        }
                    }
                }
            }
        }
        if out.is_empty() {
            return;
        }
        let unwanted = self
            .with_plugin_bridge(|b| {
                let mut unwanted = Vec::new();
                for d in out {
                    match d {
                        Deliver::Open(o) => {
                            let chan = o.chan;
                            if b.channel_open(o).is_err() {
                                unwanted.push(chan);
                            }
                        }
                        Deliver::Data(chan, bytes) => b.channel_data(chan, bytes),
                        Deliver::End(chan, end, Some(why), None) => {
                            b.channel_failed(chan, end, &why);
                        }
                        Deliver::End(chan, end, why, Some(kind)) => b.channel_failed_kind(
                            chan,
                            end,
                            why.as_deref().unwrap_or_default(),
                            Some(kind),
                        ),
                        Deliver::End(chan, end, None, None) => b.channel_ended(chan, end),
                    }
                }
                unwanted
            })
            .unwrap_or_default();
        if !unwanted.is_empty() {
            let mut h = lock(&rt.hosts);
            for chan in unwanted {
                if let Some(c) = h.chans.remove(&chan) {
                    c.link.close();
                }
            }
        }
    }
}
