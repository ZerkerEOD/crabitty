//! The daemon with its own services (I2): the event bus, the layout files
//! and access log, dormant sessions and resurrection, the plugin host, and
//! the control requests they answer. In-process connections; a private
//! root per test; `test` channels write JSON lines under the state
//! directory.

use std::time::Duration;

use crabitty_session_proto::features;
use crabitty_session_proto::ids::{PaneId, SessionId};
use crabitty_session_proto::intent::Launch;
use crabitty_session_proto::msg::{ClientKind, ControlMsg, ErrorCode, Role, SessionTarget};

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
                crate::testing::TestEvent::Msg(crabitty_session_proto::Message::Control(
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

/// In-terminal clients attached to the session show desktop deliveries
/// too (spec 14.4), with or without a GUI attached (I2c).
#[test]
fn a_program_notification_reaches_in_terminal_clients() {
    let td = daemon("");
    let tui = td.connect_as(ClientKind::Tui, features::OFFERED, Role::ReadWrite);
    let (_, p) = session(&tui, "term");
    td.scripts().output(p, b"\x1b]9;alone\x07");
    let ControlMsg::Notify { delivery } =
        tui.expect("Notify", |m| matches!(m, ControlMsg::Notify { .. }))
    else {
        unreachable!()
    };
    assert!(delivery.body.contains("alone"), "{delivery:?}");
    let gui = td.connect_as(ClientKind::Gui, features::OFFERED, Role::ReadWrite);
    gui.send(ControlMsg::Attach {
        target: SessionTarget::Name("term".into()),
        params: attach_params(80, 24),
    });
    gui.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }));
    td.scripts().output(p, b"\x1b]9;both\x07");
    for c in [&tui, &gui] {
        c.expect(
            "Notify both",
            |m| matches!(m, ControlMsg::Notify { delivery } if delivery.body.contains("both")),
        );
    }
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
    // The relay agent answers (relay::daemon_tests has the rest).
    c.send(ControlMsg::RelayStatus);
    c.expect("RelayStatusReply", |m| {
        matches!(m, ControlMsg::RelayStatusReply(_))
    });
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
        choice: crabitty_session_proto::msg::ConfirmChoice::Accept,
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
        intent: crabitty_session_proto::intent::Intent::Park {
            pane: p,
            reason: crabitty_session_proto::intent::ParkReason::User,
        },
    });
    // Collapsed: nothing is computed.
    assert!(
        c.drain(Duration::from_millis(400))
            .iter()
            .all(|e| !matches!(
                e,
                crate::testing::TestEvent::Msg(crabitty_session_proto::Message::Control(
                    ControlMsg::TrayPreview { .. }
                ))
            ))
    );
    c.send(ControlMsg::Presence(
        crabitty_session_proto::msg::Presence {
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
        intent: crabitty_session_proto::intent::Intent::Park {
            pane: p,
            reason: crabitty_session_proto::intent::ParkReason::User,
        },
    });
    let expanded = crabitty_session_proto::msg::Presence {
        focused: true,
        tray_expanded: true,
        ..Default::default()
    };
    a.send(ControlMsg::Presence(expanded.clone()));
    a.expect("A's preview", |m| {
        matches!(m, ControlMsg::TrayPreview { .. })
    });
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

// ------------------------------------------------------------- output taps

const TRIGGER_TO_TEST: &str = r#"
[notify]
default_rules = false
[[notify.channel]]
name = "t"
kind = "test"
rate_limit = "10000/s"
burst = 1000
[[notify.rule]]
name = "m"
events = ["output.matched"]
channels = ["t"]
[[notify.trigger]]
name = "deploy-done"
regex = 'Deployment (succeeded|failed)'
panes = { session_name = "dep*" }
"#;

/// Lines and recorded bytes a plugin would receive.
#[derive(Default)]
struct Collected {
    lines: std::sync::Mutex<Vec<String>>,
    bytes: std::sync::Mutex<Vec<u8>>,
    resized: std::sync::Mutex<Vec<(u16, u16)>>,
    ended: std::sync::Mutex<Vec<u64>>,
}

impl crabitty_core::plugins::OutputSink for Collected {
    fn lines(&self, _: crabitty_core::layout::PaneId, lines: &[String]) {
        self.lines.lock().unwrap().extend(lines.iter().cloned());
    }
}

impl crabitty_core::plugins::RecordSink for Collected {
    fn bytes(&self, _: crabitty_core::layout::PaneId, _: u64, data: &[u8]) {
        self.bytes.lock().unwrap().extend_from_slice(data);
    }
    fn ended(&self, _: crabitty_core::layout::PaneId, total: u64) {
        self.ended.lock().unwrap().push(total);
    }
    fn resized(&self, _: crabitty_core::layout::PaneId, rows: u16, cols: u16) {
        self.resized.lock().unwrap().push((cols, rows));
    }
}

fn matched_lines(td: &TestDaemon) -> Vec<String> {
    test_channel_lines(td)
        .into_iter()
        .filter(|l| l.contains("output.matched"))
        .collect()
}

#[test]
fn a_trigger_matches_a_completed_line_of_a_daemon_pane() {
    use crabitty_core::plugins::PaneAccess as _;
    let td = daemon(TRIGGER_TO_TEST);
    let c = td.connect();
    let (_, p) = session(&c, "deploy");
    let (_, other) = session(&td.connect(), "other");
    // Only panes of sessions a trigger applies to are tapped (13.3).
    let h = td.handle().panes().get(p).unwrap();
    assert!(h.has_lines(crate::panes::LineTap::Events));
    let ho = td.handle().panes().get(other).unwrap();
    assert!(!ho.has_lines(crate::panes::LineTap::Events));
    // A plugin subscribed to the same pane gets the lines as well.
    let plugin = std::sync::Arc::new(Collected::default());
    let view = td.ports().panes_view.clone().unwrap();
    assert!(view.subscribe_output(
        crabitty_core::layout::PaneId(p.0),
        Some(plugin.clone() as std::sync::Arc<dyn crabitty_core::plugins::OutputSink>)
    ));
    td.scripts()
        .output(p, b"\x1b[32mDeployment succeeded\x1b[m\r\n$ ");
    td.scripts().output(other, b"Deployment failed\r\n$ ");
    eventually("output.matched on the test channel", || {
        !matched_lines(&td).is_empty()
    });
    eventually("the plugin's line", || {
        plugin
            .lines
            .lock()
            .unwrap()
            .iter()
            .any(|l| l == "Deployment succeeded")
    });
    std::thread::sleep(Duration::from_millis(200));
    let m = matched_lines(&td);
    assert_eq!(m.len(), 1, "{m:?}");
    assert!(
        m[0].contains("deploy-done") && m[0].contains("Deployment succeeded"),
        "{m:?}"
    );
    // The plugin unsubscribes: the trigger keeps its tap.
    assert!(view.subscribe_output(crabitty_core::layout::PaneId(p.0), None));
    assert!(h.has_lines(crate::panes::LineTap::Events));
    assert!(!h.has_lines(crate::panes::LineTap::Plugins));
    // Renamed out of the trigger's filter: the tap goes.
    c.send(ControlMsg::RenameSession {
        target: SessionTarget::Name("deploy".into()),
        name: "elsewhere".into(),
    });
    eventually("untapped after the rename", || {
        !h.has_lines(crate::panes::LineTap::Events)
    });
    // A gone pane cannot be subscribed.
    assert!(!view.subscribe_output(crabitty_core::layout::PaneId(9_999_999), None));
}

/// `sessions3.pane-place` in the service: every pane is a session pane in
/// the service's own ids, on this service; a pane it does not have is none.
#[test]
fn a_daemon_pane_is_placed_in_its_session_with_the_services_own_ids() {
    use crabitty_core::plugins::{PaneAccess as _, PanePlace, ServiceLink, ServicePane};
    let td = daemon("");
    let c = td.connect();
    let (sid, p) = session(&c, "placed");
    let view = td.ports().panes_view.clone().unwrap();
    let cp = crabitty_core::layout::PaneId(p.0);
    eventually("the pane is published", || view.pane_place(cp).is_some());
    assert_eq!(
        view.pane_place(cp),
        Some(PanePlace::Session(ServicePane {
            session: sid.0,
            pane: p.0,
            link: ServiceLink::ThisService,
            read_only: false,
            tmux: false,
        }))
    );
    assert_eq!(
        view.pane_place(crabitty_core::layout::PaneId(9_999_999)),
        None
    );
}

#[test]
fn a_plugin_records_a_daemon_panes_output_and_resizes() {
    use crabitty_core::plugins::PaneAccess as _;
    let td = daemon("");
    let c = td.connect();
    let (_, p) = session(&c, "rec");
    let view = td.ports().panes_view.clone().unwrap();
    let rec = std::sync::Arc::new(Collected::default());
    let cp = crabitty_core::layout::PaneId(p.0);
    assert!(view.record_output(
        cp,
        Some(rec.clone() as std::sync::Arc<dyn crabitty_core::plugins::RecordSink>)
    ));
    td.scripts().output(p, b"\x1b[1mbold\x1b[m out\r\n");
    eventually("the recorded bytes", || {
        rec.bytes.lock().unwrap().as_slice() == b"\x1b[1mbold\x1b[m out\r\n"
    });
    // The client's area grows: the session and its one pane resize.
    c.send(ControlMsg::ClientArea {
        cols: 100,
        rows: 30,
        cell_px: (8, 16),
    });
    let h = td.handle().panes().get(p).unwrap();
    eventually("the recording learnt the resize", || {
        let size = h.size();
        size.0 >= 100 && rec.resized.lock().unwrap().last() == Some(&size)
    });
    assert!(view.record_output(cp, None));
    assert_eq!(*rec.ended.lock().unwrap(), vec![17]);
    td.scripts().output(p, b"after\r\n");
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(rec.bytes.lock().unwrap().len(), 17);
    assert!(!view.record_output(crabitty_core::layout::PaneId(9_999_999), None));
}

// ------------------------------------------------------------- monitors

/// `[notify]` sending `activity` and `silence` to the `test` channel, and
/// a profile that monitors its panes.
const MONITORS: &str = r#"
[profile.watched]
monitor = { activity = true, silence = 1 }
[notify]
default_rules = false
[[notify.channel]]
name = "t"
kind = "test"
rate_limit = "10000/s"
burst = 1000
[[notify.rule]]
name = "monitors"
events = ["activity", "silence"]
channels = ["t"]
"#;

/// The `test` channel's events of `kind` for pane `p`.
fn monitor_events(td: &TestDaemon, kind: crabitty_notify::EventKind, p: PaneId) -> usize {
    test_channel_lines(td)
        .iter()
        .filter_map(|l| {
            crabitty_notify::Event::from_json(l, &crabitty_notify::EventLimits::default()).ok()
        })
        .filter(|e| e.kind == kind && e.pane.as_ref().map(|r| r.id) == Some(p.0))
        .count()
}

/// Output after a quiet stretch: the pane's output clock last saw output
/// `QUIET_FOR` and a second ago.
fn after_a_quiet_stretch(td: &TestDaemon, p: PaneId) {
    let now = u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    let quiet = u64::try_from(crate::events::QUIET_FOR.as_millis()).unwrap();
    let events = td.ports().events.clone().unwrap();
    events.output_clock(p).touch_at(now - quiet - 1_000);
    td.scripts().output(p, b"woke up\r\n");
}

#[test]
fn monitors_of_a_profile_and_of_the_intent_raise_activity_and_silence() {
    use crabitty_notify::EventKind;
    let td = daemon(MONITORS);
    let c = td.connect();
    // A pane of the monitoring profile.
    c.send(ControlMsg::NewSession {
        name: Some("watched".into()),
        launch: Launch {
            profile: Some("watched".into()),
            ..Launch::default()
        },
        size: None,
        attach: Some(attach_params(80, 24)),
    });
    let ControlMsg::Attached { panes, .. } =
        c.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }))
    else {
        unreachable!()
    };
    let p = panes[0].pane;
    td.scripts().output(p, b"$ ");
    eventually("silence after a quiet second", || {
        monitor_events(&td, EventKind::Silence, p) >= 1
    });
    after_a_quiet_stretch(&td, p);
    eventually("activity after the quiet stretch", || {
        monitor_events(&td, EventKind::Activity, p) >= 1
    });
    // A pane of no profile raises neither, until the action turns its
    // monitor on.
    let other = td.connect();
    let (_, q) = session(&other, "plain");
    after_a_quiet_stretch(&td, q);
    std::thread::sleep(Duration::from_millis(1_500));
    assert_eq!(monitor_events(&td, EventKind::Activity, q), 0);
    assert_eq!(monitor_events(&td, EventKind::Silence, q), 0);
    other.send(ControlMsg::Intent {
        id: 1,
        rev: 0,
        intent: crabitty_session_proto::intent::Intent::SetMonitor {
            pane: q,
            activity: true,
            silence_s: 0,
        },
    });
    other.expect("IntentResult", |m| {
        matches!(m, ControlMsg::IntentResult { id: 1, .. })
    });
    after_a_quiet_stretch(&td, q);
    eventually("activity of the monitored pane", || {
        monitor_events(&td, EventKind::Activity, q) >= 1
    });
    std::thread::sleep(Duration::from_millis(1_500));
    assert_eq!(
        monitor_events(&td, EventKind::Silence, q),
        0,
        "silence stays off"
    );
}

