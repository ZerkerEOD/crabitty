//! Keepalive, `transport.lost`/`transport.restored`, reconnect with
//! backoff and resume (spec 6.10, 6.11).

mod support;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crabitty_core::session::{ConnectionState, SessionLink, SessionUpdate};
use crabitty_session_client::Timing;
use crabitty_session_proto::ids::{ClientId, PaneId, SessionId};
use crabitty_session_proto::msg::{
    ByeReason, ControlMsg, ErrorAbout, ErrorCode, Role, SessionTarget,
};
use crabitty_session_proto::{Message, features};
use support::{
    EPOCH, EventLog, FakeDaemon, QueueDialer, attach_with, doc, pair, server_hello, timing,
    wait_for,
};

const T: Duration = Duration::from_secs(5);

fn quick() -> Timing {
    let mut t = timing();
    t.lost_after = Duration::from_millis(600);
    t
}

struct Setup {
    link: crabitty_session_client::AttachedSession,
    d: FakeDaemon,
    dialer: Arc<QueueDialer>,
    events: Arc<EventLog>,
}

fn setup(f: u64, t: Timing) -> Setup {
    let dialer = Arc::new(QueueDialer::default());
    let events = Arc::new(EventLog::default());
    let (dd, ee) = (dialer.clone(), events.clone());
    let (link, d, _w) = attach_with(f, doc(3, 2), Role::ReadWrite, t, move |c| {
        c.set_dialer(dd);
        c.set_transport_events(ee);
    });
    Setup {
        link,
        d,
        dialer,
        events,
    }
}

/// Queues a new transport on the dialer and returns its daemon end.
fn next_daemon(dialer: &QueueDialer) -> FakeDaemon {
    let (t, d) = pair();
    dialer.queue.lock().unwrap().push_back(t);
    d
}

#[test]
fn a_dropped_transport_reconnects_and_resumes() {
    let s = setup(features::INPUT_ACKS, quick());
    let mut seen = Vec::new();
    wait_for(&s.link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::Layout(_))
    });
    let mut d2 = next_daemon(&s.dialer);
    s.d.close();
    wait_for(&s.link, &mut seen, T, |u| {
        matches!(
            u,
            SessionUpdate::Connection(ConnectionState::Reconnecting { .. })
        )
    });
    // The new connection: a resuming hello, then Attach with Resume.
    let hello = d2.accept(features::INPUT_ACKS);
    assert!(matches!(
        hello,
        ControlMsg::ClientHello { resume: true, .. }
    ));
    let m = d2
        .recv_control(T, |c| matches!(c, ControlMsg::Attach { .. }))
        .unwrap();
    let ControlMsg::Attach { target, params } = m else {
        unreachable!()
    };
    assert_eq!(target, SessionTarget::Id(SessionId(1)));
    let r = params.resume.expect("a resume");
    assert_eq!(r.daemon_epoch, EPOCH);
    assert_eq!(r.client, ClientId(5));
    assert_ne!(params.resume_token, [0; 16]);
    // The layout is resent in full; the same revision is not posted again,
    // a newer one is.
    d2.attached(doc(3, 2), true);
    seen.clear();
    wait_for(&s.link, &mut seen, T, |u| {
        matches!(
            u,
            SessionUpdate::Connection(ConnectionState::Connected { .. })
        )
    });
    d2.control(ControlMsg::LayoutUpdate { doc: doc(4, 2) });
    seen.clear();
    wait_for(
        &s.link,
        &mut seen,
        T,
        |u| matches!(u, SessionUpdate::Layout(v) if v.rev == 4),
    );
    assert!(support::eventually(T, || {
        s.events.events.lock().unwrap().as_slice() == ["lost local prod1", "restored"]
    }));
    assert_eq!(s.link.info().alias.as_deref(), Some("prod1"));
    // The same process ids after the resume: the facts map to the same
    // panes as before.
    assert!(matches!(
        s.link.info().state,
        ConnectionState::Connected { .. }
    ));
}

#[test]
fn the_same_resume_token_is_used_on_every_reconnect() {
    let (t, mut d) = pair();
    let h = std::thread::spawn(move || {
        d.accept(0);
        let p = d.expect_attach();
        d.attached(doc(1, 1), false);
        (d, p)
    });
    let dialer = Arc::new(QueueDialer::default());
    let mut c =
        crabitty_session_client::Connection::open_with(t, support::hello(), quick()).unwrap();
    c.set_dialer(dialer.clone());
    let link = c
        .attach(
            support::attach_request(Role::ReadWrite),
            Arc::new(support::TestWaker::default()),
        )
        .unwrap();
    let (d, p1) = h.join().unwrap();
    let mut d2 = next_daemon(&dialer);
    d.close();
    d2.accept(0);
    let p2 = d2.expect_attach();
    assert_eq!(p1.resume_token, p2.resume_token);
    drop(link);
}

