//! The list of programs that control a session (`ControlNotice`, feature
//! `CONTROL`) and the request to disconnect one (`ControlKick`): the list
//! of the attached session becomes `SessionUpdate::Controls`, cleaned; a
//! kick is sent with the id asked for and its answer comes back as
//! `SessionUpdate::ControlKicked`; after a lost connection the list is
//! empty until the daemon sends it again.

mod support;

use std::sync::Arc;
use std::time::Duration;

use crabitty_core::session::{
    ConnectionState, ControlMember, KickOutcome, SessionLink, SessionUpdate,
};
use crabitty_session_proto::control::{CONTROLS_MAX, ControlInfo, ControlTransport, Rights};
use crabitty_session_proto::features;
use crabitty_session_proto::ids::SessionId;
use crabitty_session_proto::msg::{ControlMsg, ErrorAbout, ErrorCode, Role};
use support::{QueueDialer, attach_with, doc, pair, timing, wait_for};

const T: Duration = Duration::from_secs(5);

fn info(control: u64) -> ControlInfo {
    ControlInfo {
        control,
        label: "build watcher".into(),
        pid: Some(4242),
        uid: Some(1000),
        transport: ControlTransport::Local,
        rights: Rights(Rights::READS),
        token: None,
        opened_ms: 1,
        writes: 2,
        last_write_ms: Some(3),
        who: None,
    }
}

fn controls(seen: &[SessionUpdate]) -> Vec<Vec<ControlMember>> {
    seen.iter()
        .filter_map(|u| match u {
            SessionUpdate::Controls(l) => Some(l.clone()),
            _ => None,
        })
        .collect()
}

fn kicked(seen: &[SessionUpdate]) -> Vec<(u64, KickOutcome)> {
    seen.iter()
        .filter_map(|u| match u {
            SessionUpdate::ControlKicked { control, outcome } => Some((*control, outcome.clone())),
            _ => None,
        })
        .collect()
}

fn attached(
    role: Role,
) -> (
    crabitty_session_client::AttachedSession,
    support::FakeDaemon,
) {
    let (link, d, _w) = attach_with(features::CONTROL, doc(1, 1), role, timing(), |_| {});
    (link, d)
}

#[test]
fn the_list_of_the_attached_session_becomes_an_update() {
    let (link, mut d) = attached(Role::ReadWrite);
    for list in [Vec::new(), vec![info(5)], vec![info(5), info(6)]] {
        d.control(ControlMsg::ControlNotice {
            session: SessionId(1),
            controls: list,
        });
    }
    let mut seen = Vec::new();
    wait_for(
        &link,
        &mut seen,
        T,
        |u| matches!(u, SessionUpdate::Controls(l) if l.len() == 2),
    );
    let lists = controls(&seen);
    assert_eq!(lists.len(), 3);
    assert!(lists[0].is_empty());
    let m = &lists[2][1];
    assert_eq!(
        (m.control, m.pid, m.uid, m.transport, m.rights),
        (
            6,
            Some(4242),
            Some(1000),
            ControlTransport::Local,
            Rights(Rights::READS)
        )
    );
    assert_eq!((m.opened_ms, m.writes, m.last_write_ms), (1, 2, Some(3)));
    assert_eq!(m.label, "build watcher");
    assert!(matches!(
        link.info().state,
        ConnectionState::Connected { .. }
    ));
    assert_eq!(link.stats().unknown_dropped, 0);
}

