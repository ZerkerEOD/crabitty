//! Bring here, who shows a session and the figures of the machine from the
//! client's side (features `MOVE_IN`, `SHOWN`, `HOST_STATS`): each call is
//! sent only to a daemon that has its bit and answered without sending
//! otherwise; answers are routed by call number; the place and the
//! subscription are said again after a reconnect; ending every session
//! leaves what appeared meanwhile.

mod support;

use std::sync::Arc;
use std::time::Duration;

use crabitty_core::layout::PaneId as CorePaneId;
use crabitty_core::session::{CallRefused, SessionLink, SessionUpdate, StatsSpec, process_tag};
use crabitty_session_client::{ClientError, Connection, NO_MOVE_IN, NO_PANE_MOVES, NO_SHOWN};
use crabitty_session_proto::Message;
use crabitty_session_proto::features;
use crabitty_session_proto::host_stats::{self as hs, DiskStat, HostSample};
use crabitty_session_proto::ids::{ClientId, PaneId, SessionId, TabId};
use crabitty_session_proto::intent::SizePolicy;
use crabitty_session_proto::move_in::{MoveInto, MoveOutcome, MoveWhat};
use crabitty_session_proto::msg::{
    ClientKind, ControlMsg, ErrorAbout, ErrorCode, Role, SessionInfo, SessionTarget,
};
use crabitty_session_proto::overview::{TreePane, TreeSession, TreeTab};
use crabitty_session_proto::sharing::RosterWho;
use crabitty_session_proto::shown::{ShownSession, ShownView};
use support::{
    FakeDaemon, QueueDialer, attach, attach_with, doc, open_with, pair, timing, wait_for,
};

const T: Duration = Duration::from_secs(5);
/// How long a test waits to be sure something was not sent.
const QUIET: Duration = Duration::from_millis(300);

fn a_tab() -> MoveWhat {
    MoveWhat::Tab {
        session: SessionId(2),
        tab: TabId(20),
    }
}

/// The first control message `d` receives that `pred` accepts within
/// [`QUIET`]; `None` when there is none.
fn sent(d: &mut FakeDaemon, pred: impl Fn(&ControlMsg) -> bool) -> Option<ControlMsg> {
    d.recv_control(QUIET, pred)
}

/// The first layout among `seen`.
fn layout(seen: &[SessionUpdate]) -> &crabitty_core::session::LayoutView {
    seen.iter()
        .find_map(|u| match u {
            SessionUpdate::Layout(v) => Some(&**v),
            _ => None,
        })
        .expect("a layout")
}

/// This process's id of the daemon's pane `wire` in `v`.
fn core_of(v: &crabitty_core::session::LayoutView, wire: u64) -> CorePaneId {
    v.facts
        .iter()
        .find(|(_, f)| f.pane == PaneId(wire))
        .map(|(p, _)| *p)
        .expect("the pane")
}

fn is_new_kind(c: &ControlMsg) -> bool {
    matches!(
        c,
        ControlMsg::MoveIn { .. }
            | ControlMsg::BreakPane { .. }
            | ControlMsg::ClientPlace { .. }
            | ControlMsg::RaiseView { .. }
            | ControlMsg::StatsSubscribe { .. }
            | ControlMsg::StatsUnsubscribe
    )
}

/// Broken, this shows a call sent to a daemon that did not negotiate its
/// bit (which would refuse it as a protocol error and close the window's
/// connection), or a call reported as sent that no answer will follow.
#[test]
fn an_older_daemon_is_asked_nothing_and_every_call_says_so() {
    let without = features::OFFERED & !features::MOVE_IN & !features::SHOWN & !features::HOST_STATS;
    let (link, mut d, _w) = attach(without, doc(1, 2), Role::ReadWrite);
    assert_eq!(link.features() & features::MOVE_IN, 0);
    assert_eq!(SessionLink::features(&link), link.features());
    assert_eq!(
        link.move_in(a_tab(), true, false),
        Err(CallRefused::Unsupported)
    );
    let mut seen = Vec::new();
    wait_for(&link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::Layout(_))
    });
    let pane = core_of(layout(&seen), 100);
    assert_eq!(
        link.break_pane(pane, Some("alone"), true),
        Err(CallRefused::Unsupported)
    );
    assert_eq!(link.client_place(7, true), Err(CallRefused::Unsupported));
    assert_eq!(
        link.stats_subscribe(StatsSpec::default()),
        Err(CallRefused::Unsupported)
    );
    link.stats_unsubscribe();
    assert_eq!(sent(&mut d, is_new_kind), None);
}

