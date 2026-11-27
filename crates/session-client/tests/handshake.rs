//! The hello exchange (spec 6.3) and every refusal, against a scripted
//! fake daemon.

mod support;

use std::time::Duration;

use crabitty_session_client::{ClientError, Connection, HelloOptions};
use crabitty_session_proto::msg::{ClientKind, ControlMsg, RefuseReason};
use crabitty_session_proto::{FLAG_ZSTD, Lane, features};
use support::{EPOCH, frame, open_with, pair, raw_control, server_hello, timing};

const T: Duration = Duration::from_secs(5);

#[test]
fn the_hello_is_answered_and_features_are_the_intersection() {
    let (c, h) = open_with(timing(), |mut d| {
        let hello = d.accept(features::ZSTD | features::EVENTS | features::IMAGES);
        // The connection is usable after the hello.
        let req = d.recv_control(T, |c| matches!(c, ControlMsg::ListSessions { .. }));
        d.control(ControlMsg::SessionList {
            sessions: Vec::new(),
        });
        (hello, req)
    });
    let mut c = c.expect("hello");
    let s = c.server().clone();
    assert_eq!(s.daemon_epoch, EPOCH);
    assert_eq!(s.host_label, "testhost");
    assert_eq!(
        s.features,
        features::ZSTD | features::EVENTS | features::IMAGES
    );
    assert_eq!(c.list(false).expect("list"), Vec::new());
    let (hello, req) = h.join().unwrap();
    let ControlMsg::ClientHello {
        magic,
        versions,
        client_kind,
        features: f,
        conformance_rev,
        saved_state_versions,
        max_frame,
        resume,
        ..
    } = hello
    else {
        panic!()
    };
    assert_eq!(magic, crabitty_brand::SESSION_PROTO_MAGIC);
    assert_eq!(versions, [1, 1]);
    assert_eq!(client_kind, ClientKind::Test);
    assert_eq!(f, features::OFFERED);
    assert_eq!(conformance_rev, crabitty_vt_core::CONFORMANCE_REV);
    assert_eq!(saved_state_versions, vec![6, 5, 4]);
    assert_eq!(max_frame, 1 << 20);
    assert!(!resume);
    assert_eq!(req, Some(ControlMsg::ListSessions { dormant: false }));
}

#[test]
fn hostile_texts_in_the_hello_are_sanitised() {
    let (c, _h) = open_with(timing(), |mut d| {
        d.recv(T);
        let mut sh = server_hello(0, 1);
        if let ControlMsg::ServerHello { host_label, .. } = &mut sh {
            *host_label = "evil\x1b]0;x\x07\u{202E}host".into();
        }
        d.control(sh);
        d
    });
    assert_eq!(c.expect("hello").server().host_label, "evil]0;xhost");
}

#[test]
fn every_refusal_reason_fails_the_open_with_its_text() {
    for (reason, want) in [
        (RefuseReason::Version, "no common protocol version"),
        (RefuseReason::SavedState, "update this program"),
        (RefuseReason::Limit, "limit"),
        (RefuseReason::ShuttingDown, "shutting down"),
        (RefuseReason::Forbidden, "not allowed"),
    ] {
        let (c, h) = open_with(timing(), move |mut d| {
            d.recv(T);
            d.control(ControlMsg::Refused {
                reason,
                daemon_versions: [2, 3],
                message: "go \x07away".into(),
            });
            d.closed_by_client(T)
        });
        match c {
            Err(ClientError::Refused {
                reason: r,
                message: m,
            }) => {
                assert_eq!(r, reason);
                assert!(m.contains(want), "{m}");
                assert!(m.ends_with("go away"), "{m}");
            }
            r => panic!("{reason:?}: {r:?}"),
        }
        assert!(h.join().unwrap(), "the client closes after a refusal");
    }
}

#[test]
fn no_hello_within_the_timeout_closes() {
    let (c, h) = open_with(timing(), |mut d| {
        d.recv(T);
        d.closed_by_client(T)
    });
    assert!(matches!(c, Err(ClientError::Timeout)), "{c:?}");
    assert!(h.join().unwrap());
}

/// Each case: what the fake daemon sends instead of a valid hello.
fn refused_hello(bytes: Vec<u8>) {
    let (c, h) = open_with(timing(), move |mut d| {
        d.recv(T);
        d.send_raw(&bytes);
        d.closed_by_client(T)
    });
    assert!(matches!(c, Err(ClientError::Protocol(_))), "{c:?}");
    assert!(h.join().unwrap(), "the client closes the connection");
}

fn raw(c: &ControlMsg) -> Vec<u8> {
    let (kind, body) = raw_control(c);
    frame(Lane::Control, kind, 0, &body)
}

#[test]
fn a_message_before_the_hello_closes() {
    refused_hello(raw(&ControlMsg::Ping { nonce: 1 }));
    refused_hello(raw(&ControlMsg::Done));
}

#[test]
fn a_hello_naming_features_the_client_did_not_offer_closes() {
    let (t, mut d) = pair();
    let h = std::thread::spawn(move || {
        d.recv(T);
        d.control(server_hello(features::ZSTD | features::EVENTS, 1));
        d.closed_by_client(T)
    });
    let mut o = HelloOptions::new(ClientKind::Ctl, "0.0.0");
    o.features = features::ZSTD;
    let c = Connection::open_with(t, o, timing());
    assert!(matches!(c, Err(ClientError::Protocol(_))), "{c:?}");
    assert!(h.join().unwrap());
}