#[test]
fn labels_and_token_names_are_cleaned_again() {
    let (link, mut d) = attached(Role::ReadWrite);
    let mut c = info(5);
    c.label = "evil\u{202e}\x1b[31mla\u{200b}bel\r\n".into();
    c.token = Some("t\u{2066}ok\x07".into());
    c.transport = ControlTransport::Shared;
    c.who = Some("da\u{202e}na\x1b]0;x\x07".into());
    d.control(ControlMsg::ControlNotice {
        session: SessionId(1),
        controls: vec![c],
    });
    let mut seen = Vec::new();
    wait_for(
        &link,
        &mut seen,
        T,
        |u| matches!(u, SessionUpdate::Controls(l) if !l.is_empty()),
    );
    let m = controls(&seen).pop().unwrap().pop().unwrap();
    assert_eq!(m.transport, ControlTransport::Shared);
    for t in [&m.label, m.token.as_ref().unwrap(), m.who.as_ref().unwrap()] {
        assert!(
            !t.chars()
                .any(|c| c.is_control() || matches!(c, '\u{202e}' | '\u{2066}')),
            "{t:?}"
        );
    }
}

#[test]
fn thirty_two_programs_are_kept() {
    let (link, mut d) = attached(Role::ReadWrite);
    d.control(ControlMsg::ControlNotice {
        session: SessionId(1),
        controls: (1..=CONTROLS_MAX as u64).map(info).collect(),
    });
    let mut seen = Vec::new();
    wait_for(
        &link,
        &mut seen,
        T,
        |u| matches!(u, SessionUpdate::Controls(l) if l.len() == CONTROLS_MAX),
    );
    // A longer list cannot reach the link: the wire's encoder and decoder
    // both refuse it (a daemon that sent one broke the protocol).
    assert_eq!(controls(&seen).len(), 1);
}

#[test]
fn another_sessions_list_is_dropped() {
    let (link, mut d) = attached(Role::ReadWrite);
    d.control(ControlMsg::ControlNotice {
        session: SessionId(9),
        controls: vec![info(5)],
    });
    d.control(ControlMsg::LayoutUpdate { doc: doc(2, 1) });
    let mut seen = Vec::new();
    wait_for(
        &link,
        &mut seen,
        T,
        |u| matches!(u, SessionUpdate::Layout(v) if v.rev == 2),
    );
    assert!(controls(&seen).is_empty());
    assert_eq!(link.stats().unknown_dropped, 1);
}

#[test]
fn a_kick_names_the_program_and_its_answer_comes_back() {
    let (link, mut d) = attached(Role::ReadWrite);
    assert!(link.control_kick(17));
    let got = d.recv_control(T, |m| matches!(m, ControlMsg::ControlKick { .. }));
    assert_eq!(got, Some(ControlMsg::ControlKick { control: 17 }));
    d.control(ControlMsg::Done);
    // Two more: one the daemon does not know, one it refuses.
    assert!(link.control_kick(18));
    assert!(link.control_kick(19));
    for id in [18, 19] {
        let got = d.recv_control(T, |m| matches!(m, ControlMsg::ControlKick { .. }));
        assert_eq!(got, Some(ControlMsg::ControlKick { control: id }));
    }
    d.control(ControlMsg::Error {
        code: ErrorCode::NotFound,
        message: "no such program controls this session".into(),
        about: ErrorAbout::Request,
    });
    d.control(ControlMsg::Error {
        code: ErrorCode::Forbidden,
        message: "not allowed".into(),
        about: ErrorAbout::Request,
    });
    let mut seen = Vec::new();
    wait_for(&link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::ControlKicked { control: 19, .. })
    });
    assert_eq!(
        kicked(&seen),
        vec![
            (17, KickOutcome::Done),
            (18, KickOutcome::NotFound),
            (19, KickOutcome::Forbidden),
        ]
    );
    // The link goes on.
    assert!(matches!(
        link.info().state,
        ConnectionState::Connected { .. }
    ));
}

#[test]
fn a_kick_and_a_list_are_answered_in_the_order_sent() {
    let (link, mut d) = attached(Role::ReadWrite);
    link.list_sessions();
    assert!(link.control_kick(4));
    let _ = d.recv_control(T, |m| matches!(m, ControlMsg::ControlKick { .. }));
    d.control(ControlMsg::SessionList {
        sessions: Vec::new(),
    });
    d.control(ControlMsg::Error {
        code: ErrorCode::Forbidden,
        message: String::new(),
        about: ErrorAbout::Request,
    });
    let mut seen = Vec::new();
    wait_for(&link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::ControlKicked { control: 4, .. })
    });
    assert!(seen.iter().any(|u| matches!(u, SessionUpdate::Sessions(_))));
    assert_eq!(kicked(&seen), vec![(4, KickOutcome::Forbidden)]);
}