/// Broken, this shows a move sent to the daemon in another shape than
/// asked (not into the attachment, `beside` not mapped to the daemon's
/// pane), or its answer not handed to the window with its call number.
#[test]
fn a_move_goes_into_the_attachment_and_its_answer_comes_back_by_number() {
    let (link, mut d, _w) = attach(features::OFFERED, doc(1, 2), Role::ReadWrite);
    let mut seen = Vec::new();
    wait_for(&link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::Layout(_))
    });
    // This process's id of the daemon's pane 101.
    let beside = core_of(layout(&seen), 101);
    let what = MoveWhat::Pane {
        session: SessionId(2),
        pane: PaneId(77),
        beside: Some(PaneId(beside.0)),
        axis: None,
    };
    let call = link.move_in(what, true, false).expect("sent");
    let m = d
        .recv_control(T, |c| matches!(c, ControlMsg::MoveIn { .. }))
        .expect("a MoveIn");
    assert_eq!(
        m,
        ControlMsg::MoveIn {
            call,
            into: MoveInto::Attached,
            what: MoveWhat::Pane {
                session: SessionId(2),
                pane: PaneId(77),
                beside: Some(PaneId(101)),
                axis: None,
            },
            select: true,
            confirmed: false,
        }
    );
    d.control(ControlMsg::MovedIn {
        call,
        outcome: MoveOutcome::NeedsConfirm("Another account sees \x1b[2Jthis session.".into()),
    });
    seen.clear();
    wait_for(
        &link,
        &mut seen,
        T,
        |u| matches!(u, SessionUpdate::MovedIn { call: c, .. } if *c == call),
    );
    let got = seen
        .iter()
        .find_map(|u| match u {
            SessionUpdate::MovedIn { outcome, .. } => Some(outcome.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        got,
        MoveOutcome::NeedsConfirm("Another account sees [2Jthis session.".into())
    );
    // A pane to put it beside that is not this session's is answered
    // here, with nothing sent.
    let what = MoveWhat::Pane {
        session: SessionId(2),
        pane: PaneId(77),
        beside: Some(PaneId(u64::MAX)),
        axis: None,
    };
    let call = link.move_in(what, false, true).expect("taken");
    seen.clear();
    wait_for(&link, &mut seen, T, |u| {
        matches!(
            u,
            SessionUpdate::MovedIn {
                call: c,
                outcome: MoveOutcome::Refused {
                    code: ErrorCode::NotFound,
                    ..
                },
            } if *c == call
        )
    });
    assert_eq!(
        sent(&mut d, |c| matches!(c, ControlMsg::MoveIn { .. })),
        None
    );
}

/// Broken, this shows two answers swapped between calls in flight (the
/// window would show one move's refusal for the other), an error about
/// the request given to another kind of request, or an answer with no
/// call waiting taken as one.
#[test]
fn two_calls_in_flight_get_their_own_answers() {
    let (link, mut d, _w) = attach(features::OFFERED, doc(1, 2), Role::ReadWrite);
    let mut seen = Vec::new();
    wait_for(&link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::Layout(_))
    });
    let pane = core_of(layout(&seen), 101);
    let first = link.move_in(a_tab(), true, false).expect("first");
    let second = link
        .break_pane(pane, Some("bad name with spaces"), true)
        .expect("second");
    assert_ne!(first, second);
    let third = link.move_in(a_tab(), false, false).expect("third");
    let a = d
        .recv_control(T, |c| matches!(c, ControlMsg::MoveIn { .. }))
        .unwrap();
    let b = d
        .recv_control(T, |c| matches!(c, ControlMsg::BreakPane { .. }))
        .unwrap();
    assert!(matches!(a, ControlMsg::MoveIn { call, .. } if call == first));
    // The pane is the daemon's; a name outside the name rule is left to
    // the daemon.
    assert_eq!(
        b,
        ControlMsg::BreakPane {
            call: second,
            pane: PaneId(101),
            name: None,
            free_name: true,
        }
    );
    // The second answered before the first, and an answer to no call.
    d.control(ControlMsg::MovedIn {
        call: second,
        outcome: MoveOutcome::Done {
            session: SessionId(9),
            name: "alone".into(),
            tabs: vec![TabId(90)],
            panes: vec![PaneId(101)],
            source_ended: false,
        },
    });
    d.control(ControlMsg::MovedIn {
        call: 4242,
        outcome: MoveOutcome::NeedsConfirm("stray".into()),
    });
    // An error about the request answers the oldest one waiting: the
    // first move.
    d.control(ControlMsg::Error {
        code: ErrorCode::Forbidden,
        message: "may not".into(),
        about: ErrorAbout::Request,
    });
    d.control(ControlMsg::MovedIn {
        call: third,
        outcome: MoveOutcome::Refused {
            code: ErrorCode::Invalid,
            text: "same session".into(),
        },
    });
    seen.clear();
    wait_for(
        &link,
        &mut seen,
        T,
        |u| matches!(u, SessionUpdate::MovedIn { call, .. } if *call == third),
    );
    let answers: Vec<(u32, MoveOutcome)> = seen
        .iter()
        .filter_map(|u| match u {
            SessionUpdate::MovedIn { call, outcome } => Some((*call, outcome.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        answers,
        vec![
            (
                second,
                MoveOutcome::Done {
                    session: SessionId(9),
                    name: "alone".into(),
                    tabs: vec![TabId(90)],
                    panes: vec![PaneId(101)],
                    source_ended: false,
                }
            ),
            (
                first,
                MoveOutcome::Refused {
                    code: ErrorCode::Forbidden,
                    text: "may not".into(),
                }
            ),
            (
                third,
                MoveOutcome::Refused {
                    code: ErrorCode::Invalid,
                    text: "same session".into(),
                }
            ),
        ]
    );
    assert_eq!(link.stats().unknown_dropped, 1);
}

/// Broken, this shows a move or a break waiting for its answer when the
/// connection closes left without one (the window would wait for ever).
#[test]
fn a_call_waiting_when_the_link_closes_is_answered() {
    let (link, mut d, _w) = attach(features::OFFERED, doc(1, 1), Role::ReadWrite);
    let call = link.move_in(a_tab(), true, false).expect("sent");
    d.recv_control(T, |c| matches!(c, ControlMsg::MoveIn { .. }))
        .unwrap();
    d.close();
    let mut seen = Vec::new();
    wait_for(&link, &mut seen, T, |u| {
        matches!(
            u,
            SessionUpdate::MovedIn {
                call: c,
                outcome: MoveOutcome::Refused { .. },
            } if *c == call
        )
    });
    // The link closes after it answered; then nothing more is taken.
    wait_for(&link, &mut seen, T, |u| {
        matches!(
            u,
            SessionUpdate::Connection(crabitty_core::session::ConnectionState::Closed(_))
        )
    });
    assert_eq!(
        link.move_in(a_tab(), true, false),
        Err(CallRefused::NotConnected)
    );
}

/// Broken, this shows the place said before `Attached`, more than once
/// for one connection, with another process's tag, not again after a
/// reconnect (the overview would lose this window), or the subscription
/// not made again on the new connection (the status bar would stop).
#[test]
fn the_place_and_the_subscription_are_said_once_per_connection() {
    let dialer = Arc::new(QueueDialer::default());
    let dd = dialer.clone();
    let mut quick = timing();
    quick.lost_after = Duration::from_millis(600);
    let (link, mut d, _w) =
        attach_with(features::OFFERED, doc(1, 1), Role::ReadWrite, quick, |c| {
            c.set_dialer(dd)
        });
    assert_eq!(link.client_place(42, true), Ok(()));
    let spec = StatsSpec {
        every_ms: 2000,
        what: crabitty_core::session::hoststat::What::ALL,
        disks: vec!["/".into()],
        commands: vec!["weather".into()],
    };
    assert_eq!(link.stats_subscribe(spec), Ok(()));
    let place = ControlMsg::ClientPlace {
        process: process_tag(),
        window: 42,
        raise: true,
    };
    assert_eq!(
        d.recv_control(T, |c| matches!(c, ControlMsg::ClientPlace { .. })),
        Some(place.clone())
    );
    let subscribe = ControlMsg::StatsSubscribe {
        every_ms: 2000,
        what: hs::STATS_ALL,
        disks: vec!["/".into()],
        commands: vec!["weather".into()],
    };
    assert_eq!(
        d.recv_control(T, |c| matches!(c, ControlMsg::StatsSubscribe { .. })),
        Some(subscribe.clone())
    );
    // Once: nothing more on this connection.
    assert_eq!(
        sent(&mut d, |c| matches!(c, ControlMsg::ClientPlace { .. })),
        None
    );
    // The connection is lost; the new one gets both again after Attached.
    let (t, mut d2) = pair();
    dialer.queue.lock().unwrap().push_back(t);
    d.close();
    d2.accept(features::OFFERED);
    let mut before = Vec::new();
    loop {
        let m = d2.recv(T).expect("the reattach");
        if let Message::Control(c @ ControlMsg::Attach { .. }) = m {
            before.push(c);
            break;
        }
        if let Message::Control(c) = m {
            before.push(c);
        }
    }
    assert!(!before.iter().any(is_new_kind), "{before:?}");
    d2.attached(doc(1, 1), true);
    assert_eq!(
        d2.recv_control(T, |c| matches!(c, ControlMsg::ClientPlace { .. })),
        Some(place)
    );
    assert_eq!(
        d2.recv_control(T, |c| matches!(c, ControlMsg::StatsSubscribe { .. })),
        Some(subscribe)
    );
    // Unsubscribed: said once, and nothing more after a later place.
    link.stats_unsubscribe();
    assert_eq!(
        d2.recv_control(T, |c| matches!(c, ControlMsg::StatsUnsubscribe)),
        Some(ControlMsg::StatsUnsubscribe)
    );
}

/// Broken, this shows a sample's disk given another folder of the
/// subscription, a sample handed over after the window unsubscribed, a
/// raise of another session or with a token that is not one handed to
/// the window, or the session that went into another one not reported.
#[test]
fn samples_raises_and_a_merge_reach_the_window() {
    let (link, mut d, _w) = attach(features::OFFERED, doc(1, 1), Role::ReadWrite);
    link.client_place(3, true).expect("placed");
    let spec = StatsSpec {
        every_ms: 1000,
        what: crabitty_core::session::hoststat::What::NONE,
        disks: vec!["/".into(), "/home".into()],
        commands: Vec::new(),
    };
    link.stats_subscribe(spec).expect("subscribed");
    d.recv_control(T, |c| matches!(c, ControlMsg::StatsSubscribe { .. }))
        .unwrap();
    let sample = HostSample {
        at_ms: 9,
        cpu_permille: None,
        load_x100: None,
        mem_total: None,
        mem_avail: None,
        swap_total: None,
        swap_free: None,
        disks: vec![DiskStat {
            index: 1,
            free: Some(10),
            total: Some(30),
        }],
        battery: None,
        uptime_s: None,
        commands: Vec::new(),
    };
    d.control(ControlMsg::HostStats(sample.clone()));
    let mut seen = Vec::new();
    wait_for(&link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::HostStats(_))
    });
    let f = seen
        .iter()
        .find_map(|u| match u {
            SessionUpdate::HostStats(f) => Some(f.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(f.at_ms, 9);
    assert_eq!(f.sample.disks.len(), 2);
    assert_eq!(f.sample.disks[0].space, None);
    assert_eq!(f.sample.disks[1].path, std::path::PathBuf::from("/home"));
    assert_eq!(
        f.sample.disks[1].space,
        Some(crabitty_core::session::hoststat::Space::new(30, 10))
    );
    // Raises: another session's is dropped, a bad token is left out, the
    // focus is mapped to this process's ids.
    d.control(ControlMsg::RaiseAsked {
        session: SessionId(99),
        token: None,
        focus: None,
    });
    d.control(ControlMsg::RaiseAsked {
        session: SessionId(1),
        token: Some("_TIME123".into()),
        focus: Some((TabId(10), PaneId(100))),
    });
    seen.clear();
    wait_for(&link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::RaiseAsked { .. })
    });
    let raises: Vec<_> = seen
        .iter()
        .filter_map(|u| match u {
            SessionUpdate::RaiseAsked { token, focus } => Some((token.clone(), *focus)),
            _ => None,
        })
        .collect();
    assert_eq!(raises.len(), 1, "{seen:?}");
    assert_eq!(raises[0].0.as_ref().map(|t| t.0.as_str()), Some("_TIME123"));
    let (_, pane) = raises[0].1.expect("a focus");
    assert_eq!(link.wire_pane(pane), Some(PaneId(100)));
    // No sample after unsubscribing: a late one is dropped.
    link.stats_unsubscribe();
    d.recv_control(T, |c| matches!(c, ControlMsg::StatsUnsubscribe))
        .unwrap();
    let dropped = link.stats().unknown_dropped;
    d.control(ControlMsg::HostStats(sample));
    d.control(ControlMsg::SessionMerged {
        session: SessionId(1),
        into: SessionId(4),
        into_name: "main\u{202E}".into(),
    });
    seen.clear();
    wait_for(&link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::Merged { .. })
    });
    assert!(
        !seen
            .iter()
            .any(|u| matches!(u, SessionUpdate::HostStats(_)))
    );
    assert!(seen.iter().any(|u| matches!(
        u,
        SessionUpdate::Merged { into, into_name } if *into == SessionId(4) && into_name == "main"
    )));
    // The late sample, dropped and counted.
    assert_eq!(link.stats().unknown_dropped, dropped + 1);
}

