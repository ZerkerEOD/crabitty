//! The daemon with its own services (I2): the event bus, the layout files
//! and access log, dormant sessions and resurrection, the plugin host, and
//! the control requests they answer. In-process connections; a private
//! root per test; `test` channels write JSON lines under the state
//! directory.

use std::time::Duration;

use hermitty_session_proto::features;
use hermitty_session_proto::ids::{PaneId, SessionId};
use hermitty_session_proto::intent::Launch;
use hermitty_session_proto::msg::{ClientKind, ControlMsg, ErrorCode, Role, SessionTarget};

use crate::testing::{TestConn, TestDaemon, TestOptions, attach_params, eventually, private_root};

const ALL_TO_TEST: &str = r#"
[notify]
default_rules = false
[[notify.channel]]
name = "t"
kind = "test"
rate_limit = "10000/s"
burst = 1000
[[notify.rule]]
name = "all"
events = ["*"]
channels = ["t"]
"#;

fn daemon(extra: &str) -> TestDaemon {
    TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        config_toml: extra.into(),
        ..TestOptions::default()
    })
    .unwrap()
}

/// A new attached session: its id and first pane.
fn session(c: &TestConn, name: &str) -> (SessionId, PaneId) {
    c.send(ControlMsg::NewSession {
        name: Some(name.into()),
        launch: Launch::default(),
        size: None,
        attach: Some(attach_params(80, 24)),
    });
    let ControlMsg::Attached { session, panes, .. } =
        c.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }))
    else {
        unreachable!()
    };
    (session, panes[0].pane)
}

fn test_channel_lines(td: &TestDaemon) -> Vec<String> {
    std::fs::read_to_string(
        td.state_dir()
            .join("sessiond")
            .join("test-channels")
            .join("t.jsonl"),
    )
    .unwrap_or_default()
    .lines()
    .map(str::to_owned)
    .collect()
}