#[test]
fn a_read_only_link_reads_the_list_and_refuses_a_kick_itself() {
    let (link, mut d) = attached(Role::ReadOnly);
    d.control(ControlMsg::ControlNotice {
        session: SessionId(1),
        controls: vec![info(5)],
    });
    let mut seen = Vec::new();
    wait_for(
        &link,
        &mut seen,
        T,
        |u| matches!(u, SessionUpdate::Controls(l) if l.len() == 1),
    );
    assert!(link.control_kick(5));
    wait_for(&link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::ControlKicked { control: 5, .. })
    });
    assert_eq!(kicked(&seen), vec![(5, KickOutcome::Forbidden)]);
    assert_eq!(
        d.recv_control(Duration::from_millis(300), |m| {
            matches!(m, ControlMsg::ControlKick { .. })
        }),
        None
    );
}

#[test]
fn without_the_control_calls_a_kick_is_not_sent() {
    let (link, mut d, _w) = attach_with(0, doc(1, 1), Role::ReadWrite, timing(), |_| {});
    assert!(link.control_kick(5));
    let mut seen = Vec::new();
    wait_for(&link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::ControlKicked { control: 5, .. })
    });
    assert!(matches!(
        kicked(&seen).as_slice(),
        [(5, KickOutcome::Failed(_))]
    ));
    assert_eq!(
        d.recv_control(Duration::from_millis(300), |m| {
            matches!(m, ControlMsg::ControlKick { .. })
        }),
        None
    );
}

#[test]
fn after_a_lost_connection_the_list_is_empty_until_the_daemon_sends_it() {
    let dialer = Arc::new(QueueDialer::default());
    let dd = dialer.clone();
    let mut t = timing();
    t.lost_after = Duration::from_millis(600);
    let (link, mut d, _w) = attach_with(features::CONTROL, doc(1, 1), Role::ReadWrite, t, |c| {
        c.set_dialer(dd);
    });
    d.control(ControlMsg::ControlNotice {
        session: SessionId(1),
        controls: vec![info(5)],
    });
    let mut seen = Vec::new();
    wait_for(
        &link,
        &mut seen,
        T,
        |u| matches!(u, SessionUpdate::Controls(l) if l.len() == 1),
    );
    // A kick waiting for its answer when the connection goes.
    assert!(link.control_kick(5));
    let _ = d.recv_control(T, |m| matches!(m, ControlMsg::ControlKick { .. }));
    let (t2, mut d2) = pair();
    dialer.queue.lock().unwrap().push_back(t2);
    d.close();
    seen.clear();
    wait_for(&link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::ControlKicked { control: 5, .. })
    });
    assert!(matches!(
        kicked(&seen).as_slice(),
        [(5, KickOutcome::Failed(_))]
    ));
    wait_for(
        &link,
        &mut seen,
        T,
        |u| matches!(u, SessionUpdate::Controls(l) if l.is_empty()),
    );
    // The reattach; then the daemon's list again.
    d2.accept(features::CONTROL);
    let _ = d2.recv_control(T, |c| matches!(c, ControlMsg::Attach { .. }));
    d2.attached(doc(1, 1), true);
    d2.control(ControlMsg::ControlNotice {
        session: SessionId(1),
        controls: vec![info(7)],
    });
    seen.clear();
    wait_for(
        &link,
        &mut seen,
        T,
        |u| matches!(u, SessionUpdate::Controls(l) if l.len() == 1 && l[0].control == 7),
    );
}

