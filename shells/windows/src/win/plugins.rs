//! The plugin host of this process (`docs/specs/plugins.md` 4.1, 9.1):
//! installed as the core's bridge factory before the first window; the core
//! asks it for a host only after the first frame was presented and only
//! with `plugins.enabled`. On Windows the one executable links the runtime
//! (daily-driver spec 10.1); nothing of it runs before then.

use std::sync::Arc;

use hermitty_core::plugins::{BridgeFactory, NullBridge, PluginBridge, PluginDirs, PluginsConfig};
use hermitty_plugin_host::{HostOptions, PluginHost};
use hermitty_plugin_package::store::Layout;

struct Factory;

impl BridgeFactory for Factory {
    fn create(&self, config: &PluginsConfig) -> Box<dyn PluginBridge> {
        match PluginDirs::from_env() {
            Some(d) => Box::new(PluginHost::new(HostOptions {
                layout: Layout {
                    data: d.data,
                    state: d.state,
                    cache: d.cache,
                    config: d.config,
                    bundled: d.bundled,
                },
                config: config.plugins.clone(),
            })),
            // No profile directory: no plugin store, no plugins.
            None => Box::new(NullBridge::default()),
        }
    }
}

/// Installs the factory (cheap: no plugin code runs).
pub(crate) fn install() {
    hermitty_core::plugins::set_bridge_factory(Arc::new(Factory));
}