/// A dialer of another account's sessions: the account's name as
/// `guest_of`.
struct Guest(Arc<QueueDialer>);

impl crabitty_session_client::Dialer for Guest {
    fn dial(
        &self,
    ) -> Result<
        Box<dyn crabitty_session_transport::Transport>,
        crabitty_session_transport::TransportError,
    > {
        crabitty_session_client::Dialer::dial(&*self.0)
    }
    fn guest_of(&self) -> Option<String> {
        Some("dana".into())
    }
}

/// Broken, this shows a move asked on another account's session (a
/// session never moves between accounts), this window's process and
/// window told to another account's daemon, or the owner's folders or
/// command names sent there.
#[test]
fn another_account_s_session_gets_no_move_no_place_and_no_folder() {
    let queue = Arc::new(QueueDialer::default());
    let (link, mut d, _w) = attach_with(
        features::OFFERED,
        doc(1, 1),
        Role::ReadWrite,
        timing(),
        move |c| c.set_dialer(Arc::new(Guest(queue))),
    );
    assert_eq!(
        link.move_in(a_tab(), true, false),
        Err(CallRefused::Unsupported)
    );
    assert_eq!(
        link.break_pane(CorePaneId(1), None, false),
        Err(CallRefused::Unsupported)
    );
    assert_eq!(link.client_place(1, true), Err(CallRefused::Unsupported));
    let spec = StatsSpec {
        every_ms: 5000,
        what: crabitty_core::session::hoststat::What::ALL,
        disks: vec!["/home/dana".into()],
        commands: vec!["weather".into()],
    };
    assert_eq!(link.stats_subscribe(spec), Ok(()));
    let m = d.recv_control(T, is_new_kind).expect("a subscription");
    assert_eq!(
        m,
        ControlMsg::StatsSubscribe {
            every_ms: 5000,
            what: hs::STATS_ALL & !hs::STATS_DISK,
            disks: Vec::new(),
            commands: Vec::new(),
        }
    );
    assert_eq!(sent(&mut d, is_new_kind), None);
}

