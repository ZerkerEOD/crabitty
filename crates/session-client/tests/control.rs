//! Control requests (spec 6.4): each request and its reply, `Error`
//! replies, and replies that break the protocol.

mod support;

use std::time::Duration;

use crabitty_session_client::{ClientError, Connection};
use crabitty_session_proto::ids::SessionId;
use crabitty_session_proto::intent::{Launch, SizePolicy};
use crabitty_session_proto::msg::{
    ControlMsg, ErrorAbout, ErrorCode, LogVerdict, RelayStatusReply, SessionInfo, SessionTarget,
    WatchRequest,
};
use crabitty_session_proto::{Message, features};
use support::{FakeDaemon, open_with, timing};

const T: Duration = Duration::from_secs(5);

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

fn session(name: &str) -> SessionInfo {
    SessionInfo {
        id: SessionId(3),
        name: name.into(),
        tabs: 1,
        panes: 2,
        cols: 80,
        rows: 24,
        policy: SizePolicy::Smallest,
        clients: 0,
        created_ms: 1,
        last_attached_ms: None,
        dormant: false,
        tmux: false,
        last_active_ms: None,
        running: false,
    }
}

#[test]
fn list_returns_sanitised_sessions() {
    let (mut c, _h) = serving(0, |m| {
        matches!(m, ControlMsg::ListSessions { dormant: true }).then(|| ControlMsg::SessionList {
            sessions: vec![session("work"), session("ev\x1bil")],
        })
    });
    let l = c.list(true).expect("list");
    assert_eq!(l.len(), 2);
    assert_eq!(l[0].name, "work");
    assert_eq!(l[1].name, "evil");
}

#[test]
fn every_request_gets_its_own_reply() {
    let (mut c, h) = serving(features::RELAY_WATCH, |m| {
        Some(match m {
            ControlMsg::KillSession { .. }
            | ControlMsg::RenameSession { .. }
            | ControlMsg::SetSizePolicy { .. }
            | ControlMsg::SecretSet { .. }
            | ControlMsg::TmuxAdopt { .. } => ControlMsg::Done,
            ControlMsg::NewSession { attach: None, .. } => ControlMsg::Created {
                session: SessionId(9),
                name: "0".into(),
            },
            // The daemon names the revived session (I2c: it was taken
            // for the reply of another request).
            ControlMsg::Resurrect { .. } => ControlMsg::Created {
                session: SessionId(3),
                name: "work".into(),
            },
            ControlMsg::IdentityRequest => ControlMsg::IdentityKey {
                key_id: [1; 16],
                public: vec![4; 65],
            },
            ControlMsg::HookCall { .. } => ControlMsg::HookReply {
                reply: Some(b"{}".to_vec()),
            },
            ControlMsg::RelayStatus => ControlMsg::RelayStatusReply(RelayStatusReply::default()),
            ControlMsg::VerifyLog => ControlMsg::LogVerdict(LogVerdict {
                ok: true,
                records: 3,
                checkpoints: 1,
                signed_checkpoints: 1,
                first_bad: None,
                message: "ok".into(),
            }),
            ControlMsg::ListProfiles => ControlMsg::Profiles {
                profiles: Vec::new(),
            },
            _ => return None,
        })
    });
    let t = || SessionTarget::Name("work".into());
    assert_eq!(
        c.control(ControlMsg::KillSession { target: t() }).unwrap(),
        ControlMsg::Done
    );
    assert_eq!(
        c.control(ControlMsg::RenameSession {
            target: t(),
            name: "w2".into()
        })
        .unwrap(),
        ControlMsg::Done
    );
    assert_eq!(
        c.control(ControlMsg::SetSizePolicy {
            target: t(),
            policy: SizePolicy::Largest
        })
        .unwrap(),
        ControlMsg::Done
    );
    assert!(matches!(
        c.control(ControlMsg::NewSession {
            name: None,
            launch: Launch::default(),
            size: None,
            attach: None
        })
        .unwrap(),
        ControlMsg::Created { .. }
    ));
    assert_eq!(
        c.control(ControlMsg::Resurrect { target: t() }).unwrap(),
        ControlMsg::Created {
            session: SessionId(3),
            name: "work".into()
        }
    );
    assert!(matches!(
        c.control(ControlMsg::IdentityRequest).unwrap(),
        ControlMsg::IdentityKey { .. }
    ));
    assert!(matches!(
        c.control(ControlMsg::HookCall {
            plugin: "p".into(),
            args: vec!["a".into()],
            payload: b"{}".to_vec(),
            pane: None
        })
        .unwrap(),
        ControlMsg::HookReply { .. }
    ));
    assert!(matches!(
        c.control(ControlMsg::RelayStatus).unwrap(),
        ControlMsg::RelayStatusReply(_)
    ));
    assert!(matches!(
        c.control(ControlMsg::VerifyLog).unwrap(),
        ControlMsg::LogVerdict(_)
    ));
    assert!(matches!(
        c.control(ControlMsg::ListProfiles).unwrap(),
        ControlMsg::Profiles { .. }
    ));
    assert_eq!(
        c.control(ControlMsg::SecretSet {
            name: "k".into(),
            value: b"v".to_vec()
        })
        .unwrap(),
        ControlMsg::Done
    );
    drop(c);
    assert_eq!(h.join().unwrap().len(), 11);
}

