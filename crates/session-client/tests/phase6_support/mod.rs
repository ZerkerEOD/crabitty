//! Phase 6 test support: a scripted daemon that grants chosen features,
//! answers requests from a closure, and builds the replies the wrappers
//! expect (supporter-services spec 6.4).

#![allow(dead_code)] // each test file uses part of it

use std::time::Duration;

use hermitty_session_client::{Connection, RequestError};
use hermitty_session_proto::msg::{
    BrokerRoute, ControlMsg, DeviceInfo, DeviceRole, ErrorCode, Platform, Role,
};
use hermitty_session_proto::{Encoder, Lane, Message, features};

use crate::support::{FakeDaemon, frame, hello, pair, server_hello, timing};

/// The scripted daemon's key and its id (SHA-256 of the point, first 16
/// bytes).
pub fn daemon_key() -> Vec<u8> {
    let mut k = vec![4u8; 65];
    for (i, b) in k.iter_mut().enumerate().skip(1) {
        *b = i as u8;
    }
    k
}

pub fn daemon_key_id() -> [u8; 16] {
    hermitty_session_client::key_id(&daemon_key())
}

/// Every Phase 6 bit.
pub const ALL6: u64 = features::DEVICES | features::SERVICES | features::SYNC;

/// Reads the hello and answers with `features` (intersected with the
/// offer), `admin`, and the scripted daemon key id.
pub fn accept6(d: &mut FakeDaemon, f: u64, admin: bool) {
    let hello = d.recv(Duration::from_secs(5)).expect("a ClientHello");
    let Message::Control(ControlMsg::ClientHello {
        features: offered, ..
    }) = hello
    else {
        panic!("the first message was not a hello: {hello:?}");
    };
    let f = f & offered;
    let mut h = server_hello(f, crate::support::EPOCH);
    if let ControlMsg::ServerHello {
        daemon_key_id,
        admin: a,
        role_ceiling,
        host_label,
        ..
    } = &mut h
    {
        *daemon_key_id = Some(self::daemon_key_id());
        *a = admin;
        *role_ceiling = if admin {
            Role::ReadWrite
        } else {
            Role::ReadOnly
        };
        *host_label = "remote\u{1b}host".into();
    }
    d.control(h);
    d.dec.set_features(f);
    d.dec.set_max_frame(1 << 20);
    d.enc = Encoder::new(1 << 20, false);
}

/// A connection whose daemon granted `f` and answers every control
/// message with `reply(request)`; the daemon thread returns every control
/// message it received, after the client went quiet for 1.5 s.
pub fn serving6(
    f: u64,
    admin: bool,
    reply: impl Fn(&ControlMsg) -> Option<Vec<u8>> + Send + 'static,
) -> (Connection, std::thread::JoinHandle<Vec<ControlMsg>>) {
    serving_with(f, admin, false, reply)
}

/// [`serving6`] for an unpaired connection.
pub fn serving_unpaired(
    f: u64,
    reply: impl Fn(&ControlMsg) -> Option<Vec<u8>> + Send + 'static,
) -> (Connection, std::thread::JoinHandle<Vec<ControlMsg>>) {
    serving_with(f, false, true, reply)
}

fn serving_with(
    f: u64,
    admin: bool,
    unpaired: bool,
    reply: impl Fn(&ControlMsg) -> Option<Vec<u8>> + Send + 'static,
) -> (Connection, std::thread::JoinHandle<Vec<ControlMsg>>) {
    let (t, mut d) = pair();
    let h = std::thread::spawn(move || {
        accept6(&mut d, f, admin);
        let mut seen = Vec::new();
        while let Some(m) = d.recv(Duration::from_millis(1500)) {
            if let Message::Control(c) = m {
                if let Some(r) = reply(&c) {
                    d.send_raw(&r);
                }
                seen.push(c);
            }
        }
        seen
    });
    let c = if unpaired {
        Connection::open_unpaired(t, hello(), timing())
    } else {
        Connection::open_with(t, hello(), timing())
    };
    (c.expect("hello"), h)
}

/// One control message as wire bytes, from a body the encoder may refuse
/// (postcard without the variant index; the kind taken from `template`,
/// a valid message of the same variant).
pub fn raw6(template: &ControlMsg, m: &ControlMsg) -> Vec<u8> {
    let (_, kind, _) = hermitty_session_proto::kind_of(&Message::Control(template.clone()));
    assert_ne!(kind, 0, "the template encodes");
    let b = postcard::to_stdvec(m).expect("serialises");
    // Strip the variant index varint (one or two bytes).
    let skip = b.iter().position(|x| x & 0x80 == 0).expect("varint") + 1;
    let body = &b[skip..];
    if body.len() <= 1 << 20 {
        frame(Lane::Control, kind, 0, body)
    } else {
        crate::support::fragments(Lane::Control, kind, body, 1 << 20)
    }
}

/// A valid message as wire bytes.
pub fn wire(m: &ControlMsg) -> Vec<u8> {
    let mut e = Encoder::new(1 << 20, false);
    let mut b = Vec::new();
    e.encode(&Message::Control(m.clone()), &mut b)
        .expect("encodable");
    b
}

pub fn error(code: ErrorCode, message: &str) -> ControlMsg {
    ControlMsg::Error {
        code,
        message: message.into(),
        about: hermitty_session_proto::msg::ErrorAbout::Request,
    }
}

pub fn ticket() -> Vec<u8> {
    (0..106).map(|i| i as u8).collect()
}

/// A valid invitation answer for `via` both.
pub fn invitation() -> ControlMsg {
    ControlMsg::Invitation {
        inv_id: [9; 16],
        secret: [0x5E; 32],
        expires_ms: 1_000,
        endpoints: vec!["100.64.0.1:7000".into()],
        broker: Some(BrokerRoute {
            url: "https://broker.example".into(),
            routing_id: [3; 16],
            ticket: ticket(),
        }),
        uri: format!(
            "{}:v1?d=AAAA&n=h&e=100.64.0.1%3A7000&i=x&s=SECRETSECRET&x=1&r=rw",
            hermitty_brand::PAIR_URI_SCHEME
        ),
    }
}

pub fn device(key: u8, this: bool) -> DeviceInfo {
    DeviceInfo {
        key_id: [key; 16],
        name: format!("dev\u{1b}{key}"),
        platform: Platform::Linux,
        role: DeviceRole::ReadWrite,
        added_by: "local".into(),
        added_ms: 1,
        expires_ms: None,
        last_seen_ms: None,
        push: false,
        this_device: this,
    }
}

pub fn paired(role: DeviceRole) -> ControlMsg {
    ControlMsg::Paired {
        role,
        daemon_name: "work\u{1b}box".into(),
        notify_epoch: 1,
        ticket: Some(ticket()),
    }
}

/// The client closed with `Error{Protocol}` (the hostile-daemon rule).
pub fn assert_closed_for_protocol(seen: &[ControlMsg]) {
    assert!(
        seen.iter().any(|c| matches!(
            c,
            ControlMsg::Error {
                code: ErrorCode::Protocol,
                ..
            }
        )),
        "no Error{{Protocol}} in {seen:?}"
    );
}

/// The error is a closed-for-protocol one of either kind: the codec's
/// (a cap) or the wrapper's (an answer that contradicts the request).
pub fn is_protocol(e: &RequestError) -> bool {
    matches!(
        e,
        RequestError::Answer(_)
            | RequestError::Client(hermitty_session_client::ClientError::Protocol(_))
    )
}
