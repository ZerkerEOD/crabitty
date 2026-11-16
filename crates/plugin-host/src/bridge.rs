//! [`PluginHost`]: the core's [`PluginBridge`] (spec 9.1). Every method
//! returns at once: it sends a message to the host thread
//! ([`crate::hostloop`]) or reads shared state.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use hermitty_config::ActionRef;
use hermitty_core::action::ActionError;
use hermitty_core::layout::PaneId;
use hermitty_core::plugins::{
    BridgeError, BridgeStart, Contributions, CoreEvent, Invocation, PluginBridge, PluginRequest,
    PluginState, PluginTable, PluginsConfig, UiEvent,
};
use hermitty_plugin_package::store::Layout;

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

/// How the shell configures the host.
#[derive(Clone, Debug)]
pub struct HostOptions {
    /// Directories.
    pub layout: Layout,
    /// `[plugins]` at start (later changes arrive as `ConfigReloaded`
    /// and `set_enabled`).
    pub config: hermitty_config::model::Plugins,
    /// What the host uses from the rest of the application.
    pub services: HostServices,
}

impl HostOptions {
    /// Options with the default services (no keychain, no clipboard
    /// reads, no HTTPS transport, the plugin tool next to the executable
    /// as compiler).
    pub fn new(layout: Layout, config: hermitty_config::model::Plugins) -> Self {
        Self {
            layout,
            config,
            services: HostServices::default(),
        }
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
        if !hermitty_core::trace::first_frame_presented() {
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
        let env = Arc::new(HostEnv::new(
            self.requests.clone(),
            start.panes,
            services,
            tx.clone(),
            self.options.layout.clone(),
        ));
        let cfg = LoopConfig {
            env,
            config: self.options.config.clone(),
            commands: start.commands,
            contributions: self.contributions.clone(),
            logs: self.logs.clone(),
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
        let Some((plugin, _)) = hermitty_plugin_api::id::split_action(action.id()) else {
            return Err(ActionError::Unknown(action.id().to_owned()));
        };
        let known = lock(&self.contributions)
            .plugins
            .iter()
            .find(|p| p.id == plugin.as_str())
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

    fn pane_opened(&mut self, plugin: &str, token: u64, result: Result<PaneId, String>) {
        let _ = plugin;
        self.send(HostMsg::PaneOpened {
            token,
            pane: result.ok().map(|p| p.0),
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

    fn shutdown(&mut self) {
        if let Some(tx) = self.tx.take() {
            let (rtx, rrx) = std::sync::mpsc::channel();
            let _ = tx.send(HostMsg::Shutdown(rtx));
            // Bounded by the lifecycle deadline of `deactivate`.
            let _ = rrx.recv_timeout(crate::runtime::LIFECYCLE_TIMEOUT + Duration::from_secs(1));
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
