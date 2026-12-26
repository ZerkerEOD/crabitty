//! [`PluginHost`]: the core's [`PluginBridge`] (spec 9.1). Every method
//! returns at once: it sends a message to the host thread
//! ([`crate::hostloop`]) or reads shared state.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use crabitty_config::ActionRef;
use crabitty_core::action::ActionError;
use crabitty_core::layout::PaneId;
use crabitty_core::plugins::{
    BridgeError, BridgeStart, BusEvent, ChannelOpen, CommandStart, Contributions, CoreEvent,
    HookReplier, HookRequest, Invocation, NotifyKinds, PluginBridge, PluginRequest, PluginState,
    PluginTable, PluginsConfig, RemoteRequest, UiEvent,
};
use crabitty_plugin_package::store::Layout;

use crate::env::{HostEnv, HostServices, RequestQueue, lock};
use crate::hostloop::{HostLoop, HostMsg, LoopConfig};
use crate::pluginlog::PluginLog;
use crate::seams::SettingsSource;

/// The `[plugin."<id>"]` tables the core handed over with
/// [`PluginBridge::configure`]; before the first `configure`, the services'
/// own source answers.
struct Configured {
    tables: RwLock<Option<std::collections::BTreeMap<String, PluginTable>>>,
    fallback: Arc<dyn SettingsSource>,
}

impl SettingsSource for Configured {
    fn values(&self, plugin: &str) -> Vec<(String, String)> {
        match self.tables.read().map(|t| t.clone()) {
            Ok(Some(t)) => t
                .get(plugin)
                .map(|t| {
                    t.0.iter()
                        .map(|(k, v)| (k.clone(), v.to_toml_text()))
                        .collect()
                })
                .unwrap_or_default(),
            _ => self.fallback.values(plugin),
        }
    }

    fn table(&self, plugin: &str) -> Option<PluginTable> {
        match self.tables.read().map(|t| t.clone()) {
            Ok(Some(t)) => t.get(plugin).cloned(),
            _ => self.fallback.table(plugin),
        }
    }
}

/// Which process hosts the plugins (remote-sessions spec 16.1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HostMode {
    /// The GUI: nothing starts before the first frame (plugins spec 4.1);
    /// plugins whose `hosts` contain `gui` run.
    #[default]
    Gui,
    /// The session daemon (`HostMode::Headless` of spec 16.1): no
    /// first-frame gate (it protects the GUI's start-up only), started
    /// lazily by the daemon; plugins whose `hosts` contain `daemon` run;
    /// UI interfaces answer `unsupported`; hooks and served channels exist
    /// only here.
    Headless,
}

impl HostMode {
    /// The manifest `hosts` value this mode serves.
    pub fn host_kind(self) -> crabitty_plugin_api::manifest::HostKind {
        match self {
            Self::Gui => crabitty_plugin_api::manifest::HostKind::Gui,
            Self::Headless => crabitty_plugin_api::manifest::HostKind::Daemon,
        }
    }

    /// Whether this is the daemon's host.
    pub fn is_headless(self) -> bool {
        self == Self::Headless
    }
}

/// How the shell configures the host.
#[derive(Clone, Debug)]
pub struct HostOptions {
    /// Directories.
    pub layout: Layout,
    /// `[plugins]` at start (later changes arrive as `ConfigReloaded`
    /// and `set_enabled`).
    pub config: crabitty_config::model::Plugins,
    /// What the host uses from the rest of the application.
    pub services: HostServices,
    /// GUI or session daemon.
    pub mode: HostMode,
    /// The process run plugins are told (`capture.run-info`): the
    /// process's own ([`crabitty_core::instance::process_run`]) by default;
    /// the session daemon gives its epoch, which a live upgrade keeps.
    pub run: u64,
}

impl HostOptions {
    /// Options with the default services (no keychain, no clipboard
    /// reads, no HTTPS transport, the plugin tool next to the executable
    /// as compiler).
    pub fn new(layout: Layout, config: crabitty_config::model::Plugins) -> Self {
        Self {
            layout,
            config,
            services: HostServices::default(),
            mode: HostMode::Gui,
            run: crabitty_core::instance::process_run(),
        }
    }

    /// The same options for the session daemon's headless host.
    #[must_use]
    pub fn headless(mut self) -> Self {
        self.mode = HostMode::Headless;
        self
    }
}

