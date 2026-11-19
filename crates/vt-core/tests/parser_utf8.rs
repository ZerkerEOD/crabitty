//! UTF-8 decoding ahead of the state machine: U+FFFD substitution of maximal
//! subparts (The Unicode Standard, chapter 3, section 3.9, "U+FFFD
//! Substitution of Maximal Subparts", and Table 3-7 "Well-Formed UTF-8 Byte
//! Sequences"), checked whole and across every chunk boundary.

mod parser_support;

use crabitty_vt_core::config::{C1Policy, Limits};
use crabitty_vt_core::parser::{Parser, Terminator};
use parser_support::{Action, Recorder, normalize, parse};

const R: char = '\u{FFFD}';

/// Decodes `bytes` as ground-state text, whole and split at every point.
fn decode(bytes: &[u8]) -> String {
    let whole = parse(bytes);
    for k in 0..=bytes.len() {
        let mut p = Parser::new(&Limits::default(), C1Policy::Ignore);
        let mut r = Recorder::new();
        p.advance(&mut r, &bytes[..k]);
        p.advance(&mut r, &bytes[k..]);
        assert_eq!(normalize(&r.actions), whole, "split at {k} of {bytes:02x?}");
    }
    // Byte at a time.
    let mut p = Parser::new(&Limits::default(), C1Policy::Ignore);
    let mut r = Recorder::new();
    for b in bytes {
        p.advance(&mut r, std::slice::from_ref(b));
    }
    assert_eq!(normalize(&r.actions), whole, "byte at a time {bytes:02x?}");
    match whole.as_slice() {
        [] => String::new(),
        [Action::Print(s)] => s.clone(),
        other => panic!("unexpected actions {other:?}"),
    }
}

fn reps(n: usize) -> String {
    std::iter::repeat_n(R, n).collect()
}

#[test]
fn valid_sequences_of_every_length() {
    assert_eq!(decode(b"a"), "a");
    assert_eq!(decode("é".as_bytes()), "é");
    assert_eq!(decode("€".as_bytes()), "€");
    assert_eq!(decode("😀".as_bytes()), "😀");
    // Boundaries of Table 3-7.
    for c in [
        '\u{a0}',
        '\u{7ff}',
        '\u{800}',
        '\u{fff}',
        '\u{1000}',
        '\u{cfff}',
        '\u{d7ff}',
        '\u{e000}',
        '\u{fffd}',
        '\u{ffff}',
        '\u{10000}',
        '\u{3ffff}',
        '\u{40000}',
        '\u{fffff}',
        '\u{100000}',
        '\u{10ffff}',
    ] {
        let mut b = [0; 4];
        assert_eq!(
            decode(c.encode_utf8(&mut b).as_bytes()),
            c.to_string(),
            "{c:?}"
        );
    }
}

#[test]
fn unicode_chapter3_maximal_subpart_example() {
    // The Unicode Standard, section 3.9, the example under "U+FFFD
    // Substitution of Maximal Subparts" (Table 3-8 discussion):
    // 61 F1 80 80 E1 80 C2 62 80 63 80 BF 64
    // -> 0061 FFFD FFFD FFFD 0062 FFFD 0063 FFFD FFFD 0064
    let bytes = b"\x61\xF1\x80\x80\xE1\x80\xC2\x62\x80\x63\x80\xBF\x64";
    assert_eq!(decode(bytes), format!("a{R}{R}{R}b{R}c{R}{R}d"));
}

