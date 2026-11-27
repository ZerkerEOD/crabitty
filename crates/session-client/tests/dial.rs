//! `DialDialer` (supporter-services spec 6.5, 13.2) against a scripted
//! local daemon: the hello offering `DEVICES`, `Dial{target}`, `Dialed`
//! checked against the pinned key, then a fresh attach connection inside
//! the splice; the local daemon's refusals and errors; no byte after
//! `Dialed` lost; the time limit.

mod phase6_support;
mod support;

use std::time::Duration;

use crabitty_session_client::{Connection, DialDialer, DialError, Feature};
use crabitty_session_proto::msg::{
    ClientKind, ControlMsg, DialTarget, ErrorCode, RefuseReason, SessionInfo,
};
use crabitty_session_proto::{Decoder, Encoder, Limits, Message, features};
use crabitty_session_transport::{Endpoint, PeerKind, TransportError};
use phase6_support::{daemon_key, daemon_key_id, error, ticket, wire};
use support::{FakeDaemon, hello, pair, server_hello, timing};

const T: Duration = Duration::from_secs(5);

fn tls() -> DialTarget {
    DialTarget::Tls {
        addr: "100.64.0.1:7000".into(),
        daemon_key: daemon_key(),
    }
}

fn broker() -> DialTarget {
    DialTarget::Broker {
        url: "https://broker.example/v1".into(),
        routing_id: [3; 16],
        daemon_key: daemon_key(),
        ticket: ticket(),
    }
}

fn dialer(target: DialTarget) -> DialDialer {
    DialDialer {
        local: Endpoint {
            path: "/nonexistent/sessiond.sock".into(),
        },
        target,
    }
}

/// The local daemon's side of the preamble up to the `Dial`: checks the
/// hello (DEVICES only, a control client), grants `granted`, returns the
/// target asked for.
fn local_hello(d: &mut FakeDaemon, granted: u64) -> Option<DialTarget> {
    let h = d.recv(T).expect("a ClientHello");
    let Message::Control(ControlMsg::ClientHello {
        features: offered,
        client_kind,
        ..
    }) = h
    else {
        panic!("{h:?}");
    };
    assert_eq!(
        offered,
        features::DEVICES,
        "the preamble offers DEVICES only"
    );
    assert_eq!(client_kind, ClientKind::Ctl);
    let mut sh = server_hello(granted & offered, 1);
    if let ControlMsg::ServerHello { max_frame, .. } = &mut sh {
        *max_frame = crabitty_session_proto::MIN_MAX_FRAME;
    }
    d.control(sh);
    d.dec.set_features(granted & offered);
    d.enc = Encoder::new(crabitty_session_proto::MIN_MAX_FRAME, false);
    match d.recv(T)? {
        Message::Control(ControlMsg::Dial { target }) => Some(target),
        m => panic!("expected Dial, got {m:?}"),
    }
}

/// After `Dialed` the same stream is the remote daemon's: fresh codecs.
fn become_remote(d: &mut FakeDaemon) {
    d.dec = Decoder::new(Limits::default());
    d.enc = Encoder::new(crabitty_session_proto::DEFAULT_MAX_FRAME, false);
}

fn session() -> SessionInfo {
    SessionInfo {
        id: crabitty_session_proto::ids::SessionId(1),
        name: "remote".into(),
        tabs: 1,
        panes: 1,
        cols: 80,
        rows: 24,
        policy: crabitty_session_proto::intent::SizePolicy::Smallest,
        clients: 0,
        created_ms: 1,
        last_attached_ms: None,
        dormant: false,
        tmux: false,
        last_active_ms: None,
        running: false,
    }
}

/// The remote daemon behind the splice: a hello and one `ListSessions`.
fn remote(d: &mut FakeDaemon) {
    become_remote(d);
    d.accept(0);
    if d.recv_control(T, |c| matches!(c, ControlMsg::ListSessions { .. }))
        .is_some()
    {
        d.control(ControlMsg::SessionList {
            sessions: vec![session()],
        });
    }
}

