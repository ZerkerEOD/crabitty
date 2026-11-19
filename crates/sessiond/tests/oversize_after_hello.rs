//! Threat-model check 3 (hostile peer on the daemon's socket): a control
//! message larger than the negotiated `max_frame`, sent AFTER a good
//! hello, closes that connection with `Error{Protocol}` (spec 6.13) and
//! nothing else: the daemon keeps serving other clients. The connection is
//! a raw transport on the daemon's real socket (the daemon's own
//! connection code, `TestDaemon`), so the bytes are exactly the test's.

#![cfg(unix)]

mod support;

use std::io::{Read as _, Write as _};
use std::sync::mpsc;
use std::time::Instant;

use crabitty_session_proto::msg::{ClientKind, ControlMsg, ErrorCode, Message};
use crabitty_session_proto::{Decoder, Encoder, FrameHeader, Lane, Limits, kind_of};
use crabitty_session_transport::{Autostart, connect_local};
use crabitty_sessiond::testing::TestDaemon;

/// The `max_frame` this client offers (below the daemon's default, so the
/// negotiated value is this one).
const OFFERED_MAX_FRAME: u32 = 64 << 10;

fn hello() -> Message {
    Message::Control(ControlMsg::ClientHello {
        magic: crabitty_brand::SESSION_PROTO_MAGIC,
        versions: [1, 1],
        app_version: "test".into(),
        client_kind: ClientKind::Gui,
        features: 0,
        conformance_rev: crabitty_vt_core::CONFORMANCE_REV,
        saved_state_versions: vec![crabitty_vt_core::snapshot::SAVED_STATE_VERSION],
        max_frame: OFFERED_MAX_FRAME,
        resume: false,
    })
}

#[test]
fn an_oversize_control_message_after_the_hello_closes_only_that_connection() {
    let td = TestDaemon::start().expect("daemon");
    let mut reader = connect_local(&td.endpoint(), Autostart::Never).expect("connect");
    let mut t = reader.split_writer().expect("a writer");
    let mut out = Vec::new();
    Encoder::new(crabitty_session_proto::DEFAULT_MAX_FRAME, false)
        .encode(&hello(), &mut out)
        .unwrap();
    t.write_all(&out).unwrap();
    t.flush().unwrap();

    // Everything the daemon sends, decoded on a reader thread, until the
    // connection ends.
    let (tx, rx) = mpsc::channel::<Option<Message>>();
    std::thread::spawn(move || {
        let mut d = Decoder::new(Limits::default());
        let mut buf = vec![0u8; 64 << 10];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => {
                    let _ = tx.send(None);
                    return;
                }
                Ok(n) => {
                    if d.push(&buf[..n]).is_err() {
                        let _ = tx.send(None);
                        return;
                    }
                    while let Ok(Some(m)) = d.next() {
                        if tx.send(Some(m)).is_err() {
                            return;
                        }
                    }
                }
            }
        }
    });
    let until = Instant::now() + support::T;
    let next = || {
        rx.recv_timeout(until.saturating_duration_since(Instant::now()))
            .expect("the daemon answers within the deadline")
    };
    loop {
        match next() {
            Some(Message::Control(ControlMsg::ServerHello { .. })) => break,
            Some(_) => {}
            None => panic!("the connection ended before the server hello"),
        }
    }

    // A control frame one byte over the negotiated maximum (a `Ping`'s
    // kind), body included.
    let (_, kind, _) = kind_of(&Message::Control(ControlMsg::Ping { nonce: 1 }));
    let header = FrameHeader {
        len: OFFERED_MAX_FRAME + 1,
        lane: Lane::Control,
        kind,
        flags: 0,
    };
    t.write_all(&header.to_bytes()).unwrap();
    let _ = t.write_all(&vec![0u8; OFFERED_MAX_FRAME as usize + 1]);
    let _ = t.flush();

    let mut protocol_error = false;
    loop {
        match next() {
            Some(Message::Control(ControlMsg::Error {
                code: ErrorCode::Protocol,
                ..
            })) => protocol_error = true,
            Some(_) => {}
            None => break,
        }
    }
    assert!(protocol_error, "the daemon names the protocol error");

    // The daemon serves on: a new client lists the sessions.
    let (mut c, _d) = support::connect(&td, ClientKind::Ctl);
    let r = c
        .control(ControlMsg::ListSessions { dormant: false })
        .expect("the daemon still answers");
    assert!(matches!(r, ControlMsg::SessionList { .. }), "{r:?}");
}
