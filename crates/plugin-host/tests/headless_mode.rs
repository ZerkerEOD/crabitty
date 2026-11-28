//! The session daemon's headless host (remote-sessions spec 16.1): no
//! first-frame gate, while the GUI's host keeps it; hooks and channels
//! fail open or are refused when no plugin serves them. Its own test
//! binary, so no other test has recorded a first frame in this process.

use std::sync::Arc;
use std::sync::mpsc::channel;
use std::time::Duration;

use crabitty_core::plugins::{
    BridgeError, BridgeStart, ChannelOpen, ChannelPeer, HookReplier, HookRequest, NoPanes,
    PluginBridge,
};
use crabitty_plugin_host::runtime::{Runtime, RuntimeError};
use crabitty_plugin_host::{HostMode, HostOptions, PluginHost};
use crabitty_plugin_package::store::Layout;

struct NoWake;
impl crabitty_core::Waker for NoWake {
    fn wake(&self) {}
}

fn start() -> BridgeStart {
    BridgeStart {
        waker: Arc::new(NoWake),
        panes: Arc::new(NoPanes),
        commands: Arc::new(crabitty_core::events::CommandLog::new()),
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
        crabitty_config::model::Plugins::default(),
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
    let dir = TempDir(std::env::temp_dir().join(format!("plugin-headless-{}", std::process::id())));
    std::fs::create_dir_all(&dir.0).unwrap();
    assert!(!crabitty_core::trace::first_frame_presented());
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
    assert!(!crabitty_core::trace::first_frame_presented());

    // No such plugin: no decision, at once.
    assert_eq!(hook_answer(&mut h, "dev.example.none"), None);
    // No such plugin or channel: refused before anything is queued.
    assert!(
        h.channel_open(ChannelOpen {
            chan: 1,
            client: 1,
            read_only: false,
            admin: false,
            plugin: "dev.example.none".into(),
            name: "agents".into(),
            peer: ChannelPeer::Local,
        })
        .is_err()
    );
    assert!(h.wait_idle(Duration::from_secs(10)));
    h.shutdown();
    // After shutdown, hooks still fail open.
    assert_eq!(hook_answer(&mut h, "dev.example.none"), None);
}

/// A bundled daemon plugin serving channel `agents` and notification
/// kind `probe` (the test kit's probe component under this manifest).
fn bundle(dir: &TempDir) -> std::path::PathBuf {
    let bundled = dir.0.join("bundled");
    let p = bundled.join("dev.example.cold");
    std::fs::create_dir_all(&p).unwrap();
    std::fs::copy(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../plugin-testkit/fixtures/probe.wasm"),
        p.join("probe.wasm"),
    )
    .unwrap();
    std::fs::write(
        p.join("plugin.toml"),
        "manifest = 1\nid = \"dev.example.cold\"\nname = \"Cold\"\nversion = \"1.0.0\"\n\
         api = \"1.0.0-draft.1\"\nkind = \"component\"\nhosts = [\"daemon\"]\n\
         capabilities = []\n[entry]\ncomponent = \"probe.wasm\"\n\
         [[channel]]\nname = \"agents\"\n\
         [[channel]]\nname = \"guarded\"\npeers = [\"local\", \"ssh\"]\n\
         [[channel_kind]]\nid = \"probe\"\ntitle = \"Probe\"\n",
    )
    .unwrap();
    bundled
}

/// The first channel open and the first notification-kind request on a
/// lazily started headless host (the session daemon starts its host on
/// first use): the host thread may not have read its index yet, and its
/// plugins must not be refused as unknown. (Hook calls and notification
/// deliveries go through the host thread, which reads its index first.)
#[test]
fn the_first_calls_on_a_cold_headless_host_are_not_refused_for_its_plugins() {
    for first in ["channel", "kinds"] {
        let dir = TempDir(std::env::temp_dir().join(format!(
            "plugin-headless-cold-{first}-{}",
            std::process::id()
        )));
        std::fs::create_dir_all(&dir.0).unwrap();
        let bundled = bundle(&dir);
        let mut h = PluginHost::new(
            HostOptions::new(
                Layout {
                    data: dir.0.join("data"),
                    state: dir.0.join("state"),
                    cache: dir.0.join("cache"),
                    config: dir.0.join("config"),
                    bundled: Some(bundled),
                },
                crabitty_config::model::Plugins::default(),
            )
            .headless(),
        );
        assert_eq!(h.start(start()), Ok(()));
        if first == "channel" {
            let r = h.channel_open(ChannelOpen {
                chan: 1,
                client: 1,
                read_only: false,
                admin: false,
                plugin: "dev.example.cold".into(),
                name: "agents".into(),
                peer: ChannelPeer::Local,
            });
            assert_eq!(r, Ok(()), "the first open on a cold host");
            // Once published, the bridge's own checks apply: an undeclared
            // channel of the same plugin is refused as such, which shows
            // the plugin is known. (A hook round trip: the host thread
            // has published by the time it answers.)
            assert_eq!(hook_answer(&mut h, "dev.example.none"), None);
            let r = h.channel_open(ChannelOpen {
                chan: 2,
                client: 1,
                read_only: false,
                admin: false,
                plugin: "dev.example.cold".into(),
                name: "nope".into(),
                peer: ChannelPeer::Local,
            });
            assert_eq!(r, Err("the plugin serves no such channel".into()));
            // A channel with `peers`: another kind is refused with its
            // sentence before anything is queued; a listed kind is not.
            let guarded = |chan, peer| ChannelOpen {
                chan,
                client: 1,
                read_only: false,
                admin: true,
                plugin: "dev.example.cold".into(),
                name: "guarded".into(),
                peer,
            };
            assert_eq!(
                h.channel_open(guarded(3, ChannelPeer::Device)),
                Err("Only a connection from this machine or over ssh can open this.".into())
            );
            assert!(h.channel_open(guarded(4, ChannelPeer::Shared)).is_err());
            assert_eq!(h.channel_open(guarded(5, ChannelPeer::Ssh)), Ok(()));
        } else {
            let kinds = h.notify_kinds().expect("a running host").kinds();
            assert_eq!(
                kinds,
                vec![("probe".to_owned(), "dev.example.cold".to_owned())],
                "the first kinds request on a cold host"
            );
        }
        h.shutdown();
    }
}