/// A connection whose daemon answers every control request with
/// `reply(request)` (several answers each), for `f`.
fn serving(
    f: u64,
    reply: impl Fn(&ControlMsg) -> Vec<ControlMsg> + Send + 'static,
) -> (Connection, std::thread::JoinHandle<Vec<ControlMsg>>) {
    let (c, h) = open_with(timing(), move |mut d: FakeDaemon| {
        d.accept(f);
        let mut seen = Vec::new();
        while let Some(m) = d.recv(Duration::from_millis(1500)) {
            if let Message::Control(c) = m {
                for r in reply(&c) {
                    d.control(r);
                }
                seen.push(c);
            }
        }
        seen
    });
    (c.expect("hello"), h)
}

/// Broken, this shows a management connection's move or raise sent to a
/// daemon without its bit, a late answer of another call taken for this
/// one, or the daemon's texts passed on uncleaned.
#[test]
fn a_management_move_and_a_raise_are_asked_only_of_a_daemon_with_the_bit() {
    let (mut c, h) = serving(
        features::OFFERED & !features::MOVE_IN & !features::SHOWN,
        |_| Vec::new(),
    );
    match c.move_in(MoveInto::Session(SessionId(1)), a_tab(), true, false) {
        Err(ClientError::Unsupported(m)) => assert_eq!(m, NO_MOVE_IN),
        other => panic!("{other:?}"),
    }
    match c.raise_view(SessionId(1), ClientId(2), None, None) {
        Err(ClientError::Unsupported(m)) => assert_eq!(m, NO_SHOWN),
        other => panic!("{other:?}"),
    }
    drop(c);
    assert!(!h.join().unwrap().iter().any(is_new_kind));

    let (mut c, h) = serving(features::OFFERED, |m| match m {
        ControlMsg::MoveIn { call, .. } => vec![
            // The late answer of an earlier call first.
            ControlMsg::MovedIn {
                call: call.wrapping_add(100),
                outcome: MoveOutcome::NeedsConfirm("old".into()),
            },
            ControlMsg::MovedIn {
                call: *call,
                outcome: MoveOutcome::Done {
                    session: SessionId(1),
                    name: "ma\x07in".into(),
                    tabs: vec![TabId(20)],
                    panes: vec![PaneId(21)],
                    source_ended: true,
                },
            },
        ],
        ControlMsg::RaiseView { call, token, .. } => vec![ControlMsg::RaiseDone {
            call: *call,
            sent: token.is_none(),
        }],
        _ => Vec::new(),
    });
    let o = c
        .move_in(MoveInto::Session(SessionId(1)), a_tab(), true, true)
        .expect("moved");
    assert_eq!(
        o,
        MoveOutcome::Done {
            session: SessionId(1),
            name: "main".into(),
            tabs: vec![TabId(20)],
            panes: vec![PaneId(21)],
            source_ended: true,
        }
    );
    // A token that is not printable ASCII is left out, not sent.
    assert!(
        c.raise_view(
            SessionId(1),
            ClientId(2),
            Some("bad\ntoken".into()),
            Some((TabId(1), PaneId(2)))
        )
        .expect("answered")
    );
    drop(c);
    let seen = h.join().unwrap();
    assert!(seen.iter().any(|m| matches!(
        m,
        ControlMsg::MoveIn {
            into: MoveInto::Session(SessionId(1)),
            confirmed: true,
            ..
        }
    )));
    assert!(seen.iter().any(|m| matches!(
        m,
        ControlMsg::RaiseView {
            token: None,
            focus: Some((TabId(1), PaneId(2))),
            ..
        }
    )));
}