// ------------------------------------------------------------- hot reload

#[test]
fn a_notify_reload_installs_triggers_and_retaps_panes() {
    use crate::panes::LineTap;
    let rule = r#"
[notify]
default_rules = false
[[notify.channel]]
name = "t"
kind = "test"
rate_limit = "10000/s"
burst = 1000
[[notify.rule]]
name = "m"
events = ["output.matched"]
channels = ["t"]
"#;
    let td = daemon(rule);
    let c = td.connect();
    let (_, p) = session(&c, "deploy");
    let h = td.handle().panes().get(p).unwrap();
    assert!(!h.has_lines(LineTap::Events), "no trigger, no tap");
    let path = td.root.join("config.toml");
    let base = std::fs::read_to_string(&path).unwrap();
    let trigger =
        "[[notify.trigger]]\nname = \"deploy-done\"\nregex = 'Deployment (succeeded|failed)'\n";
    std::fs::write(&path, format!("{base}{trigger}")).unwrap();
    eventually("the pane tapped after the reload", || {
        h.has_lines(LineTap::Events)
    });
    td.scripts().output(p, b"Deployment failed\r\n$ ");
    eventually("output.matched after the reload", || {
        !matched_lines(&td).is_empty()
    });
    // A rule set with an invalid entry keeps the previous one (13.2).
    std::fs::write(
        &path,
        format!("{base}{trigger}[[notify.trigger]]\nname = \"bad\"\nregex = '('\n"),
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(800));
    assert!(h.has_lines(LineTap::Events));
    // Without the trigger the pane is untapped again.
    std::fs::write(&path, &base).unwrap();
    eventually("the tap gone after the reload", || {
        !h.has_lines(LineTap::Events)
    });
}

