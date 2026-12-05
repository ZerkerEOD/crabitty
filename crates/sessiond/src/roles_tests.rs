//! Who may do what, through the actor: the three roles (a read-only
//! client, a client that may write, an admin) and a peer from another
//! account, which sees and reaches only the sessions named for it.
//! In-process connections; a private root per test.

use std::time::Duration;

use crabitty_session_proto::Message;
use crabitty_session_proto::features;
use crabitty_session_proto::ids::{PaneId, SessionId};
use crabitty_session_proto::intent::{Intent, IntentOutcome, Launch, SizePolicy};
use crabitty_session_proto::msg::{
    ByeReason, ClientKind, ControlMsg, ErrorAbout, ErrorCode, Role, SessionInfo, SessionTarget,
};

use crate::actor::FORBIDDEN_ADMIN;
use crate::conn::GUEST_REFUSED;
use crate::sessions::NO_SUCH_SESSION;
use crate::testing::{
    TestConn, TestDaemon, TestEvent, TestOptions, attach_params, eventually, private_root,
};

const QUIET: Duration = Duration::from_millis(250);
const READ_ONLY: &str = "not allowed for a read-only client";

fn scripted() -> TestDaemon {
    TestDaemon::scripted().unwrap()
}

fn with_services(extra: &str) -> TestDaemon {
    TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        config_toml: extra.into(),
        ..TestOptions::default()
    })
    .unwrap()
}

