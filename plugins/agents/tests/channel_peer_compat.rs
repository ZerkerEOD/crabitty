//! Mobile spec 18.3, compatibility half: the admin flag reaches service
//! plugins as a call of its own (`channels2-guest.on-channel-peer`, made
//! before a channel's `opened`), so a plugin built against the previous
//! interface, which has no such export, still opens channels. The plugin
//! here is the test service (`plugin-rpc-test-service`, built with the
//! plugin RPC's `test-service` feature): it answers `channels-guest` as
//! such a plugin does and everything it does not know, the new call
//! included, with `failed`. It runs in the real **headless** plugin host
//! (as the session daemon runs it: the real supervisor, the plugin tool's
//! sandbox launcher), driven through the same bridge calls the daemon makes
//! for plugin channels, with the test kit's fakes for the rest.
//!
//! Needs the workspace binaries (the plugin tool and the test service;
//! `just test` builds them with every feature): without them the test
//! skips with a message.

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crabitty_core::plugins::{BridgeStart, ChannelEnd, ChannelOpen, PluginBridge, RemoteRequest};
use crabitty_plugin_api::index::{FileStamp, IndexEntry, ManifestIndex};
use crabitty_plugin_api::{Manifest, TrustLevel};
use crabitty_plugin_host::{HostOptions, HostServices, PluginHost};
use crabitty_plugin_package::store::Layout;
use crabitty_plugin_testkit::{FakePanes, FakeSecrets, FakeSettings, RecordingLog};

const ID: &str = "dev.example.oldservice";
/// Activation starts a sandboxed process; generous for a loaded CI host.
const SLOW: Duration = Duration::from_secs(60);

const MANIFEST: &str = r#"manifest = 1
id = "dev.example.oldservice"
name = "Old Service"
version = "1.0.0"
api = "1.0.0-draft.1"
kind = "service"
hosts = ["daemon"]
activation = ["onChannel:agents"]
capabilities = []

[entry]
linux = "bin/svc"
windows = "bin/svc.exe"
macos = "bin/svc"

[[channel]]
name = "agents"
schema = 1
readonly = "observe"
"#;

struct NoWake;
impl crabitty_core::Waker for NoWake {
    fn wake(&self) {}
}

/// A workspace binary next to the test executable's target directory.
fn workspace_bin(name: &str) -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let p = exe.parent()?.parent()?.join(name);
    p.is_file().then_some(p)
}

struct Harness {
    host: PluginHost,
    root: PathBuf,
    remote: Vec<RemoteRequest>,
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.host.shutdown();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Harness {
    fn start() -> Option<Self> {
        let (Some(tool), Some(service)) = (
            crabitty_plugin_testkit::default_tool(),
            workspace_bin("plugin-rpc-test-service"),
        ) else {
            eprintln!(
                "SKIPPED: the plugin tool or plugin-rpc-test-service is not built \
                 (`just test` builds the workspace binaries with every feature)"
            );
            return None;
        };
        static N: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "agents-peer-compat-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let layout = Layout {
            data: root.join("data"),
            state: root.join("state"),
            cache: root.join("cache"),
            config: root.join("config"),
            bundled: None,
        };
        let manifest = Manifest::parse(MANIFEST.as_bytes()).unwrap();
        let dir = layout.version_dir(&manifest.id, &manifest.version);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::write(dir.join("plugin.toml"), MANIFEST).unwrap();
        let exe = std::fs::read(&service).unwrap();
        let entry = dir.join("bin/svc");
        std::fs::write(&entry, &exe).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let index = ManifestIndex {
            api_version: crabitty_plugin_api::API_VERSION.into(),
            entries: vec![IndexEntry {
                manifest: manifest.clone(),
                trust: TrustLevel::Bundled,
                enabled: true,
                dir: dir.clone(),
                manifest_stamp: FileStamp::of(&dir.join("plugin.toml")).unwrap_or_default(),
                entry_sha256: crabitty_plugin_host::aot::sha256(&exe),
                palette: Vec::new(),
                profiles: Vec::new(),
            }],
        };
        crabitty_plugin_host::indexio::write(&layout, &index).unwrap();
        std::fs::create_dir_all(root.join("home")).unwrap();
        std::fs::create_dir_all(root.join("bin")).unwrap();
        let mut services = HostServices {
            capability_log: Arc::new(RecordingLog::default()),
            secrets: Arc::new(FakeSecrets::default()),
            settings: Arc::new(FakeSettings(Vec::new())),
            ..HostServices::default()
        };
        services.service.tool = Some(tool);
        services.service.home = Some(root.join("home"));
        services.service.program_dirs = Some(vec![root.join("bin")]);
        services.service.runtime_dir = Some(root.join("run"));
        services.service.agent = false;
        let mut options =
            HostOptions::new(layout, crabitty_config::model::Plugins::default()).headless();
        options.services = services;
        let mut host = PluginHost::new(options);
        host.start(BridgeStart {
            waker: Arc::new(NoWake),
            panes: Arc::new(FakePanes::default()),
            commands: Arc::new(crabitty_core::events::CommandLog::new()),
        })
        .unwrap();
        let end = Instant::now() + SLOW;
        while host.state(ID).is_none() {
            assert!(Instant::now() < end, "the host never published the plugin");
            std::thread::sleep(Duration::from_millis(5));
        }
        Some(Self {
            host,
            root,
            remote: Vec::new(),
        })
    }