#[test]
fn table_3_8_style_vectors() {
    // Section 3.9 Tables 3-8 to 3-11 describe the same practice for these
    // classes of ill-formed input; each byte that cannot begin or continue a
    // well-formed sequence is its own maximal subpart.
    // Non-shortest forms (overlongs): C0, C1 never lead; E0 80..9F and
    // F0 80..8F are not valid second bytes.
    assert_eq!(decode(b"\xC0\xAF"), reps(2));
    assert_eq!(decode(b"\xC1\xBF"), reps(2));
    assert_eq!(decode(b"\xE0\x80\xAF"), reps(3));
    assert_eq!(decode(b"\xE0\x9F\xBF"), reps(3));
    assert_eq!(decode(b"\xF0\x80\x80\xAF"), reps(4));
    assert_eq!(decode(b"\xF0\x8F\xBF\xBF"), reps(4));
    // Surrogates: ED A0..BF is ill-formed.
    assert_eq!(decode(b"\xED\xA0\x80"), reps(3));
    assert_eq!(decode(b"\xED\xBF\xBF"), reps(3));
    assert_eq!(decode(b"\xED\xA0\x80\xED\xB0\x80"), reps(6));
    // Beyond U+10FFFF: F4 90.. and F5..FF.
    assert_eq!(decode(b"\xF4\x90\x80\x80"), reps(4));
    assert_eq!(decode(b"\xF5\x80\x80\x80"), reps(4));
    assert_eq!(decode(b"\xF7\xBF\xBF\xBF"), reps(4));
    assert_eq!(decode(b"\xF8\x88\x80\x80\x80"), reps(5));
    assert_eq!(decode(b"\xFC\x84\x80\x80\x80\x80"), reps(6));
    assert_eq!(decode(b"\xFE\xFF"), reps(2));
    // Lone continuation bytes, including the raw C1 range: never controls.
    assert_eq!(decode(b"\x80"), reps(1));
    assert_eq!(decode(b"\x9b31m"), format!("{R}31m"));
    assert_eq!(decode(b"\xBF\x80\x80"), reps(3));
    // Truncated sequences followed by something else: one U+FFFD per
    // maximal subpart, then the next character is decoded normally.
    assert_eq!(decode(b"\xC2a"), format!("{R}a"));
    assert_eq!(decode(b"\xE2\x82a"), format!("{R}a"));
    assert_eq!(decode(b"\xF0\x9F\x98a"), format!("{R}a"));
    assert_eq!(decode(b"\xF0\x9F\x98\xF0\x9F\x98\x80"), format!("{R}😀"));
    assert_eq!(decode(b"\xE2\x82\xE2\x82\xAC"), format!("{R}€"));
    assert_eq!(
        decode(b"\xE1\x80\xE2\xF0\x91\x92\xF1\xBF\x41"),
        format!("{R}{R}{R}{R}A")
    );
}

#[test]
fn truncated_sequence_at_end_of_chunk_is_held() {
    for partial in [&b"\xC3"[..], b"\xE2\x82", b"\xF0\x9F\x98"] {
        let mut p = Parser::new(&Limits::default(), C1Policy::Ignore);
        let mut r = Recorder::new();
        p.advance(&mut r, partial);
        assert!(
            r.actions.is_empty(),
            "nothing emitted for a partial sequence"
        );
        assert!(!p.at_ground());
        assert_eq!(
            p.tail().bytes,
            partial,
            "partial bytes form the tail (at most 3)"
        );
        assert!(p.tail().bytes.len() <= 3);
    }
}

#[test]
fn controls_interrupt_a_partial_sequence() {
    // ESC and C0 bytes are never continuation bytes.
    assert_eq!(
        parse(b"\xE2\x82\x1b[m"),
        vec![
            Action::Print(R.to_string()),
            Action::Csi {
                params: vec![],
                private: None,
                intermediates: vec![],
                final_byte: b'm',
                truncated: false
            }
        ]
    );
    assert_eq!(
        parse(b"\xC3\n"),
        vec![Action::Print(R.to_string()), Action::Execute(b'\n')]
    );
}

#[test]
fn osc_payload_is_reencoded_utf8() {
    let a = parse(b"\x1b]2;caf\xC3\xA9 \xFF\xE2\x82!\x07");
    assert_eq!(
        a,
        vec![Action::Osc(
            format!("2;café {R}{R}!").into_bytes(),
            Terminator::Bel
        )]
    );
}

#[test]
fn every_two_byte_prefix_never_panics_and_is_chunk_invariant() {
    // Exhaustive over all 65 536 two-byte inputs followed by 'z'.
    let mut buf = [0u8; 3];
    buf[2] = b'z';
    for a in 0..=255u8 {
        for b in 0..=255u8 {
            buf[0] = a;
            buf[1] = b;
            let whole = parse(&buf);
            let mut p = Parser::new(&Limits::default(), C1Policy::Ignore);
            let mut r = Recorder::new();
            p.advance(&mut r, &buf[..1]);
            p.advance(&mut r, &buf[1..2]);
            p.advance(&mut r, &buf[2..]);
            assert_eq!(normalize(&r.actions), whole, "{buf:02x?}");
        }
    }
}
