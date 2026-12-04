//! A window as a session from the client's side (feature `CLIENT_ENV`):
//! the environment and a session from a whole layout are sent only to a
//! service that has the bit, their answers are checked against the
//! request, and the service's refusal comes back as its error.

mod support;

use std::time::Duration;

use crabitty_session_client::window_session::{Built, NO_KEPT_TEXT, NO_WINDOW_SESSIONS, Prelude};
use crabitty_session_client::{ClientError, Connection};
use crabitty_session_proto::Message;
use crabitty_session_proto::features;
use crabitty_session_proto::ids::{PaneId, SessionId, TabId};
use crabitty_session_proto::intent::{Launch, SizePolicy};
use crabitty_session_proto::layout::{LayoutDoc, Node, PaneFacts, Progress, TabDoc};
use crabitty_session_proto::msg::{ControlMsg, ErrorAbout, ErrorCode};
use support::{FakeDaemon, open_with, timing};

/// A connection whose daemon answers every request with `reply(request)`.
fn serving(
    f: u64,
    reply: impl Fn(&ControlMsg) -> Option<ControlMsg> + Send + 'static,
) -> (Connection, std::thread::JoinHandle<Vec<ControlMsg>>) {
    let (c, h) = open_with(timing(), move |mut d: FakeDaemon| {
        d.accept(f);
        let mut seen = Vec::new();
        while let Some(m) = d.recv(Duration::from_millis(1500)) {
            if let Message::Control(c) = m {
                if let Some(r) = reply(&c) {
                    d.control(r);
                }
                seen.push(c);
            }
        }
        seen
    });
    (c.expect("hello"), h)
}

fn doc() -> LayoutDoc {
    LayoutDoc {
        rev: 1,
        daemon_now_ms: 0,
        session: SessionId(1),
        name: "w".into(),
        cols: 80,
        rows: 24,
        policy: SizePolicy::Smallest,
        tabs: vec![TabDoc {
            id: TabId(7),
            name: None,
            root: Node::Leaf(PaneId(9)),
            focused: PaneId(9),
            zoomed: None,
            history: vec![],
            bell: false,
            activity: false,
            progress: Progress::None,
        }],
        active_tab: TabId(7),
        tray: vec![],
        panes: vec![PaneFacts {
            pane: PaneId(9),
            instance: crabitty_session_proto::ids::Instance(1),
            profile: None,
            program: String::new(),
            integrated: false,
            exited: None,
            command_since_ms: None,
            program_running: None,
            monitor_activity: false,
            monitor_silence_s: 0,
        }],
    }
}

#[test]
fn nothing_is_sent_to_a_service_without_the_bit() {
    let (mut c, h) = serving(features::OFFERED & !features::CLIENT_ENV, |_| None);
    assert_eq!(c.server().features & features::CLIENT_ENV, 0);
    match c.send_window_env(vec![("PATH".into(), "/x".into())]) {
        Err(ClientError::Unsupported(m)) => assert_eq!(m, NO_WINDOW_SESSIONS),
        other => panic!("{other:?}"),
    }
    match c.new_session_layout(doc(), None, true, vec![Launch::default()]) {
        Err(ClientError::Unsupported(m)) => assert_eq!(m, NO_WINDOW_SESSIONS),
        other => panic!("{other:?}"),
    }
    drop(c);
    let seen = h.join().unwrap();
    assert!(
        !seen.iter().any(|m| matches!(
            m,
            ControlMsg::ClientEnv { .. } | ControlMsg::NewSessionLayout { .. }
        )),
        "{seen:?}"
    );
}

