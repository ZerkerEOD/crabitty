//! The approval prompt on an attached session (feature `CONTROL`): a
//! request is handed to the window cleaned, one at a time; the answer goes
//! back once; a closed prompt is reported; a read-only link never shows
//! one.

mod support;

use std::time::Duration;

use crabitty_core::session::{ClientAnswer, SessionLink, SessionUpdate};
use crabitty_session_proto::control::{
    ApprovalChoice, ApprovalEnd, ApprovalKind, ControlTransport,
};
use crabitty_session_proto::features;
use crabitty_session_proto::ids::PaneId;
use crabitty_session_proto::msg::{ControlMsg, Role};
use support::{attach_with, doc, timing, wait_for};

const T: Duration = Duration::from_secs(5);

fn request(id: u64, label: &str) -> ControlMsg {
    ControlMsg::ApprovalRequest {
        id,
        control: 9,
        label: label.into(),
        pid: Some(4242),
        uid: Some(1000),
        transport: ControlTransport::Local,
        token: None,
        pane: Some(PaneId(1)),
        kind: ApprovalKind::Run,
        bytes: b"make\x1b[2J\r".to_vec(),
        sha256: [0; 32],
        replay_of: None,
        may_grant: true,
        expires_ms: 1,
    }
}

#[test]
fn a_request_is_shown_cleaned_and_answered_once() {
    let (link, mut d, _w) = attach_with(
        features::CONTROL,
        doc(1, 1),
        Role::ReadWrite,
        timing(),
        |_| {},
    );
    d.control(request(3, "evil\u{202e}\x1b[31mlabel"));
    // A second request while one is open is a daemon's fault: dropped.
    d.control(request(4, "second"));
    let mut seen = Vec::new();
    wait_for(
        &link,
        &mut seen,
        T,
        |u| matches!(u, SessionUpdate::Approval(p) if p.id == 3),
    );
    let Some(SessionUpdate::Approval(p)) = seen
        .iter()
        .find(|u| matches!(u, SessionUpdate::Approval(_)))
    else {
        unreachable!()
    };
    assert!(!p.label.chars().any(|c| c.is_control() || c == '\u{202e}'));
    // The bytes are handed on exactly; they are escaped only when drawn.
    assert_eq!(p.bytes, b"make\x1b[2J\r");
    assert_eq!(p.wire_pane, Some(1));
    // The debug print leaves the bytes out.
    assert!(!format!("{p:?}").contains("make"));
    link.answer(ClientAnswer::Approval {
        id: 3,
        choice: ApprovalChoice::Once,
    });
    link.answer(ClientAnswer::Approval {
        id: 3,
        choice: ApprovalChoice::Once,
    });
    let got = d.recv_control(T, |m| matches!(m, ControlMsg::ApprovalAnswer { .. }));
    assert_eq!(
        got,
        Some(ControlMsg::ApprovalAnswer {
            id: 3,
            choice: ApprovalChoice::Once
        })
    );
    assert_eq!(
        d.recv_control(Duration::from_millis(300), |m| {
            matches!(m, ControlMsg::ApprovalAnswer { .. })
        }),
        None
    );
    assert!(
        !seen
            .iter()
            .any(|u| matches!(u, SessionUpdate::Approval(p) if p.id == 4))
    );
    assert_eq!(link.stats().approval_dropped, 1);
    // The next one is shown, and its close reported.
    d.control(ControlMsg::ApprovalClosed {
        id: 3,
        why: ApprovalEnd::Answered,
    });
    d.control(request(5, "next"));
    d.control(ControlMsg::ApprovalClosed {
        id: 5,
        why: ApprovalEnd::TimedOut,
    });
    wait_for(&link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::ApprovalClosed { id: 5, .. })
    });
}

#[test]
fn a_read_only_link_never_shows_one() {
    let (link, mut d, _w) = attach_with(
        features::CONTROL,
        doc(1, 1),
        Role::ReadOnly,
        timing(),
        |_| {},
    );
    d.control(request(3, "x"));
    d.control(ControlMsg::LayoutUpdate { doc: doc(2, 1) });
    let mut seen = Vec::new();
    wait_for(
        &link,
        &mut seen,
        T,
        |u| matches!(u, SessionUpdate::Layout(v) if v.rev == 2),
    );
    assert!(!seen.iter().any(|u| matches!(u, SessionUpdate::Approval(_))));
    assert_eq!(link.stats().approval_dropped, 1);
}

#[test]
fn a_lost_connection_closes_the_prompt() {
    let (link, mut d, _w) = attach_with(
        features::CONTROL,
        doc(1, 1),
        Role::ReadWrite,
        timing(),
        |_| {},
    );
    let mut r = request(7, "x");
    if let ControlMsg::ApprovalRequest { replay_of, .. } = &mut r {
        *replay_of = Some(PaneId(1));
    }
    d.control(r);
    let mut seen = Vec::new();
    wait_for(
        &link,
        &mut seen,
        T,
        |u| matches!(u, SessionUpdate::Approval(p) if p.id == 7),
    );
    let replay = seen.iter().find_map(|u| match u {
        SessionUpdate::Approval(p) => Some(p.replay_of),
        _ => None,
    });
    // The pane the text was read from is handed on for the sentence.
    assert_eq!(replay, Some(Some(1)));
    d.close();
    // The prompt of a connection that is gone is closed, with no reason
    // from the daemon.
    wait_for(&link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::ApprovalClosed { id: 7, why: None })
    });
}

#[test]
fn the_daemon_says_why_a_prompt_closed() {
    let (link, mut d, _w) = attach_with(
        features::CONTROL,
        doc(1, 1),
        Role::ReadWrite,
        timing(),
        |_| {},
    );
    d.control(request(8, "x"));
    d.control(ControlMsg::ApprovalClosed {
        id: 8,
        why: ApprovalEnd::PaneGone,
    });
    let mut seen = Vec::new();
    wait_for(&link, &mut seen, T, |u| {
        matches!(
            u,
            SessionUpdate::ApprovalClosed {
                id: 8,
                why: Some(ApprovalEnd::PaneGone)
            }
        )
    });
}
