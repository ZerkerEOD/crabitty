//! One large paste (0xB8, feature `PASTE`): the number and the bit, and
//! the text's cap at its edges in the sender and in the receiver, over
//! several frames. The golden bytes of one sample are in `golden.rs` with
//! every other kind.
#![cfg(feature = "codec")]

#[allow(dead_code)] // the golden test uses the rest
mod support;

use crabitty_session_proto::automation::{PASTE_BODY_MAX, PASTE_TEXT_MAX};
use crabitty_session_proto::ids::PaneId;
use crabitty_session_proto::msg::ControlMsg;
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

/// As many frames of `body` as the frame cap `max` needs.
fn raw(kind: u8, body: &[u8], max: usize) -> Vec<u8> {
    let mut w = Vec::new();
    let chunks: Vec<&[u8]> = if body.is_empty() {
        vec![body]
    } else {
        body.chunks(max).collect()
    };
    for (i, c) in chunks.iter().enumerate() {
        let more = i + 1 < chunks.len();
        w.extend_from_slice(
            &FrameHeader {
                len: u32::try_from(c.len()).unwrap(),
                lane: Lane::Control,
                kind,
                flags: u8::from(more),
            }
            .to_bytes(),
        );
        w.extend_from_slice(c);
    }
    w
}

fn decode(wire: &[u8], features: u64, max_frame: u32) -> Result<Option<Message>, ProtoError> {
    let mut d = Decoder::new(Limits::default());
    d.set_features(features);
    d.set_max_frame(max_frame);
    d.push(wire)?;
    d.next()
}

fn paste(len: usize) -> ControlMsg {
    ControlMsg::PanePaste {
        call: 1,
        pane: PaneId(7),
        text: "a\n".repeat(len / 2) + &"b".repeat(len % 2),
    }
}

/// The sender takes `c`, and the receiver gets it back from its frames,
/// at the smallest and the largest frame cap.
fn passes(c: &ControlMsg) -> bool {
    let m = Message::Control(c.clone());
    [64 << 10, MAX_MAX_FRAME].into_iter().all(|max| {
        let mut out = Vec::new();
        Encoder::new(max, false).encode(&m, &mut out).is_ok()
            && decode(&out, features::PASTE, max) == Ok(Some(m.clone()))
    })
}

/// The sender refuses `c`, and the receiver refuses its raw frames.
fn refused(c: &ControlMsg) -> bool {
    let m = Message::Control(c.clone());
    let sender = Encoder::new(MAX_MAX_FRAME, false)
        .encode(&m, &mut Vec::new())
        .is_err();
    let receiver = matches!(
        decode(
            &raw(0xB8, &body(c), MAX_MAX_FRAME as usize),
            features::PASTE,
            MAX_MAX_FRAME
        ),
        Err(ProtoError::TooLarge { .. } | ProtoError::Malformed(_))
    );
    sender && receiver
}

#[test]
fn the_kind_has_its_number_and_needs_the_bit() {
    assert_eq!(features::PASTE, 1 << 21);
    assert_eq!(
        features::OFFERED & features::PASTE,
        features::PASTE,
        "offered on every platform"
    );
    let all = samples::paste();
    assert_eq!(all.len(), 1);
    let c = &all[0];
    let m = Message::Control(c.clone());
    assert_eq!(kind_of(&m), (Lane::Control, 0xB8, "PanePaste"));
    assert_eq!(m.required_feature(), features::PASTE);
    let wire = raw(0xB8, &body(c), MAX_MAX_FRAME as usize);
    assert_eq!(
        decode(&wire, features::OFFERED & !features::PASTE, MAX_MAX_FRAME),
        Err(ProtoError::Feature(features::PASTE))
    );
    assert_eq!(
        decode(&wire, features::PASTE, MAX_MAX_FRAME),
        Ok(Some(m.clone()))
    );
    // Its own size class: 1 MiB of text and its other fields.
    let l = Limits::default();
    assert_eq!(m.size_cap(&l), PASTE_BODY_MAX);
    assert!(PASTE_BODY_MAX > l.large_control_bytes);
    assert_eq!(PASTE_TEXT_MAX, 1 << 20);
}

#[test]
fn a_paste_of_one_byte_to_1_mib_passes_and_more_or_none_is_refused() {
    assert!(passes(&paste(1)));
    assert!(passes(&paste((64 << 10) + 1)));
    assert!(passes(&paste(PASTE_TEXT_MAX)));
    assert!(refused(&paste(PASTE_TEXT_MAX + 1)));
    assert!(refused(&paste(0)));
}
