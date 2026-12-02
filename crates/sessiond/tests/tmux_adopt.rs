//! The daemon adopts a tmux session (spec 11.1 placement 2) through the
//! actor: `TmuxAdopt` against the scripted fake tmux (`tmux::fake`, from
//! the manual; no real tmux ran), `ls` lists it as `tmux:<name>` with the
//! tmux flag, a client attaches like to any session, its intents become
//! tmux commands, read-only clients are refused, and the end of tmux ends
//! the daemon session.

use std::sync::Arc;
use std::time::Duration;

use crabitty_session_proto::intent::{Axis, Intent, IntentOutcome, Launch};
use crabitty_session_proto::msg::{ControlMsg, Role, SessionTarget};
use crabitty_sessiond::limits::DaemonLimits;
use crabitty_sessiond::testing::{TestDaemon, TestOptions, attach_params};
use crabitty_sessiond::tmux::adopt::{TmuxIo, TmuxSettings};
use crabitty_sessiond::tmux::fake::{FakeConn, FakeTmux};

const T: Duration = Duration::from_secs(10);

fn daemon() -> (TestDaemon, FakeConn) {
    daemon_with(|_| {})
}

fn daemon_with(adjust: impl FnOnce(&mut TmuxSettings)) -> (TestDaemon, FakeConn) {
    let mut t = FakeTmux::new();
    let (_, _, p) = t.add_session("work", 80, 24);
    t.panes.get_mut(&p).unwrap().lines = vec!["in tmux".into()];
    t.attach(None);
    let conn = FakeConn::new(t);
    let c = conn.clone();
    let spawn = Arc::new(move || {
        let (r, w) = c.ends();
        let c2 = c.clone();
        Ok(TmuxIo {
            reader: Box::new(r),
            writer: Box::new(w),
            stop: Box::new(move || c2.close()),
        })
    });
    let mut tmux = TmuxSettings {
        pause_after_s: 5,
        spawn: Some(spawn),
        ..TmuxSettings::default()
    };
    adjust(&mut tmux);
    let d = TestDaemon::start_with(TestOptions {
        tmux,
        ..TestOptions::default()
    })
    .unwrap();
    (d, conn)
}

#[test]
fn an_adopted_tmux_session_is_a_daemon_session() {
    let (d, tmux) = daemon();
    let c = d.connect();
    c.send(ControlMsg::TmuxAdopt {
        target: Some("work".into()),
    });
    c.expect("done", |m| matches!(m, ControlMsg::Done));
    c.send(ControlMsg::ListSessions { dormant: false });
    let ControlMsg::SessionList { sessions } =
        c.expect("the list", |m| matches!(m, ControlMsg::SessionList { .. }))
    else {
        unreachable!()
    };
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].name, "tmux:work");
    assert!(sessions[0].tmux);
    // Attach as to any session.
    c.send(ControlMsg::Attach {
        target: SessionTarget::Name("tmux:work".into()),
        params: attach_params(80, 24),
    });
    let ControlMsg::Attached { layout, .. } =
        c.expect("attached", |m| matches!(m, ControlMsg::Attached { .. }))
    else {
        unreachable!()
    };
    let pane = layout.tabs[0].focused;
    c.send(ControlMsg::Intent {
        id: 5,
        rev: layout.rev,
        intent: Intent::Split {
            pane,
            axis: Axis::Horizontal,
            launch: Launch::default(),
        },
    });
    c.expect("the split's result", |m| {
        matches!(
            m,
            ControlMsg::IntentResult {
                id: 5,
                outcome: IntentOutcome::Applied { .. }
            }
        )
    });
    c.expect(
        "the new layout",
        |m| matches!(m, ControlMsg::LayoutUpdate { doc } if doc.panes.len() == 2),
    );
    assert!(tmux.with(|t| t.received.iter().any(|l| l.starts_with("split-window"))));
    // Input reaches tmux as send-keys.
    c.input(pane, b"ls\r").unwrap();
    assert!(tmux.wait_for(T, |t| t.keys.iter().any(|k| k.1 == b"ls\r")));
    // tmux exits: the session ends.
    tmux.with(|t| t.exit(None));
    c.expect("the end", |m| matches!(m, ControlMsg::Bye { .. }));
}