/// Broken, this shows a pane asked in as a tab of its own of a daemon
/// that moves between sessions but does not know that kind of move (it
/// would refuse the request as malformed), or not asked of one that does.
#[test]
fn a_pane_as_a_tab_is_asked_only_of_a_daemon_with_pane_moves() {
    let as_tab = MoveWhat::PaneAsTab {
        session: SessionId(2),
        pane: PaneId(21),
    };
    let (mut c, h) = serving(features::OFFERED & !features::PANE_MOVES, |_| Vec::new());
    match c.move_in(MoveInto::Session(SessionId(1)), as_tab, true, false) {
        Err(ClientError::Unsupported(m)) => assert_eq!(m, NO_PANE_MOVES),
        other => panic!("{other:?}"),
    }
    drop(c);
    assert!(!h.join().unwrap().iter().any(is_new_kind));
    let (mut c, h) = serving(features::OFFERED, |m| match m {
        ControlMsg::MoveIn { call, .. } => vec![ControlMsg::MovedIn {
            call: *call,
            outcome: MoveOutcome::Done {
                session: SessionId(1),
                name: "main".into(),
                tabs: vec![TabId(30)],
                panes: vec![PaneId(21)],
                source_ended: false,
            },
        }],
        _ => Vec::new(),
    });
    let o = c
        .move_in(MoveInto::Session(SessionId(1)), as_tab, true, false)
        .expect("moved");
    assert!(matches!(o, MoveOutcome::Done { ref tabs, .. } if *tabs == vec![TabId(30)]));
    drop(c);
    assert!(h.join().unwrap().iter().any(|m| matches!(
        m,
        ControlMsg::MoveIn {
            what: MoveWhat::PaneAsTab { .. },
            ..
        }
    )));
}