#[test]
fn daemon_events_reach_channels_and_tail_subscribers() {
    let td = daemon(ALL_TO_TEST);
    let tail = td.connect();
    tail.send(ControlMsg::EventsSubscribe {
        filter: vec!["session.*".into()],
    });
    tail.expect("Done", |m| matches!(m, ControlMsg::Done));
    let c = td.connect();
    let (_, p) = session(&c, "work");
    // `session.created` (raised by the actor) to the subscriber.
    let ControlMsg::EventNotice { json } = tail.expect(
        "a notice",
        |m| matches!(m, ControlMsg::EventNotice { json } if json.contains("session.created")),
    ) else {
        unreachable!()
    };
    assert!(json.contains("\"work\""), "{json}");
    // A bell from the pane: the bus learnt the pane (spec 12.2).
    td.scripts().output(p, b"\x07");
    eventually("bell and session.created on the test channel", || {
        let l = test_channel_lines(&td);
        l.iter().any(|x| x.contains("session.created")) && l.iter().any(|x| x.contains("\"bell\""))
    });
    // The subscriber's filter keeps the bell out.
    assert!(
        tail.drain(Duration::from_millis(200))
            .iter()
            .all(|e| !matches!(
                e,
                crate::testing::TestEvent::Msg(hermitty_session_proto::Message::Control(
                    ControlMsg::EventNotice { json }
                )) if json.contains("\"bell\"")
            ))
    );
    // A read-only peer may not tail every session's events.
    let ro = td.connect_as(ClientKind::Ctl, features::OFFERED, Role::ReadOnly);
    ro.send(ControlMsg::EventsSubscribe { filter: vec![] });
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

#[test]
fn a_program_notification_goes_to_the_gui_client() {
    let td = daemon("");
    let gui = td.connect_as(ClientKind::Gui, features::OFFERED, Role::ReadWrite);
    let (_, p) = session(&gui, "build");
    // Default rules send program notifications to the desktop channel,
    // which the actor gives to the session's GUI client (spec 14.4).
    td.scripts().output(p, b"\x1b]9;compiled\x07");
    let ControlMsg::Notify { delivery } =
        gui.expect("Notify", |m| matches!(m, ControlMsg::Notify { .. }))
    else {
        unreachable!()
    };
    assert!(delivery.body.contains("compiled"), "{delivery:?}");
    assert_eq!(delivery.pane, Some(p));
}

#[test]
fn notify_test_verify_log_and_secrets_are_answered() {
    let td = daemon(ALL_TO_TEST);
    let c = td.connect();
    c.send(ControlMsg::NotifyTest {
        channel: "t".into(),
    });
    c.expect("Done", |m| matches!(m, ControlMsg::Done));
    assert!(
        test_channel_lines(&td)
            .iter()
            .any(|l| l.contains("Test notification"))
    );
    c.send(ControlMsg::NotifyTest {
        channel: "nope".into(),
    });
    c.expect("Failed", |m| {
        matches!(
            m,
            ControlMsg::Error {
                code: ErrorCode::Failed,
                ..
            }
        )
    });
    // The access log of what happened so far verifies.
    let _ = session(&c, "audited");
    c.send(ControlMsg::VerifyLog);
    let ControlMsg::LogVerdict(v) =
        c.expect("LogVerdict", |m| matches!(m, ControlMsg::LogVerdict(_)))
    else {
        unreachable!()
    };
    assert!(v.ok, "{v:?}");
    // Channel secrets go to the key store, never back out.
    c.send(ControlMsg::SecretSet {
        name: "ntfy-token".into(),
        value: b"s3cret".to_vec(),
    });
    c.expect("Done", |m| matches!(m, ControlMsg::Done));
    let store = td.ports().key_store.clone().unwrap();
    assert_eq!(
        store
            .get(&crate::actor::channel_secret_service(), "ntfy-token")
            .unwrap()
            .as_deref(),
        Some(&b"s3cret"[..])
    );
    c.send(ControlMsg::SecretDelete {
        name: "ntfy-token".into(),
    });
    c.expect("Done", |m| matches!(m, ControlMsg::Done));
    assert_eq!(
        store
            .get(&crate::actor::channel_secret_service(), "ntfy-token")
            .unwrap(),
        None
    );
    c.send(ControlMsg::SecretSet {
        name: "../etc".into(),
        value: vec![1],
    });
    c.expect("Invalid", |m| {
        matches!(
            m,
            ControlMsg::Error {
                code: ErrorCode::Invalid,
                ..
            }
        )
    });
    // A read-only peer may not write secrets.
    let ro = td.connect_as(ClientKind::Ctl, features::OFFERED, Role::ReadOnly);
    ro.send(ControlMsg::SecretSet {
        name: "x".into(),
        value: vec![1],
    });
    ro.expect("Forbidden", |m| {
        matches!(
            m,
            ControlMsg::Error {
                code: ErrorCode::Forbidden,
                ..
            }
        )
    });
    // Wave 3 and 4 requests are a clean error.
    for m in [
        ControlMsg::RelayStatus,
        ControlMsg::IdentityRequest,
        ControlMsg::TmuxAdopt { target: None },
    ] {
        c.send(m);
        c.expect("Unsupported", |m| {
            matches!(
                m,
                ControlMsg::Error {
                    code: ErrorCode::Unsupported,
                    ..
                }
            )
        });
    }
}

#[test]
fn a_session_is_dormant_after_a_restart_and_resurrects_with_its_scrollback() {
    let root = private_root().unwrap();
    let opts = TestOptions {
        scripted: true,
        services: true,
        config_toml: "sessiond.persist_scrollback = true\nsessiond.resurrect = \"ask\"\n".into(),
        root: Some(root.clone()),
        ..TestOptions::default()
    };
    let (sid, p) = {
        let td = TestDaemon::start_with(opts.clone()).unwrap();
        let c = td.connect();
        let (sid, p) = session(&c, "keep");
        td.scripts().output(p, b"remember this line\r\n$ ");
        eventually("the output", || {
            td.handle().panes().get(p).is_some_and(|h| {
                let pane = h.pane();
                let t = pane.lock();
                t.grid()
                    .active_row(0)
                    .is_some_and(|r| r.text().contains("remember"))
            })
        });
        // Stopped as by a signal: the session stays on disk.
        td.stop();
        (sid, p)
    };
    let td = TestDaemon::start_with(opts.clone()).unwrap();
    let c = td.connect();
    c.send(ControlMsg::ListSessions { dormant: true });
    let ControlMsg::SessionList { sessions } = c.expect("SessionList", |m| {
        matches!(m, ControlMsg::SessionList { .. })
    }) else {
        unreachable!()
    };
    assert!(
        sessions
            .iter()
            .any(|s| s.id == sid && s.dormant && s.name == "keep"),
        "{sessions:?}"
    );
    // `resurrect = "ask"`: an attach does not revive it, `resurrect` does.
    c.send(ControlMsg::Attach {
        target: SessionTarget::Name("keep".into()),
        params: attach_params(80, 24),
    });
    c.expect("NotFound", |m| {
        matches!(
            m,
            ControlMsg::Error {
                code: ErrorCode::NotFound,
                ..
            }
        )
    });
    c.send(ControlMsg::Resurrect {
        target: SessionTarget::Name("keep".into()),
    });
    let ControlMsg::Created {
        session: revived, ..
    } = c.expect("Created", |m| matches!(m, ControlMsg::Created { .. }))
    else {
        unreachable!()
    };
    assert_eq!(revived, sid, "the session keeps its id");
    // A fresh shell in the same pane, the saved screen above it.
    assert!(td.scripts().started().contains(&p));
    let h = td.handle().panes().get(p).unwrap();
    let text: Vec<String> = {
        let pane = h.pane();
        let t = pane.lock();
        (0..t.size().rows)
            .filter_map(|r| Some(t.grid().active_row(r)?.text()))
            .collect()
    };
    assert!(
        text.iter().any(|l| l.contains("remember this line")),
        "{text:?}"
    );
    assert!(
        text.iter().any(|l| l.contains("restored scrollback")),
        "{text:?}"
    );
    // New ids never reuse a dormant one.
    let (other, q) = session(&c, "new");
    assert!(other.0 > sid.0 && q.0 > p.0);
    drop(td);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_killed_session_leaves_no_dormant_copy() {
    let root = private_root().unwrap();
    let opts = TestOptions {
        scripted: true,
        services: true,
        root: Some(root.clone()),
        ..TestOptions::default()
    };
    {
        let td = TestDaemon::start_with(opts.clone()).unwrap();
        let c = td.connect();
        let (sid, _) = session(&c, "gone");
        let c2 = td.connect();
        c2.send(ControlMsg::KillSession {
            target: SessionTarget::Id(sid),
        });
        c2.expect("Done", |m| matches!(m, ControlMsg::Done));
        td.stop();
    }
    let td = TestDaemon::start_with(opts).unwrap();
    let c = td.connect();
    c.send(ControlMsg::ListSessions { dormant: true });
    let ControlMsg::SessionList { sessions } = c.expect("SessionList", |m| {
        matches!(m, ControlMsg::SessionList { .. })
    }) else {
        unreachable!()
    };
    assert!(sessions.is_empty(), "{sessions:?}");
    drop(td);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn hooks_without_a_plugin_fail_open_and_stray_confirm_answers_are_ignored() {
    let td = daemon("");
    let c = td.connect();
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    td.handle().post(crate::msg::ActorMsg::Hook(
        crate::msg::HookCall {
            conn: c.id,
            plugin: "dev.example.none".into(),
            args: vec![],
            payload: b"{}".to_vec(),
            pane: None,
            verified: false,
            pid: None,
        },
        crate::msg::HookReplyTx(tx),
    ));
    // No decision (or none at all): never a block (spec 16.3).
    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(40)),
        Ok(None) | Err(_)
    ));
    // A read-only peer's hook call never reaches a plugin.
    let ro = td.connect_as(ClientKind::Ctl, features::OFFERED, Role::ReadOnly);
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    td.handle().post(crate::msg::ActorMsg::Hook(
        crate::msg::HookCall {
            conn: ro.id,
            plugin: "dev.example.none".into(),
            args: vec![],
            payload: Vec::new(),
            pane: None,
            verified: false,
            pid: None,
        },
        crate::msg::HookReplyTx(tx),
    ));
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(None));
    c.send(ControlMsg::ConfirmAnswer {
        id: 99,
        choice: hermitty_session_proto::msg::ConfirmChoice::Accept,
    });
    c.send(ControlMsg::Ping { nonce: 5 });
    c.expect("Pong", |m| matches!(m, ControlMsg::Pong { nonce: 5 }));
}

