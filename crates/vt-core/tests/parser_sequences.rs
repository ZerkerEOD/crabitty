//! Behaviour of complete sequences through the public API: parameters and
//! sub-parameters (ECMA-48 5.4.2), private markers, intermediates, OSC with
//! BEL and ST (xterm ctlseqs, "Operating System Commands"), DCS streaming,
//! SOS/PM/APC, CAN/SUB/ESC aborts, the C1 policy and VT52 mode.

mod parser_support;

use crabitty_vt_core::config::{C1Policy, Limits};
use crabitty_vt_core::parser::{Parser, ParserMode, StringKind, Terminator};
use parser_support::{Action, Recorder, normalize, parse, parse_with};

fn csi(params: &[(Option<u16>, bool)], private: Option<u8>, inter: &[u8], f: u8) -> Action {
    Action::Csi {
        params: params.to_vec(),
        private,
        intermediates: inter.to_vec(),
        final_byte: f,
        truncated: false,
    }
}

fn p(v: u16) -> (Option<u16>, bool) {
    (Some(v), false)
}

fn s(v: u16) -> (Option<u16>, bool) {
    (Some(v), true)
}

const E: (Option<u16>, bool) = (None, false);
const ES: (Option<u16>, bool) = (None, true);

fn print(t: &str) -> Action {
    Action::Print(t.into())
}

#[test]
fn csi_parameters() {
    assert_eq!(parse(b"\x1b[m"), vec![csi(&[], None, &[], b'm')]);
    assert_eq!(parse(b"\x1b[0m"), vec![csi(&[p(0)], None, &[], b'm')]);
    assert_eq!(parse(b"\x1b[;m"), vec![csi(&[E, E], None, &[], b'm')]);
    assert_eq!(parse(b"\x1b[1;m"), vec![csi(&[p(1), E], None, &[], b'm')]);
    assert_eq!(parse(b"\x1b[;5H"), vec![csi(&[E, p(5)], None, &[], b'H')]);
    assert_eq!(
        parse(b"\x1b[0007;012H"),
        vec![csi(&[p(7), p(12)], None, &[], b'H')]
    );
    // ITU T.416 colour forms with sub-parameters.
    assert_eq!(
        parse(b"\x1b[38:2::10:20:30;4:3m"),
        vec![csi(
            &[p(38), s(2), ES, s(10), s(20), s(30), p(4), s(3)],
            None,
            &[],
            b'm'
        )]
    );
    assert_eq!(parse(b"\x1b[:5m"), vec![csi(&[E, s(5)], None, &[], b'm')]);
}

#[test]
fn csi_private_markers_and_intermediates() {
    assert_eq!(
        parse(b"\x1b[?25h"),
        vec![csi(&[p(25)], Some(b'?'), &[], b'h')]
    );
    assert_eq!(parse(b"\x1b[>c"), vec![csi(&[], Some(b'>'), &[], b'c')]);
    assert_eq!(
        parse(b"\x1b[=1;2u"),
        vec![csi(&[p(1), p(2)], Some(b'='), &[], b'u')]
    );
    assert_eq!(
        parse(b"\x1b[<1u"),
        vec![csi(&[p(1)], Some(b'<'), &[], b'u')]
    );
    assert_eq!(
        parse(b"\x1b[?2$p"),
        vec![csi(&[p(2)], Some(b'?'), b"$", b'p')]
    );
    assert_eq!(parse(b"\x1b[2 q"), vec![csi(&[p(2)], None, b" ", b'q')]);
    assert_eq!(parse(b"\x1b[ !p"), vec![csi(&[], None, b" !", b'p')]);
    // Private marker after the first byte: ignored, then ground.
    assert_eq!(parse(b"\x1b[1?hX"), vec![print("X")]);
    assert_eq!(parse(b"\x1b[??hX"), vec![print("X")]);
    // Parameter byte after an intermediate: ignored.
    assert_eq!(parse(b"\x1b[ 1qX"), vec![print("X")]);
    // Non-ASCII inside a CSI: ignored up to the final byte.
    assert_eq!(parse("\x1b[1é2mX".as_bytes()), vec![print("X")]);
}