#[test]
fn read_only_clients_of_an_adopted_session_are_refused() {
    let (d, tmux) = daemon();
    let c = d.connect();
    c.send(ControlMsg::TmuxAdopt {
        target: Some("work".into()),
    });
    c.expect("done", |m| matches!(m, ControlMsg::Done));
    let mut p = attach_params(80, 24);
    p.role = Role::ReadOnly;
    c.send(ControlMsg::Attach {
        target: SessionTarget::Name("tmux:work".into()),
        params: p,
    });
    let ControlMsg::Attached { layout, .. } =
        c.expect("attached", |m| matches!(m, ControlMsg::Attached { .. }))
    else {
        unreachable!()
    };
    let pane = layout.tabs[0].focused;
    c.send(ControlMsg::Intent {
        id: 1,
        rev: layout.rev,
        intent: Intent::NewTab(Launch::default()),
    });
    c.expect("forbidden", |m| {
        matches!(
            m,
            ControlMsg::IntentResult {
                outcome: IntentOutcome::Forbidden,
                ..
            }
        )
    });
    assert!(c.input(pane, b"rm -rf ~\r").is_err());
    std::thread::sleep(Duration::from_millis(100));
    assert!(tmux.with(|t| t.keys.is_empty()));
    assert!(!tmux.with(|t| t.received.iter().any(|l| l.starts_with("new-window"))));
}

#[test]
fn adopting_is_an_admin_request() {
    use crabitty_session_proto::features;
    use crabitty_session_proto::msg::{ClientKind, ErrorCode};
    let (d, tmux) = daemon();
    // The refusal says what the request needs (an admin), not that the
    // peer is read-only (it may not be).
    let forbidden = |m: &ControlMsg| {
        matches!(
            m,
            ControlMsg::Error {
                code: ErrorCode::Forbidden,
                message,
                ..
            } if message.starts_with("an admin request") && !message.contains("read-only client")
        )
    };
    // A peer that is not an admin, even with a read-write ceiling.
    let other = d.connect_peer(ClientKind::Ctl, features::OFFERED, Role::ReadWrite, false);
    other.send(ControlMsg::TmuxAdopt {
        target: Some("work".into()),
    });
    other.expect("forbidden", forbidden);
    // An admin whose transport is read-only.
    let ro = d.connect_as(ClientKind::Ctl, features::OFFERED, Role::ReadOnly);
    ro.send(ControlMsg::TmuxAdopt {
        target: Some("work".into()),
    });
    ro.expect("forbidden", forbidden);
    assert!(tmux.with(|t| t.received.is_empty()));
    // An admin may.
    let c = d.connect();
    c.send(ControlMsg::TmuxAdopt {
        target: Some("work".into()),
    });
    c.expect("done", |m| matches!(m, ControlMsg::Done));
}

