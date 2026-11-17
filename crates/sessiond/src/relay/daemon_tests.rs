//! The relay inside a whole daemon (I3 wiring): the seven relay requests
//! over a real client connection, the admin rule, the identity's key id in
//! the next start's `ServerHello` and events, the watchers' diagnostic on
//! the next attach, and `[relay]` hot reload.

use std::io::{Read, Write};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use hermitty_session_proto::intent::Launch;
use hermitty_session_proto::msg::{ClientKind, ControlMsg, ErrorCode, Role};
use hermitty_session_proto::{Decoder, Encoder, Limits, MAX_MAX_FRAME, Message, features};
use hermitty_session_transport::{Autostart, ShutdownHandle};

use crate::msg::{ActorMsg, RelayMsg};
use crate::testing::{TestDaemon, TestOptions, attach_params};

const T: Duration = Duration::from_secs(20);

/// A client over the daemon's real socket: the hello, then every control
/// message it is sent, in order.
struct SocketClient {
    w: Box<dyn Write + Send>,
    enc: Encoder,
    hello: ControlMsg,
    rx: Receiver<ControlMsg>,
    stop: ShutdownHandle,
}

impl SocketClient {
    fn connect(td: &TestDaemon) -> Self {
        let mut t =
            hermitty_session_transport::connect_local(&td.endpoint(), Autostart::Never).unwrap();
        let stop = t.shutdown_handle();
        let mut w = t.split_writer().unwrap();
        let hello = Message::Control(ControlMsg::ClientHello {
            magic: hermitty_brand::SESSION_PROTO_MAGIC,
            versions: [1, 1],
            app_version: "test".into(),
            client_kind: ClientKind::Ctl,
            features: features::OFFERED,
            conformance_rev: hermitty_vt_core::CONFORMANCE_REV,
            saved_state_versions: vec![6, 5, 4],
            max_frame: MAX_MAX_FRAME,
            resume: false,
        });
        let mut out = Vec::new();
        Encoder::new(hermitty_session_proto::DEFAULT_MAX_FRAME, false)
            .encode(&hello, &mut out)
            .unwrap();
        w.write_all(&out).unwrap();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let mut dec = Decoder::new(Limits::default());
            let mut buf = vec![0u8; 64 << 10];
            loop {
                let n = match t.read(&mut buf) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => n,
                };
                if dec.push(&buf[..n]).is_err() {
                    return;
                }
                while let Ok(Some(m)) = dec.next() {
                    if let Message::Control(c) = m {
                        if let ControlMsg::ServerHello {
                            features,
                            max_frame,
                            ..
                        } = &c
                        {
                            dec.set_features(*features);
                            dec.set_max_frame(*max_frame);
                        }
                        if tx.send(c).is_err() {
                            return;
                        }
                    }
                }
            }
        });
        let hello = rx.recv_timeout(T).expect("a ServerHello");
        assert!(matches!(hello, ControlMsg::ServerHello { .. }), "{hello:?}");
        Self {
            w,
            enc: Encoder::new(MAX_MAX_FRAME, false),
            hello,
            rx,
            stop,
        }
    }

    fn key_id(&self) -> Option<[u8; 16]> {
        match &self.hello {
            ControlMsg::ServerHello { daemon_key_id, .. } => *daemon_key_id,
            _ => None,
        }
    }

    /// Sends a request and returns the next control message.
    fn ask(&mut self, c: ControlMsg) -> ControlMsg {
        let mut out = Vec::new();
        self.enc.encode(&Message::Control(c), &mut out).unwrap();
        self.w.write_all(&out).unwrap();
        self.w.flush().unwrap();
        self.rx.recv_timeout(T).expect("an answer")
    }
}

impl Drop for SocketClient {
    fn drop(&mut self) {
        self.stop.shutdown();
    }
}

fn root() -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!(
        "relay-daemon-{}-{:08x}",
        std::process::id(),
        u32::from_le_bytes(hermitty_crypto::random::<4>().unwrap())
    ));
    let mut b = std::fs::DirBuilder::new();
    {
        use std::os::unix::fs::DirBuilderExt as _;
        b.mode(0o700);
    }
    b.create(&d).unwrap();
    d
}

fn daemon(root: &std::path::Path, extra: &str) -> TestDaemon {
    TestDaemon::start_with(TestOptions {
        scripted: true,
        listen: true,
        services: true,
        root: Some(root.to_path_buf()),
        config_toml: extra.to_string(),
        ..TestOptions::default()
    })
    .unwrap()
}