/// Broken, this shows a window's tab with its place sent into another
/// session through a daemon that moves between sessions but not to a
/// place (it would refuse the request as malformed), or not sent, or sent
/// without its place, through one that does.
#[test]
fn a_windows_tab_at_a_place_goes_only_to_a_daemon_with_pane_moves() {
    let at = MoveWhat::TabAt {
        session: SessionId(1),
        tab: TabId(20),
        index: 2,
    };
    let (link, mut d, _w) = attach(
        features::OFFERED & !features::PANE_MOVES,
        doc(1, 2),
        Role::ReadWrite,
    );
    let mut seen = Vec::new();
    wait_for(&link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::Layout(_))
    });
    assert_eq!(
        link.move_to(SessionId(9), at, true, false),
        Err(CallRefused::Unsupported)
    );
    assert_eq!(sent(&mut d, is_new_kind), None);
    let (link, mut d, _w) = attach(features::OFFERED, doc(1, 2), Role::ReadWrite);
    let mut seen = Vec::new();
    wait_for(&link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::Layout(_))
    });
    let call = link.move_to(SessionId(9), at, true, false).expect("sent");
    let m = d
        .recv_control(T, |c| matches!(c, ControlMsg::MoveIn { .. }))
        .expect("a MoveIn");
    assert_eq!(
        m,
        ControlMsg::MoveIn {
            call,
            into: MoveInto::Session(SessionId(9)),
            what: at,
            select: true,
            confirmed: false,
        }
    );
}

