//! The sharing kinds (0xD4 and 0xD5): their numbers and bit, the caps of
//! the status, and the variant indices `WIRE.md` gives the nested types.
//! The round trips of every kind and the refusal without the bit are in
//! `phase6.rs`, with the other kinds from 0x70.
#![cfg(feature = "codec")]

use crabitty_session_proto::msg::{ControlMsg, Role};
use crabitty_session_proto::sharing::{
    SHARE_ACCOUNTS_MAX, SHARE_ATTACHED_MAX, SHARE_PATH_MAX, SHARE_REASON_MAX, SHARE_SESSION_MAX,
    ShareAccount, ShareAttachment, ShareSocket,
};
use crabitty_session_proto::{
    Decoder, Encoder, FrameHeader, Lane, Limits, MAX_MAX_FRAME, Message, ProtoError, features,
    kind_of,
};

fn body(c: &ControlMsg) -> Vec<u8> {
    let b = postcard::to_stdvec(c).unwrap();
    let idx_len = b.iter().position(|x| x & 0x80 == 0).unwrap() + 1;
    b[idx_len..].to_vec()
}

fn raw(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut w = FrameHeader {
        len: u32::try_from(body.len()).unwrap(),
        lane: Lane::Control,
        kind,
        flags: 0,
    }
    .to_bytes()
    .to_vec();
    w.extend_from_slice(body);
    w
}

fn decode(wire: &[u8], features: u64) -> Result<Option<Message>, ProtoError> {
    let mut d = Decoder::new(Limits::default());
    d.set_features(features);
    d.set_max_frame(MAX_MAX_FRAME);
    d.push(wire)?;
    d.next()
}

fn attachment(session: usize) -> ShareAttachment {
    ShareAttachment {
        session: "s".repeat(session),
        role: Role::ReadWrite,
        pid: Some(u32::MAX),
        since_ms: u64::MAX,
    }
}

fn status(socket: ShareSocket, accounts: usize, attached: usize) -> ControlMsg {
    ControlMsg::SharingStatus {
        socket,
        accounts: (0..accounts)
            .map(|i| ShareAccount {
                uid: u32::try_from(i).unwrap() + 1000,
                connections: u16::MAX,
                attached: (0..attached)
                    .map(|_| attachment(SHARE_SESSION_MAX))
                    .collect(),
            })
            .collect(),
    }
}

/// The sender takes `c`, and the receiver gets it back from its frame.
fn passes(c: &ControlMsg) -> bool {
    let m = Message::Control(c.clone());
    let mut out = Vec::new();
    if Encoder::new(MAX_MAX_FRAME, false)
        .encode(&m, &mut out)
        .is_err()
    {
        return false;
    }
    decode(&out, features::SHARING) == Ok(Some(m))
}

/// The sender refuses `c`, and the receiver refuses its raw frame.
fn refused(c: &ControlMsg) -> bool {
    let m = Message::Control(c.clone());
    let sender = Encoder::new(MAX_MAX_FRAME, false)
        .encode(&m, &mut Vec::new())
        .is_err();
    let k = kind_of(&m).1;
    let receiver = matches!(
        decode(&raw(k, &body(c)), features::SHARING),
        Err(ProtoError::TooLarge { .. })
    );
    sender && receiver
}

#[test]
fn the_kinds_and_their_bit_are_the_numbers_of_the_wire_document() {
    let kind = |c: &ControlMsg| kind_of(&Message::Control(c.clone()));
    assert_eq!(
        kind(&ControlMsg::SharingStatusRequest),
        (Lane::Control, 0xD4, "SharingStatusRequest")
    );
    assert_eq!(
        kind(&status(ShareSocket::Off, 0, 0)),
        (Lane::Control, 0xD5, "SharingStatus")
    );
    assert_eq!(features::SHARING, 1 << 24);
    for c in [
        ControlMsg::SharingStatusRequest,
        status(ShareSocket::Off, 1, 1),
    ] {
        let m = Message::Control(c);
        assert_eq!(m.required_feature(), features::SHARING);
        assert!(!m.feature_negotiated(features::OFFERED & !features::SHARING));
    }
}

#[test]
fn a_full_status_fits_and_every_cap_holds_at_its_edge() {
    // Every account, every attachment, the longest texts: one message.
    let full = status(
        ShareSocket::Failed {
            reason: "r".repeat(SHARE_REASON_MAX),
        },
        SHARE_ACCOUNTS_MAX,
        SHARE_ATTACHED_MAX,
    );
    assert!(passes(&full));
    assert!(passes(&status(
        ShareSocket::Listening {
            path: "p".repeat(SHARE_PATH_MAX)
        },
        1,
        0
    )));
    // One over, field by field.
    assert!(refused(&status(
        ShareSocket::Off,
        SHARE_ACCOUNTS_MAX + 1,
        0
    )));
    assert!(refused(&status(
        ShareSocket::Off,
        1,
        SHARE_ATTACHED_MAX + 1
    )));
    assert!(refused(&status(
        ShareSocket::Listening {
            path: "p".repeat(SHARE_PATH_MAX + 1)
        },
        0,
        0
    )));
    assert!(refused(&status(
        ShareSocket::Failed {
            reason: "r".repeat(SHARE_REASON_MAX + 1)
        },
        0,
        0
    )));
    let mut long_name = status(ShareSocket::Off, 1, 0);
    if let ControlMsg::SharingStatus { accounts, .. } = &mut long_name {
        accounts[0].attached.push(attachment(SHARE_SESSION_MAX + 1));
    }
    assert!(refused(&long_name));
}

#[test]
fn the_nested_types_have_the_indices_of_the_wire_document() {
    // `ShareSocket`: 0 `Off`, 1 `Listening`, 2 `Failed`.
    let first = |s: ShareSocket| postcard::to_stdvec(&s).unwrap()[0];
    assert_eq!(first(ShareSocket::Off), 0);
    assert_eq!(first(ShareSocket::Listening { path: "x".into() }), 1);
    assert_eq!(first(ShareSocket::Failed { reason: "x".into() }), 2);
    // A request has no body.
    assert!(body(&ControlMsg::SharingStatusRequest).is_empty());
    // A hostile count is refused before anything is allocated for it.
    let mut b = vec![0u8]; // Off
    b.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF, 0x0F]);
    assert!(decode(&raw(0xD5, &b), features::SHARING).is_err());
}
