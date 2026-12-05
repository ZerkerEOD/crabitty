//! `exit_agents` (remote-sessions spec 23.5 item 8, fixture mode, no real
//! agent): the agents plugin in the real **headless** plugin host (the one
//! the session daemon runs, `HostMode::Headless`), launched as the daemon
//! launches it (the real supervisor, the plugin tool's sandbox launcher,
//! the broker for its file reads), reached through the same bridge calls
//! the daemon's `DaemonPlugins` makes for `ctl hook` and plugin channels
//! (`PluginBridge::hook`, `channel_open`, `channel_data`,
//! `channel_close`, `take_remote_requests`).
//!
//! Covered: hook calls raise status events and channel updates; a
//! permission request with a watching read-write admin client (the
//! desktop window) is held and answered allow and deny; without a watcher
//! it is "no decision" at once; the timeout is "no decision"; a read-only
//! client's answer never reaches the plugin; a read-write client that is
//! not an admin (mobile spec 18.3) is refused and holds nothing;
//! transcripts tail and normalise from the fixtures.
//!
//! Not covered here (needs the daemon to start service plugins in a test,
//! see the plugin's README): the hook process inside a real pane and the
//! daemon's `/proc` verification (`crates/session/tests/hook_end_to_end.rs`
//! proves that path with a component), and the connection's own deadlines
//! (asserted as constants by the daemon's tests).
//!
//! `~` for the broker is a private directory with the fixtures; nothing
//! reads the user's agent directories. Needs the workspace binaries (the
//! plugin tool; `just test` builds them): without them the tests skip with
//! a message.
//!
//! The long hold (120 s, spec 16.3 and 17.4: no deadline on the path may
//! cut it) is `long_permission_hold_is_not_cut`, ignored by default:
//!
//! ```sh
//! cargo build --workspace --bins   # the plugin tool
//! cd plugins/agents && cargo test --test exit_agents -- --ignored long_permission_hold
//! ```

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use crabitty_core::plugins::{
    BridgeStart, ChannelOpen, HookReplier, HookRequest, PluginBridge, RemoteRequest,
};
use crabitty_plugin_agents::schema::{ClientMsg, Kind, Outcome, Role, ServerMsg, State};
use crabitty_plugin_api::index::{FileStamp, IndexEntry, ManifestIndex};
use crabitty_plugin_api::{Manifest, TrustLevel};
use crabitty_plugin_host::{HostOptions, HostServices, PluginHost};
use crabitty_plugin_package::grants::{Grant, GrantHow, Grants};
use crabitty_plugin_package::store::Layout;
use crabitty_plugin_testkit::{FakePanes, FakeSecrets, FakeSettings, RecordingLog};

const MANIFEST: &str = include_str!("../plugin.toml");
const ID: &str = "io.zerkersec.agents";
const SID: &str = "5f2c1d7e-8a9b-4c3d-9e0f-1a2b3c4d5e6f";
const KEY: &str = "claude:5f2c1d7e-8a9b-4c3d-9e0f-1a2b3c4d5e6f";
/// Activation starts a sandboxed process; generous for a loaded CI host.
const SLOW: Duration = Duration::from_secs(60);

struct NoWake;
impl crabitty_core::Waker for NoWake {
    fn wake(&self) {}
}

fn fixture(p: &str) -> Vec<u8> {
    std::fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(p),
    )
    .unwrap()
}