#[test]
fn c0_inside_csi_and_escape_executes_in_place() {
    assert_eq!(
        parse(b"\x1b[1\n;2\rH"),
        vec![
            Action::Execute(b'\n'),
            Action::Execute(b'\r'),
            csi(&[p(1), p(2)], None, &[], b'H')
        ]
    );
    assert_eq!(
        parse(b"\x1b(\x08B"),
        vec![Action::Execute(8), Action::Esc(b"(".to_vec(), b'B')]
    );
    // DEL is ignored everywhere.
    assert_eq!(parse(b"\x1b[3\x7f1m"), vec![csi(&[p(31)], None, &[], b'm')]);
    assert_eq!(parse(b"a\x7fb"), vec![print("ab")]);
}

#[test]
fn escape_sequences() {
    assert_eq!(parse(b"\x1b7"), vec![Action::Esc(vec![], b'7')]);
    assert_eq!(parse(b"\x1b#8"), vec![Action::Esc(b"#".to_vec(), b'8')]);
    assert_eq!(parse(b"\x1b(%5"), vec![Action::Esc(b"(%".to_vec(), b'5')]);
    // ESC restarts.
    assert_eq!(parse(b"\x1b[1\x1b7"), vec![Action::Esc(vec![], b'7')]);
    assert_eq!(parse(b"\x1b\x1bc"), vec![Action::Esc(vec![], b'c')]);
}

#[test]
fn can_and_sub_abort_everywhere() {
    for abort in [0x18u8, 0x1a] {
        for intro in [
            &b"\x1b"[..],
            b"\x1b(",
            b"\x1b[1;2",
            b"\x1b[ ",
            b"\x1b[1?",
            b"\x1bP1",
            b"\x1b]0;x",
            b"\x1b_x",
            b"\x1bP0<",
        ] {
            let mut bytes = intro.to_vec();
            bytes.push(abort);
            bytes.extend_from_slice(b"mZ");
            assert_eq!(
                parse(&bytes),
                vec![Action::Execute(abort), print("mZ")],
                "{bytes:02x?}"
            );
        }
        let mut bytes = b"\x1bPqab".to_vec();
        bytes.push(abort);
        let a = parse(&bytes);
        assert!(
            matches!(a.as_slice(), [Action::Hook { .. }, Action::Put(d), Action::Unhook(true), Action::Execute(x)] if d == b"ab" && *x == abort)
        );
    }
}

#[test]
fn osc_terminators() {
    assert_eq!(
        parse(b"\x1b]0;hi\x07"),
        vec![Action::Osc(b"0;hi".to_vec(), Terminator::Bel)]
    );
    assert_eq!(
        parse(b"\x1b]0;hi\x1b\\"),
        vec![Action::Osc(b"0;hi".to_vec(), Terminator::St)]
    );
    assert_eq!(
        parse(b"\x1b]\x07"),
        vec![Action::Osc(vec![], Terminator::Bel)]
    );
    // C0 other than BEL, CAN, SUB, ESC is ignored inside the string; so is DEL.
    assert_eq!(
        parse(b"\x1b]0;a\nb\x7fc\x07"),
        vec![Action::Osc(b"0;abc".to_vec(), Terminator::Bel)]
    );
    // ESC not followed by '\' aborts the OSC and starts a new sequence.
    assert_eq!(
        parse(b"\x1b]0;x\x1b[1m"),
        vec![csi(&[p(1)], None, &[], b'm')]
    );
    // A raw 0x9C byte is invalid UTF-8, not ST.
    assert_eq!(
        parse(b"\x1b]0;x\x9c\x07"),
        vec![Action::Osc(
            "0;x\u{fffd}".as_bytes().to_vec(),
            Terminator::Bel
        )]
    );
    // Unterminated: nothing yet.
    assert_eq!(parse(b"\x1b]0;x"), vec![]);
}