#[test]
fn an_error_reply_is_a_daemon_error_with_a_sanitised_message() {
    let (mut c, _h) = serving(0, |_| {
        Some(ControlMsg::Error {
            code: ErrorCode::NotFound,
            message: "no \x1b[31msuch\u{2066} session".into(),
            about: ErrorAbout::Request,
        })
    });
    match c.control(ControlMsg::KillSession {
        target: SessionTarget::MostRecent,
    }) {
        Err(ClientError::Daemon { code, message }) => {
            assert_eq!(code, ErrorCode::NotFound);
            assert_eq!(message, "no [31msuch session");
        }
        r => panic!("{r:?}"),
    }
}

#[test]
fn a_reply_of_another_request_closes() {
    let (c, h) = open_with(timing(), |mut d| {
        d.accept(0);
        d.recv(T);
        d.control(ControlMsg::Done); // `ListSessions` expects `SessionList`
        d.closed_by_client(T)
    });
    let mut c = c.unwrap();
    assert!(matches!(c.list(false), Err(ClientError::Protocol(_))));
    assert!(h.join().unwrap());
    // The connection is unusable afterwards.
    assert!(c.list(false).is_err());
}

#[test]
fn unsolicited_messages_and_pings_are_skipped_while_waiting() {
    let (c, h) = open_with(timing(), |mut d| {
        d.accept(features::EVENTS);
        d.recv(T);
        d.control(ControlMsg::Ping { nonce: 77 });
        d.control(ControlMsg::EventNotice { json: "{}".into() });
        d.control(ControlMsg::Done);
        d.recv_control(T, |c| matches!(c, ControlMsg::Pong { .. }))
    });
    let mut c = c.unwrap();
    assert_eq!(
        c.control(ControlMsg::KillServer { confirm: true }).unwrap(),
        ControlMsg::Done
    );
    assert_eq!(h.join().unwrap(), Some(ControlMsg::Pong { nonce: 77 }));
}

#[test]
fn not_a_request_and_unnegotiated_requests_are_refused_without_sending() {
    let (mut c, h) = serving(0, |_| None);
    for m in [
        ControlMsg::Ping { nonce: 1 },
        ControlMsg::Detach,
        ControlMsg::Attach {
            target: SessionTarget::MostRecent,
            params: support::params(crabitty_session_proto::msg::Role::ReadWrite),
        },
    ] {
        assert!(matches!(c.control(m), Err(ClientError::Unsupported(_))));
    }
    let w = ControlMsg::WatchRequest(WatchRequest {
        device_key: vec![4; 65],
        watcher_label: "laptop".into(),
    });
    assert!(matches!(c.control(w), Err(ClientError::Unsupported(_))));
    assert!(c.subscribe_events(vec!["bell".into()]).is_err());
    drop(c);
    assert!(h.join().unwrap().is_empty());
}

#[test]
fn a_request_without_a_reply_times_out() {
    let mut t = timing();
    t.request = Duration::from_millis(200);
    let (c, _h) = open_with(t, |mut d| {
        d.accept(0);
        d.closed_by_client(Duration::from_secs(5))
    });
    let mut c = c.unwrap();
    assert!(matches!(c.list(false), Err(ClientError::Timeout)));
}

#[test]
fn events_are_received_after_subscribing() {
    let (c, h) = open_with(timing(), |mut d| {
        d.accept(features::EVENTS);
        let s = d.recv_control(T, |c| matches!(c, ControlMsg::EventsSubscribe { .. }));
        d.control(ControlMsg::EventNotice {
            json: r#"{"v":1}"#.into(),
        });
        s
    });
    let mut c = c.unwrap();
    c.subscribe_events(vec!["bell".into()]).unwrap();
    assert_eq!(c.next_event(T).unwrap().as_deref(), Some(r#"{"v":1}"#));
    assert_eq!(
        h.join().unwrap(),
        Some(ControlMsg::EventsSubscribe {
            filter: vec!["bell".into()]
        })
    );
    assert_eq!(c.next_event(Duration::from_millis(50)).unwrap(), None);
}

#[test]
fn watching_events_waits_for_the_answer_and_keeps_the_connection_usable() {
    let (mut c, h) = serving(features::EVENTS, |m| match m {
        ControlMsg::EventsSubscribe { .. } => Some(ControlMsg::Done),
        ControlMsg::ListSessions { .. } => Some(ControlMsg::SessionList { sessions: vec![] }),
        _ => None,
    });
    c.watch_events(vec!["device.paired".into()]).unwrap();
    // The `Done` was consumed: the next request gets its own reply.
    assert!(c.list(false).unwrap().is_empty());
    drop(c);
    let seen = h.join().unwrap();
    assert_eq!(
        seen[0],
        ControlMsg::EventsSubscribe {
            filter: vec!["device.paired".into()]
        }
    );
}

#[test]
fn watching_events_reports_the_daemons_refusal() {
    let (mut c, _h) = serving(features::EVENTS, |_| {
        Some(ControlMsg::Error {
            code: ErrorCode::Unsupported,
            message: "this daemon runs no event bus".into(),
            about: ErrorAbout::Request,
        })
    });
    assert!(matches!(
        c.watch_events(vec!["device.paired".into()]),
        Err(ClientError::Daemon {
            code: ErrorCode::Unsupported,
            ..
        })
    ));
    // Without the feature nothing is sent.
    let (mut c, h) = serving(0, |_| None);
    assert!(matches!(
        c.watch_events(vec!["device.paired".into()]),
        Err(ClientError::Unsupported(_))
    ));
    drop(c);
    assert!(h.join().unwrap().is_empty());
}
