//! [`PluginHost`]: the core's [`PluginBridge`], skeleton (spec 9.1).

use std::sync::Arc;

use hermitty_config::ActionRef;
use hermitty_core::action::ActionError;
use hermitty_core::plugins::{
    BridgeError, BridgeStart, Contributions, CoreEvent, Invocation, PluginBridge, PluginRequest,
    UiEvent,
};
use hermitty_plugin_package::store::Layout;

/// How the shell configures the host.
#[derive(Clone, Debug)]
pub struct HostOptions {
    /// Directories.
    pub layout: Layout,
    /// `[plugins]` at start (later changes arrive as `ConfigReloaded`).
    pub config: hermitty_config::model::Plugins,
}

/// The plugin host. Created by the shell after its first frame.
#[derive(Debug)]
pub struct PluginHost {
    options: HostOptions,
    contributions: Arc<Contributions>,
    started: bool,
    requests: Vec<PluginRequest>,
}

impl PluginHost {
    /// A host that has not started.
    pub fn new(options: HostOptions) -> Self {
        Self {
            options,
            contributions: Arc::new(Contributions::default()),
            started: false,
            requests: Vec::new(),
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
}

impl PluginBridge for PluginHost {
    fn start(&mut self, _start: BridgeStart) -> Result<(), BridgeError> {
        if !hermitty_core::trace::first_frame_presented() {
            return Err(BridgeError::BeforeFirstFrame);
        }
        if !self.options.config.enabled {
            return Err(BridgeError::Disabled);
        }
        // Skeleton: the host-thread work package reads the index here (on
        // its thread), marks `plugin_index_loaded`, publishes stubs and
        // activates `onStartupFinished` plugins by band.
        self.started = true;
        Ok(())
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
        std::mem::take(&mut self.requests)
    }

    fn shutdown(&mut self) {
        self.started = false;
    }
}