fn dial_and_list(target: DialTarget, kind: PeerKind) {
    let (t, mut d) = pair();
    let want = target.clone();
    let h = std::thread::spawn(move || {
        assert_eq!(local_hello(&mut d, features::OFFERED), Some(want));
        d.control(ControlMsg::Dialed {
            daemon_key_id: daemon_key_id(),
        });
        remote(&mut d);
        d
    });
    let spliced = dialer(target).dial_through(t).expect("dialled");
    assert_eq!(spliced.peer().kind, kind);
    let mut c = Connection::open_with(spliced, hello(), timing()).expect("inner hello");
    assert_eq!(c.list(false).unwrap()[0].name, "remote");
    drop(c);
    let _ = h.join().unwrap();
}

#[test]
fn a_tls_target_is_dialled_and_the_attach_protocol_runs_inside() {
    dial_and_list(tls(), PeerKind::Tls);
}

#[test]
fn a_broker_target_is_dialled_and_the_attach_protocol_runs_inside() {
    dial_and_list(broker(), PeerKind::Broker);
}

#[test]
fn bytes_right_after_dialed_belong_to_the_splice() {
    let (t, mut d) = pair();
    let h = std::thread::spawn(move || {
        local_hello(&mut d, features::OFFERED).unwrap();
        // `Dialed` and the remote's hello in one write: the preamble must
        // leave the hello's bytes in the stream.
        let mut b = wire(&ControlMsg::Dialed {
            daemon_key_id: daemon_key_id(),
        });
        let mut e = Encoder::new(crabitty_session_proto::DEFAULT_MAX_FRAME, false);
        e.encode(&Message::Control(server_hello(0, 7)), &mut b)
            .unwrap();
        d.send_raw(&b);
        become_remote(&mut d);
        let h = d.recv(T).expect("the inner ClientHello");
        assert!(matches!(
            h,
            Message::Control(ControlMsg::ClientHello { .. })
        ));
        d
    });
    let spliced = dialer(tls()).dial_through(t).expect("dialled");
    let c = Connection::open_with(spliced, hello(), timing()).expect("inner hello");
    assert_eq!(c.server().daemon_epoch, 7);
    let _ = h.join().unwrap();
}

#[test]
fn pings_during_the_dial_are_answered() {
    let (t, mut d) = pair();
    let h = std::thread::spawn(move || {
        local_hello(&mut d, features::OFFERED).unwrap();
        d.control(ControlMsg::Ping { nonce: 42 });
        let p = d.recv_control(T, |c| matches!(c, ControlMsg::Pong { .. }));
        assert_eq!(p, Some(ControlMsg::Pong { nonce: 42 }));
        d.control(ControlMsg::Dialed {
            daemon_key_id: daemon_key_id(),
        });
        d
    });
    dialer(tls()).dial_through(t).expect("dialled");
    let _ = h.join().unwrap();
}

fn failing(
    target: DialTarget,
    script: impl FnOnce(&mut FakeDaemon) + Send + 'static,
    limit: Duration,
) -> (DialError, FakeDaemon) {
    let (t, mut d) = pair();
    let h = std::thread::spawn(move || {
        script(&mut d);
        d
    });
    let e = match dialer(target).dial_through_within(t, limit) {
        Err(e) => e,
        Ok(_) => panic!("the dial succeeded"),
    };
    let mut d = h.join().unwrap();
    assert!(d.closed_by_client(T), "the local connection is closed");
    (e, d)
}

