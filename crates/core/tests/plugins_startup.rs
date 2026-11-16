//! Start-up order (`docs/specs/plugins.md` 4.1, 13.1): no plugin work
//! before `first_frame_presented` (no factory call, no host, no request
//! drained), however often the window draws and wakes; then the host is
//! created once, and never with `plugins.enabled = false`. Its own test
//! binary, so no other test has recorded a first frame in this process.

mod support;

use std::sync::{Arc, Mutex};

use hermitty_config::ActionRef;
use hermitty_core::plugins::{
    BridgeError, BridgeFactory, BridgeStart, Contributions, CoreEvent, Invocation, PluginBridge,
    PluginRequest, PluginsConfig, UiEvent,
};
use support::{Harness, config};

#[derive(Default)]
struct Calls {
    created: usize,
    started: usize,
}

struct Factory(Arc<Mutex<Calls>>);

struct Bridge(Arc<Mutex<Calls>>);

impl PluginBridge for Bridge {
    fn start(&mut self, _: BridgeStart) -> Result<(), BridgeError> {
        if !hermitty_core::trace::first_frame_presented() {
            return Err(BridgeError::BeforeFirstFrame);
        }
        self.0.lock().unwrap().started += 1;
        Ok(())
    }
    fn contributions(&self) -> Arc<Contributions> {
        Arc::default()
    }
    fn run_action(
        &mut self,
        _: &ActionRef,
        _: Invocation,
    ) -> Result<(), hermitty_core::action::ActionError> {
        Ok(())
    }
    fn ui_event(&mut self, _: &str, _: UiEvent) {}
    fn core_event(&mut self, _: CoreEvent) {}
    fn set_enabled(&mut self, _: &str, _: bool) {}
    fn take_requests(&mut self) -> Vec<PluginRequest> {
        Vec::new()
    }
    fn shutdown(&mut self) {}
}

impl BridgeFactory for Factory {
    fn create(&self, _: &PluginsConfig) -> Box<dyn PluginBridge> {
        self.0.lock().unwrap().created += 1;
        Box::new(Bridge(self.0.clone()))
    }
}

fn window(enabled: bool) -> (Harness, Arc<Mutex<Calls>>) {
    let mut c = config();
    c.plugins.enabled = enabled;
    let calls = Arc::new(Mutex::new(Calls::default()));
    let h = Harness::with_config(30, 5, c);
    h.window
        .process_state()
        .set_plugin_factory(Arc::new(Factory(calls.clone())));
    (h, calls)
}

#[test]
fn nothing_before_the_first_frame_then_one_host() {
    let (mut on, calls) = window(true);
    let (mut off, off_calls) = window(false);
    for h in [&mut on, &mut off] {
        h.wake();
        h.render();
        h.output(b"text");
        h.render();
        h.wake();
        h.window.first_frame_presented(&mut h.host);
    }
    assert!(!hermitty_core::trace::first_frame_presented());
    assert_eq!(
        calls.lock().unwrap().created,
        0,
        "no host before the first frame"
    );
    assert!(!on.window.process_state().has_plugin_bridge());

    hermitty_core::trace::mark_at(hermitty_core::trace::FIRST_FRAME_MARK, 1, "test");
    for h in [&mut on, &mut off] {
        h.window.first_frame_presented(&mut h.host);
        h.wake();
        h.wake();
    }
    let c = calls.lock().unwrap();
    assert_eq!((c.created, c.started), (1, 1), "created and started once");
    assert!(on.window.process_state().has_plugin_bridge());
    assert_eq!(
        off_calls.lock().unwrap().created,
        0,
        "plugins.enabled = false"
    );
    assert!(!off.window.process_state().has_plugin_bridge());
}