/// A service that runs as root adopts no tmux session and reports to no
/// relay: an admin asking for either gets the reason, and tmux is never
/// started (the run-time rules alone; the configuration's refusals are
/// tested in the crate).
#[test]
fn a_root_service_refuses_to_adopt_or_enrol_and_says_why() {
    use crabitty_session_proto::msg::ErrorCode;
    let mut t = FakeTmux::new();
    let _ = t.add_session("work", 80, 24);
    t.attach(None);
    let conn = FakeConn::new(t);
    let c = conn.clone();
    let spawn = Arc::new(move || {
        let (r, w) = c.ends();
        let c2 = c.clone();
        Ok(TmuxIo {
            reader: Box::new(r),
            writer: Box::new(w),
            stop: Box::new(move || c2.close()),
        })
    });
    let d = TestDaemon::start_with(TestOptions {
        tmux: TmuxSettings {
            pause_after_s: 5,
            spawn: Some(spawn),
            ..TmuxSettings::default()
        },
        as_root: true,
        ..TestOptions::default()
    })
    .unwrap();
    let refused = |want: &'static str| {
        move |m: &ControlMsg| {
            matches!(
                m,
                ControlMsg::Error {
                    code: ErrorCode::Unsupported,
                    message,
                    ..
                } if message == want
            )
        }
    };
    let admin = d.connect();
    admin.send(ControlMsg::TmuxAdopt {
        target: Some("work".into()),
    });
    admin.expect(
        "the tmux refusal",
        refused("The background session service does not adopt tmux sessions as root."),
    );
    assert!(conn.with(|t| t.received.is_empty()), "tmux was started");
    admin.send(ControlMsg::RelayEnroll {
        url: "https://relay.example".into(),
        token: "t".into(),
    });
    admin.expect(
        "the relay refusal",
        refused("The background session service does not report to a relay as root."),
    );
    // The relay status changes nothing and is still answered (or said to
    // be missing when the test daemon runs no relay agent).
    admin.send(ControlMsg::RelayStatus);
    admin.expect("the status", |m| {
        matches!(m, ControlMsg::RelayStatusReply(_))
            || matches!(
                m,
                ControlMsg::Error {
                    code: ErrorCode::Unsupported,
                    message,
                    ..
                } if message != "The background session service does not report to a relay as root."
            )
    });
}

