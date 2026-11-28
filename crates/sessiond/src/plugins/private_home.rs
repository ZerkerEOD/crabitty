//! The daemon's plugin host factory with the service plugins' `~` and
//! runtime directory set (tests: a test daemon starts service plugins
//! against a private home, never the user's; remote-sessions spec 16.1,
//! threat model: a test touches no real home, agent socket or runtime
//! directory).
//!
//! The host is built exactly as [`PlatformFactory::host`] builds it (the
//! same services, the same headless mode); only the service options
//! differ: `~` for the broker, `<home>/.run` for askpass endpoints and
//! control sockets, and no agent socket handed to brokered programs.

use std::path::PathBuf;

use crabitty_core::plugins::{BridgeFactory, PluginBridge, PluginsConfig};
use crabitty_plugin_host::bridge::{HostOptions, PluginHost};
use crabitty_plugin_host::env::HostServices;
use crabitty_plugin_host::platform::PlatformFactory;
use crabitty_plugin_package::store::Layout;

/// A [`PlatformFactory`] whose service plugins see `home` as `~`.
pub struct PrivateHomeFactory {
    /// The daemon's factory (tool, compiler, secrets).
    pub inner: PlatformFactory,
    /// The plugin store.
    pub layout: Layout,
    /// `~` of service plugins.
    pub home: PathBuf,
}

impl std::fmt::Debug for PrivateHomeFactory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PrivateHomeFactory")
            .field("home", &self.home)
            .finish_non_exhaustive()
    }
}

impl PrivateHomeFactory {
    /// The daemon factory's services with the private home.
    pub fn services(&self) -> HostServices {
        let mut services = self.inner.services(&self.layout);
        services.service.home = Some(self.home.clone());
        services.service.runtime_dir = Some(self.home.join(".run"));
        services.service.agent = false;
        services
    }

    /// The host, not yet started.
    pub fn host(&self, config: &PluginsConfig) -> PluginHost {
        let mut options = HostOptions::new(self.layout.clone(), config.plugins.clone()).headless();
        options.services = self.services();
        if let Some(run) = self.inner.run() {
            options.run = run;
        }
        PluginHost::new(options)
    }
}

impl BridgeFactory for PrivateHomeFactory {
    fn create(&self, config: &PluginsConfig) -> Box<dyn PluginBridge> {
        Box::new(self.host(config))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_plugins_get_the_private_home_and_no_agent_socket() {
        let root = std::env::temp_dir().join(format!("private-home-{}", std::process::id()));
        let layout = Layout {
            data: root.join("data"),
            state: root.join("state"),
            cache: root.join("cache"),
            config: root.join("config"),
            bundled: None,
        };
        let f = PrivateHomeFactory {
            inner: PlatformFactory::new()
                .headless()
                .with_tool(root.join("tool"))
                .with_layout(layout.clone()),
            layout: layout.clone(),
            home: root.join("home"),
        };
        let s = f.services();
        assert_eq!(s.service.tool, Some(root.join("tool")), "the given tool");
        assert_eq!(s.service.home, Some(root.join("home")));
        assert_eq!(s.service.runtime_dir, Some(root.join("home/.run")));
        assert!(!s.service.agent, "no agent socket");
        let _ = std::fs::remove_dir_all(&root);
    }
}