// ------------------------------------------------------------- command text

#[test]
fn a_finished_command_carries_its_command_line_when_a_rule_asks() {
    let td = daemon(
        r#"
[notify]
default_rules = false
long_command = "1s"
[[notify.channel]]
name = "t"
kind = "test"
rate_limit = "10000/s"
burst = 1000
[[notify.rule]]
name = "done"
events = ["command.finished"]
channels = ["t"]
include_command = true
"#,
    );
    let c = td.connect();
    let (_, p) = session(&c, "cmd");
    td.scripts().output(
        p,
        "\x1b]133;A\x07$ \x1b]133;B\x07make \u{4e2d}\u{6587} all\r\n\x1b]133;C\x07".as_bytes(),
    );
    std::thread::sleep(Duration::from_millis(1_200));
    td.scripts().output(p, b"\x1b]133;D;0\x07");
    eventually("command.finished on the test channel", || {
        test_channel_lines(&td)
            .iter()
            .any(|l| l.contains("command.finished"))
    });
    let e = test_channel_lines(&td)
        .iter()
        .filter_map(|l| {
            crabitty_notify::Event::from_json(l, &crabitty_notify::EventLimits::default()).ok()
        })
        .find(|e| e.kind == crabitty_notify::EventKind::CommandFinished)
        .unwrap();
    assert_eq!(e.data["command"], "make \u{4e2d}\u{6587} all", "{e:?}");
}