#[test]
fn a_dial_refused_by_the_local_daemon_is_typed() {
    let (e, _) = failing(
        tls(),
        |d| {
            local_hello(d, features::OFFERED).unwrap();
            d.control(error(ErrorCode::Forbidden, "not on a network peer"));
        },
        T,
    );
    match &e {
        DialError::Daemon { code, message } => {
            assert_eq!(*code, ErrorCode::Forbidden);
            assert_eq!(message, "not on a network peer");
        }
        other => panic!("{other:?}"),
    }
    let t: TransportError = e.into();
    assert!(
        matches!(&t, TransportError::Io(io) if io.kind() == std::io::ErrorKind::PermissionDenied),
        "{t:?}"
    );
    let (e, _) = failing(
        tls(),
        |d| {
            local_hello(d, features::OFFERED).unwrap();
            d.control(error(ErrorCode::Limited, "16 dialled connections"));
        },
        T,
    );
    assert!(matches!(
        e,
        DialError::Daemon {
            code: ErrorCode::Limited,
            ..
        }
    ));
}

#[test]
fn a_local_daemon_without_devices_cannot_dial() {
    let (e, _) = failing(
        tls(),
        |d| {
            let _ = d.recv(T);
            let mut sh = server_hello(0, 1);
            if let ControlMsg::ServerHello { max_frame, .. } = &mut sh {
                *max_frame = crabitty_session_proto::MIN_MAX_FRAME;
            }
            d.control(sh);
        },
        T,
    );
    assert!(
        matches!(e, DialError::Unsupported(Feature::Devices)),
        "{e:?}"
    );
}

#[test]
fn a_refused_hello_is_typed() {
    let (e, _) = failing(
        tls(),
        |d| {
            let _ = d.recv(T);
            d.control(ControlMsg::Refused {
                reason: RefuseReason::ShuttingDown,
                daemon_versions: [1, 1],
                message: "bye\u{1b}".into(),
            });
        },
        T,
    );
    assert!(
        matches!(&e, DialError::Refused { reason: RefuseReason::ShuttingDown, message } if message == "bye"),
        "{e:?}"
    );
}

#[test]
fn dialed_naming_another_key_fails() {
    let (e, _) = failing(
        broker(),
        |d| {
            local_hello(d, features::OFFERED).unwrap();
            d.control(ControlMsg::Dialed {
                daemon_key_id: [0; 16],
            });
        },
        T,
    );
    assert!(matches!(e, DialError::KeyMismatch), "{e:?}");
}

#[test]
fn a_reply_of_another_request_breaks_the_preamble() {
    let (e, _) = failing(
        tls(),
        |d| {
            local_hello(d, features::OFFERED).unwrap();
            d.control(ControlMsg::Done);
        },
        T,
    );
    assert!(matches!(e, DialError::Protocol(_)), "{e:?}");
}

#[test]
fn a_frame_over_the_negotiated_cap_breaks_the_preamble() {
    let (e, _) = failing(
        tls(),
        |d| {
            local_hello(d, features::OFFERED).unwrap();
            let h = crabitty_session_proto::FrameHeader {
                len: (64 << 10) + 1,
                lane: crabitty_session_proto::Lane::Control,
                kind: support::raw_control(&ControlMsg::Done).0,
                flags: 0,
            };
            d.send_raw(&h.to_bytes());
        },
        T,
    );
    assert!(matches!(e, DialError::Protocol(_)), "{e:?}");
}

#[test]
fn a_silent_local_daemon_runs_into_the_time_limit() {
    let (e, _) = failing(
        tls(),
        |d| {
            local_hello(d, features::OFFERED).unwrap();
            std::thread::sleep(Duration::from_millis(400));
        },
        Duration::from_millis(200),
    );
    assert!(matches!(e, DialError::Timeout), "{e:?}");
}

#[test]
fn a_target_over_its_caps_is_refused_before_a_byte_is_sent() {
    let (t, mut d) = pair();
    let e = match dialer(DialTarget::Tls {
        addr: "a".repeat(256),
        daemon_key: daemon_key(),
    })
    .dial_through(t)
    {
        Err(e) => e,
        Ok(_) => panic!("dialled"),
    };
    assert!(matches!(e, DialError::Protocol(_)), "{e:?}");
    assert!(d.recv(Duration::from_millis(200)).is_none(), "nothing sent");
    let e = match dialer(DialTarget::Broker {
        url: "https://b".into(),
        routing_id: [0; 16],
        daemon_key: daemon_key(),
        ticket: vec![1; 105],
    })
    .dial_through(pair().0)
    {
        Err(e) => e,
        Ok(_) => panic!("dialled"),
    };
    assert!(matches!(e, DialError::Protocol(_)), "{e:?}");
}