#[test]
fn dcs_is_streamed() {
    let a = parse(b"\x1bP1$qm\x1b\\");
    assert_eq!(
        a,
        vec![
            Action::Hook {
                params: vec![p(1)],
                private: None,
                intermediates: b"$".to_vec(),
                final_byte: b'q',
                truncated: false
            },
            Action::Put(b"m".to_vec()),
            Action::Unhook(false)
        ]
    );
    // C0 and DEL inside DCS data are ignored (spec: inside strings).
    let a = parse(b"\x1bP+qa\nb\x7fc\x1b\\");
    assert_eq!(a[1], Action::Put(b"abc".to_vec()));
    // UTF-8 data is passed re-encoded.
    let a = parse("\x1bPqé\x1b\\".as_bytes());
    assert_eq!(a[1], Action::Put("é".as_bytes().to_vec()));
    // ESC that is not ST aborts.
    let a = parse(b"\x1bPqab\x1b[m");
    assert_eq!(&a[2..], &[Action::Unhook(true), csi(&[], None, &[], b'm')]);
    // BEL does not terminate DCS.
    let a = parse(b"\x1bPqa\x07b\x1b\\");
    assert_eq!(a[1], Action::Put(b"ab".to_vec()));
    // DCS with an invalid header goes to dcs ignore: nothing at all.
    assert_eq!(parse(b"\x1bP1?qdata\x1b\\Z"), vec![print("Z")]);
    assert_eq!(parse(b"\x1bP 1qdata\x1b\\Z"), vec![print("Z")]);
    // C0 in the DCS header is ignored (DEC parser: dcs entry/param ignore).
    let a = parse(b"\x1bP1\n;2|x\x1b\\");
    assert!(
        matches!(&a[0], Action::Hook { params, final_byte: b'|', .. } if params == &vec![p(1), p(2)])
    );
}

#[test]
fn sos_pm_apc_strings() {
    assert_eq!(
        parse(b"\x1b_Gabc\x1b\\"),
        vec![Action::Str(StringKind::Apc, b"Gabc".to_vec())]
    );
    assert_eq!(
        parse(b"\x1b^pm\x1b\\"),
        vec![Action::Str(StringKind::Pm, b"pm".to_vec())]
    );
    assert_eq!(
        parse(b"\x1bXsos\x1b\\"),
        vec![Action::Str(StringKind::Sos, b"sos".to_vec())]
    );
    // BEL is ignored inside these strings; it is an OSC-only terminator.
    assert_eq!(
        parse(b"\x1b_a\x07b\x1b\\"),
        vec![Action::Str(StringKind::Apc, b"ab".to_vec())]
    );
    // Aborted by ESC that is not ST: not dispatched.
    assert_eq!(parse(b"\x1b_abc\x1b7"), vec![Action::Esc(vec![], b'7')]);
}

#[test]
fn c1_ignore_policy_drops_c1_everywhere() {
    // U+009B (CSI) and U+0085 (NEL) as UTF-8.
    assert_eq!(
        parse("a\u{9b}31mb\u{85}c".as_bytes()),
        vec![print("a31mbc")]
    );
    // Inside a sequence: as if absent.
    assert_eq!(
        parse("\x1b[3\u{90}1m".as_bytes()),
        vec![csi(&[p(31)], None, &[], b'm')]
    );
    // Inside a string: as if absent, even between ESC and '\'.
    assert_eq!(
        parse("\x1b]0;a\u{9c}b\x1b\u{9c}\\".as_bytes()),
        vec![Action::Osc(b"0;ab".to_vec(), Terminator::St)]
    );
}