#[test]
fn relay_requests_are_answered_over_a_real_connection_and_the_key_id_reaches_the_next_hello() {
    let root = root();
    let key_id = {
        let td = daemon(&root, "");
        let mut c = SocketClient::connect(&td);
        assert_eq!(c.key_id(), None, "no identity yet");
        let ControlMsg::RelayStatusReply(s) = c.ask(ControlMsg::RelayStatus) else {
            panic!("no RelayStatusReply");
        };
        assert!(s.enrollment.is_none() && s.watching.is_empty(), "{s:?}");
        // The first identity request creates the identity (18.4).
        let ControlMsg::IdentityKey { key_id, public } = c.ask(ControlMsg::IdentityRequest) else {
            panic!("no IdentityKey");
        };
        assert_eq!(public.len(), 65, "an uncompressed SEC1 P-256 key");
        // A watch the daemon cannot grant (not enrolled) is refused, not
        // left unanswered.
        let a = c.ask(ControlMsg::Unwatch { handle: [7; 16] });
        assert!(matches!(a, ControlMsg::Error { .. }), "{a:?}");
        drop(c);
        td.stop();
        key_id
    };
    // The next start reads the key id from the state file (never the key
    // store): the hello and the events' `host.id` carry it.
    let td = daemon(&root, "");
    let c = SocketClient::connect(&td);
    assert_eq!(c.key_id(), Some(key_id));
    let t = td.connect();
    t.send(ControlMsg::EventsSubscribe {
        filter: vec!["session.*".into()],
    });
    t.send(ControlMsg::NewSession {
        name: None,
        launch: Launch::default(),
        size: None,
        attach: None,
    });
    let ControlMsg::EventNotice { json } =
        t.expect("an event", |m| matches!(m, ControlMsg::EventNotice { .. }))
    else {
        unreachable!()
    };
    let v: serde_json::Value = serde_json::from_str(&json).unwrap();
    let want: String = key_id[..8].iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(v["host"]["id"], serde_json::Value::String(want), "{json}");
    drop(c);
    td.stop();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn only_an_admin_with_a_read_write_ceiling_may_make_relay_requests() {
    let root = root();
    let td = daemon(&root, "");
    let ro = td.connect_as(ClientKind::Test, features::OFFERED, Role::ReadOnly);
    for m in [
        ControlMsg::IdentityRequest,
        ControlMsg::Unwatch { handle: [1; 16] },
        ControlMsg::UnwatchHost {
            host_id: "0123456789abcdef".into(),
        },
        ControlMsg::RelayEnroll {
            url: "https://relay.invalid".into(),
            token: "x".repeat(43),
        },
    ] {
        ro.send(m.clone());
        let a = ro.expect("an answer", |_| true);
        assert!(
            matches!(
                a,
                ControlMsg::Error {
                    code: ErrorCode::Forbidden,
                    ..
                }
            ),
            "{m:?} answered {a:?}"
        );
    }
    // The status is not an admin request.
    ro.send(ControlMsg::RelayStatus);
    let a = ro.expect("an answer", |_| true);
    assert!(matches!(a, ControlMsg::RelayStatusReply(_)), "{a:?}");
    // No identity was created by the refused request.
    assert_eq!(
        super::cached_key_id(&td.state_dir().join(crate::persist::SESSIOND_DIR)),
        None
    );
    td.stop();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_watcher_diagnostic_is_shown_once_on_the_next_attach_of_a_person() {
    let root = root();
    let td = daemon(&root, "");
    td.handle().post(ActorMsg::Relay(RelayMsg::Diagnostic(
        "the relay https://relay.invalid has not been reachable for 10 minutes\x1b[2J".into(),
    )));
    // A ctl client's attach does not take it.
    let ctl = td.connect_as(ClientKind::Ctl, features::OFFERED, Role::ReadWrite);
    ctl.send(ControlMsg::NewSession {
        name: Some("a".into()),
        launch: Launch::default(),
        size: None,
        attach: Some(attach_params(80, 24)),
    });
    ctl.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }));
    let gui = td.connect_as(ClientKind::Gui, features::OFFERED, Role::ReadWrite);
    gui.send(ControlMsg::Attach {
        target: hermitty_session_proto::msg::SessionTarget::Name("a".into()),
        params: attach_params(80, 24),
    });
    let ControlMsg::Notify { delivery } =
        gui.expect("the banner", |m| matches!(m, ControlMsg::Notify { .. }))
    else {
        unreachable!()
    };
    assert!(delivery.body.contains("relay.invalid"), "{delivery:?}");
    assert!(!delivery.body.contains('\x1b'), "sanitised: {delivery:?}");
    assert!(hermitty_notify::is_ulid(&delivery.event_id));
    // Once: the next person's attach gets none (the status answer is
    // queued after anything the attach sent).
    let gui2 = td.connect_as(ClientKind::Gui, features::OFFERED, Role::ReadWrite);
    gui2.send(ControlMsg::Attach {
        target: hermitty_session_proto::msg::SessionTarget::Name("a".into()),
        params: attach_params(80, 24),
    });
    gui2.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }));
    gui2.send(ControlMsg::RelayStatus);
    let end = Instant::now() + T;
    loop {
        let m = gui2
            .recv_control(end.saturating_duration_since(Instant::now()))
            .expect("the status answer");
        assert!(
            !matches!(m, ControlMsg::Notify { .. }),
            "shown twice: {m:?}"
        );
        if matches!(m, ControlMsg::RelayStatusReply(_)) {
            break;
        }
    }
    td.stop();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_reloaded_relay_url_that_names_another_relay_shows_in_the_status() {
    // Enrolment needs a relay; the reload is checked through the problem
    // the agent reports for a recorded enrolment: written into the state
    // file before the start, as an enrolment leaves it.
    let root = root();
    let dir = root.join("state").join(crate::persist::SESSIOND_DIR);
    {
        let td = daemon(&root, "");
        let t = td.connect();
        t.send(ControlMsg::IdentityRequest);
        let ControlMsg::IdentityKey { key_id, .. } = t.expect("IdentityKey", |m| {
            matches!(m, ControlMsg::IdentityKey { .. })
        }) else {
            unreachable!()
        };
        let st = super::StateFile::open(&dir).unwrap();
        st.update(|s| {
            s.enrollment = Some(super::state::Enrollment {
                url: "https://relay-a.invalid".into(),
                key_id: hermitty_relay_client::encoding::hex_encode(&key_id),
                interval_s: 60,
                deadline_s: 180,
            });
        })
        .unwrap();
        td.stop();
    }
    let td = daemon(&root, "relay.url = \"https://relay-a.invalid\"\n");
    let relay = td.ports().relay.clone().expect("a relay agent");
    let problem = |r: &dyn crate::msg::RelayPort| {
        r.status()
            .enrollment
            .map(|e| format!("{:?}", e.last))
            .unwrap_or_default()
    };
    // Another relay in the configuration: the agent stops heartbeating
    // (the identity is gone with the in-memory key store, so the problem
    // may also be the key: wait for the URL's).
    std::fs::write(
        root.join("config.toml"),
        "shell.program = \"/bin/sh\"\nshell_integration.enabled = false\nrelay.url = \"https://relay-b.invalid\"\n",
    )
    .unwrap();
    crate::testing::eventually("the reloaded relay.url", || {
        problem(&*relay).contains("another relay")
    });
    td.stop();
    let _ = std::fs::remove_dir_all(&root);
}