#[test]
fn a_hello_with_a_larger_frame_than_offered_closes() {
    let (t, mut d) = pair();
    let h = std::thread::spawn(move || {
        d.recv(T);
        d.control(server_hello(0, 1)); // 1 MiB
        d.closed_by_client(T)
    });
    let mut o = HelloOptions::new(ClientKind::Ctl, "0.0.0");
    o.max_frame = 64 << 10;
    let c = Connection::open_with(t, o, timing());
    assert!(matches!(c, Err(ClientError::Protocol(_))), "{c:?}");
    assert!(h.join().unwrap());
}

#[test]
fn a_hello_with_another_version_or_saved_state_closes() {
    let mut sh = server_hello(0, 1);
    if let ControlMsg::ServerHello { version, .. } = &mut sh {
        *version = 2;
    }
    refused_hello(raw(&sh));
    let mut sh = server_hello(0, 1);
    if let ControlMsg::ServerHello {
        saved_state_version,
        ..
    } = &mut sh
    {
        *saved_state_version = 99;
    }
    refused_hello(raw(&sh));
    let mut sh = server_hello(0, 1);
    if let ControlMsg::ServerHello { max_frame, .. } = &mut sh {
        *max_frame = 1000; // under 64 KiB: the decoder refuses it
    }
    refused_hello(raw(&sh));
}

#[test]
fn a_hello_over_4_kib_closes() {
    // A valid-looking ServerHello padded past the 4 KiB hello cap.
    let mut sh = server_hello(0, 1);
    if let ControlMsg::ServerHello { app_version, .. } = &mut sh {
        *app_version = "v".repeat(5000);
    }
    refused_hello(raw(&sh));
}

#[test]
fn hello_strings_over_their_caps_close() {
    let mut sh = server_hello(0, 1);
    if let ControlMsg::ServerHello { host_label, .. } = &mut sh {
        *host_label = "h".repeat(256);
    }
    refused_hello(raw(&sh));
}

#[test]
fn a_compressed_frame_before_the_hello_closes() {
    let (kind, body) = raw_control(&server_hello(0, 1));
    let z = crabitty_session_proto::compress_body(&body);
    refused_hello(frame(Lane::Control, kind, FLAG_ZSTD, &z));
}

#[test]
fn garbage_and_trailing_bytes_close() {
    refused_hello(b"SSH-2.0-OpenSSH_9.9\r\n".to_vec());
    let (kind, mut body) = raw_control(&server_hello(0, 1));
    body.push(0);
    refused_hello(frame(Lane::Control, kind, 0, &body));
    // An unknown kind on the control lane.
    refused_hello(frame(Lane::Control, 0xEE, 0, &[0]));
}

#[test]
fn a_daemon_that_closes_during_the_hello_is_a_transport_error() {
    let (c, _h) = open_with(timing(), |mut d| {
        d.recv(T);
        d.close();
    });
    assert!(matches!(c, Err(ClientError::Transport(_))), "{c:?}");
}

/// A dialer whose transport has a prompt open until `answered` (an SSH
/// askpass prompt, spec 7.2).
struct Prompting {
    transport: std::sync::Mutex<Option<Box<dyn crabitty_session_transport::Transport>>>,
    answered: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl crabitty_session_client::Dialer for Prompting {
    fn dial(
        &self,
    ) -> Result<
        Box<dyn crabitty_session_transport::Transport>,
        crabitty_session_transport::TransportError,
    > {
        self.transport
            .lock()
            .unwrap()
            .take()
            .ok_or(crabitty_session_transport::TransportError::NotRunning)
    }
    fn awaiting_user(&self) -> bool {
        !self.answered.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// The hello timer does not expire while the user answers a prompt of the
/// transport: the daemon's hello arrives long after the timeout, once
/// the prompt is answered, and the connect succeeds; with the prompt
/// answered, the timer runs again.
#[test]
fn the_hello_timer_waits_for_a_prompt_of_the_transport() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let (t, mut d) = pair();
    let answered = Arc::new(AtomicBool::new(false));
    let dialer = Arc::new(Prompting {
        transport: std::sync::Mutex::new(Some(t)),
        answered: answered.clone(),
    });
    let a = answered.clone();
    let h = std::thread::spawn(move || {
        // `ssh` asks; the user takes four hello timeouts to answer.
        std::thread::sleep(timing().hello * 4);
        // The hello follows the answer (`ssh` authenticates first); the
        // flag drops only once the daemon has answered.
        d.accept(features::ZSTD);
        a.store(true, Ordering::SeqCst);
        d
    });
    let c = Connection::dial(dialer, support::hello(), timing());
    assert!(c.is_ok(), "{:?}", c.err());
    let _d = h.join().unwrap();

    // Answered and still no hello: the timeout applies again.
    let (t, d) = pair();
    let dialer = Arc::new(Prompting {
        transport: std::sync::Mutex::new(Some(t)),
        answered: Arc::new(AtomicBool::new(true)),
    });
    let started = std::time::Instant::now();
    let c = Connection::dial(dialer, support::hello(), timing());
    assert!(matches!(c, Err(ClientError::Timeout)), "{:?}", c.err());
    assert!(started.elapsed() < timing().hello * 3);
    drop(d);
}
