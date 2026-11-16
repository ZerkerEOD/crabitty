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
//! - **Requests.** The host queues requests for the UI thread and wakes
//!   every window. The first window to wake drains them and files each
//!   under the window it is for: the window it names, else the window of
//!   the pane it names, else the most recently focused window; other
//!   windows are woken to take theirs.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::Waker;
use crate::instance::{CommandLog, ProcessState};
use crate::layout::WindowId;
use crate::pane_access::PaneRegistry;
use crate::plugins::{
    BridgeError, BridgeFactory, BridgeStart, Contributions, PluginRequest, PluginsConfig,
};

/// Most requests waiting for one window (our choice; the host rate-limits
/// UI calls far below this).
const MAX_INBOX: usize = 1024;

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
        config: &hermitty_config::Config,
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
        let start = BridgeStart {
            waker: Arc::new(FanOut(self.plugin_rt().wakers.clone())),
            panes: self.plugin_rt().panes.clone(),
            commands: commands.unwrap_or_default(),
        };
        match bridge.start(start) {
            Ok(()) => {
                bridge.configure(cfg);
                self.set_plugin_bridge(bridge);
                None
            }
            Err(BridgeError::Disabled | BridgeError::BeforeFirstFrame) => None,
            Err(BridgeError::Other(m)) => Some(format!("Plugins did not start: {m}")),
        }
    }

    /// A reload: applies `[plugins]` and `[plugin."<id>"]` changes to the
    /// host live (spec 4.8, 9.3). Returns a banner text when a restart of
    /// the host failed.
    pub(crate) fn plugins_reconfigure(&self, config: &hermitty_config::Config) -> Option<String> {
        let cfg = PluginsConfig::of(config);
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
        let before: HashSet<String> = prev
            .map(|p| p.plugins.disabled.into_iter().collect())
            .unwrap_or_default();
        let now: HashSet<&String> = cfg.plugins.disabled.iter().collect();
        self.with_plugin_bridge(|b| {
            for id in &before {
                if !now.contains(id) {
                    b.set_enabled(id, true);
                }
            }
            for id in &cfg.plugins.disabled {
                if !before.contains(id) {
                    b.set_enabled(id, false);
                }
            }
            b.configure(&cfg);
        });
        None
    }

    /// The host's contributions and the key that changes whenever they
    /// do: `(host epoch, contributions generation)`. `None` without a host.
    pub(crate) fn plugin_contributions(&self) -> (u64, Option<Arc<Contributions>>) {
        let epoch = self.plugin_rt().epoch();
        (epoch, self.with_plugin_bridge(|b| b.contributions()))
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
                        | PluginRequest::OpenPane { window, .. } => pick(*window),
                        PluginRequest::ShowPanel(m) => pick(m.window),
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