/// The plugin host. Created by the shell after its first frame.
pub struct PluginHost {
    options: HostOptions,
    contributions: Arc<Mutex<Arc<Contributions>>>,
    requests: Arc<RequestQueue>,
    logs: Arc<Mutex<HashMap<String, Arc<PluginLog>>>>,
    tx: Option<Sender<HostMsg>>,
    started: bool,
    settings: Arc<Configured>,
    /// API 1.1 requests for the process.
    remote: Arc<crate::remote::RemoteQueue>,
    /// Usable plugins' manifests (published by the host thread).
    published: Arc<crate::hostloop::remote_loop::Published>,
}

impl std::fmt::Debug for PluginHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginHost")
            .field("started", &self.started)
            .finish_non_exhaustive()
    }
}

impl PluginHost {
    /// A host that has not started.
    pub fn new(options: HostOptions) -> Self {
        let settings = Arc::new(Configured {
            tables: RwLock::new(None),
            fallback: options.services.settings.clone(),
        });
        Self {
            settings,
            options,
            contributions: Arc::new(Mutex::new(Arc::new(Contributions::default()))),
            requests: Arc::new(RequestQueue::default()),
            logs: Arc::new(Mutex::new(HashMap::new())),
            tx: None,
            started: false,
            remote: Arc::new(crate::remote::RemoteQueue::default()),
            published: Arc::new(crate::hostloop::remote_loop::Published::default()),
        }
    }

    /// The options.
    pub fn options(&self) -> &HostOptions {
        &self.options
    }

    /// Whether `start` succeeded.
    pub fn is_started(&self) -> bool {
        self.started
    }

    fn send(&self, m: HostMsg) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(m);
        }
    }

    /// Developer mode (spec 4.9): reload a development plugin now (also
    /// done when its directory changes).
    pub fn reload(&mut self, plugin: &str) {
        self.send(HostMsg::Reload {
            plugin: plugin.to_owned(),
        });
    }

    /// Developer mode: loads the unpacked plugin in `dir` (unsigned, badge
    /// "dev"). Waits for the host thread (at most 5 s).
    pub fn add_dev(&mut self, dir: PathBuf) -> Result<String, String> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.send(HostMsg::AddDev { dir, reply: tx });
        rx.recv_timeout(Duration::from_secs(5))
            .map_err(|_| "the plugin host did not answer".to_owned())?
    }

    /// A plugin's own log (the plugin page), oldest first.
    pub fn plugin_log(&self, plugin: &str) -> Vec<String> {
        lock(&self.logs)
            .get(plugin)
            .map(|l| l.lines())
            .unwrap_or_default()
    }

    /// Waits until no plugin call is running or queued (tests and the
    /// testkit). `false` on timeout.
    pub fn wait_idle(&self, timeout: Duration) -> bool {
        let end = Instant::now() + timeout;
        loop {
            let (tx, rx) = std::sync::mpsc::channel();
            self.send(HostMsg::Sync(tx));
            match rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
                Ok(true) => return true,
                Ok(false) => {}
                Err(_) => return false,
            }
        }
    }

    /// The state of a plugin on the plugin page.
    pub fn state(&self, plugin: &str) -> Option<PluginState> {
        lock(&self.contributions)
            .plugins
            .iter()
            .find(|p| p.id == plugin)
            .map(|p| p.state.clone())
    }
}

impl PluginBridge for PluginHost {
    fn start(&mut self, start: BridgeStart) -> Result<(), BridgeError> {
        if self.options.mode == HostMode::Gui && !crabitty_core::trace::first_frame_presented() {
            return Err(BridgeError::BeforeFirstFrame);
        }
        if !self.options.config.enabled {
            return Err(BridgeError::Disabled);
        }
        if self.started {
            return Ok(());
        }
        self.requests.set_waker(start.waker);
        let (tx, rx) = std::sync::mpsc::channel();
        let mut services = self.options.services.clone();
        services.settings = self.settings.clone();
        let mut env = HostEnv::new(
            self.requests.clone(),
            start.panes,
            services,
            tx.clone(),
            self.options.layout.clone(),
        );
        env.mode = self.options.mode;
        env.run = self.options.run;
        env.remote = self.remote.clone();
        let env = Arc::new(env);
        let cfg = LoopConfig {
            env,
            config: self.options.config.clone(),
            commands: start.commands,
            contributions: self.contributions.clone(),
            logs: self.logs.clone(),
            published: self.published.clone(),
        };
        // The index is read on the host thread, never on the UI thread.
        std::thread::Builder::new()
            .name("plugin-host".into())
            .spawn(move || HostLoop::new(cfg).run(rx))
            .map_err(|e| BridgeError::Other(format!("cannot start the plugin host: {e}")))?;
        self.tx = Some(tx);
        self.started = true;
        Ok(())
    }