#[test]
fn parked_panes_send_tray_previews_while_a_tray_is_expanded() {
    let td = TestDaemon::scripted().unwrap();
    let c = td.connect();
    let (_, p) = session(&c, "tray");
    td.scripts()
        .output(p, b"building step 1\r\nbuilding step 2\r\n");
    c.send(ControlMsg::Intent {
        id: 1,
        rev: 0,
        intent: hermitty_session_proto::intent::Intent::Park {
            pane: p,
            reason: hermitty_session_proto::intent::ParkReason::User,
        },
    });
    // Collapsed: nothing is computed.
    assert!(
        c.drain(Duration::from_millis(400))
            .iter()
            .all(|e| !matches!(
                e,
                crate::testing::TestEvent::Msg(hermitty_session_proto::Message::Control(
                    ControlMsg::TrayPreview { .. }
                ))
            ))
    );
    c.send(ControlMsg::Presence(
        hermitty_session_proto::msg::Presence {
            focused: true,
            tray_expanded: true,
            ..Default::default()
        },
    ));
    let ControlMsg::TrayPreview { pane, lines } = c.expect("TrayPreview", |m| {
        matches!(m, ControlMsg::TrayPreview { .. })
    }) else {
        unreachable!()
    };
    assert_eq!(pane, p);
    assert!(
        lines.iter().any(|l| l.contains("building step 2")),
        "{lines:?}"
    );
    assert!(lines.len() <= 20);
}