#[test]
fn no_local_daemon_is_not_running() {
    let e = match crabitty_session_client::Dialer::dial(&dialer(tls())) {
        Err(e) => e,
        Ok(_) => panic!("dialled"),
    };
    assert!(
        matches!(
            e,
            TransportError::NotRunning | TransportError::Io(_) | TransportError::Unsafe(_)
        ),
        "{e:?}"
    );
}

/// The real local socket (Linux): `Dialer::dial` connects it, runs the
/// preamble, and the attach protocol runs inside.
#[cfg(unix)]
#[test]
fn dial_over_the_local_socket() {
    use crabitty_session_transport::Transport;
    use std::io::{Read, Write};
    use std::os::unix::fs::PermissionsExt;

    // A private directory with a short path (a socket path has at most
    // 108 bytes): the system's temporary directory, our own 0700
    // subdirectory as the runtime directory.
    let base = std::env::temp_dir().join(format!(
        "c6d-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
    ));
    std::fs::create_dir_all(&base).unwrap();
    std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700)).unwrap();
    let ep = Endpoint {
        path: base.join("r").join("s.sock"),
    };
    let mut listener = match crabitty_session_transport::Listener::bind(&ep) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("skipped: cannot bind a private socket here: {e}");
            return;
        }
    };
    let h = std::thread::spawn(move || {
        let mut s = listener.accept().expect("accept");
        let mut dec = Decoder::new(Limits::default());
        let mut enc = Encoder::new(crabitty_session_proto::DEFAULT_MAX_FRAME, false);
        fn recv(s: &mut Box<dyn Transport>, dec: &mut Decoder) -> Message {
            loop {
                if let Some(m) = dec.next().unwrap() {
                    return m;
                }
                let mut b = [0u8; 4096];
                let n = s.read(&mut b).unwrap();
                assert!(n > 0, "eof");
                dec.push(&b[..n]).unwrap();
            }
        }
        fn send(s: &mut Box<dyn Transport>, enc: &mut Encoder, m: ControlMsg) {
            let mut b = Vec::new();
            enc.encode(&Message::Control(m), &mut b).unwrap();
            s.write_all(&b).unwrap();
        }
        assert!(matches!(
            recv(&mut s, &mut dec),
            Message::Control(ControlMsg::ClientHello { .. })
        ));
        let mut sh = server_hello(features::DEVICES, 1);
        if let ControlMsg::ServerHello { max_frame, .. } = &mut sh {
            *max_frame = crabitty_session_proto::MIN_MAX_FRAME;
        }
        send(&mut s, &mut enc, sh);
        dec.set_features(features::DEVICES);
        enc = Encoder::new(crabitty_session_proto::MIN_MAX_FRAME, false);
        assert!(matches!(
            recv(&mut s, &mut dec),
            Message::Control(ControlMsg::Dial { .. })
        ));
        send(
            &mut s,
            &mut enc,
            ControlMsg::Dialed {
                daemon_key_id: daemon_key_id(),
            },
        );
        // The remote daemon.
        let mut dec = Decoder::new(Limits::default());
        let mut enc = Encoder::new(crabitty_session_proto::DEFAULT_MAX_FRAME, false);
        assert!(matches!(
            recv(&mut s, &mut dec),
            Message::Control(ControlMsg::ClientHello { .. })
        ));
        send(&mut s, &mut enc, server_hello(0, 9));
    });
    let d = std::sync::Arc::new(DialDialer {
        local: ep,
        target: tls(),
    });
    let c = Connection::dial(d, hello(), timing()).expect("dialled and greeted");
    assert_eq!(c.server().daemon_epoch, 9);
    h.join().unwrap();
    drop(c);
    let _ = std::fs::remove_dir_all(&base);
}