/// A new session nobody is attached to.
fn new_detached(c: &TestConn, name: &str) -> SessionId {
    c.send(ControlMsg::NewSession {
        name: Some(name.into()),
        launch: Launch::default(),
        size: Some(crabitty_session_proto::msg::Area { cols: 80, rows: 24 }),
        attach: None,
    });
    match c.expect("Created", |m| {
        matches!(m, ControlMsg::Created { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Created { session, .. } => session,
        other => panic!("{other:?}"),
    }
}

/// Attaches read-write (as far as the peer may): the session and its
/// first pane.
fn attach(c: &TestConn, name: &str) -> (SessionId, PaneId) {
    c.send(ControlMsg::Attach {
        target: SessionTarget::Name(name.into()),
        params: attach_params(80, 24),
    });
    match c.expect("Attached", |m| {
        matches!(m, ControlMsg::Attached { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Attached { session, panes, .. } => (session, panes[0].pane),
        other => panic!("{other:?}"),
    }
}

/// Attaches to `target` and says which session that was.
fn attach_to(c: &TestConn, target: SessionTarget) -> SessionId {
    c.send(ControlMsg::Attach {
        target,
        params: attach_params(80, 24),
    });
    match c.expect("Attached", |m| {
        matches!(m, ControlMsg::Attached { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Attached { session, .. } => session,
        other => panic!("{other:?}"),
    }
}

fn list_with(c: &TestConn, dormant: bool) -> Vec<SessionInfo> {
    c.send(ControlMsg::ListSessions { dormant });
    match c.expect("SessionList", |m| {
        matches!(m, ControlMsg::SessionList { .. })
    }) {
        ControlMsg::SessionList { sessions } => sessions,
        _ => unreachable!(),
    }
}

fn names(c: &TestConn) -> Vec<String> {
    let mut n: Vec<String> = list_with(c, false).into_iter().map(|s| s.name).collect();
    n.sort();
    n
}

/// The next error, whole.
fn error(c: &TestConn) -> (ErrorCode, String, ErrorAbout) {
    match c.expect("Error", |m| matches!(m, ControlMsg::Error { .. })) {
        ControlMsg::Error {
            code,
            message,
            about,
        } => (code, message, about),
        _ => unreachable!(),
    }
}

fn intent(c: &TestConn, id: u64, i: Intent) -> IntentOutcome {
    c.send(ControlMsg::Intent {
        id,
        rev: 0,
        intent: i,
    });
    match c.expect(
        "IntentResult",
        |m| matches!(m, ControlMsg::IntentResult { id: x, .. } if *x == id),
    ) {
        ControlMsg::IntentResult { outcome, .. } => outcome,
        _ => unreachable!(),
    }
}

/// The five requests that manage a session or the daemon, for `name`.
fn manage_requests(name: &str) -> Vec<(&'static str, ControlMsg)> {
    let target = || SessionTarget::Name(name.to_owned());
    vec![
        (
            "detach others",
            ControlMsg::DetachClients {
                target: target(),
                all_but_me: true,
            },
        ),
        (
            "rename",
            ControlMsg::RenameSession {
                target: target(),
                name: "renamed".into(),
            },
        ),
        (
            "size policy",
            ControlMsg::SetSizePolicy {
                target: target(),
                policy: SizePolicy::Largest,
            },
        ),
        ("kill", ControlMsg::KillSession { target: target() }),
        ("kill-server", ControlMsg::KillServer { confirm: true }),
    ]
}

fn access_lines(td: &TestDaemon) -> Vec<String> {
    std::fs::read_to_string(
        td.state_dir()
            .join(crate::persist::SESSIOND_DIR)
            .join(crate::access_log::LOG_NAME),
    )
    .unwrap_or_default()
    .lines()
    .map(str::to_owned)
    .collect()
}

fn got(events: &[TestEvent], f: impl Fn(&ControlMsg) -> bool) -> bool {
    events
        .iter()
        .any(|e| matches!(e, TestEvent::Msg(Message::Control(c)) if f(c)))
}

// ------------------------------------------------------------- the roles

#[test]
fn a_client_that_may_write_but_is_no_admin_cannot_manage() {
    let td = scripted();
    let owner = td.connect();
    attach_new(&owner, "s");
    // Read-write, not an admin: a paired device with the read-write role.
    let dev = td.connect_peer(ClientKind::Gui, features::OFFERED, Role::ReadWrite, false);
    let (_, pane) = attach(&dev, "s");
    for (what, m) in manage_requests("s") {
        dev.send(m);
        assert_eq!(
            error(&dev),
            (
                ErrorCode::Forbidden,
                FORBIDDEN_ADMIN.to_owned(),
                ErrorAbout::Request
            ),
            "{what}"
        );
    }
    // Nothing changed: the session, its name, its policy, both clients,
    // the daemon.
    let l = list_with(&owner, false);
    assert_eq!(l.len(), 1);
    assert_eq!(
        (l[0].name.as_str(), l[0].clients, l[0].policy),
        ("s", 2, SizePolicy::Smallest)
    );
    assert!(!td.handle().stopping());
    assert!(!got(&owner.drain(QUIET), |m| matches!(
        m,
        ControlMsg::Bye { .. }
    )));
    // It still writes: input, a layout intent, a new session.
    dev.input(pane, b"ls\r").unwrap();
    eventually("the input", || {
        td.scripts().written(pane).ends_with(b"ls\r")
    });
    assert!(matches!(
        intent(&dev, 1, Intent::ToggleTraySeen),
        IntentOutcome::Applied { .. }
    ));
    new_detached(&dev, "mine");
    // The two intents that manage the session are refused too.
    assert_eq!(
        intent(
            &dev,
            2,
            Intent::RenameSession {
                name: "renamed".into()
            }
        ),
        IntentOutcome::Forbidden
    );
    assert_eq!(
        intent(
            &dev,
            3,
            Intent::SetSizePolicy {
                policy: SizePolicy::Largest
            }
        ),
        IntentOutcome::Forbidden
    );
    let l = list_with(&owner, false);
    let s = l.iter().find(|s| s.name == "s").expect("the session");
    assert_eq!(s.policy, SizePolicy::Smallest);
}

/// A new session with this connection attached.
fn attach_new(c: &TestConn, name: &str) -> (SessionId, PaneId) {
    c.send(ControlMsg::NewSession {
        name: Some(name.into()),
        launch: Launch::default(),
        size: None,
        attach: Some(attach_params(80, 24)),
    });
    match c.expect("Attached", |m| {
        matches!(m, ControlMsg::Attached { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Attached { session, panes, .. } => (session, panes[0].pane),
        other => panic!("{other:?}"),
    }
}

#[test]
fn an_admin_manages() {
    let td = scripted();
    let admin = td.connect();
    attach_new(&admin, "s");
    let other = td.connect();
    attach(&other, "s");
    for (what, m) in manage_requests("s") {
        // The rename is second: later requests name the session anew.
        let m = match m {
            ControlMsg::SetSizePolicy { policy, .. } => ControlMsg::SetSizePolicy {
                target: SessionTarget::Name("renamed".into()),
                policy,
            },
            ControlMsg::KillSession { .. } => ControlMsg::KillSession {
                target: SessionTarget::Name("renamed".into()),
            },
            m => m,
        };
        // Killing the session ends the connection that was attached to
        // it; the daemon is stopped from another one.
        let last = td.connect();
        let from = if matches!(m, ControlMsg::KillServer { .. }) {
            &last
        } else {
            &admin
        };
        from.send(m);
        from.expect(what, |m| matches!(m, ControlMsg::Done));
    }
    eventually("the daemon stops", || td.handle().stopping());
    assert!(got(&other.drain(QUIET), |m| matches!(
        m,
        ControlMsg::Bye {
            reason: ByeReason::Kicked
        }
    )));
}

#[test]
fn a_read_only_client_keeps_its_own_answer() {
    let td = scripted();
    let owner = td.connect();
    attach_new(&owner, "s");
    // An admin whose transport is read-only, and a peer that is neither:
    // the role is checked first, so both get the read-only answer.
    for admin in [true, false] {
        let ro = td.connect_peer(ClientKind::Ctl, features::OFFERED, Role::ReadOnly, admin);
        for (what, m) in manage_requests("s") {
            ro.send(m);
            assert_eq!(
                error(&ro),
                (
                    ErrorCode::Forbidden,
                    READ_ONLY.to_owned(),
                    ErrorAbout::Request
                ),
                "{what}, admin {admin}"
            );
        }
    }
    assert_eq!(names(&owner), ["s"]);
    assert!(!td.handle().stopping());
}

#[test]
fn the_session_intents_of_an_admin_apply_and_the_rename_is_logged() {
    let td = with_services("");
    let admin = td.connect();
    let (sid, _) = attach_new(&admin, "s");
    assert!(matches!(
        intent(
            &admin,
            1,
            Intent::SetSizePolicy {
                policy: SizePolicy::Largest
            }
        ),
        IntentOutcome::Applied { .. }
    ));
    assert!(matches!(
        intent(
            &admin,
            2,
            Intent::RenameSession {
                name: "renamed".into()
            }
        ),
        IntentOutcome::Applied { .. }
    ));
    let l = list_with(&admin, false);
    assert_eq!(
        (l[0].name.as_str(), l[0].policy),
        ("renamed", SizePolicy::Largest)
    );
    eventually("the rename record", || {
        access_lines(&td).iter().any(|l| {
            l.contains("\"action\":\"rename\"") && l.contains(&format!("\"session\":{}", sid.0))
        })
    });
    // A rename that fails writes none.
    new_detached(&admin, "taken");
    assert!(matches!(
        intent(
            &admin,
            3,
            Intent::RenameSession {
                name: "taken".into()
            }
        ),
        IntentOutcome::Failed(_)
    ));
    admin.send(ControlMsg::VerifyLog);
    admin.expect("LogVerdict", |m| matches!(m, ControlMsg::LogVerdict(_)));
    let renames = access_lines(&td)
        .iter()
        .filter(|l| l.contains("\"action\":\"rename\""))
        .count();
    assert_eq!(renames, 1);
}

// ------------------------------------------------- a peer of another account

fn guest(td: &TestDaemon, role: Role, sessions: &[&str]) -> TestConn {
    td.connect_guest(ClientKind::Gui, role, sessions)
}

fn no_such_session() -> (ErrorCode, String, ErrorAbout) {
    (
        ErrorCode::NotFound,
        NO_SUCH_SESSION.to_owned(),
        ErrorAbout::Request,
    )
}

#[test]
fn a_guest_lists_and_reaches_only_its_sessions() {
    let td = scripted();
    let owner = td.connect();
    new_detached(&owner, "work");
    new_detached(&owner, "workshop");
    let private = new_detached(&owner, "private");
    let build_a = new_detached(&owner, "build-a");
    new_detached(&owner, "build-b");
    let g = guest(
        &td,
        Role::ReadWrite,
        &["work", "workshop", "build-a", "nothing-yet"],
    );
    assert_eq!(names(&g), ["build-a", "work", "workshop"]);
    // Outside the list and missing altogether: one answer, byte for byte.
    let mut answers = Vec::new();
    for target in [
        SessionTarget::Name("private".into()),
        SessionTarget::Name("no-such-name".into()),
        SessionTarget::Name("priv".into()),
        SessionTarget::Id(private),
        SessionTarget::Id(SessionId(u64::MAX)),
    ] {
        g.send(ControlMsg::Attach {
            target,
            params: attach_params(80, 24),
        });
        answers.push(error(&g));
    }
    for a in &answers {
        assert_eq!(a, &no_such_session());
    }
    // A prefix that two of the daemon's sessions share and one of the
    // guest's has: it resolves.
    assert_eq!(attach_to(&g, SessionTarget::Name("build".into())), build_a);
    // The owner is told the same prefix is ambiguous, with both names.
    owner.send(ControlMsg::Attach {
        target: SessionTarget::Name("build".into()),
        params: attach_params(80, 24),
    });
    let (_, message, _) = error(&owner);
    assert!(
        message.contains("build-a") && message.contains("build-b"),
        "{message}"
    );
}

#[test]
fn an_ambiguous_prefix_names_a_guests_sessions_only() {
    let td = scripted();
    let owner = td.connect();
    let own: Vec<SessionId> = ["web-1", "web-2"]
        .iter()
        .map(|n| new_detached(&owner, n))
        .collect();
    new_detached(&owner, "web-secret");
    let g = guest(&td, Role::ReadOnly, &["web-1", "web-2"]);
    g.send(ControlMsg::Attach {
        target: SessionTarget::Name("web".into()),
        params: attach_params(80, 24),
    });
    let (_, message, _) = error(&g);
    assert!(
        message.contains("web-1") && message.contains("web-2"),
        "{message}"
    );
    assert!(!message.contains("secret"), "{message}");
    // The most recent session is the most recent one of its own.
    attach_new(&td.connect(), "newest");
    let got = attach_to(&g, SessionTarget::MostRecent);
    assert!(own.contains(&got), "{got:?}");
}

#[test]
fn a_guest_with_no_sessions_sees_nothing() {
    let td = scripted();
    let owner = td.connect();
    new_detached(&owner, "work");
    for sessions in [&[][..], &["other"][..]] {
        let g = guest(&td, Role::ReadWrite, sessions);
        assert!(names(&g).is_empty());
        for target in [SessionTarget::MostRecent, SessionTarget::Name("w".into())] {
            g.send(ControlMsg::Attach {
                target,
                params: attach_params(80, 24),
            });
            assert_eq!(error(&g), no_such_session());
        }
    }
    // A peer of that kind that no entry of the owner's list admits is
    // closed when its hello completes, whatever scope and admin flag its
    // transport gave it: only the list lets another account in.
    let unlisted = td.connect_with(
        ClientKind::Gui,
        features::OFFERED & crate::conn::GUEST_FEATURES,
        crabitty_session_transport::PeerInfo {
            kind: crabitty_session_transport::PeerKind::Shared,
            admin: true,
            pid: None,
            uid: Some(59_999),
            bridge_addr: None,
            device: None,
            role_ceiling: Role::ReadWrite,
            scope: crabitty_session_transport::Scope::All,
            account: Some("guest".into()),
            account_id: Some(crabitty_session_transport::AccountId::Uid(59_999)),
            integrity: None,
        },
    );
    assert!(unlisted.closed_within(Duration::from_secs(5)));
    unlisted.send(ControlMsg::KillServer { confirm: true });
    std::thread::sleep(Duration::from_millis(100));
    assert!(!td.handle().stopping());
}

#[test]
fn a_guest_may_not_manage_or_ask_for_what_is_the_owners() {
    let td = with_services("");
    let owner = td.connect();
    let (_, pane) = attach_new(&owner, "work");
    let g = guest(&td, Role::ReadWrite, &["work"]);
    attach(&g, "work");
    let refused = (
        ErrorCode::Forbidden,
        GUEST_REFUSED.to_owned(),
        ErrorAbout::Request,
    );
    let mut requests = manage_requests("work");
    requests.extend([
        (
            "a new session",
            ControlMsg::NewSession {
                name: Some("mine".into()),
                launch: Launch::default(),
                size: None,
                attach: None,
            },
        ),
        (
            "every event",
            ControlMsg::EventsSubscribe { filter: vec![] },
        ),
        (
            "the command events",
            ControlMsg::EventsSubscribe {
                filter: vec!["shell.*".into()],
            },
        ),
        (
            "a resurrection",
            ControlMsg::Resurrect {
                target: SessionTarget::Name("work".into()),
            },
        ),
        ("the profiles", ControlMsg::ListProfiles),
        ("the log check", ControlMsg::VerifyLog),
        ("the relay state", ControlMsg::RelayStatus),
        (
            "a secret",
            ControlMsg::SecretSet {
                name: "x".into(),
                value: vec![1],
            },
        ),
        (
            "a clipboard answer",
            ControlMsg::ClipboardAnswer {
                id: 1,
                data: Some(b"x".to_vec()),
            },
        ),
    ]);
    for (what, m) in requests {
        g.send(m);
        assert_eq!(error(&g), refused, "{what}");
    }
    assert_eq!(names(&owner), ["work"]);
    assert!(!td.handle().stopping());
    // Its intents: the layout, not the session.
    assert!(matches!(
        intent(&g, 1, Intent::ToggleTraySeen),
        IntentOutcome::Applied { .. }
    ));
    assert_eq!(
        intent(&g, 2, Intent::RenameSession { name: "x".into() }),
        IntentOutcome::Forbidden
    );
    assert_eq!(
        intent(
            &g,
            3,
            Intent::SetSizePolicy {
                policy: SizePolicy::Largest
            }
        ),
        IntentOutcome::Forbidden
    );
    assert_eq!(names(&owner), ["work"]);
    // It types into the session it shares.
    g.input(pane, b"hi").unwrap();
    eventually("the guest's input", || {
        td.scripts().written(pane).ends_with(b"hi")
    });
    // Its attachment is in the access log as a shared one.
    eventually("the guest's attach record", || {
        access_lines(&td)
            .iter()
            .any(|l| l.contains("\"action\":\"attach\"") && l.contains("\"transport\":\"shared\""))
    });
}

#[test]
fn a_guest_reaches_no_pane_of_a_session_outside_its_list() {
    let td = with_services("");
    let owner = td.connect();
    let (_, private) = attach_new(&owner, "private");
    let other = td.connect();
    let (_, work) = attach_new(&other, "work");
    let g = guest(&td, Role::ReadWrite, &["work"]);
    attach(&g, "work");
    // It types into its own session only.
    assert!(g.input(private, b"x").is_err());
    g.input(work, b"y").unwrap();
    eventually("the guest's input", || {
        td.scripts().written(work).ends_with(b"y")
    });
    assert!(!td.scripts().written(private).contains(&b'x'));
    // The command records of a pane outside its session: the answer for
    // a pane that does not exist, and no record.
    let ask = |call: u32, pane: PaneId| {
        g.send(ControlMsg::CommandsRequest {
            call,
            pane,
            after: 0,
            max: 8,
        });
        g.expect("the answer to the call", |m| {
            matches!(
                m,
                ControlMsg::CommandsReply { call: n, .. } | ControlMsg::CallError { call: n, .. }
                    if *n == call
            )
        })
    };
    let refusal = |m: ControlMsg| match m {
        ControlMsg::CallError { name, message, .. } => (name, message),
        other => panic!("{other:?}"),
    };
    let outside = refusal(ask(1, private));
    assert_eq!(outside, refusal(ask(2, PaneId(u64::MAX - 7))));
    assert_eq!(
        outside.0,
        crabitty_session_proto::command::Refusal::NotFound
    );
    // Those of its own session are answered.
    assert!(matches!(
        ask(3, work),
        ControlMsg::CommandsReply { pane, .. } if pane == work
    ));
}

#[test]
fn a_read_only_guest_only_watches() {
    let td = scripted();
    let owner = td.connect();
    let (_, pane) = attach_new(&owner, "work");
    let g = guest(&td, Role::ReadOnly, &["work"]);
    attach(&g, "work");
    assert!(g.input(pane, b"x").is_err());
    assert_eq!(
        intent(&g, 1, Intent::ToggleTraySeen),
        IntentOutcome::Forbidden
    );
}

#[test]
fn a_rename_moves_a_session_out_of_and_into_a_guests_scope() {
    let td = scripted();
    let owner = td.connect();
    attach_new(&owner, "work");
    new_detached(&owner, "private");
    let g = guest(&td, Role::ReadWrite, &["work", "later"]);
    attach(&g, "work");
    let watcher = guest(&td, Role::ReadOnly, &["work", "later"]);
    assert_eq!(names(&watcher), ["work"]);
    // Out of scope: the guest is detached, and never sees the new name.
    owner.send(ControlMsg::RenameSession {
        target: SessionTarget::Name("work".into()),
        name: "moved".into(),
    });
    owner.expect("Done", |m| matches!(m, ControlMsg::Done));
    let after = g.drain(QUIET);
    assert!(
        got(&after, |m| matches!(
            m,
            ControlMsg::Bye {
                reason: ByeReason::Kicked
            }
        )),
        "{after:?}"
    );
    assert!(!format!("{after:?}").contains("moved"), "{after:?}");
    assert!(names(&watcher).is_empty());
    let l = list_with(&owner, false);
    let moved = l.iter().find(|s| s.name == "moved").expect("the session");
    assert_eq!(moved.clients, 1, "the owner's client stays");
    // Into scope: it is listed and can be attached.
    owner.send(ControlMsg::RenameSession {
        target: SessionTarget::Name("private".into()),
        name: "later".into(),
    });
    owner.expect("Done", |m| matches!(m, ControlMsg::Done));
    assert_eq!(names(&watcher), ["later"]);
    attach(&watcher, "later");
}

#[test]
fn a_rename_by_intent_detaches_a_guest_too() {
    let td = scripted();
    let owner = td.connect();
    attach_new(&owner, "work");
    let g = guest(&td, Role::ReadWrite, &["work"]);
    attach(&g, "work");
    assert!(matches!(
        intent(
            &owner,
            1,
            Intent::RenameSession {
                name: "moved".into()
            }
        ),
        IntentOutcome::Applied { .. }
    ));
    let after = g.drain(QUIET);
    assert!(
        got(&after, |m| matches!(
            m,
            ControlMsg::Bye {
                reason: ByeReason::Kicked
            }
        )),
        "{after:?}"
    );
    assert!(!format!("{after:?}").contains("moved"), "{after:?}");
    // A rename that keeps the session in scope keeps the guest.
    let td = scripted();
    let owner = td.connect();
    attach_new(&owner, "a");
    let g = guest(&td, Role::ReadWrite, &["a", "b"]);
    attach(&g, "a");
    owner.send(ControlMsg::RenameSession {
        target: SessionTarget::Name("a".into()),
        name: "b".into(),
    });
    owner.expect("Done", |m| matches!(m, ControlMsg::Done));
    assert!(!got(&g.drain(QUIET), |m| matches!(
        m,
        ControlMsg::Bye { .. }
    )));
    assert_eq!(names(&g), ["b"]);
}

#[test]
fn a_dormant_session_is_not_shown_to_a_guest() {
    let root = private_root().unwrap();
    let opts = TestOptions {
        scripted: true,
        services: true,
        // The default `resurrect`: attaching brings a dormant session
        // back, for the owner.
        config_toml: "sessiond.persist_scrollback = true\n".into(),
        root: Some(root),
        ..TestOptions::default()
    };
    {
        let td = TestDaemon::start_with(opts.clone()).unwrap();
        attach_new(&td.connect(), "keep");
        td.stop();
    }
    let td = TestDaemon::start_with(opts).unwrap();
    let owner = td.connect();
    assert!(
        list_with(&owner, true)
            .iter()
            .any(|s| s.name == "keep" && s.dormant)
    );
    let g = guest(&td, Role::ReadWrite, &["keep"]);
    assert!(list_with(&g, true).is_empty());
    assert!(list_with(&g, false).is_empty());
    // Attaching does not revive it for a guest, whatever the setting.
    g.send(ControlMsg::Attach {
        target: SessionTarget::Name("keep".into()),
        params: attach_params(80, 24),
    });
    assert_eq!(error(&g), no_such_session());
    assert!(
        list_with(&owner, true)
            .iter()
            .any(|s| s.name == "keep" && s.dormant),
        "still dormant"
    );
}

// ------------------------------------------- the clipboard and notifications

#[test]
fn a_programs_clipboard_requests_never_go_to_a_guest() {
    let td = scripted();
    let owner = td.connect_as(ClientKind::Gui, features::OFFERED, Role::ReadWrite);
    let (_, pane) = attach_new(&owner, "work");
    let g = guest(&td, Role::ReadWrite, &["work"]);
    attach(&g, "work");
    // The guest typed last: it is the most recently active client.
    g.input(pane, b"g").unwrap();
    eventually("the guest's input", || {
        td.scripts().written(pane).ends_with(b"g")
    });
    let _ = owner.drain(QUIET);
    let _ = g.drain(QUIET);
    // A write ("aGk=" is base64 of "hi") goes to the owner's client.
    td.scripts().output(pane, b"\x1b]52;c;aGk=\x07");
    owner.expect(
        "the write",
        |m| matches!(m, ControlMsg::ClipboardWrite { data, .. } if data == b"hi"),
    );
    // A read goes to the owner's client too, which answers it.
    td.scripts().output(pane, b"\x1b]52;c;?\x07");
    let ControlMsg::ClipboardRead { id, .. } = owner.expect("the read", |m| {
        matches!(m, ControlMsg::ClipboardRead { .. })
    }) else {
        unreachable!()
    };
    owner.send(ControlMsg::ClipboardAnswer {
        id,
        data: Some(b"mine".to_vec()),
    });
    eventually("the answer reaches the program", || {
        td.scripts().written(pane).len() > 1
    });
    // Only guests attached: to nobody.
    owner.send(ControlMsg::Detach);
    owner.expect("Bye", |m| matches!(m, ControlMsg::Bye { .. }));
    td.scripts().output(pane, b"\x1b]52;c;aG8=\x07");
    td.scripts().output(pane, b"\x1b]52;c;?\x07");
    // The owner comes back (a detached connection is closed, so on a new
    // one); a third write is the proof that the pane's two requests before
    // it were handled.
    let owner = td.connect_as(ClientKind::Gui, features::OFFERED, Role::ReadWrite);
    attach(&owner, "work");
    td.scripts().output(pane, b"\x1b]52;c;aGk=\x07");
    owner.expect(
        "the later write",
        |m| matches!(m, ControlMsg::ClipboardWrite { data, .. } if data == b"hi"),
    );
    let seen = g.drain(QUIET);
    assert!(
        !got(&seen, |m| matches!(
            m,
            ControlMsg::ClipboardWrite { .. } | ControlMsg::ClipboardRead { .. }
        )),
        "{seen:?}"
    );
}

#[test]
fn notifications_never_go_to_a_guest() {
    let td = with_services("");
    // The owner watches both sessions from terminals; no window of the
    // owner's is connected.
    let owner = td.connect_as(ClientKind::Tui, features::OFFERED, Role::ReadWrite);
    let (_, private) = attach_new(&owner, "private");
    let owner_2 = td.connect_as(ClientKind::Tui, features::OFFERED, Role::ReadWrite);
    let (_, work) = attach_new(&owner_2, "work");
    // The guest's window is the only window, and the most recently
    // active client of `work`; its terminal is attached as well.
    let g = guest(&td, Role::ReadWrite, &["work"]);
    attach(&g, "work");
    g.input(work, b"g").unwrap();
    eventually("the guest's input", || {
        td.scripts().written(work).ends_with(b"g")
    });
    let term = td.connect_guest(ClientKind::Tui, Role::ReadOnly, &["work"]);
    attach(&term, "work");
    let _ = g.drain(QUIET);
    let _ = term.drain(QUIET);
    // From a session outside its scope, then from the one it shares: the
    // owner's terminals show them.
    td.scripts().output(private, b"\x1b]9;secret build\x07");
    owner.expect(
        "the owner's notification",
        |m| matches!(m, ControlMsg::Notify { delivery } if delivery.body.contains("secret build")),
    );
    td.scripts().output(work, b"\x1b]9;shared build\x07");
    owner_2.expect(
        "the owner's second notification",
        |m| matches!(m, ControlMsg::Notify { delivery } if delivery.body.contains("shared build")),
    );
    for c in [&g, &term] {
        let seen = c.drain(QUIET);
        assert!(
            !got(&seen, |m| matches!(m, ControlMsg::Notify { .. })),
            "{seen:?}"
        );
        assert!(!format!("{seen:?}").contains("secret build"), "{seen:?}");
    }
}

/// Root on this account's private socket: the peer the session listener
/// makes of uid 0. No list names it, and none is needed: it sees and
/// attaches to every session, types, and may do nothing that is the
/// owner's alone. Its records name it.
#[test]
fn root_is_a_read_write_guest_of_every_session_and_no_admin() {
    let td = with_services("");
    let owner = td.connect();
    let (_, pane) = attach_new(&owner, "work");
    new_detached(&owner, "build");
    let root = td.connect_with(
        ClientKind::Gui,
        features::OFFERED & crate::conn::GUEST_FEATURES,
        crabitty_session_transport::PeerInfo::root_guest(Some(4243)),
    );
    assert_eq!(names(&root), ["build", "work"]);
    attach(&root, "work");
    let refused = (
        ErrorCode::Forbidden,
        GUEST_REFUSED.to_owned(),
        ErrorAbout::Request,
    );
    let mut requests = manage_requests("work");
    requests.push((
        "a new session",
        ControlMsg::NewSession {
            name: Some("mine".into()),
            launch: Launch::default(),
            size: None,
            attach: None,
        },
    ));
    for (what, m) in requests {
        root.send(m);
        assert_eq!(error(&root), refused, "{what}");
    }
    assert_eq!(names(&owner), ["build", "work"]);
    assert!(!td.handle().stopping());
    assert_eq!(
        intent(&root, 1, Intent::RenameSession { name: "x".into() }),
        IntentOutcome::Forbidden
    );
    root.input(pane, b"hi").unwrap();
    eventually("root's input", || {
        td.scripts().written(pane).ends_with(b"hi")
    });
    eventually("root's attach record", || {
        access_lines(&td).iter().any(|l| {
            l.contains("\"action\":\"attach\"")
                && l.contains("\"transport\":\"shared\"")
                && l.contains("\"uid\":0")
                && l.contains("\"detail\":\"root\"")
        })
    });
}
