//! Whether the daemon could read its config file (0xCA and 0xCB, feature
//! `CONFIG_STATE`): the numbers and the bit, a peer without the bit never
//! taking one of the kinds, and the one text at its cap and one over in the
//! sender and in the receiver. The golden bytes of one sample of each kind
//! are in `golden.rs` with every other kind.
#![cfg(feature = "codec")]

#[allow(dead_code)] // the golden test uses the rest
mod support;

use crabitty_session_proto::msg::ControlMsg;
use crabitty_session_proto::text::MESSAGE_MAX;
use crabitty_session_proto::{
    Decoder, Encoder, FrameHeader, Lane, Limits, MAX_MAX_FRAME, Message, ProtoError, features,
    kind_of,
};

use support::samples;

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

fn passes(c: &ControlMsg) -> bool {
    let m = Message::Control(c.clone());
    let mut out = Vec::new();
    if Encoder::new(MAX_MAX_FRAME, false)
        .encode(&m, &mut out)
        .is_err()
    {
        return false;
    }
    decode(&out, features::CONFIG_STATE) == Ok(Some(m))
}

fn refused(c: &ControlMsg) -> bool {
    let m = Message::Control(c.clone());
    let sender = Encoder::new(MAX_MAX_FRAME, false)
        .encode(&m, &mut Vec::new())
        .is_err();
    let k = kind_of(&m).1;
    let receiver = matches!(
        decode(&raw(k, &body(c)), features::CONFIG_STATE),
        Err(ProtoError::TooLarge { .. } | ProtoError::Malformed(_))
    );
    sender && receiver
}

/// Broken, this shows a kind under another number or name than `WIRE.md`
/// gives it, a kind behind another bit, the bit not offered by this
/// build on some system, or a kind given the 1 MiB cap.
#[test]
fn the_kinds_have_their_numbers_and_bit() {
    assert_eq!(features::CONFIG_STATE, 1 << 32);
    assert_ne!(features::OFFERED & features::CONFIG_STATE, 0);
    let want: &[(u8, &str)] = &[(0xCA, "ConfigWatch"), (0xCB, "ConfigState")];
    let all = samples::config_state();
    assert_eq!(all.len(), want.len());
    let l = Limits::default();
    for (c, (kind, name)) in all.iter().zip(want) {
        let m = Message::Control(c.clone());
        assert_eq!(kind_of(&m), (Lane::Control, *kind, *name));
        assert_eq!(m.required_feature(), features::CONFIG_STATE, "{name}");
        assert_eq!(m.size_cap(&l), l.control_bytes, "{name}: its cap");
        assert!(passes(c), "{name}");
    }
    // No problem is a message too: what a daemon that reads its file says.
    assert!(passes(&ControlMsg::ConfigState { problem: None }));
}

/// Broken, this shows a peer without the bit (an older daemon or window)
/// taking one of the two kinds: a window of this build would then ask a
/// daemon that cannot read the request, or a daemon would tell a window
/// that closes on it. The stream goes on after the refusal.
#[test]
fn a_peer_without_the_bit_never_takes_one_of_the_kinds() {
    for c in samples::config_state() {
        let m = Message::Control(c.clone());
        let wire = raw(kind_of(&m).1, &body(&c));
        let without = features::OFFERED & !features::CONFIG_STATE;
        assert!(!m.feature_negotiated(without), "{m:?}");
        let mut d = Decoder::new(Limits::default());
        d.set_features(without);
        d.set_max_frame(MAX_MAX_FRAME);
        d.push(&wire).unwrap();
        d.push(&raw(0x04, &[7])).unwrap();
        assert_eq!(
            d.next(),
            Err(ProtoError::Feature(features::CONFIG_STATE)),
            "{m:?}"
        );
        assert_eq!(
            d.next(),
            Ok(Some(Message::Control(ControlMsg::Ping { nonce: 7 }))),
            "the stream goes on"
        );
    }
}

/// Broken, this shows a daemon able to send a problem text of any length
/// (a client would hold it whole), or one at the cap refused.
#[test]
fn the_problem_is_capped() {
    let at = |n: usize| ControlMsg::ConfigState {
        problem: Some("p".repeat(n)),
    };
    assert!(passes(&at(MESSAGE_MAX)));
    assert!(refused(&at(MESSAGE_MAX + 1)));
    assert!(passes(&at(0)));
}
