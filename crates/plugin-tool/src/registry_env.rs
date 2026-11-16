//! What the registry subcommands (`search`, `outdated`, `registry`) share:
//! the configured registry URL, the client's state and cache directories,
//! and the client itself.
//!
//! The directories follow the plugin layout (plugins spec 7.6, plugin-package
//! `store::Layout::platform`, the one resolver): `<state>/plugins/` and
//! `<cache>/plugins/registry/`.

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use hermitty_plugin_registry::{Client, NoTransport, Store, Transport};

/// Unix seconds now.
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The user config file's sources (the same rules as the application:
/// `<ENV_PREFIX>_CONFIG`, then the platform location).
fn sources() -> hermitty_config::Sources {
    hermitty_config::Sources::platform_default(None)
}

/// `plugins.registry_url` from the user's configuration ("" when unset).
pub fn registry_url() -> Result<String, String> {
    match hermitty_config::load(&sources()) {
        Ok(l) => Ok(l.config.plugins.registry_url),
        Err(r) => Err(r
            .diagnostics
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")),
    }
}

/// The directory of the user config file (where `plugins.lock` lives).
pub fn config_dir() -> Option<PathBuf> {
    sources().user?.parent().map(PathBuf::from)
}

/// The client's directories, or `None` when no home directory is known.
pub fn store() -> Option<Store> {
    let layout = hermitty_plugin_package::store::Layout::platform()?;
    Some(Store {
        state_dir: layout.state_dir(),
        cache_dir: layout.registry_cache_dir(),
    })
}

/// The client for the configured registry. `offline` gives it a transport
/// that refuses every request, so only the cache is read.
pub fn open(offline: bool) -> Result<Client<Box<dyn Transport + Send + Sync>>, String> {
    let url = registry_url()?;
    let transport: Box<dyn Transport + Send + Sync> = if offline || url.trim().is_empty() {
        Box::new(NoTransport)
    } else {
        hermitty_plugin_registry::registry_transport(&url)
    };
    Client::new(&url, transport, store()).map_err(|e| e.to_string())
}

/// Text that may quote the network or a file (error messages) made safe
/// for the terminal: control characters other than newline become `?`.
pub fn plain(s: &impl std::fmt::Display) -> String {
    s.to_string()
        .chars()
        .map(|c| if c.is_control() && c != '\n' { '?' } else { c })
        .collect()
}