    fn contributions(&self) -> Arc<Contributions> {
        lock(&self.contributions).clone()
    }

    fn run_action(&mut self, action: &ActionRef, context: Invocation) -> Result<(), ActionError> {
        // A view's palette entry names its plugin in the argument.
        let plugin = match crabitty_core::plugins::view_action_target(action) {
            Some((plugin, _)) => plugin.to_owned(),
            None => match crabitty_plugin_api::id::split_action(action.id()) {
                Some((plugin, _)) => plugin.as_str().to_owned(),
                None => return Err(ActionError::Unknown(action.id().to_owned())),
            },
        };
        let known = lock(&self.contributions)
            .plugins
            .iter()
            .find(|p| p.id == plugin)
            .map(|p| p.state.clone());
        match known {
            None => Err(ActionError::Unknown(action.id().to_owned())),
            Some(PluginState::Disabled) => Err(ActionError::Unavailable("the plugin is disabled")),
            Some(PluginState::Unavailable(_)) => {
                Err(ActionError::Unavailable("the plugin cannot load"))
            }
            Some(_) => {
                self.send(HostMsg::RunAction {
                    action: action.clone(),
                    context,
                });
                Ok(())
            }
        }
    }

    fn ui_event(&mut self, plugin: &str, event: UiEvent) {
        self.send(HostMsg::Ui {
            plugin: plugin.to_owned(),
            event,
        });
    }

    fn core_event(&mut self, event: CoreEvent) {
        self.send(HostMsg::Core(event));
    }

    fn set_enabled(&mut self, plugin: &str, enabled: bool) {
        self.send(HostMsg::SetEnabled {
            plugin: plugin.to_owned(),
            enabled,
        });
    }

    fn take_requests(&mut self) -> Vec<PluginRequest> {
        self.requests.take()
    }

    fn configure(&mut self, config: &PluginsConfig) {
        if let Ok(mut t) = self.settings.tables.write() {
            *t = Some(config.tables.clone());
        }
        self.options.config = config.plugins.clone();
        self.send(HostMsg::Configure(config.plugins.clone()));
    }

    fn take_window_calls(
        &mut self,
    ) -> Vec<(String, u64, crabitty_core::plugins::windows::WindowCall)> {
        self.requests.take_windows()
    }

    fn window_reply(
        &mut self,
        plugin: &str,
        token: u64,
        result: Result<
            crabitty_core::plugins::windows::WindowAnswer,
            crabitty_core::plugins::windows::WindowError,
        >,
    ) {
        self.send(HostMsg::WindowReply {
            plugin: plugin.to_owned(),
            token,
            result,
        });
    }

    fn window_event(&mut self, event: crabitty_core::plugins::windows::WindowEvent) {
        self.send(HostMsg::Window(event));
    }

    fn view_request(
        &self,
        plugin: &str,
        view: &str,
        id: u64,
        request: crabitty_core::views::ViewRequest,
    ) -> Option<crabitty_core::views::ViewAnswer> {
        // The host thread answers every request but `Closed`, at the
        // latest when the plugin's instance ends.
        let Some(tx) = &self.tx else {
            return crabitty_core::plugins::view_failure(&request, "Plugins are not running.");
        };
        let msg = HostMsg::View(crate::view_calls::ViewMsg::Request {
            plugin: plugin.to_owned(),
            view: view.to_owned(),
            id,
            request,
        });
        match tx.send(msg) {
            Ok(()) => None,
            Err(std::sync::mpsc::SendError(HostMsg::View(
                crate::view_calls::ViewMsg::Request { request, .. },
            ))) => crabitty_core::plugins::view_failure(&request, "Plugins are not running."),
            Err(_) => None,
        }
    }

    fn text_sent(&mut self, token: u64, result: Result<(), String>) {
        self.send(HostMsg::TextSent { token, result });
    }

    fn pane_opened(
        &mut self,
        plugin: &str,
        token: u64,
        result: Result<PaneId, crabitty_core::plugins::PaneOpenError>,
    ) {
        let _ = plugin;
        self.send(HostMsg::PaneOpened {
            token,
            result: result.map(|p| p.0),
        });
    }

    fn grants_changed(&mut self) {
        self.send(HostMsg::ReloadGrants);
    }

    fn ui_idle(&mut self) {
        self.send(HostMsg::UiIdle);
    }

    fn log_tail(&self, plugin: &str) -> Vec<String> {
        self.plugin_log(plugin)
    }

    fn resume(&mut self, plugin: &str) {
        self.send(HostMsg::Resume {
            plugin: plugin.to_owned(),
        });
    }

