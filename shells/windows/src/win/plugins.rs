//! The plugin host of this process (`docs/specs/plugins.md` 4.1, 9.1):
//! installed as the core's bridge factory before the first window; the core
//! asks it for a host only after the first frame was presented and only
//! with `plugins.enabled`. On Windows the one executable links the runtime
//! (daily-driver spec 10.1); nothing of it runs before then.

use std::sync::Arc;

use hermitty_plugin_host::platform::PlatformFactory;

/// Installs the factory (cheap: no plugin code runs).
pub(crate) fn install() {
    hermitty_core::plugins::set_bridge_factory(Arc::new(PlatformFactory::new()));
}