/// A relay port whose admin answers wait until released.
struct Slow {
    gate: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    asked: std::sync::atomic::AtomicUsize,
}

impl crate::msg::RelayPort for Slow {
    fn watch_request(
        &self,
        _r: crate::msg::WatchRequest,
    ) -> Result<crate::msg::WatchGranted, String> {
        Err("no".into())
    }
    fn install(&self, _g: crate::msg::WatchGranted) -> Result<(), String> {
        Err("no".into())
    }
    fn enroll(&self, _url: &str, _token: &str) -> Result<(), String> {
        Err("no".into())
    }
    fn status(&self) -> crate::msg::RelayStatus {
        crate::msg::RelayStatus::default()
    }
    fn answer(&self, _admin: bool, _c: ControlMsg) -> ControlMsg {
        self.asked.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        let _ = self.gate.lock().unwrap().recv_timeout(T);
        ControlMsg::Done
    }
}

#[test]
fn admin_relay_requests_are_bounded_and_refusals_are_counted() {
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    let (release, gate) = channel();
    let slow = Arc::new(Slow {
        gate: std::sync::Mutex::new(gate),
        asked: std::sync::atomic::AtomicUsize::new(0),
    });
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        ports: crate::actor::Ports {
            relay: Some(Arc::clone(&slow) as Arc<dyn crate::msg::RelayPort>),
            ..crate::actor::Ports::default()
        },
        ..TestOptions::default()
    })
    .unwrap();
    let c = td.connect();
    let n = crate::actor::RELAY_WORKERS;
    for _ in 0..n {
        c.send(ControlMsg::IdentityRequest);
    }
    // One more than the bound is refused at once as busy.
    crate::testing::eventually("every worker busy", || {
        slow.asked.load(Ordering::Acquire) >= 1
    });
    c.send(ControlMsg::IdentityRequest);
    let a = c.expect("busy", |m| matches!(m, ControlMsg::Error { .. }));
    assert!(
        matches!(
            a,
            ControlMsg::Error {
                code: ErrorCode::Limited,
                ..
            }
        ),
        "{a:?}"
    );
    for _ in 0..n {
        release.send(()).unwrap();
    }
    for _ in 0..n {
        c.expect("Done", |m| matches!(m, ControlMsg::Done));
    }
    // The slots came back.
    c.send(ControlMsg::IdentityRequest);
    release.send(()).unwrap();
    c.expect("Done", |m| matches!(m, ControlMsg::Done));
    // A read-only peer is refused (the count and the log are
    // `relay_glue`'s unit test).
    let ro = td.connect_as(ClientKind::Test, features::OFFERED, Role::ReadOnly);
    for _ in 0..3 {
        ro.send(ControlMsg::IdentityRequest);
        ro.expect("Forbidden", |m| {
            matches!(
                m,
                ControlMsg::Error {
                    code: ErrorCode::Forbidden,
                    ..
                }
            )
        });
    }
    td.stop();
}