/// Broken, this shows the daemon's notification rules following the marks
/// of an entry under a running command (a remote shell's own marks after
/// a typed `ssh`): `command.finished` would come for the remote command,
/// and the local command's own end, whose start the entry replaced, would
/// raise nothing.
#[test]
fn an_entrys_marks_raise_no_rule_event_and_the_commands_own_end_does() {
    let td = daemon(
        r#"
[notify]
default_rules = false
long_command = "1s"
[[notify.channel]]
name = "t"
kind = "test"
rate_limit = "10000/s"
burst = 1000
[[notify.rule]]
name = "done"
events = ["command.finished"]
channels = ["t"]
include_command = true
"#,
    );
    td.scripts().jobs_next_spawn();
    let c = td.connect();
    let (_, p) = session(&c, "nest");
    let report = td.scripts().jobs_report(p).expect("a secret");
    let key = report.split(';').nth(2).expect("jobs;<secret>;").to_owned();
    let sg = |k: &str| format!("\x1b]133;{k};k={key}\x07");
    let out = |s: String| td.scripts().output(p, s.as_bytes());
    out(format!("{}$ {}ssh host\r\n{}", sg("A"), sg("B"), sg("C")));
    std::thread::sleep(Duration::from_millis(1_200));
    out("\x1b]133;A\x07h$ \x1b]133;B\x07ls\r\n\x1b]133;C\x07".to_owned());
    std::thread::sleep(Duration::from_millis(1_200));
    out(format!("\x1b]133;D;5\x07closed\r\n{}", sg("D;7")));
    eventually("command.finished on the test channel", || {
        test_channel_lines(&td)
            .iter()
            .any(|l| l.contains("command.finished"))
    });
    let finished: Vec<crabitty_notify::Event> = test_channel_lines(&td)
        .iter()
        .filter_map(|l| {
            crabitty_notify::Event::from_json(l, &crabitty_notify::EventLimits::default()).ok()
        })
        .filter(|e| e.kind == crabitty_notify::EventKind::CommandFinished)
        .collect();
    assert_eq!(finished.len(), 1, "{finished:?}");
    assert_eq!(finished[0].data["command"], "ssh host", "{finished:?}");
    assert_eq!(finished[0].data["exit_code"], 7);
}