#[test]
fn the_environment_and_a_layout_reach_the_service_and_come_back_checked() {
    let (mut c, h) = serving(features::OFFERED, |m| match m {
        ControlMsg::ClientEnv { vars } if vars.iter().any(|(k, _)| k == "REFUSE") => {
            Some(ControlMsg::Error {
                code: ErrorCode::Forbidden,
                message: "no\x1b[2J".into(),
                about: ErrorAbout::Request,
            })
        }
        ControlMsg::ClientEnv { .. } => Some(ControlMsg::Done),
        ControlMsg::NewSessionLayout { .. } => Some(ControlMsg::SessionBuilt {
            session: SessionId(40),
            name: "de\x1bfault-2".into(),
            tabs: vec![TabId(41)],
            panes: vec![PaneId(42)],
        }),
        _ => None,
    });
    c.send_window_env(vec![("PATH".into(), "/x".into())])
        .expect("taken");
    match c.send_window_env(vec![("REFUSE".into(), "1".into())]) {
        Err(ClientError::Daemon { code, message }) => {
            assert_eq!(code, ErrorCode::Forbidden);
            assert!(!message.contains('\x1b'));
        }
        other => panic!("{other:?}"),
    }
    let built = c
        .new_session_layout(doc(), Some("default".into()), true, vec![Launch::default()])
        .expect("built");
    assert_eq!(
        built,
        Built {
            session: SessionId(40),
            name: "default-2".into(),
            tabs: vec![TabId(41)],
            panes: vec![PaneId(42)],
        }
    );
    drop(c);
    let seen = h.join().unwrap();
    assert!(seen.contains(&ControlMsg::ClientEnv {
        vars: vec![("PATH".into(), "/x".into())]
    }));
    assert!(seen.iter().any(|m| matches!(
        m,
        ControlMsg::NewSessionLayout {
            name: Some(n),
            free_name: true,
            ..
        } if n == "default"
    )));
}

#[test]
fn an_answer_that_does_not_match_the_layout_breaks_the_protocol() {
    let (mut c, _h) = serving(features::OFFERED, |m| {
        matches!(m, ControlMsg::NewSessionLayout { .. }).then(|| ControlMsg::SessionBuilt {
            session: SessionId(40),
            name: "x".into(),
            tabs: vec![TabId(41)],
            // Two panes for a document of one.
            panes: vec![PaneId(42), PaneId(43)],
        })
    });
    assert!(matches!(
        c.new_session_layout(doc(), None, false, vec![Launch::default()]),
        Err(ClientError::Protocol(_))
    ));
}

fn built() -> ControlMsg {
    ControlMsg::SessionBuilt {
        session: SessionId(40),
        name: "w".into(),
        tabs: vec![TabId(41)],
        panes: vec![PaneId(42)],
    }
}

#[test]
fn a_restored_window_s_first_lines_go_only_to_a_service_that_shows_them() {
    let kept = b"\x1b[31mold row\x1b[m\r\n".to_vec();
    // A service with the bit gets them in `NewSessionLayout2`.
    let (mut c, h) = serving(features::OFFERED, |m| {
        matches!(m, ControlMsg::NewSessionLayout2 { .. }).then(built)
    });
    c.new_session_layout_with(
        doc(),
        None,
        true,
        vec![Launch::default()],
        Prelude::KeptText(vec![kept.clone()]),
    )
    .expect("built");
    drop(c);
    let seen = h.join().unwrap();
    assert!(seen.iter().any(|m| matches!(
        m,
        ControlMsg::NewSessionLayout2 { preludes, .. } if *preludes == vec![kept.clone()]
    )));

    // Without it: lines are left out and the session is made as before;
    // kept text is never sent, and the window is told why.
    let (mut c, h) = serving(features::OFFERED & !features::PRELUDE, |m| {
        matches!(m, ControlMsg::NewSessionLayout { .. }).then(built)
    });
    assert_eq!(c.server().features & features::PRELUDE, 0);
    c.new_session_layout_with(
        doc(),
        None,
        true,
        vec![Launch::default()],
        Prelude::Lines(vec![b"a line\r\n".to_vec()]),
    )
    .expect("built without the lines");
    match c.new_session_layout_with(
        doc(),
        None,
        true,
        vec![Launch::default()],
        Prelude::KeptText(vec![kept]),
    ) {
        Err(ClientError::Unsupported(m)) => assert_eq!(m, NO_KEPT_TEXT),
        other => panic!("{other:?}"),
    }
    drop(c);
    let seen = h.join().unwrap();
    assert_eq!(
        seen.iter()
            .filter(|m| matches!(m, ControlMsg::NewSessionLayout { .. }))
            .count(),
        1,
        "{seen:?}"
    );
    assert!(
        !seen
            .iter()
            .any(|m| matches!(m, ControlMsg::NewSessionLayout2 { .. }))
    );
}