/// Broken, this shows a tab with its place asked of a daemon that moves
/// between sessions but does not know that kind of move (it would refuse
/// the request as malformed), or not asked of one that does, or its place
/// lost on the way.
#[test]
fn a_tab_at_a_place_is_asked_only_of_a_daemon_with_pane_moves() {
    let at = MoveWhat::TabAt {
        session: SessionId(2),
        tab: TabId(5),
        index: 1,
    };
    let (mut c, h) = serving(features::OFFERED & !features::PANE_MOVES, |_| Vec::new());
    match c.move_in(MoveInto::Session(SessionId(1)), at, true, false) {
        Err(ClientError::Unsupported(m)) => assert_eq!(m, NO_PANE_MOVES),
        other => panic!("{other:?}"),
    }
    drop(c);
    assert!(!h.join().unwrap().iter().any(is_new_kind));
    let (mut c, h) = serving(features::OFFERED, |m| match m {
        ControlMsg::MoveIn { call, .. } => vec![ControlMsg::MovedIn {
            call: *call,
            outcome: MoveOutcome::Done {
                session: SessionId(1),
                name: "main".into(),
                tabs: vec![TabId(5)],
                panes: vec![PaneId(21)],
                source_ended: false,
            },
        }],
        _ => Vec::new(),
    });
    let o = c
        .move_in(MoveInto::Session(SessionId(1)), at, true, false)
        .expect("moved");
    assert!(matches!(o, MoveOutcome::Done { ref tabs, .. } if *tabs == vec![TabId(5)]));
    drop(c);
    assert!(h.join().unwrap().iter().any(|m| matches!(
        m,
        ControlMsg::MoveIn {
            what: MoveWhat::TabAt { index: 1, .. },
            ..
        }
    )));
}

fn info(id: u64, name: &str) -> SessionInfo {
    SessionInfo {
        id: SessionId(id),
        name: name.into(),
        tabs: 1,
        panes: 1,
        cols: 80,
        rows: 24,
        policy: SizePolicy::default(),
        clients: 1,
        created_ms: 0,
        last_attached_ms: None,
        dormant: false,
        tmux: false,
        last_active_ms: None,
        running: false,
    }
}