#[test]
fn c1_execute_policy_acts_as_esc_fe() {
    let x = |b: &[u8]| parse_with(&Limits::default(), C1Policy::Execute, b);
    assert_eq!(
        x("\u{9b}31m".as_bytes()),
        vec![csi(&[p(31)], None, &[], b'm')]
    );
    assert_eq!(
        x("\u{9d}0;t\u{9c}".as_bytes()),
        vec![Action::Osc(b"0;t".to_vec(), Terminator::St)]
    );
    assert_eq!(
        x("\u{9f}g\u{9c}".as_bytes()),
        vec![Action::Str(StringKind::Apc, b"g".to_vec())]
    );
    assert_eq!(
        x("\u{98}s\u{9c}".as_bytes()),
        vec![Action::Str(StringKind::Sos, b"s".to_vec())]
    );
    assert_eq!(
        x("\u{9e}m\u{9c}".as_bytes()),
        vec![Action::Str(StringKind::Pm, b"m".to_vec())]
    );
    let a = x("\u{90}qd\u{9c}".as_bytes());
    assert!(matches!(
        a.as_slice(),
        [
            Action::Hook {
                final_byte: b'q',
                ..
            },
            Action::Put(_),
            Action::Unhook(false)
        ]
    ));
    // Non-introducer C1: executed, and aborts a sequence in progress.
    assert_eq!(
        x("a\u{85}b".as_bytes()),
        vec![print("a"), Action::Execute(0x85), print("b")]
    );
    assert_eq!(
        x("\x1b[1\u{84}m".as_bytes()),
        vec![Action::Execute(0x84), print("m")]
    );
    // ST outside a string: back to ground, nothing else.
    assert_eq!(x("\x1b[1\u{9c}m".as_bytes()), vec![print("m")]);
    assert_eq!(x("\u{9c}".as_bytes()), vec![]);
    // An introducer aborts a string in progress.
    assert_eq!(
        x("\x1b]0;x\u{9b}m".as_bytes()),
        vec![csi(&[], None, &[], b'm')]
    );
    let a = x("\x1bPqd\u{9b}m".as_bytes());
    assert_eq!(&a[2..], &[Action::Unhook(true), csi(&[], None, &[], b'm')]);
}

#[test]
fn vt52_grammar_and_mode_requests() {
    let mut parser = Parser::new(&Limits::default(), C1Policy::Ignore);
    let mut r = Recorder::with_mode_switching();
    parser.advance(&mut r, b"\x1b[?2l");
    assert_eq!(parser.mode(), ParserMode::Vt52, "polled after CSI dispatch");
    parser.advance(&mut r, b"\x1bA\x1bY%*x\x1b[\x1bY\n !\x1b<\x1b[1m");
    assert_eq!(parser.mode(), ParserMode::Ansi, "polled after ESC dispatch");
    assert_eq!(
        normalize(&r.actions[1..]),
        vec![
            Action::Esc(vec![], b'A'),
            Action::Vt52Cup(5, 10),
            print("x"),
            Action::Esc(vec![], b'['),
            Action::Execute(b'\n'),
            Action::Vt52Cup(0, 1),
            Action::Esc(vec![], b'<'),
            csi(&[p(1)], None, &[], b'm'),
        ]
    );
    // C1 is dropped in VT52 mode even under Execute.
    let mut parser = Parser::new(&Limits::default(), C1Policy::Execute);
    parser.set_mode(ParserMode::Vt52);
    let mut r = Recorder::new();
    parser.advance(&mut r, "a\u{85}\u{9b}b".as_bytes());
    assert_eq!(normalize(&r.actions), vec![print("ab")]);
}

#[test]
fn reset_returns_to_ground() {
    let mut parser = Parser::new(&Limits::default(), C1Policy::Ignore);
    let mut r = Recorder::new();
    parser.advance(&mut r, b"\x1b]0;abc");
    assert!(!parser.at_ground());
    parser.reset();
    assert!(parser.at_ground());
    assert!(parser.tail().bytes.is_empty());
    parser.advance(&mut r, b"x\x07");
    assert_eq!(normalize(&r.actions), vec![print("x"), Action::Execute(7)]);
}

#[test]
fn ascii_fast_path_is_used_and_split_runs_print_the_same() {
    let mut parser = Parser::new(&Limits::default(), C1Policy::Ignore);
    let mut r = Recorder::new();
    parser.advance(&mut r, b"hello, world, this is a long printable run\r\n");
    assert!(r.ascii_runs >= 1);
    assert_eq!(
        normalize(&r.actions),
        vec![
            print("hello, world, this is a long printable run"),
            Action::Execute(b'\r'),
            Action::Execute(b'\n')
        ]
    );
}