    fn hook(&mut self, call: HookRequest, reply: HookReplier) {
        // Fail open: no host running, a GUI host, or a host that stopped.
        if !self.options.mode.is_headless() {
            return reply.send(None);
        }
        match &self.tx {
            Some(tx) => {
                // A send to a stopped thread drops the message and with it
                // the reply: "no decision".
                let _ = tx.send(HostMsg::Hook { call, reply });
            }
            None => reply.send(None),
        }
    }

    fn channel_open(&mut self, open: ChannelOpen) -> Result<(), String> {
        if self.tx.is_none() {
            return Err("plugins are not running".into());
        }
        // Checked here once the host thread has published its plugins;
        // before that (a host started lazily by this very open) the host
        // thread checks the same rules and refuses through the remote
        // queue (`ChannelClosed { Refused }`), never "no such plugin" for
        // a plugin that is there.
        if self.options.mode.is_headless() && self.published.is_ready() {
            let m = self
                .published
                .manifest(&open.plugin)
                .ok_or_else(|| "no such plugin".to_owned())?;
            let decl = m
                .served_channel(&open.name)
                .ok_or_else(|| "the plugin serves no such channel".to_owned())?;
            if open.read_only
                && decl.readonly != crabitty_plugin_api::manifest::ChannelReadOnly::Observe
            {
                return Err("read-only clients cannot open this channel".into());
            }
            if !crate::hostloop::remote_loop::peer_admitted(decl, open.peer) {
                return Err(decl.peers_sentence());
            }
        }
        self.send(HostMsg::ChannelOpen(open));
        Ok(())
    }

    fn channel_data(&mut self, chan: u64, bytes: Vec<u8>) {
        self.send(HostMsg::ChannelData { chan, bytes });
    }

    fn channel_close(&mut self, chan: u64) {
        self.send(HostMsg::ChannelClose {
            chan,
            reason: crabitty_core::plugins::ChannelEnd::Normal,
        });
    }

    fn channel_ended(&mut self, chan: u64, reason: crabitty_core::plugins::ChannelEnd) {
        self.send(HostMsg::ChannelClose { chan, reason });
    }

    fn channel_failed(&mut self, chan: u64, reason: crabitty_core::plugins::ChannelEnd, why: &str) {
        self.send(HostMsg::ChannelFailed {
            chan,
            reason,
            why: why.to_owned(),
            kind: None,
        });
    }

    fn channel_failed_kind(
        &mut self,
        chan: u64,
        reason: crabitty_core::plugins::ChannelEnd,
        why: &str,
        kind: Option<crabitty_core::plugins::ReachKind>,
    ) {
        self.send(HostMsg::ChannelFailed {
            chan,
            reason,
            why: why.to_owned(),
            kind,
        });
    }

    fn pane_via(&mut self, via: crabitty_core::plugins::PaneVia) {
        self.send(HostMsg::PaneVia(via));
    }

    fn ssh_marks_failed(&mut self, plugin: &str, pane: crabitty_core::layout::PaneId, alias: &str) {
        self.send(HostMsg::SshMarksFailed {
            plugin: plugin.to_owned(),
            pane: pane.0,
            alias: alias.to_owned(),
        });
    }

    fn bus_events(&mut self, events: &[BusEvent]) {
        if !events.is_empty() {
            self.send(HostMsg::Bus(events.to_vec()));
        }
    }

    fn session_activity(&mut self, session: u64) {
        self.send(HostMsg::Session(session));
    }

    fn command_started(&mut self, start: CommandStart) {
        self.send(HostMsg::CommandStarted(start));
    }

    fn take_remote_requests(&mut self) -> Vec<RemoteRequest> {
        self.remote.take()
    }

    fn notify_kinds(&self) -> Option<Arc<dyn NotifyKinds>> {
        let tx = self.tx.clone()?;
        Some(Arc::new(crate::hostloop::remote_loop::HostNotify::new(
            tx,
            self.published.clone(),
        )))
    }

    fn shutdown(&mut self) {
        if let Some(tx) = self.tx.take() {
            let (rtx, rrx) = std::sync::mpsc::channel();
            let _ = tx.send(HostMsg::Shutdown(rtx));
            // Bounded by the lifecycle deadline of `deactivate`.
            let _ = rrx.recv_timeout(crate::runtime::LIFECYCLE_TIMEOUT + Duration::from_secs(1));
            // After the plugins' last calls: at most a table's worth of
            // lines.
            self.options.services.capability_log.flush();
        }
        self.started = false;
    }
}

impl Drop for PluginHost {
    fn drop(&mut self) {
        if self.started {
            self.shutdown();
        }
    }
}