/// A session that mirrors tmux is never opened to another account, even
/// when the owner's list names it: its windows and panes are tmux's, and
/// what a guest may do there is not decided.
#[test]
fn an_adopted_tmux_session_is_not_shown_to_a_guest() {
    use crabitty_session_proto::msg::{ClientKind, ErrorCode};
    let (d, _tmux) = daemon();
    let c = d.connect();
    c.send(ControlMsg::TmuxAdopt {
        target: Some("work".into()),
    });
    c.expect("done", |m| matches!(m, ControlMsg::Done));
    let g = d.connect_guest(ClientKind::Gui, Role::ReadWrite, &["tmux:work", "work"]);
    g.send(ControlMsg::ListSessions { dormant: false });
    let ControlMsg::SessionList { sessions } =
        g.expect("the list", |m| matches!(m, ControlMsg::SessionList { .. }))
    else {
        unreachable!()
    };
    assert!(sessions.is_empty(), "{sessions:?}");
    for name in ["tmux:work", "tmux", "work"] {
        g.send(ControlMsg::Attach {
            target: SessionTarget::Name(name.into()),
            params: attach_params(80, 24),
        });
        let ControlMsg::Error { code, message, .. } =
            g.expect("the error", |m| matches!(m, ControlMsg::Error { .. }))
        else {
            unreachable!()
        };
        assert_eq!(
            (code, message.as_str()),
            (ErrorCode::NotFound, "no such session"),
            "{name}"
        );
    }
    // A guest may not adopt one either.
    g.send(ControlMsg::TmuxAdopt {
        target: Some("work".into()),
    });
    g.expect("forbidden", |m| {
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
fn adopting_an_unknown_session_fails() {
    let (d, _tmux) = daemon();
    let c = d.connect();
    c.send(ControlMsg::TmuxAdopt {
        target: Some("nope".into()),
    });
    c.expect("the error", |m| matches!(m, ControlMsg::Error { .. }));
    c.send(ControlMsg::TmuxAdopt { target: None });
    c.expect("the error", |m| matches!(m, ControlMsg::Error { .. }));
}

#[test]
fn configured_sessions_are_adopted_at_start() {
    // `[tmux] adopt = ["work", "absent"]`: the existing one is adopted
    // when the daemon starts, the absent one is skipped.
    let (d, tmux) = daemon_with(|t| {
        t.adopt = vec!["work".into(), "absent".into()];
        t.list = Some(Arc::new(|| Ok(vec!["work".into(), "other".into()])));
    });
    let c = d.connect();
    let deadline = std::time::Instant::now() + T;
    loop {
        c.send(ControlMsg::ListSessions { dormant: false });
        let ControlMsg::SessionList { sessions } =
            c.expect("the list", |m| matches!(m, ControlMsg::SessionList { .. }))
        else {
            unreachable!()
        };
        if !sessions.is_empty() {
            assert_eq!(sessions.len(), 1);
            assert_eq!(sessions[0].name, "tmux:work");
            assert!(sessions[0].tmux);
            break;
        }
        assert!(std::time::Instant::now() < deadline, "never adopted");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(tmux.with(|t| !t.received.is_empty()));
}

fn no_pane(m: &ControlMsg) -> bool {
    matches!(
        m,
        ControlMsg::TmuxPaneIs {
            session: None,
            pane: None
        }
    )
}

#[test]
fn hook_env_maps_a_tmux_pane_to_its_daemon_pane() {
    let (d, tmux) = daemon();
    let c = d.connect();
    // Before any adoption: no answer names a pane.
    c.send(ControlMsg::TmuxPane { pane: 0 });
    c.expect("no pane", no_pane);
    // The caller runs inside the tmux pane: here it is the pane's process
    // (the in-process client's pid is this test's).
    tmux.with(|t| {
        for p in t.panes.values_mut() {
            p.pid = Some(std::process::id());
        }
    });
    c.send(ControlMsg::TmuxAdopt {
        target: Some("work".into()),
    });
    c.expect("done", |m| matches!(m, ControlMsg::Done));
    c.send(ControlMsg::Attach {
        target: SessionTarget::Name("tmux:work".into()),
        params: attach_params(80, 24),
    });
    let ControlMsg::Attached { layout, .. } =
        c.expect("attached", |m| matches!(m, ControlMsg::Attached { .. }))
    else {
        unreachable!()
    };
    let ours = layout.tabs[0].focused;
    let theirs = tmux.with(|t| *t.panes.keys().next().unwrap());
    c.send(ControlMsg::TmuxPane { pane: theirs });
    let ControlMsg::TmuxPaneIs { session, pane } =
        c.expect("the pane", |m| matches!(m, ControlMsg::TmuxPaneIs { .. }))
    else {
        unreachable!()
    };
    assert_eq!(pane, Some(ours));
    assert_eq!(session, Some(layout.session));
    // A tmux pane number no adopted session shows.
    c.send(ControlMsg::TmuxPane {
        pane: theirs + 1000,
    });
    c.expect("no pane", no_pane);
}

#[test]
fn a_tmux_session_over_the_pane_limit_is_not_adopted() {
    // Three tmux panes against `panes_per_session = 2`: the adoption ends
    // with the limit as the reason, and no pane is left behind.
    let mut t = FakeTmux::new();
    let (s, _, p) = t.add_session("big", 80, 24);
    t.attached = Some(s);
    t.input(format!("split-window -t '%{p}' -h\n").as_bytes());
    t.input(format!("split-window -t '%{p}' -v\n").as_bytes());
    let _ = t.take_out();
    t.received.clear();
    t.attached = None;
    t.attach(None);
    let conn = FakeConn::new(t);
    let c = conn.clone();
    let spawn = Arc::new(move || {
        let (r, w) = c.ends();
        let c2 = c.clone();
        Ok(TmuxIo {
            reader: Box::new(r),
            writer: Box::new(w),
            stop: Box::new(move || c2.close()),
        })
    });
    let d = TestDaemon::start_with(TestOptions {
        limits: Some(DaemonLimits {
            panes_per_session: 2,
            ..DaemonLimits::default()
        }),
        tmux: TmuxSettings {
            pause_after_s: 5,
            spawn: Some(spawn),
            ..TmuxSettings::default()
        },
        ..TestOptions::default()
    })
    .unwrap();
    let c = d.connect();
    c.send(ControlMsg::TmuxAdopt {
        target: Some("big".into()),
    });
    let ControlMsg::Error { message, .. } =
        c.expect("the error", |m| matches!(m, ControlMsg::Error { .. }))
    else {
        unreachable!()
    };
    assert!(message.contains("too large"), "{message}");
    c.send(ControlMsg::ListSessions { dormant: false });
    let ControlMsg::SessionList { sessions } =
        c.expect("the list", |m| matches!(m, ControlMsg::SessionList { .. }))
    else {
        unreachable!()
    };
    assert!(sessions.is_empty());
    assert!(d.handle().panes().is_empty());
}

#[test]
fn hook_env_names_no_pane_to_a_caller_outside_it() {
    // Another tmux server numbers its panes the same way: a caller whose
    // parent chain does not reach the adopted pane's process gets none.
    let (d, tmux) = daemon();
    tmux.with(|t| {
        for p in t.panes.values_mut() {
            p.pid = Some(u32::MAX - 7);
        }
    });
    let c = d.connect();
    c.send(ControlMsg::TmuxAdopt {
        target: Some("work".into()),
    });
    c.expect("done", |m| matches!(m, ControlMsg::Done));
    c.send(ControlMsg::Attach {
        target: SessionTarget::Name("tmux:work".into()),
        params: attach_params(80, 24),
    });
    c.expect("attached", |m| matches!(m, ControlMsg::Attached { .. }));
    let theirs = tmux.with(|t| *t.panes.keys().next().unwrap());
    c.send(ControlMsg::TmuxPane { pane: theirs });
    c.expect("no pane", no_pane);
}

/// Threat-model item 31: an adoption counts as a new session against
/// `[sessiond.limits] sessions`: at the limit it is refused with `Limit`
/// before tmux is even started.
#[test]
fn an_adoption_over_the_session_limit_is_refused() {
    use crabitty_session_proto::msg::{Area, ErrorCode};
    let spawned = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (d, tmux) = {
        let n = Arc::clone(&spawned);
        let mut t = FakeTmux::new();
        t.add_session("work", 80, 24);
        t.attach(None);
        let conn = FakeConn::new(t);
        let c = conn.clone();
        let spawn = Arc::new(move || {
            n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let (r, w) = c.ends();
            let c2 = c.clone();
            Ok(TmuxIo {
                reader: Box::new(r),
                writer: Box::new(w),
                stop: Box::new(move || c2.close()),
            })
        });
        let d = TestDaemon::start_with(TestOptions {
            scripted: true,
            limits: Some(DaemonLimits {
                sessions: 1,
                ..DaemonLimits::default()
            }),
            tmux: TmuxSettings {
                pause_after_s: 5,
                spawn: Some(spawn),
                ..TmuxSettings::default()
            },
            ..TestOptions::default()
        })
        .unwrap();
        (d, conn)
    };
    let c = d.connect();
    c.send(ControlMsg::NewSession {
        name: Some("one".into()),
        launch: Launch::default(),
        size: Some(Area { cols: 80, rows: 24 }),
        attach: None,
    });
    c.expect("created", |m| matches!(m, ControlMsg::Created { .. }));
    c.send(ControlMsg::TmuxAdopt {
        target: Some("work".into()),
    });
    let a = c.expect("refused", |m| matches!(m, ControlMsg::Error { .. }));
    assert!(
        matches!(
            a,
            ControlMsg::Error {
                code: ErrorCode::Limit,
                ..
            }
        ),
        "{a:?}"
    );
    assert_eq!(
        spawned.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "tmux was never started"
    );
    assert!(tmux.with(|t| t.received.is_empty()));
}