#[test]
fn silence_past_lost_after_raises_transport_lost() {
    let s = setup(0, quick());
    // The daemon never answers (no Pong, nothing): lost after 600 ms.
    let start = Instant::now();
    let mut seen = Vec::new();
    wait_for(&s.link, &mut seen, T, |u| {
        matches!(
            u,
            SessionUpdate::Connection(ConnectionState::Reconnecting { .. })
        )
    });
    assert!(start.elapsed() >= Duration::from_millis(500));
    assert!(support::eventually(T, || {
        s.events.events.lock().unwrap().first().map(String::as_str) == Some("lost local prod1")
    }));
    // The client pinged before giving up and closed the old transport.
    let mut d = s.d;
    assert!(
        d.recv_control(T, |c| matches!(c, ControlMsg::Ping { .. }))
            .is_some()
    );
    assert!(d.closed_by_client(T));
}

#[test]
fn reconnect_backs_off_while_dialing_fails() {
    let s = setup(0, quick());
    s.d.close();
    let mut seen = Vec::new();
    // backoff 50 ms doubling to 400 ms: about 6 attempts in 1.5 s.
    std::thread::sleep(Duration::from_millis(1500));
    seen.extend(s.link.take_updates());
    let dials = s.dialer.dials.load(Ordering::SeqCst);
    assert!((3..=12).contains(&dials), "{dials} dials");
    let delays: Vec<u64> = seen
        .iter()
        .filter_map(|u| match u {
            SessionUpdate::Connection(ConnectionState::Reconnecting {
                next_attempt_ms, ..
            }) => Some(*next_attempt_ms),
            _ => None,
        })
        .collect();
    assert_eq!(delays.first(), Some(&50));
    assert!(delays.windows(2).all(|w| w[1] >= w[0]));
    assert!(delays.iter().all(|d| *d <= 400));
    assert!(delays.contains(&400));
    // A detach while reconnecting closes the link.
    s.link.detach();
    wait_for(&s.link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::Connection(ConnectionState::Closed(_)))
    });
    let n = s.dialer.dials.load(Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        s.dialer.dials.load(Ordering::SeqCst),
        n,
        "no dial after close"
    );
}

#[test]
fn without_a_dialer_a_lost_transport_closes_the_link() {
    let events = Arc::new(EventLog::default());
    let ee = events.clone();
    let (link, d, _w) = attach_with(0, doc(1, 1), Role::ReadWrite, quick(), move |c| {
        c.set_transport_events(ee);
    });
    d.close();
    let mut seen = Vec::new();
    wait_for(
        &link,
        &mut seen,
        T,
        |u| matches!(u, SessionUpdate::Connection(ConnectionState::Closed(t)) if t.contains("lost")),
    );
    assert_eq!(events.events.lock().unwrap().as_slice(), ["lost local -"]);
}

#[test]
fn unacknowledged_input_is_reported_while_reconnecting() {
    let s = setup(features::INPUT_ACKS, quick());
    let mut seen = Vec::new();
    wait_for(&s.link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::Layout(_))
    });
    let pane = seen
        .iter()
        .find_map(|u| match u {
            SessionUpdate::Layout(v) => Some(v.layout.pane_ids()[0]),
            _ => None,
        })
        .unwrap();
    let mut d = s.d;
    // A snapshot and output acknowledging input 1; input 2 stays unacked.
    let sink = s.link.input_sink(pane).unwrap();
    sink.send(b"abc".to_vec());
    sink.send(b"defgh".to_vec());
    let mut n = 0;
    while n < 2 {
        if let Some(Message::Input(_)) = d.recv(T) {
            n += 1;
        }
    }
    d.send(support::snapshot(
        PaneId(100),
        crabitty_session_proto::ids::Instance(1),
        0,
    ));
    d.send(support::output(
        PaneId(100),
        crabitty_session_proto::ids::Instance(1),
        0,
        b"x",
        1,
    ));
    // Let the output be applied before the loss.
    assert!(
        d.recv_control(T, |c| matches!(c, ControlMsg::Ack { .. }))
            .is_some()
    );
    d.close();
    seen.clear();
    wait_for(&s.link, &mut seen, T, |u| {
        matches!(
            u,
            SessionUpdate::Connection(ConnectionState::Reconnecting {
                unacked_input: 5,
                ..
            })
        )
    });
    // Input while reconnecting is dropped, never queued for later.
    sink.send(b"lost".to_vec());
    assert!(support::eventually(T, || s.link.stats().input_dropped == 1));
}

