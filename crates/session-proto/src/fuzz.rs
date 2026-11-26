//! Fuzz target bodies (docs/specs/remote-sessions.md 23.4), shared by
//! the cargo-fuzz binaries in `fuzz/` and the crate's stable replay
//! test over `fuzz/seeds/` and `fuzz/regressions/`. Each body must never
//! panic on any input, and checks the properties it can (a decoded message
//! re-encodes and decodes to itself; a decoded snapshot or page re-encodes
//! to a container that decodes to the same value).

use crate::{Decoder, Encoder, Lane, Limits, Message, features};

fn decoder(max_frame: u32) -> Decoder {
    let mut d = Decoder::new(Limits::default());
    // `PROMOTE`, `SHARING` and `ROSTER` by name: the build offers them on
    // Linux only, and their kinds are fuzzed on every platform.
    d.set_features(features::OFFERED | features::PROMOTE | features::SHARING | features::ROSTER);
    d.set_max_frame(max_frame);
    d
}

/// Every message the decoder yields re-encodes (compressed or not) and
/// decodes to itself.
fn round_trip(m: &Message) {
    for zstd in [false, true] {
        let mut out = Vec::new();
        Encoder::new(crate::MIN_MAX_FRAME, zstd)
            .encode(m, &mut out)
            .expect("a decoded message re-encodes");
        let mut d = decoder(crate::MIN_MAX_FRAME);
        d.push(&out).expect("re-encoded frames");
        assert_eq!(d.next().expect("re-encoded message").as_ref(), Some(m));
    }
}

fn drain(d: &mut Decoder) {
    loop {
        match d.next() {
            Ok(Some(m)) => round_trip(&m),
            Ok(None) => break,
            Err(_) if d.failed().is_some() => break,
            Err(_) => {}
        }
    }
}

/// Frame headers, fragmentation and lanes: the input is a byte stream fed
/// in pieces whose sizes the first byte chooses.
pub fn frames(data: &[u8]) {
    let Some((&step, rest)) = data.split_first() else {
        return;
    };
    let step = usize::from(step).max(1);
    let mut d = decoder(crate::MIN_MAX_FRAME);
    for piece in rest.chunks(step) {
        if d.push(piece).is_err() {
            break;
        }
        drain(&mut d);
    }
    drain(&mut d);
}

/// Every message kind, both directions: `lane, kind, body…` as one frame
/// (the body split in two fragments when the first byte's top bit is set;
/// the kind byte is used whole, since the Phase 6 kinds reach 0xA6).
pub fn messages(data: &[u8]) {
    let Some(wire) = messages_wire(data) else {
        return;
    };
    let mut d = messages_decoder();
    if d.push(&wire).is_ok() {
        drain(&mut d);
    }
}

/// The decoder the `messages` target feeds: every offered feature (Phase 6
/// bits included) and the largest `max_frame`.
#[must_use]
pub fn messages_decoder() -> Decoder {
    decoder(crate::MAX_MAX_FRAME)
}

/// The frames the `messages` target builds from its input (`None` for an
/// input shorter than two bytes): the first byte's low seven bits pick the
/// lane (modulo 5) and its top bit splits the body in two fragments, the
/// second byte is the kind, used whole. Public so a test can show which
/// kinds the committed seeds reach.
#[must_use]
pub fn messages_wire(data: &[u8]) -> Option<Vec<u8>> {
    let [lane, kind, body @ ..] = data else {
        return None;
    };
    let split = *lane & 0x80 != 0;
    let lane = Lane::from_u8((*lane & 0x7F) % 5)?;
    let header = |len: usize, flags: u8| {
        crate::FrameHeader {
            len: len as u32,
            lane,
            kind: *kind,
            flags,
        }
        .to_bytes()
    };
    let mut wire = Vec::new();
    if split && body.len() > 1 {
        let (a, b) = body.split_at(body.len() / 2);
        wire.extend_from_slice(&header(a.len(), crate::FLAG_MORE));
        wire.extend_from_slice(a);
        wire.extend_from_slice(&header(b.len(), 0));
        wire.extend_from_slice(b);
    } else {
        wire.extend_from_slice(&header(body.len(), 0));
        wire.extend_from_slice(body);
    }
    Some(wire)
}