#[test]
fn a_reloaded_allow_http_private_replaces_the_helper_exchanges_only_when_it_changes() {
    use std::sync::Arc;
    let root = root();
    let host = hermitty_notify::HostRef {
        id: "0123456789abcdef".into(),
        label: "h".into(),
        tags: Vec::new(),
    };
    let config = hermitty_config::remote::Relay::default();
    let store: Arc<dyn hermitty_crypto::KeyStore> =
        Arc::new(hermitty_crypto::MemoryKeyStore::default());
    let o = super::RelayOptions::new(root.clone(), Some(store), host, config.clone());
    let svc = super::RelayService::start(o).unwrap();
    let current = || Arc::clone(&*super::lock(&svc.core().exchanges));
    let before = current();
    svc.reconfigure(&config);
    assert!(Arc::ptr_eq(&before, &current()), "nothing changed");
    let mut lan = config.clone();
    lan.allow_http_private = true;
    lan.alert_on_clean_stop = true;
    svc.reconfigure(&lan);
    assert!(!Arc::ptr_eq(&before, &current()));
    assert_eq!(svc.core().config(), lan);
    svc.stop(true);
    let _ = std::fs::remove_dir_all(&root);
}

/// Threat-model item 30: a planted `relay.json` (a symbolic link to a
/// valid state file elsewhere, or a valid file open to the group or
/// others) is refused: the relay agent does not start on it, the identity's
/// key id is not read from it, the daemon runs on, and neither the file
/// nor a link's target is ever written. (A damaged one:
/// `relay::tests::the_seq_store_persists_reserves_ahead_and_ignores_replay`.)
#[test]
fn a_planted_relay_state_file_is_refused_and_never_written() {
    use std::os::unix::fs::PermissionsExt as _;
    let valid = br#"{"v":1,"key_id":"00112233445566778899aabbccddeeff"}"#;
    assert!(
        super::state::RelayState::parse(valid).is_ok(),
        "a valid file"
    );
    for planted in ["link", "loose"] {
        let root = crate::testing::private_root().unwrap();
        let dir = root.join("state").join(crate::persist::SESSIOND_DIR);
        {
            use std::os::unix::fs::DirBuilderExt as _;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&dir)
                .unwrap();
        }
        let file = dir.join(super::state::STATE_FILE);
        let outside = root.join("elsewhere.json");
        let watched = if planted == "link" {
            std::fs::write(&outside, valid).unwrap();
            std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o600)).unwrap();
            std::os::unix::fs::symlink(&outside, &file).unwrap();
            outside.clone()
        } else {
            std::fs::write(&file, valid).unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
            file.clone()
        };
        assert!(super::state::StateFile::open(&dir).is_err(), "{planted}");
        assert_eq!(super::state::cached_key_id(&dir), None, "{planted}");
        let td = TestDaemon::start_with(TestOptions {
            scripted: true,
            services: true,
            root: Some(root.clone()),
            ..TestOptions::default()
        })
        .unwrap();
        let c = td.connect();
        c.send(ControlMsg::RelayStatus);
        let a = c.expect("an answer", |m| {
            matches!(
                m,
                ControlMsg::Error { .. } | ControlMsg::RelayStatusReply(_)
            )
        });
        assert!(
            matches!(
                a,
                ControlMsg::Error {
                    code: ErrorCode::Unsupported,
                    ..
                }
            ),
            "{planted}: no relay agent on a refused state: {a:?}"
        );
        drop(c);
        drop(td);
        assert_eq!(
            std::fs::read(&watched).unwrap(),
            valid,
            "{planted}: untouched"
        );
        if planted == "link" {
            assert!(
                std::fs::symlink_metadata(&file)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "the link is not replaced either"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