#[test]
fn a_new_daemon_epoch_starts_over_without_resume() {
    let s = setup(0, quick());
    let mut seen = Vec::new();
    wait_for(&s.link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::Layout(_))
    });
    let old = seen
        .iter()
        .find_map(|u| match u {
            SessionUpdate::Layout(v) => Some(v.layout.pane_ids()),
            _ => None,
        })
        .unwrap();
    let mut d2 = next_daemon(&s.dialer);
    s.d.close();
    // A restarted daemon: another epoch.
    let hello = d2.recv(T).unwrap();
    assert!(matches!(
        hello,
        Message::Control(ControlMsg::ClientHello { .. })
    ));
    d2.control(server_hello(0, EPOCH + 1));
    let p = d2.expect_attach();
    assert!(p.resume.is_none(), "no resume across daemon lives");
    // The same revision number is a new document in a new epoch.
    d2.attached(doc(3, 2), false);
    seen.clear();
    wait_for(
        &s.link,
        &mut seen,
        T,
        |u| matches!(u, SessionUpdate::Layout(v) if v.rev == 3),
    );
    let gone = seen
        .iter()
        .filter(|u| matches!(u, SessionUpdate::PaneGone { .. }))
        .count();
    assert_eq!(gone, 2);
    let new = seen
        .iter()
        .find_map(|u| match u {
            SessionUpdate::Layout(v) => Some(v.layout.pane_ids()),
            _ => None,
        })
        .unwrap();
    assert!(new.iter().all(|p| !old.contains(p)), "fresh ids");
}

#[test]
fn a_session_gone_while_away_closes() {
    let s = setup(0, quick());
    let mut d2 = next_daemon(&s.dialer);
    s.d.close();
    d2.accept(0);
    d2.expect_attach();
    d2.control(ControlMsg::Error {
        code: ErrorCode::NotFound,
        message: "no such session".into(),
        about: ErrorAbout::Request,
    });
    let mut seen = Vec::new();
    wait_for(
        &s.link,
        &mut seen,
        T,
        |u| matches!(u, SessionUpdate::Connection(ConnectionState::Closed(t)) if t == "the session ended"),
    );
}

#[test]
fn an_upgrade_bye_resumes_at_once() {
    let s = setup(0, quick());
    let mut d = s.d;
    let mut d2 = next_daemon(&s.dialer);
    d.control(ControlMsg::Bye {
        reason: ByeReason::Upgrade,
    });
    d2.accept(0);
    let p = d2.expect_attach();
    assert!(p.resume.is_some());
    d2.attached(doc(3, 2), true);
    let mut seen = Vec::new();
    wait_for(&s.link, &mut seen, T, |u| {
        matches!(
            u,
            SessionUpdate::Connection(ConnectionState::Connected { .. })
        )
    });
}

/// A daemon that took over (the same epoch) and counts its revisions anew:
/// the reattach document is below the last one used. It is used, and so is
/// every document after it. Before, the window kept the layout from before
/// the upgrade and dropped each of them as stale: no tab could be selected
/// or opened in it (2026-12-20).
#[test]
fn a_reattach_document_below_the_last_one_used_is_the_daemons_word() {
    let s = setup(0, quick());
    let mut seen = Vec::new();
    wait_for(
        &s.link,
        &mut seen,
        T,
        |u| matches!(u, SessionUpdate::Layout(v) if v.rev == 3),
    );
    let mut d = s.d;
    let mut d2 = next_daemon(&s.dialer);
    d.control(ControlMsg::Bye {
        reason: ByeReason::Upgrade,
    });
    d2.accept(0);
    let p = d2.expect_attach();
    assert!(p.resume.is_some());
    d2.attached(doc(1, 2), true);
    seen.clear();
    wait_for(
        &s.link,
        &mut seen,
        T,
        |u| matches!(u, SessionUpdate::Layout(v) if v.rev == 1),
    );
    d2.control(ControlMsg::LayoutUpdate { doc: doc(2, 2) });
    seen.clear();
    wait_for(
        &s.link,
        &mut seen,
        T,
        |u| matches!(u, SessionUpdate::Layout(v) if v.rev == 2),
    );
}

#[test]
fn a_refused_reconnect_for_version_closes_and_shutting_down_retries() {
    let s = setup(0, quick());
    let mut d2 = next_daemon(&s.dialer);
    s.d.close();
    d2.recv(T).unwrap();
    d2.control(ControlMsg::Refused {
        reason: crabitty_session_proto::msg::RefuseReason::ShuttingDown,
        daemon_versions: [1, 1],
        message: String::new(),
    });
    let mut d3 = next_daemon(&s.dialer);
    d3.recv(T).unwrap();
    d3.control(ControlMsg::Refused {
        reason: crabitty_session_proto::msg::RefuseReason::Version,
        daemon_versions: [2, 2],
        message: String::new(),
    });
    let mut seen = Vec::new();
    wait_for(
        &s.link,
        &mut seen,
        T,
        |u| matches!(u, SessionUpdate::Connection(ConnectionState::Closed(t)) if t.contains("version")),
    );
}