struct Harness {
    host: PluginHost,
    root: PathBuf,
    home: PathBuf,
    /// Remote requests taken from the host, not yet looked at.
    remote: Vec<RemoteRequest>,
    next_chan: u64,
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.host.shutdown();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Harness {
    /// The plugin installed as bundled, every capability granted, `~` a
    /// private directory holding the fixture transcript. `None` (with a
    /// message) when the plugin tool is not built.
    fn start(settings: &[(&str, &str)]) -> Option<Self> {
        let Some(tool) = crabitty_plugin_testkit::default_tool() else {
            eprintln!(
                "SKIPPED: the plugin tool is not built (`just test` builds the workspace binaries)"
            );
            return None;
        };
        static N: AtomicU64 = AtomicU64::new(0);
        let root = canonical_temp_dir().join(format!(
            "agents-exit-{}-{}",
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
        let exe = std::fs::read(env!("CARGO_BIN_EXE_agents")).unwrap();
        let entry = dir.join("bin/agents");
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
        let mut grants = Grants::default();
        // No agent program runs in this test: without the process list
        // the plugin finds agents by the panes' foreground programs (pane
        // 7 says `claude`), so the hook-bound pane stays the agent's. With
        // the grant, the host's real list (no `claude` here) would end
        // the binding at the first scan, as it must for a real pane.
        for capability in manifest
            .capabilities
            .clone()
            .into_iter()
            .filter(|c| !c.to_string().starts_with("processes.list"))
        {
            grants
                .plugin
                .entry(manifest.id.clone())
                .or_default()
                .push(Grant {
                    capability,
                    how: GrantHow::Install,
                    at: 0,
                });
        }
        std::fs::create_dir_all(layout.state.join("plugins")).unwrap();
        std::fs::write(
            layout.state.join("plugins/grants.toml"),
            toml::to_string(&grants).unwrap(),
        )
        .unwrap();
        // `~`: the fixture transcript where Claude Code keeps it.
        let home = root.join("home");
        let tdir = home.join(".claude/projects/-home-user-parser");
        std::fs::create_dir_all(&tdir).unwrap();
        std::fs::create_dir_all(root.join("bin")).unwrap();
        let mut services = HostServices {
            capability_log: Arc::new(RecordingLog::default()),
            secrets: Arc::new(FakeSecrets::default()),
            settings: Arc::new(FakeSettings(
                settings
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                    .collect(),
            )),
            ..HostServices::default()
        };
        services.service.tool = Some(tool);
        services.service.home = Some(home.clone());
        services.service.program_dirs = Some(vec![root.join("bin")]);
        services.service.runtime_dir = Some(root.join("run"));
        services.service.agent = false;
        let mut options =
            HostOptions::new(layout, crabitty_config::model::Plugins::default()).headless();
        options.services = services;
        let mut host = PluginHost::new(options);
        let panes = Arc::new(FakePanes::default());
        let mut p = FakePanes::pane(7, "claude");
        p.foreground = Some("claude".into());
        p.cwd = Some("/home/user/parser".into());
        panes.panes.lock().unwrap().push(p);
        host.start(BridgeStart {
            waker: Arc::new(NoWake),
            panes,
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
            home,
            remote: Vec::new(),
            next_chan: 1,
        })
    }

    fn transcript(&self) -> PathBuf {
        self.home
            .join(".claude/projects/-home-user-parser")
            .join(format!("{SID}.jsonl"))
    }

    /// A hook call as the daemon delivers one from `ctl hook claude` in
    /// pane 7 (verified when the caller is below the pane's shell).
    fn hook(&mut self, name: &str, verified: bool) -> Receiver<Option<Vec<u8>>> {
        let payload = String::from_utf8(fixture(&format!("hooks/{name}")))
            .unwrap()
            .replace("/HOME", self.home.to_str().unwrap())
            .into_bytes();
        let (tx, rx) = channel();
        self.host.hook(
            HookRequest {
                plugin: ID.into(),
                hook: "claude".into(),
                args: vec!["claude".into()],
                payload,
                pane: Some(crabitty_core::layout::PaneId(7)),
                verified,
            },
            HookReplier::new(move |r| {
                let _ = tx.send(r);
            }),
        );
        rx
    }

    fn pump(&mut self) {
        self.remote.extend(self.host.take_remote_requests());
    }

    /// A channel of the local desktop window: an admin peer (mobile spec
    /// 18.3; the daemon passes `PeerInfo.admin`, true for local peers).
    fn open(&mut self, read_only: bool) -> u64 {
        self.open_as(read_only, true).0
    }

    /// A channel and its `hello.can_decide`.
    fn open_as(&mut self, read_only: bool, admin: bool) -> (u64, bool) {
        let chan = self.next_chan;
        self.next_chan += 1;
        self.host
            .channel_open(ChannelOpen {
                chan,
                client: chan,
                read_only,
                admin,
                plugin: ID.into(),
                name: "agents".into(),
                peer: crabitty_core::plugins::ChannelPeer::Local,
            })
            .unwrap();
        // The plugin greets every channel.
        match self.wait_msg(chan, "hello", |m| matches!(m, ServerMsg::Hello { .. })) {
            ServerMsg::Hello { can_decide, .. } => (chan, can_decide),
            _ => unreachable!(),
        }
    }

    fn say(&mut self, chan: u64, m: &ClientMsg) {
        self.host.channel_data(chan, m.encode());
    }

    /// The next message on `chan` matching `f` (earlier ones dropped).
    fn wait_msg(&mut self, chan: u64, what: &str, f: impl Fn(&ServerMsg) -> bool) -> ServerMsg {
        let end = Instant::now() + SLOW;
        loop {
            self.pump();
            let mut found = None;
            let mut rest = Vec::new();
            for r in std::mem::take(&mut self.remote) {
                match r {
                    RemoteRequest::ChannelData { chan: c, bytes }
                        if c == chan && found.is_none() =>
                    {
                        let m = ServerMsg::decode(&bytes).expect("schema message");
                        if f(&m) {
                            found = Some(m);
                        }
                    }
                    other => rest.push(other),
                }
            }
            self.remote = rest;
            if let Some(m) = found {
                return m;
            }
            assert!(Instant::now() < end, "no {what} on channel {chan}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Events the plugin raised so far (type, data), taken.
    fn events(&mut self) -> Vec<(String, serde_json::Value)> {
        self.pump();
        let mut out = Vec::new();
        let mut rest = Vec::new();
        for r in std::mem::take(&mut self.remote) {
            match r {
                RemoteRequest::Emit {
                    event_type,
                    data_json,
                    ..
                } => out.push((event_type, serde_json::from_str(&data_json).unwrap())),
                other => rest.push(other),
            }
        }
        self.remote = rest;
        out
    }

    fn wait_event(&mut self, name: &str) -> serde_json::Value {
        let ty = format!("plugin:{ID}/{name}");
        let end = Instant::now() + SLOW;
        loop {
            if let Some((_, d)) = self.events().into_iter().find(|(t, _)| *t == ty) {
                return d;
            }
            assert!(Instant::now() < end, "no event {ty}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn permission(&mut self, chan: u64) -> u64 {
        match self.wait_msg(chan, "permission", |m| {
            matches!(m, ServerMsg::Permission { .. })
        }) {
            ServerMsg::Permission {
                id,
                tool,
                input_summary,
                ..
            } => {
                assert_eq!(tool, "Bash");
                assert_eq!(input_summary, "command: cargo test --workspace");
                id
            }
            _ => unreachable!(),
        }
    }
}

fn answer(rx: &Receiver<Option<Vec<u8>>>, within: Duration) -> Option<Vec<u8>> {
    rx.recv_timeout(within).expect("the hook call was answered")
}

fn behavior(reply: &[u8]) -> String {
    let v: serde_json::Value = serde_json::from_slice(reply).unwrap();
    v["hookSpecificOutput"]["decision"]["behavior"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn exit_agents_status_permissions_and_transcripts() {
    let Some(mut h) = Harness::start(&[("permission_timeout", "120")]) else {
        return;
    };
    // The transcript exists from the start (first line only).
    let full = fixture("claude/session.jsonl");
    let cut = full.iter().position(|b| *b == b'\n').unwrap() + 1;
    std::fs::write(h.transcript(), &full[..cut]).unwrap();

    // Status hooks: answered with no decision, status raised.
    let rx = h.hook("claude-session-start.json", true);
    assert_eq!(answer(&rx, SLOW), None, "status hooks never decide");
    let rx = h.hook("claude-stop.json", true);
    assert_eq!(answer(&rx, SLOW), None);
    let d = h.wait_event("finished");
    assert_eq!(d["session_id"], SID);
    assert_eq!(d["agent"], "claude");

    // A read-write client watches the session: status and transcript.
    let rw = h.open(false);
    h.say(
        rw,
        &ClientMsg::Subscribe {
            agent_session: KEY.into(),
            from: None,
        },
    );
    let st = h.wait_msg(
        rw,
        "status",
        |m| matches!(m, ServerMsg::Status { session } if session.key == KEY),
    );
    let ServerMsg::Status { session } = st else {
        unreachable!()
    };
    assert_eq!(
        (session.state, session.pane, session.read_only),
        (State::Waiting, Some(7), false)
    );
    let t = h.wait_msg(rw, "transcript", |m| {
        matches!(m, ServerMsg::Transcript { .. })
    });
    let ServerMsg::Transcript { from, entries, .. } = t else {
        unreachable!()
    };
    assert_eq!((from, entries.len()), (0, 1));
    // The file grows; the watched transcript reaches the client.
    std::fs::write(h.transcript(), &full).unwrap();
    let t = h.wait_msg(rw, "more transcript", |m| {
        matches!(m, ServerMsg::Transcript { from: 1, .. })
    });
    let ServerMsg::Transcript { entries, .. } = t else {
        unreachable!()
    };
    assert_eq!(entries.len(), 9);
    assert_eq!((entries[0].role, entries[0].kind), (Role::User, Kind::Text));
    assert_eq!(entries[5].tool.as_deref(), Some("Bash"));

    // Held while a read-write client watches: allow.
    let rx = h.hook("claude-permission-request.json", true);
    let id = h.permission(rw);
    assert!(rx.try_recv().is_err(), "held, not answered");
    h.say(rw, &ClientMsg::Decide { id, allow: true });
    assert_eq!(behavior(&answer(&rx, SLOW).unwrap()), "allow");
    let d = h.wait_event("permission-decided");
    assert_eq!(d["outcome"], "allow");

    // A read-only client's answer never reaches the plugin; the
    // read-write client denies.
    let ro = h.open(true);
    h.say(
        ro,
        &ClientMsg::Subscribe {
            agent_session: KEY.into(),
            from: Some(1_000),
        },
    );
    let rx = h.hook("claude-permission-request.json", true);
    let id = h.permission(rw);
    h.say(ro, &ClientMsg::Decide { id, allow: true });
    std::thread::sleep(Duration::from_millis(500));
    assert!(rx.try_recv().is_err(), "a read-only answer decides nothing");
    h.say(rw, &ClientMsg::Decide { id, allow: false });
    assert_eq!(behavior(&answer(&rx, SLOW).unwrap()), "deny");
    h.wait_msg(rw, "closed", |m| {
        matches!(
            m,
            ServerMsg::PermissionClosed {
                outcome: Outcome::Deny,
                ..
            }
        )
    });

    // An unverified call is never held.
    let rx = h.hook("claude-permission-request.json", false);
    assert_eq!(answer(&rx, Duration::from_secs(10)), None);

    // Without a read-write watcher: no decision at once.
    h.say(
        rw,
        &ClientMsg::Unsubscribe {
            agent_session: KEY.into(),
        },
    );
    // (ordering: the unsubscribe is processed before the next hook call.)
    std::thread::sleep(Duration::from_millis(200));
    h.events();
    let start = Instant::now();
    let rx = h.hook("claude-permission-request.json", true);
    assert_eq!(answer(&rx, Duration::from_secs(10)), None);
    assert!(start.elapsed() < Duration::from_secs(5), "at once");
    let d = h.wait_event("permission-decided");
    assert_eq!(d["outcome"], "no-watcher");
}

/// Mobile spec 9 and 18.3 through the real headless host: the admin flag
/// of a channel open reaches the plugin; the desktop window (admin) may
/// decide and holds requests as in Phase 5; a phone paired read-write sees
/// the request, is told it may not decide, its answer is refused with a
/// clear message and changes nothing, and alone it holds nothing.
#[test]
fn only_admin_peers_answer_through_the_real_host() {
    let Some(mut h) = Harness::start(&[("permission_timeout", "120")]) else {
        return;
    };
    let rx = h.hook("claude-session-start.json", true);
    answer(&rx, SLOW);
    let (desktop, desktop_decides) = h.open_as(false, true);
    let (phone, phone_decides) = h.open_as(false, false);
    assert!(desktop_decides, "the desktop window stays an admin");
    assert!(!phone_decides, "a read-write phone is not an admin");
    for chan in [desktop, phone] {
        h.say(
            chan,
            &ClientMsg::Subscribe {
                agent_session: KEY.into(),
                from: Some(1_000),
            },
        );
    }
    let rx = h.hook("claude-permission-request.json", true);
    let id = h.permission(desktop);
    assert_eq!(h.permission(phone), id, "the phone sees the request");
    h.say(phone, &ClientMsg::Decide { id, allow: true });
    let r = h.wait_msg(
        phone,
        "decide result",
        |m| matches!(m, ServerMsg::Result { op, .. } if op == "decide"),
    );
    let ServerMsg::Result { ok, message, .. } = r else {
        unreachable!()
    };
    assert!(!ok);
    assert_eq!(message, "answering needs an admin device");
    std::thread::sleep(Duration::from_millis(300));
    assert!(rx.try_recv().is_err(), "the phone's answer decided nothing");
    h.say(desktop, &ClientMsg::Decide { id, allow: true });
    assert_eq!(behavior(&answer(&rx, SLOW).unwrap()), "allow");
    let d = h.wait_event("permission-decided");
    assert_eq!(d["outcome"], "allow");

    // Only the phone watches now: nothing is held.
    h.say(
        desktop,
        &ClientMsg::Unsubscribe {
            agent_session: KEY.into(),
        },
    );
    std::thread::sleep(Duration::from_millis(200));
    h.events();
    let rx = h.hook("claude-permission-request.json", true);
    assert_eq!(answer(&rx, Duration::from_secs(10)), None);
    let d = h.wait_event("permission-decided");
    assert_eq!(d["outcome"], "no-watcher");
}

/// The fast variant of the long hold: the plugin's own timeout (2 s) ends
/// a held request with no decision, not earlier, and an answer inside a
/// longer timeout is delivered after a hold the host does not cut.
#[test]
fn permission_timeout_is_no_decision_and_holds_are_not_cut() {
    let Some(mut h) = Harness::start(&[("permission_timeout", "2")]) else {
        return;
    };
    let rx = h.hook("claude-session-start.json", true);
    answer(&rx, SLOW);
    let rw = h.open(false);
    h.say(
        rw,
        &ClientMsg::Subscribe {
            agent_session: KEY.into(),
            from: None,
        },
    );
    let rx = h.hook("claude-permission-request.json", true);
    h.permission(rw);
    let start = Instant::now();
    assert_eq!(
        answer(&rx, Duration::from_secs(30)),
        None,
        "the timeout is no decision"
    );
    let waited = start.elapsed();
    assert!(
        waited >= Duration::from_millis(1_400),
        "not cut early: {waited:?}"
    );
    let d = h.wait_event("permission-decided");
    assert_eq!(d["outcome"], "timeout");
    drop(h);

    // Hold 4 s under a 10 s timeout, then answer: delivered.
    let Some(mut h) = Harness::start(&[("permission_timeout", "10")]) else {
        return;
    };
    let rx = h.hook("claude-session-start.json", true);
    answer(&rx, SLOW);
    let rw = h.open(false);
    h.say(
        rw,
        &ClientMsg::Subscribe {
            agent_session: KEY.into(),
            from: None,
        },
    );
    let rx = h.hook("claude-permission-request.json", true);
    let id = h.permission(rw);
    std::thread::sleep(Duration::from_secs(4));
    assert!(rx.try_recv().is_err());
    h.say(rw, &ClientMsg::Decide { id, allow: true });
    assert_eq!(behavior(&answer(&rx, SLOW).unwrap()), "allow");
}

/// The live long hold (spec 16.3: the host answers at the hook's declared
/// `timeout_s`, 600 s for `claude`; spec 17.4: the default permission
/// timeout is 120 s): a request held for 125 s is still answered.
/// Ignored by default (it takes over two minutes); see the module docs.
#[test]
#[ignore = "takes over two minutes; run with --ignored"]
fn long_permission_hold_is_not_cut() {
    let Some(mut h) = Harness::start(&[("permission_timeout", "150")]) else {
        return;
    };
    let rx = h.hook("claude-session-start.json", true);
    answer(&rx, SLOW);
    let rw = h.open(false);
    h.say(
        rw,
        &ClientMsg::Subscribe {
            agent_session: KEY.into(),
            from: None,
        },
    );
    let rx = h.hook("claude-permission-request.json", true);
    let id = h.permission(rw);
    std::thread::sleep(Duration::from_secs(125));
    assert!(rx.try_recv().is_err(), "nothing ended the hold");
    h.say(rw, &ClientMsg::Decide { id, allow: true });
    assert_eq!(behavior(&answer(&rx, SLOW).unwrap()), "allow");
}

/// The temporary folder as the system resolves it (the broker and the
/// sandbox compare resolved paths). macOS: `/tmp` (really `/private/tmp`),
/// not the per-user `TMPDIR` under `/var/folders`, whose length leaves no
/// room under macOS's 103-byte socket path limit for the sockets the
/// fixtures make (the askpass endpoint among them).
fn canonical_temp_dir() -> std::path::PathBuf {
    let t = if cfg!(target_os = "macos") {
        std::path::PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };
    std::fs::canonicalize(&t).unwrap_or(t)
}