/// The client that creates a session is not a reattach; a later attach is
/// (spec 12.2; found by the I2c events exit test).
#[test]
fn creating_a_session_raises_no_reattach() {
    let td = daemon(ALL_TO_TEST);
    let a = td.connect();
    let _ = session(&a, "fresh");
    eventually("session.created", || {
        test_channel_lines(&td)
            .iter()
            .any(|l| l.contains("session.created"))
    });
    let b = td.connect();
    b.send(ControlMsg::Attach {
        target: SessionTarget::Name("fresh".into()),
        params: attach_params(80, 24),
    });
    b.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }));
    eventually("client.reattached", || {
        test_channel_lines(&td)
            .iter()
            .any(|l| l.contains("client.reattached"))
    });
    std::thread::sleep(Duration::from_millis(200));
    let n = test_channel_lines(&td)
        .iter()
        .filter(|l| l.contains("client.reattached"))
        .count();
    assert_eq!(n, 1, "{:#?}", test_channel_lines(&td));
}

/// A client whose tray expands after another client already received the
/// previews (and with no new output since) gets them at once (I2c).
#[test]
fn a_late_tray_gets_the_previews_without_new_output() {
    let td = TestDaemon::scripted().unwrap();
    let a = td.connect();
    let (_, p) = session(&a, "tray");
    td.scripts().output(p, b"step 1\r\nstep 2\r\n");
    a.send(ControlMsg::Intent {
        id: 1,
        rev: 0,
        intent: hermitty_session_proto::intent::Intent::Park {
            pane: p,
            reason: hermitty_session_proto::intent::ParkReason::User,
        },
    });
    let expanded = hermitty_session_proto::msg::Presence {
        focused: true,
        tray_expanded: true,
        ..Default::default()
    };
    a.send(ControlMsg::Presence(expanded.clone()));
    a.expect("A's preview", |m| matches!(m, ControlMsg::TrayPreview { .. }));
    // B attaches later and expands its tray; nothing new was printed.
    let b = td.connect();
    b.send(ControlMsg::Attach {
        target: SessionTarget::Name("tray".into()),
        params: attach_params(80, 24),
    });
    b.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }));
    b.send(ControlMsg::Presence(expanded));
    let ControlMsg::TrayPreview { pane, lines } = b.expect("B's preview", |m| {
        matches!(m, ControlMsg::TrayPreview { .. })
    }) else {
        unreachable!()
    };
    assert_eq!(pane, p);
    assert!(lines.iter().any(|l| l.contains("step 2")), "{lines:?}");
}