/// A reconnect refused `Forbidden` (a network daemon that no longer knows
/// this device's key) closes the link for good, and the link says why.
#[test]
fn a_reconnect_refused_forbidden_closes_and_names_the_reason() {
    let s = setup(0, quick());
    assert_eq!(s.link.refused(), None);
    let mut d2 = next_daemon(&s.dialer);
    s.d.close();
    d2.recv(T).unwrap();
    d2.control(ControlMsg::Refused {
        reason: crabitty_session_proto::msg::RefuseReason::Forbidden,
        daemon_versions: [1, 1],
        message: "not paired".into(),
    });
    let mut seen = Vec::new();
    wait_for(&s.link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::Connection(ConnectionState::Closed(_)))
    });
    assert_eq!(
        s.link.refused(),
        Some(crabitty_session_proto::msg::RefuseReason::Forbidden)
    );
}

/// The reader thread blocks in `read` on a silent daemon; detaching ends
/// it through the transport's shutdown handle (spec 26.2), so the daemon
/// sees the connection close.
#[test]
fn detach_ends_a_reader_blocked_in_read() {
    let (link, mut d, _w) = attach_with(0, doc(1, 1), Role::ReadWrite, quick(), |_| {});
    link.detach();
    assert!(d.closed_by_client(T));
}

/// A dialer of another account's sessions: the queue's transports, and
/// the account's name as `guest_of`.
struct GuestQueue(Arc<QueueDialer>);

impl crabitty_session_client::Dialer for GuestQueue {
    fn dial(
        &self,
    ) -> Result<
        Box<dyn crabitty_session_transport::Transport>,
        crabitty_session_transport::TransportError,
    > {
        crabitty_session_client::Dialer::dial(&*self.0)
    }
    fn guest_of(&self) -> Option<String> {
        Some("#1001".into())
    }
}

/// session-sharing: a link through a guest's dialer says whose session it
/// is, keeps saying so across a reconnect (through the same dialer, which
/// offers that service less than one's own), its
/// mirrors never touch the clipboard, and once the owner ends the access
/// (`Bye{Kicked}`) it closes without dialling again.
#[test]
fn a_guest_link_names_its_owner_and_does_not_come_back_after_a_kick() {
    let queue = Arc::new(QueueDialer::default());
    let q = queue.clone();
    let (link, d, _w) = support::attach_with(0, doc(3, 2), Role::ReadOnly, quick(), move |c| {
        assert_eq!(c.guest_of(), None);
        c.set_engine_config(crabitty_vt_core::Config::default());
        c.set_dialer(Arc::new(GuestQueue(q)));
        assert_eq!(c.guest_of().as_deref(), Some("#1001"));
        let deny = crabitty_vt_core::config::ClipboardAccess::Deny;
        assert_eq!(c.engine_config().clipboard.write, deny);
        assert_eq!(c.engine_config().clipboard.read, deny);
        c.set_engine_config(crabitty_vt_core::Config::default());
        assert_eq!(c.engine_config().clipboard.write, deny);
    });
    assert_eq!(link.guest_of().as_deref(), Some("#1001"));
    let mut seen = Vec::new();
    wait_for(&link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::Layout(_))
    });
    // Lost: the same dialer again, offering another account's service
    // only the guest features without images (set when the dialer was).
    let mut d2 = next_daemon(&queue);
    d.close();
    let ControlMsg::ClientHello {
        features: offered,
        resume,
        ..
    } = d2.accept(0)
    else {
        unreachable!()
    };
    assert!(resume);
    assert_eq!(offered & !crabitty_session_client::FOREIGN_OFFER, 0);
    assert_eq!(offered & crabitty_session_proto::features::IMAGES, 0);
    d2.expect_attach();
    d2.attached(doc(3, 2), true);
    wait_for(&link, &mut seen, T, |u| {
        matches!(
            u,
            SessionUpdate::Connection(ConnectionState::Connected { .. })
        )
    });
    assert_eq!(link.guest_of().as_deref(), Some("#1001"));
    let dials = queue.dials.load(Ordering::SeqCst);
    // The owner ends the access: reported, closed, never dialled again.
    d2.control(ControlMsg::Bye {
        reason: ByeReason::Kicked,
    });
    seen.clear();
    wait_for(&link, &mut seen, T, |u| {
        matches!(u, SessionUpdate::Connection(ConnectionState::Closed(_)))
    });
    assert!(
        seen.iter()
            .any(|u| matches!(u, SessionUpdate::Detached { by_other: true }))
    );
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(queue.dials.load(Ordering::SeqCst), dials);
    assert_eq!(link.guest_of().as_deref(), Some("#1001"));
}