    fn open(&mut self, chan: u64, admin: bool) {
        self.host
            .channel_open(ChannelOpen {
                chan,
                client: chan,
                read_only: false,
                admin,
                plugin: ID.into(),
                name: "agents".into(),
                peer: crabitty_core::plugins::ChannelPeer::Local,
            })
            .unwrap();
    }

    /// Waits for the remote request `f` picks out (earlier ones kept).
    fn wait<T>(&mut self, what: &str, f: impl Fn(&RemoteRequest) -> Option<T>) -> T {
        let end = Instant::now() + SLOW;
        loop {
            self.remote.extend(self.host.take_remote_requests());
            if let Some(i) = self.remote.iter().position(|r| f(r).is_some()) {
                return f(&self.remote.remove(i)).expect("matched");
            }
            assert!(Instant::now() < end, "no {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_log(&self, line: &str) {
        let end = Instant::now() + SLOW;
        while !self.host.plugin_log(ID).iter().any(|l| l.contains(line)) {
            assert!(
                Instant::now() < end,
                "no log line {line:?} in {:?}",
                self.host.plugin_log(ID)
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn refused(&self, chan: u64) -> bool {
        self.remote.iter().any(|r| {
            matches!(
                r,
                RemoteRequest::ChannelClosed { chan: c, reason: ChannelEnd::Refused } if *c == chan
            )
        })
    }
}

#[test]
fn a_plugin_without_the_admin_call_still_opens_channels() {
    let Some(mut h) = Harness::start() else {
        return;
    };
    // An admin client and a client that is not one: both channels open
    // exactly as before the admin flag existed.
    for (chan, admin) in [(1, true), (2, false)] {
        h.open(chan, admin);
        h.wait("opened", |r| match r {
            RemoteRequest::ChannelOpened { chan: c } if *c == chan => Some(()),
            _ => None,
        });
        h.wait_log(&format!("on-channel opened {chan} read-write"));
        assert!(!h.refused(chan), "channel {chan} was refused");
        // Messages flow both ways (the old plugin echoes them).
        h.host.channel_data(chan, b"ping".to_vec());
        h.wait_log(&format!("on-channel data {chan} 70696e67"));
        let echoed = h.wait("echo", |r| match r {
            RemoteRequest::ChannelData { chan: c, bytes } if *c == chan => Some(bytes.clone()),
            _ => None,
        });
        assert_eq!(echoed, b"ping");
    }
    // The host asked (this is the path under test), was told "failed"
    // once, did not ask again and did not hold it against the plugin: it
    // still runs and never saw a protocol error.
    let log = h.host.plugin_log(ID);
    let asked = log.iter().filter(|l| l.contains("on-channel-peer")).count();
    assert_eq!(asked, 1, "{log:?}");
    assert!(
        !log.iter().any(|l| l.contains("broke the protocol")),
        "{log:?}"
    );
    h.host.channel_close(1);
    h.wait_log("on-channel closed 1");
    h.host.channel_data(2, b"still".to_vec());
    h.wait_log("on-channel data 2 7374696c6c");
}
