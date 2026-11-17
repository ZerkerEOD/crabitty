//! The session daemon's headless host (remote-sessions spec 16.1): no
//! first-frame gate, while the GUI's host keeps it; hooks and channels
//! fail open or are refused when no plugin serves them. Its own test
//! binary, so no other test has recorded a first frame in this process.

use std::sync::Arc;
use std::sync::mpsc::channel;
use std::time::Duration;

use hermitty_core::plugins::{
    BridgeError, BridgeStart, ChannelOpen, HookReplier, HookRequest, NoPanes, PluginBridge,
};
use hermitty_plugin_host::runtime::{Runtime, RuntimeError};
use hermitty_plugin_host::{HostMode, HostOptions, PluginHost};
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

struct TempDir(std::path::PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn host(dir: &TempDir, mode: HostMode) -> PluginHost {
    let mut o = HostOptions::new(
        Layout {
            data: dir.0.join("data"),
            state: dir.0.join("state"),
            cache: dir.0.join("cache"),
            config: dir.0.join("config"),
            bundled: None,
        },
        hermitty_config::model::Plugins::default(),
    );
    if mode == HostMode::Headless {
        o = o.headless();
    }
    PluginHost::new(o)
}

fn hook_answer(h: &mut PluginHost, plugin: &str) -> Option<Vec<u8>> {
    let (tx, rx) = channel();
    h.hook(
        HookRequest {
            plugin: plugin.into(),
            hook: "claude".into(),
            args: Vec::new(),
            payload: b"{}".to_vec(),
            pane: None,
            verified: false,
        },
        HookReplier::new(move |r| {
            let _ = tx.send(r);
        }),
    );
    // A dropped replier (the host thread gone) is also "no decision".
    rx.recv_timeout(Duration::from_secs(10)).unwrap_or(None)
}

#[test]
fn the_headless_host_has_no_first_frame_gate_and_fails_open() {
    let dir =
        TempDir(std::env::temp_dir().join(format!("hermitty-headless-{}", std::process::id())));
    std::fs::create_dir_all(&dir.0).unwrap();
    assert!(!hermitty_core::trace::first_frame_presented());
    // The GUI's host and runtime still wait for the first frame.
    assert!(matches!(
        Runtime::new(),
        Err(RuntimeError::BeforeFirstFrame)
    ));
    assert_eq!(
        host(&dir, HostMode::Gui).start(start()),
        Err(BridgeError::BeforeFirstFrame)
    );
    // The daemon's do not.
    assert!(Runtime::for_mode(HostMode::Headless).is_ok());
    let mut h = host(&dir, HostMode::Headless);
    assert_eq!(h.start(start()), Ok(()));
    assert!(h.is_started());
    assert!(!hermitty_core::trace::first_frame_presented());

    // No such plugin: no decision, at once.
    assert_eq!(hook_answer(&mut h, "dev.example.none"), None);
    // No such plugin or channel: refused before anything is queued.
    assert!(
        h.channel_open(ChannelOpen {
            chan: 1,
            client: 1,
            read_only: false,
            plugin: "dev.example.none".into(),
            name: "agents".into(),
        })
        .is_err()
    );
    assert!(h.wait_idle(Duration::from_secs(10)));
    h.shutdown();
    // After shutdown, hooks still fail open.
    assert_eq!(hook_answer(&mut h, "dev.example.none"), None);
}
