//! The list of programs that control a session, end to end against a
//! `TestDaemon`: a window's link made by the GUI's connector over the
//! daemon's private socket receives the programs that open a control
//! attachment on its session and disconnects one. No switch has to be set
//! for it: a window of the owner's own sessions always offers the control
//! calls. Headless; never the user's runtime directory or daemon.

#![cfg(target_os = "linux")]

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_config::Config;
use crabitty_core::Waker;
use crabitty_core::session::{
    AttachTarget, ControlMember, KickOutcome, Role, SessionConnector, SessionLink, SessionUpdate,
    ViewMode,
};
use crabitty_gui::Connector;
use crabitty_session_proto::control::Rights;
use crabitty_session_proto::msg::{ByeReason, ControlMsg, SessionTarget};
use crabitty_sessiond::testing::{TestConn, TestDaemon, TestOptions};

const T: Duration = Duration::from_secs(20);

struct NoWake;

impl Waker for NoWake {
    fn wake(&self) {}
}

/// A program's control attachment on session `name`, with the owner's
/// default rights.
fn program(td: &TestDaemon, name: &str, label: &str) -> (TestConn, u64) {
    let c = td.connect();
    c.send(ControlMsg::ControlOpen {
        session: SessionTarget::Name(name.into()),
        token: None,
        want: Rights::ALL,
        label: label.into(),
    });
    match c.expect("the open's answer", |m| {
        matches!(
            m,
            ControlMsg::ControlOpened { .. } | ControlMsg::Error { .. }
        )
    }) {
        ControlMsg::ControlOpened {
            control, rights, ..
        } => {
            assert_eq!(rights, Rights::ALL, "the default reads and types");
            (c, control)
        }
        other => panic!("{other:?}"),
    }
}

/// Waits for the link's updates until `f` finds what it wants in one.
/// Updates taken from the link after that one stay in `backlog` for the
/// next wait, so two updates that arrive together are both seen.
fn until<R>(
    link: &dyn SessionLink,
    backlog: &mut VecDeque<SessionUpdate>,
    what: &str,
    mut f: impl FnMut(&SessionUpdate) -> Option<R>,
) -> R {
    let deadline = Instant::now() + T;
    loop {
        while let Some(u) = backlog.pop_front() {
            if let Some(r) = f(&u) {
                return r;
            }
        }
        assert!(Instant::now() < deadline, "{what}");
        backlog.extend(link.take_updates());
        if backlog.is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[test]
fn an_owners_window_gets_the_list_of_programs_and_disconnects_one() {
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        ..TestOptions::default()
    })
    .unwrap();
    let connector = Connector::new(&Config::default()).with_endpoint(td.endpoint());
    let waker: Arc<dyn Waker> = Arc::new(NoWake);
    let link = connector
        .attach(
            AttachTarget::Local {
                session: Some("work".into()),
                new: true,
                launch: None,
            },
            Role::ReadWrite,
            ViewMode::Follow,
            waker,
        )
        .expect("attach starts");
    let mut backlog = VecDeque::new();
    // Attached: the first list (empty) comes with the attach.
    until(&*link, &mut backlog, "the first list", |u| match u {
        SessionUpdate::Controls(l) if l.is_empty() => Some(()),
        _ => None,
    });
    let (prog, id) = program(&td, "work", "build watcher");
    let listed: Vec<ControlMember> =
        until(
            &*link,
            &mut backlog,
            "the program in the list",
            |u| match u {
                SessionUpdate::Controls(l) if !l.is_empty() => Some(l.clone()),
                _ => None,
            },
        );
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].control, id);
    assert_eq!(listed[0].label, "build watcher");
    assert!(listed[0].rights.has(Rights::WRITE));
    // Disconnect: the daemon closes the program's connection, and the list
    // is empty again (the daemon sends the new list before its answer, so
    // the two are waited for in either order).
    assert!(link.control_kick(id));
    let mut emptied = false;
    let outcome = until(
        &*link,
        &mut backlog,
        "the disconnect's outcome and the empty list",
        |u| match u {
            SessionUpdate::Controls(l) if l.is_empty() => {
                emptied = true;
                None
            }
            SessionUpdate::ControlKicked { control, outcome } if *control == id => {
                Some(outcome.clone())
            }
            _ => None,
        },
    );
    assert_eq!(outcome, KickOutcome::Done);
    if !emptied {
        until(&*link, &mut backlog, "the list empty again", |u| match u {
            SessionUpdate::Controls(l) if l.is_empty() => Some(()),
            _ => None,
        });
    }
    match prog.expect("the program is told", |m| {
        matches!(m, ControlMsg::Bye { .. })
    }) {
        ControlMsg::Bye { reason } => assert_eq!(reason, ByeReason::Kicked),
        other => panic!("{other:?}"),
    }
}