/// The snapshot container and sections, into `restore_state`.
pub fn snapshot(data: &[u8]) {
    let l = Limits::default();
    let Ok(d) = crate::snapshot::decode(data, &l) else {
        return;
    };
    let o = crate::snapshot::EncodeOptions {
        history_rows: None,
        inline_images: true,
        seq: d.seq,
        input_ack: d.input_ack,
    };
    let again = crate::snapshot::encode(&d.state, &d.params, &o).expect("re-encodes");
    let back = crate::snapshot::decode(&again.bytes, &l).expect("re-decodes");
    assert_eq!(back.state, d.state);
    assert_eq!(back.params, d.params);
    let (config, _) = crabitty_vt_core::Config {
        role: crabitty_vt_core::config::EngineRole::Mirror,
        ..crabitty_vt_core::Config::default()
    }
    .with_engine_params(&d.params);
    if let Ok(mut t) = crabitty_vt_core::Terminal::restore_state(&d.state, config) {
        // A restored engine keeps working.
        t.advance(b"x\r\n\x1b[2J");
    }
}

/// History pages.
pub fn history_page(data: &[u8]) {
    let l = Limits::default();
    if let Ok(p) = crate::snapshot::decode_page(data, &l) {
        let again = crate::snapshot::encode_page(&p).expect("re-encodes");
        assert_eq!(crate::snapshot::decode_page(&again, &l).as_ref(), Ok(&p));
    }
}

/// Layout documents (postcard), behind the same depth pre-scan the
/// decoder applies.
pub fn layout_doc(data: &[u8]) {
    let l = Limits::default();
    if crate::codec::scan_layout_doc(data, l.layout_depth).is_err() {
        return;
    }
    if let Ok(doc) = postcard::from_bytes::<crate::layout::LayoutDoc>(data) {
        let _ = doc.validate(&l);
    }
}

/// The record stream.
pub fn records(data: &[u8]) {
    let mut out = Vec::new();
    for r in crate::records::RecordReader::new(data) {
        match r {
            Ok((at, rec)) => {
                assert_eq!(at, out.len());
                crate::records::append(&mut out, &rec);
            }
            Err(_) => return,
        }
    }
    // A clean stream re-encodes to itself.
    assert_eq!(out, data);
}

/// Zstd bodies under the per-kind output cap and the 1:256 ratio. The
/// first two bytes choose the cap (in KiB, at least 1).
pub fn zstd_bounded(data: &[u8]) {
    let [a, b, body @ ..] = data else {
        return;
    };
    let cap = (usize::from(u16::from_le_bytes([*a, *b])).max(1)) << 10;
    let mut out = Vec::new();
    let r = crate::decompress_bounded(body, cap, 256, &mut out);
    assert!(out.len() <= cap.min(body.len() * 256));
    if r.is_ok() {
        // What came out goes back in and out again.
        let c = crate::compress_body(&out);
        let mut back = Vec::new();
        crate::decompress_bounded(&c, out.len().max(1), u32::MAX, &mut back).expect("own output");
        assert_eq!(back, out);
    }
}

/// A token's text form (session-control 6.2) and the mint prompt's
/// bytes: whatever is parsed prints back to the same text, the text is
/// always `ct1-` and 64 lower-case digits, and a mint prompt that decodes
/// encodes to the same bytes.
pub fn token_text(data: &[u8]) {
    use crate::token::{TOKEN_PREFIX, TOKEN_TEXT_LEN, TokenValue};
    if let Ok(s) = std::str::from_utf8(data) {
        for parsed in [TokenValue::parse(s), TokenValue::parse_line(s)]
            .into_iter()
            .flatten()
        {
            let t = parsed.text();
            assert_eq!(t.len(), TOKEN_TEXT_LEN);
            assert!(t.starts_with(TOKEN_PREFIX));
            assert!(
                t[TOKEN_PREFIX.len()..]
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            );
            assert_eq!(TokenValue::parse(&t).as_ref(), Some(&parsed));
            assert!(!format!("{parsed:?}").contains(&t[TOKEN_PREFIX.len()..]));
        }
        let _ = crate::control::token_name_ok(s);
    }
    if let Some(a) = crate::control::MintAsk::decode(data) {
        assert_eq!(a.encode(), data);
    }
}