/// Broken, this shows a session made while the others were being ended
/// ended too (a person would lose a session they never saw in the
/// question), a refusal reported as ended, a session that had ended
/// already reported as refused, or the pass stopping at a refusal.
#[test]
fn ending_every_session_leaves_one_that_appeared_meanwhile() {
    let lists = std::sync::atomic::AtomicUsize::new(0);
    let (mut c, h) = serving(features::OFFERED, move |m| match m {
        ControlMsg::ListSessions { .. } => {
            let n = lists.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let sessions = if n == 0 {
                vec![info(1, "a"), info(2, "b"), info(3, "c")]
            } else {
                // `b` was kept; `d` was made during the pass.
                vec![info(2, "b"), info(4, "d")]
            };
            vec![ControlMsg::SessionList { sessions }]
        }
        ControlMsg::KillSession {
            target: SessionTarget::Id(SessionId(1)),
        } => vec![ControlMsg::Done],
        ControlMsg::KillSession {
            target: SessionTarget::Id(SessionId(2)),
        } => vec![ControlMsg::Error {
            code: ErrorCode::Forbidden,
            message: "this device may not end \x1b]0;x\x07sessions".into(),
            about: ErrorAbout::Request,
        }],
        ControlMsg::KillSession { .. } => vec![ControlMsg::Error {
            code: ErrorCode::NotFound,
            message: "no such session".into(),
            about: ErrorAbout::Request,
        }],
        _ => Vec::new(),
    });
    let out = c.end_all().expect("ended");
    let names = |l: &[SessionInfo]| l.iter().map(|s| s.name.clone()).collect::<Vec<_>>();
    assert_eq!(names(&out.ended), ["a", "c"]);
    assert_eq!(out.refused.len(), 1);
    assert_eq!(out.refused[0].0.name, "b");
    assert!(!out.refused[0].1.contains('\x1b'));
    assert_eq!(names(&out.appeared), ["d"]);
    drop(c);
    let seen = h.join().unwrap();
    // Exactly the three listed sessions were asked to end, and never `d`.
    let killed: Vec<SessionTarget> = seen
        .iter()
        .filter_map(|m| match m {
            ControlMsg::KillSession { target } => Some(target.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        killed,
        [1, 2, 3].map(|i| SessionTarget::Id(SessionId(i))).to_vec()
    );
}

fn tree_pane(pane: u64, program: &str, running: Option<bool>) -> TreePane {
    TreePane {
        pane: PaneId(pane),
        title: String::new(),
        cwd: None,
        program: program.into(),
        cols: 80,
        rows: 24,
        focused: false,
        running,
        exited: false,
        command_since_ms: None,
    }
}

fn view(client: u64, kind: ClientKind, connected: bool) -> ShownView {
    ShownView {
        client: ClientId(client),
        kind,
        who: RosterWho::Owner,
        role: Role::ReadWrite,
        connected,
        process: None,
        window: None,
        raise: false,
    }
}

/// Broken, this shows the close question's list without the programs
/// that run (or with a shell that only waits listed as one), with a
/// program twice, without who shows a session from a daemon with the
/// feature, or with views made up for a daemon without it.
#[test]
fn the_summaries_carry_programs_and_who_shows_each_session() {
    let tree = || {
        let mut a = info(1, "work");
        a.running = true;
        a.clients = 2;
        TreeSession {
            info: a,
            tabs: vec![TreeTab {
                tab: TabId(1),
                name: None,
                active: true,
                panes: vec![
                    tree_pane(1, "vim", Some(true)),
                    tree_pane(2, "bash", Some(false)),
                    tree_pane(3, "vim", Some(true)),
                ],
            }],
            parked: vec![tree_pane(4, "make", Some(true))],
        }
    };
    let (mut c, _h) = serving(features::OFFERED, move |m| match m {
        ControlMsg::TreeRequest { .. } => vec![
            ControlMsg::SessionTree {
                sessions: vec![tree(), {
                    let mut idle = tree();
                    idle.info = info(2, "idle");
                    idle.tabs.clear();
                    idle.parked.clear();
                    idle
                }],
                truncated: false,
            },
            ControlMsg::SessionShown {
                sessions: vec![ShownSession {
                    session: SessionId(1),
                    views: vec![
                        view(5, ClientKind::Gui, true),
                        view(6, ClientKind::Tui, true),
                        view(7, ClientKind::Gui, true),
                        view(8, ClientKind::Mobile, false),
                    ],
                }],
            },
        ],
        _ => Vec::new(),
    });
    let rows = c.summaries().expect("summaries");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].info.name, "work");
    assert_eq!(rows[0].programs, ["vim", "make"]);
    assert_eq!(rows[0].views.as_ref().map(Vec::len), Some(4));
    assert_eq!(
        rows[0].kinds(),
        Some(vec![ClientKind::Gui, ClientKind::Tui])
    );
    // A session nobody shows has no view, which is not "not known".
    assert_eq!(rows[1].views, Some(Vec::new()));
    assert!(rows[1].programs.is_empty());

    // A daemon without the feature: no views at all, and nothing waited
    // for longer than the tree.
    let (mut c, _h) = serving(features::OFFERED & !features::SHOWN, move |m| match m {
        ControlMsg::TreeRequest { .. } => vec![ControlMsg::SessionTree {
            sessions: vec![tree()],
            truncated: false,
        }],
        _ => Vec::new(),
    });
    let started = std::time::Instant::now();
    let rows = c.summaries().expect("summaries");
    assert!(started.elapsed() < crabitty_session_client::SHOWN_WAIT);
    assert_eq!(rows[0].views, None);
    assert_eq!(rows[0].kinds(), None);
    assert_eq!(rows[0].programs, ["vim", "make"]);

    // A daemon without the overview: its list, without programs.
    let (mut c, _h) = serving(
        features::OFFERED & !features::OVERVIEW & !features::SHOWN,
        move |m| match m {
            ControlMsg::ListSessions { .. } => vec![ControlMsg::SessionList {
                sessions: vec![info(1, "work"), {
                    let mut d = info(2, "saved");
                    d.dormant = true;
                    d
                }],
            }],
            _ => Vec::new(),
        },
    );
    let rows = c.summaries().expect("summaries");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].info.name, "work");
    assert!(rows[0].programs.is_empty() && rows[0].views.is_none());
}