/// Waits until the link takes a notice again: it is still live.
fn still_live(link: &crabitty_session_client::AttachedSession, d: &mut support::FakeDaemon) {
    d.control(ControlMsg::ControlNotice {
        session: SessionId(1),
        controls: vec![info(42)],
    });
    let mut seen = Vec::new();
    wait_for(
        link,
        &mut seen,
        T,
        |u| matches!(u, SessionUpdate::Controls(l) if l.len() == 1 && l[0].control == 42),
    );
    assert!(matches!(
        link.info().state,
        ConnectionState::Connected { .. }
    ));
}

#[test]
fn an_error_that_was_not_the_kicks_answer_does_not_end_the_link() {
    let (link, mut d) = attached(Role::ReadWrite);
    assert!(link.control_kick(5));
    let _ = d.recv_control(T, |m| matches!(m, ControlMsg::ControlKick { .. }));
    // As the daemon answers a blob request it does not know, off the
    // actor's order; then the kick's own answer.
    d.control(ControlMsg::Error {
        code: ErrorCode::NotFound,
        message: "unknown blob".into(),
        about: ErrorAbout::Request,
    });
    d.control(ControlMsg::Done);
    let mut seen = Vec::new();
    wait_for(&link, &mut seen, T, |u| {
        matches!(
            u,
            SessionUpdate::ControlKicked {
                control: 5,
                outcome: KickOutcome::Done
            }
        )
    });
    assert_eq!(
        kicked(&seen),
        vec![(5, KickOutcome::NotFound), (5, KickOutcome::Done)]
    );
    still_live(&link, &mut d);
}

#[test]
fn a_done_before_the_lists_answer_goes_to_the_kick() {
    let (link, mut d) = attached(Role::ReadWrite);
    link.list_sessions();
    assert!(link.control_kick(4));
    let _ = d.recv_control(T, |m| matches!(m, ControlMsg::ControlKick { .. }));
    d.control(ControlMsg::Done);
    d.control(ControlMsg::SessionList {
        sessions: Vec::new(),
    });
    let mut seen = Vec::new();
    wait_for(&link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::Sessions(_))
    });
    assert_eq!(kicked(&seen), vec![(4, KickOutcome::Done)]);
    still_live(&link, &mut d);
}

#[test]
fn a_done_with_nothing_waiting_still_closes_the_link() {
    let (link, mut d) = attached(Role::ReadWrite);
    d.control(ControlMsg::Done);
    let mut seen = Vec::new();
    wait_for(&link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::Connection(ConnectionState::Closed(_)))
    });
    assert!(kicked(&seen).is_empty());
}

#[test]
fn after_a_lost_connection_no_kick_is_remembered() {
    let dialer = Arc::new(QueueDialer::default());
    let dd = dialer.clone();
    let mut t = timing();
    t.lost_after = Duration::from_millis(600);
    let (link, mut d, _w) = attach_with(features::CONTROL, doc(1, 1), Role::ReadWrite, t, |c| {
        c.set_dialer(dd);
    });
    assert!(link.control_kick(5));
    let _ = d.recv_control(T, |m| matches!(m, ControlMsg::ControlKick { .. }));
    d.control(ControlMsg::Error {
        code: ErrorCode::NotFound,
        message: String::new(),
        about: ErrorAbout::Request,
    });
    let mut seen = Vec::new();
    wait_for(&link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::ControlKicked { control: 5, .. })
    });
    let (t2, mut d2) = pair();
    dialer.queue.lock().unwrap().push_back(t2);
    d.close();
    d2.accept(features::CONTROL);
    let _ = d2.recv_control(T, |c| matches!(c, ControlMsg::Attach { .. }));
    d2.attached(doc(1, 1), true);
    seen.clear();
    wait_for(&link, &mut seen, T, |u| {
        matches!(
            u,
            SessionUpdate::Connection(ConnectionState::Connected { .. })
        )
    });
    // The first thing on the new connection: a `Done` nobody asked for.
    d2.control(ControlMsg::Done);
    wait_for(&link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::Connection(ConnectionState::Closed(_)))
    });
    assert!(kicked(&seen).is_empty());
}
