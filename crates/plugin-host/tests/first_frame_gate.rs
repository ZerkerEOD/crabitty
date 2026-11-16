//! Nothing of the plugin runtime starts before the first frame (plugins
//! spec 4.1 and 13.1). Its own test binary, so no other test has recorded
//! a first frame in this process.

use std::sync::Arc;

use hermitty_core::plugins::{BridgeError, BridgeStart, NoPanes, PluginBridge};
use hermitty_plugin_host::runtime::{Runtime, RuntimeError};
use hermitty_plugin_host::{HostOptions, PluginHost};
use hermitty_plugin_package::store::Layout;

struct NoWake;
impl hermitty_core::Waker for NoWake {
    fn wake(&self) {}
}

fn start() -> BridgeStart {
    BridgeStart {
        waker: Arc::new(NoWake),
        panes: Arc::new(NoPanes),
        commands: Arc::new(hermitty_core::events::CommandLog::new()),
    }
}

fn host() -> PluginHost {
    PluginHost::new(HostOptions {
        layout: Layout {
            data: "/nonexistent/d".into(),
            state: "/nonexistent/s".into(),
            cache: "/nonexistent/c".into(),
            config: "/nonexistent/cfg".into(),
            bundled: None,
        },
        config: hermitty_config::model::Plugins::default(),
    })
}

#[test]
fn runtime_and_host_wait_for_the_first_frame() {
    assert!(!hermitty_core::trace::first_frame_presented());
    assert!(matches!(
        Runtime::new(),
        Err(RuntimeError::BeforeFirstFrame)
    ));
    assert_eq!(host().start(start()), Err(BridgeError::BeforeFirstFrame));

    hermitty_core::trace::mark_at(hermitty_core::trace::FIRST_FRAME_MARK, 1, "test");
    assert!(hermitty_core::trace::first_frame_presented());
    let rt = Runtime::new().expect("engine after the first frame");
    assert_ne!(rt.fingerprint(), 0);
    let mut h = host();
    assert_eq!(h.start(start()), Ok(()));
    assert!(h.is_started());
}
