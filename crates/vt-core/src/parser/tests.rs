//! State-level tests: one table row per transition of the DEC parser diagram
//! (vt100.net/emu/dec_ansi_parser), every byte of each row's range checked,
//! and the ASCII fast path against the slow path.

use super::*;
use crate::config::{C1Policy, Limits};

/// What a transition did, by kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum K {
    Print,
    Exec,
    Esc,
    Csi,
    Hook,
    Put,
    Unhook(bool),
    Osc,
    Str,
    Vt52,
}

#[derive(Default)]
struct Kinds(Vec<K>);

impl Perform for Kinds {
    fn print(&mut self, _: char) {
        self.0.push(K::Print);
    }
    fn print_ascii(&mut self, bytes: &[u8]) {
        for _ in bytes {
            self.0.push(K::Print);
        }
    }
    fn execute(&mut self, _: u8) {
        self.0.push(K::Exec);
    }
    fn csi_dispatch(&mut self, _: &Csi<'_>) {
        self.0.push(K::Csi);
    }
    fn esc_dispatch(&mut self, _: &[u8], _: u8) {
        self.0.push(K::Esc);
    }
    fn osc_dispatch(&mut self, _: &Osc<'_>) {
        self.0.push(K::Osc);
    }
    fn dcs_hook(&mut self, _: &Dcs<'_>) {
        self.0.push(K::Hook);
    }
    fn dcs_put(&mut self, _: &[u8]) {
        self.0.push(K::Put);
    }
    fn dcs_unhook(&mut self, aborted: bool) {
        self.0.push(K::Unhook(aborted));
    }
    fn string_dispatch(&mut self, _: StringKind, _: &[u8]) {
        self.0.push(K::Str);
    }
    fn vt52_cursor_position(&mut self, _: u8, _: u8) {
        self.0.push(K::Vt52);
    }
}

use State as S;

/// Bytes that bring a fresh parser into `state`.
fn prefix(state: S) -> &'static [u8] {
    match state {
        S::Ground => b"",
        S::Escape => b"\x1b",
        S::EscapeIntermediate => b"\x1b(",
        S::CsiEntry => b"\x1b[",
        S::CsiParam => b"\x1b[1",
        S::CsiIntermediate => b"\x1b[1 ",
        S::CsiIgnore => b"\x1b[1?",
        S::DcsEntry => b"\x1bP",
        S::DcsParam => b"\x1bP1",
        S::DcsIntermediate => b"\x1bP1$",
        S::DcsPassthrough => b"\x1bP1$q",
        S::DcsIgnore => b"\x1bP1?",
        S::OscString => b"\x1b]",
        S::SosPmApcString => b"\x1b_",
        S::Vt52Line => b"\x1bY",
        S::Vt52Column => b"\x1bY!",
    }
}

const ALL: [S; 14] = [
    S::Ground,
    S::Escape,
    S::EscapeIntermediate,
    S::CsiEntry,
    S::CsiParam,
    S::CsiIntermediate,
    S::CsiIgnore,
    S::DcsEntry,
    S::DcsParam,
    S::DcsIntermediate,
    S::DcsPassthrough,
    S::DcsIgnore,
    S::OscString,
    S::SosPmApcString,
];

fn parser_in(state: S, c1: C1Policy, vt52: bool) -> Parser {
    let mut p = Parser::new(&Limits::default(), c1);
    if vt52 {
        p.set_mode(ParserMode::Vt52);
    }
    let mut k = Kinds::default();
    p.advance(&mut k, prefix(state));
    assert_eq!(p.state, state, "prefix for {state:?}");
    p
}

/// One transition: from `from`, every code point in `lo..=hi` performs
/// `actions` and leads to `to`.
struct T {
    from: S,
    lo: u32,
    hi: u32,
    actions: &'static [K],
    to: S,
}

const fn t(from: S, lo: u32, hi: u32, actions: &'static [K], to: S) -> T {
    T {
        from,
        lo,
        hi,
        actions,
        to,
    }
}

fn check(row: &T, c1: C1Policy, vt52: bool) {
    for cp in row.lo..=row.hi {
        let mut p = parser_in(row.from, c1, vt52);
        let mut k = Kinds::default();
        let ch = char::from_u32(cp).expect("valid scalar");
        let mut buf = [0; 4];
        p.advance(&mut k, ch.encode_utf8(&mut buf).as_bytes());
        assert_eq!(k.0, row.actions, "{:?} --{cp:#04x}--> actions", row.from);
        assert_eq!(p.state, row.to, "{:?} --{cp:#04x}--> state", row.from);
        assert!(!p.string_esc);
    }
}

const NONE: &[K] = &[];
const EXEC: &[K] = &[K::Exec];

/// C0 other than CAN, SUB, ESC: 0x00..=0x17, 0x19, 0x1C..=0x1F.
fn c0_rows(from: S, actions: &'static [K], to: S) -> [T; 3] {
    [
        t(from, 0x00, 0x17, actions, to),
        t(from, 0x19, 0x19, actions, to),
        t(from, 0x1c, 0x1f, actions, to),
    ]
}

/// The transitions of the published diagram, ANSI mode, as this parser
/// implements them. Rows that deliberately differ from the diagram say so.
fn ansi_table() -> Vec<T> {
    let mut v = Vec::new();
    // ground
    v.extend(c0_rows(S::Ground, EXEC, S::Ground));
    v.push(t(S::Ground, 0x20, 0x7e, &[K::Print], S::Ground));
    // Deviation: U+00A0 and above print (no GL folding of 0xA0..=0xFF).
    v.push(t(S::Ground, 0xa0, 0xff, &[K::Print], S::Ground));
    // escape
    v.extend(c0_rows(S::Escape, EXEC, S::Escape));
    v.push(t(S::Escape, 0x20, 0x2f, NONE, S::EscapeIntermediate));
    for (lo, hi) in [
        (0x30, 0x4f),
        (0x51, 0x57),
        (0x59, 0x5a),
        (0x5c, 0x5c),
        (0x60, 0x7e),
    ] {
        v.push(t(S::Escape, lo, hi, &[K::Esc], S::Ground));
    }
    v.push(t(S::Escape, 0x5b, 0x5b, NONE, S::CsiEntry));
    v.push(t(S::Escape, 0x5d, 0x5d, NONE, S::OscString));
    v.push(t(S::Escape, 0x50, 0x50, NONE, S::DcsEntry));
    for b in [0x58, 0x5e, 0x5f] {
        v.push(t(S::Escape, b, b, NONE, S::SosPmApcString));
    }
    // escape intermediate
    v.extend(c0_rows(S::EscapeIntermediate, EXEC, S::EscapeIntermediate));
    v.push(t(
        S::EscapeIntermediate,
        0x20,
        0x2f,
        NONE,
        S::EscapeIntermediate,
    ));
    v.push(t(S::EscapeIntermediate, 0x30, 0x7e, &[K::Esc], S::Ground));
    // csi entry
    v.extend(c0_rows(S::CsiEntry, EXEC, S::CsiEntry));
    v.push(t(S::CsiEntry, 0x20, 0x2f, NONE, S::CsiIntermediate));
    v.push(t(S::CsiEntry, 0x30, 0x39, NONE, S::CsiParam));
    // Deviation: ':' is a sub-parameter separator (diagram: csi ignore).
    v.push(t(S::CsiEntry, 0x3a, 0x3a, NONE, S::CsiParam));
    v.push(t(S::CsiEntry, 0x3b, 0x3b, NONE, S::CsiParam));
    v.push(t(S::CsiEntry, 0x3c, 0x3f, NONE, S::CsiParam));
    v.push(t(S::CsiEntry, 0x40, 0x7e, &[K::Csi], S::Ground));
    // csi param
    v.extend(c0_rows(S::CsiParam, EXEC, S::CsiParam));
    v.push(t(S::CsiParam, 0x30, 0x39, NONE, S::CsiParam));
    v.push(t(S::CsiParam, 0x3a, 0x3a, NONE, S::CsiParam)); // deviation, as above
    v.push(t(S::CsiParam, 0x3b, 0x3b, NONE, S::CsiParam));
    v.push(t(S::CsiParam, 0x3c, 0x3f, NONE, S::CsiIgnore));
    v.push(t(S::CsiParam, 0x20, 0x2f, NONE, S::CsiIntermediate));
    v.push(t(S::CsiParam, 0x40, 0x7e, &[K::Csi], S::Ground));
    // csi intermediate (the prefix holds one intermediate; a second fits)
    v.extend(c0_rows(S::CsiIntermediate, EXEC, S::CsiIntermediate));
    v.push(t(S::CsiIntermediate, 0x20, 0x2f, NONE, S::CsiIntermediate));
    v.push(t(S::CsiIntermediate, 0x30, 0x3f, NONE, S::CsiIgnore));
    v.push(t(S::CsiIntermediate, 0x40, 0x7e, &[K::Csi], S::Ground));
    // csi ignore
    v.extend(c0_rows(S::CsiIgnore, EXEC, S::CsiIgnore));
    v.push(t(S::CsiIgnore, 0x20, 0x3f, NONE, S::CsiIgnore));
    v.push(t(S::CsiIgnore, 0x40, 0x7e, NONE, S::Ground));
    // Deviation: non-ASCII in a CSI header sends it to csi ignore.
    for s in [S::CsiEntry, S::CsiParam, S::CsiIntermediate] {
        v.push(t(s, 0xa0, 0xff, NONE, S::CsiIgnore));
    }
    v.push(t(S::CsiIgnore, 0xa0, 0xff, NONE, S::CsiIgnore));
    // dcs entry
    v.extend(c0_rows(S::DcsEntry, NONE, S::DcsEntry));
    v.push(t(S::DcsEntry, 0x20, 0x2f, NONE, S::DcsIntermediate));
    v.push(t(S::DcsEntry, 0x30, 0x39, NONE, S::DcsParam));
    v.push(t(S::DcsEntry, 0x3a, 0x3a, NONE, S::DcsParam)); // deviation (diagram: dcs ignore)
    v.push(t(S::DcsEntry, 0x3b, 0x3b, NONE, S::DcsParam));
    v.push(t(S::DcsEntry, 0x3c, 0x3f, NONE, S::DcsParam));
    v.push(t(S::DcsEntry, 0x40, 0x7e, &[K::Hook], S::DcsPassthrough));
    // dcs param
    v.extend(c0_rows(S::DcsParam, NONE, S::DcsParam));
    v.push(t(S::DcsParam, 0x30, 0x3b, NONE, S::DcsParam));
    v.push(t(S::DcsParam, 0x3c, 0x3f, NONE, S::DcsIgnore));
    v.push(t(S::DcsParam, 0x20, 0x2f, NONE, S::DcsIntermediate));
    v.push(t(S::DcsParam, 0x40, 0x7e, &[K::Hook], S::DcsPassthrough));
    // dcs intermediate
    v.extend(c0_rows(S::DcsIntermediate, NONE, S::DcsIntermediate));
    v.push(t(S::DcsIntermediate, 0x20, 0x2f, NONE, S::DcsIntermediate));
    v.push(t(S::DcsIntermediate, 0x30, 0x3f, NONE, S::DcsIgnore));
    v.push(t(
        S::DcsIntermediate,
        0x40,
        0x7e,
        &[K::Hook],
        S::DcsPassthrough,
    ));
    for s in [S::DcsEntry, S::DcsParam, S::DcsIntermediate] {
        v.push(t(s, 0xa0, 0xff, NONE, S::DcsIgnore));
    }
    // dcs passthrough. Deviation: C0 is ignored (spec: inside strings),
    // the diagram puts it.
    v.extend(c0_rows(S::DcsPassthrough, NONE, S::DcsPassthrough));
    v.push(t(
        S::DcsPassthrough,
        0x20,
        0x7e,
        &[K::Put],
        S::DcsPassthrough,
    ));
    v.push(t(
        S::DcsPassthrough,
        0xa0,
        0xff,
        &[K::Put],
        S::DcsPassthrough,
    ));
    // dcs ignore
    v.extend(c0_rows(S::DcsIgnore, NONE, S::DcsIgnore));
    v.push(t(S::DcsIgnore, 0x20, 0x7e, NONE, S::DcsIgnore));
    v.push(t(S::DcsIgnore, 0xa0, 0xff, NONE, S::DcsIgnore));
    // osc string. Deviation: BEL terminates (xterm ctlseqs).
    v.push(t(S::OscString, 0x00, 0x06, NONE, S::OscString));
    v.push(t(S::OscString, 0x07, 0x07, &[K::Osc], S::Ground));
    v.push(t(S::OscString, 0x08, 0x17, NONE, S::OscString));
    v.push(t(S::OscString, 0x19, 0x19, NONE, S::OscString));
    v.push(t(S::OscString, 0x1c, 0x1f, NONE, S::OscString));
    v.push(t(S::OscString, 0x20, 0x7e, NONE, S::OscString));
    v.push(t(S::OscString, 0xa0, 0xff, NONE, S::OscString));
    // sos/pm/apc string
    v.extend(c0_rows(S::SosPmApcString, NONE, S::SosPmApcString));
    v.push(t(S::SosPmApcString, 0x20, 0x7e, NONE, S::SosPmApcString));
    v.push(t(S::SosPmApcString, 0xa0, 0xff, NONE, S::SosPmApcString));
    // Escape states ignore non-ASCII (deviation, no GL folding).
    for s in [S::Escape, S::EscapeIntermediate] {
        v.push(t(s, 0xa0, 0xff, NONE, s));
    }
    // DEL is ignored everywhere (osc string: deviation, the diagram puts it).
    for s in ALL {
        v.push(t(s, 0x7f, 0x7f, NONE, s));
    }
    v
}

#[test]
fn ansi_transitions() {
    let table = ansi_table();
    for row in &table {
        check(row, C1Policy::Ignore, false);
    }
    // Every state has rows covering all of 0x00..=0x7F except the anywhere
    // bytes (CAN, SUB, ESC), which are tested below.
    for s in ALL {
        for b in 0..0x80u32 {
            if matches!(b, 0x18 | 0x1a | 0x1b) {
                continue;
            }
            let n = table
                .iter()
                .filter(|r| r.from == s && (r.lo..=r.hi).contains(&b))
                .count();
            assert_eq!(n, 1, "{s:?} byte {b:#04x} covered by {n} rows");
        }
    }
}

/// Unhook first when leaving DCS passthrough other than by ST.
fn abort_prefix(s: S) -> &'static [K] {
    if s == S::DcsPassthrough {
        &[K::Unhook(true)]
    } else {
        NONE
    }
}

#[test]
fn anywhere_can_and_sub() {
    for s in ALL {
        for b in [0x18u8, 0x1a] {
            let mut p = parser_in(s, C1Policy::Ignore, false);
            let mut k = Kinds::default();
            p.advance(&mut k, &[b]);
            let mut want = abort_prefix(s).to_vec();
            want.push(K::Exec);
            assert_eq!(k.0, want, "{s:?} {b:#x}");
            assert_eq!(p.state, S::Ground);
            assert!(p.at_ground());
        }
    }
}

#[test]
fn anywhere_esc() {
    for s in ALL {
        let mut p = parser_in(s, C1Policy::Ignore, false);
        let mut k = Kinds::default();
        p.advance(&mut k, b"\x1b");
        assert!(k.0.is_empty(), "{s:?}");
        if s.is_string() {
            // ESC inside a string waits for '\' (ST).
            assert_eq!(p.state, s);
            assert!(p.string_esc);
            let mut q = p.clone();
            q.advance(&mut k, b"\\");
            let want: &[K] = match s {
                S::OscString => &[K::Osc],
                S::SosPmApcString => &[K::Str],
                S::DcsPassthrough => &[K::Unhook(false)],
                _ => NONE,
            };
            assert_eq!(k.0, want, "{s:?} ST");
            assert_eq!(q.state, S::Ground);
            // Anything else aborts the string and continues as an escape.
            let mut k = Kinds::default();
            p.advance(&mut k, b"7");
            let mut want = abort_prefix(s).to_vec();
            want.push(K::Esc);
            assert_eq!(k.0, want, "{s:?} ESC 7");
            assert_eq!(p.state, S::Ground);
        } else {
            assert_eq!(p.state, S::Escape, "{s:?}");
            assert_eq!(p.tail().bytes, b"\x1b");
        }
    }
}

#[test]
fn anywhere_c1_under_execute() {
    for s in ALL {
        for cp in 0x80u32..=0x9f {
            let mut p = parser_in(s, C1Policy::Execute, false);
            let mut k = Kinds::default();
            let mut buf = [0; 4];
            let ch = char::from_u32(cp).unwrap_or_default();
            p.advance(&mut k, ch.encode_utf8(&mut buf).as_bytes());
            let (want, to): (Vec<K>, S) = match cp {
                0x90 => (abort_prefix(s).to_vec(), S::DcsEntry),
                0x9b => (abort_prefix(s).to_vec(), S::CsiEntry),
                0x9d => (abort_prefix(s).to_vec(), S::OscString),
                0x98 | 0x9e | 0x9f => (abort_prefix(s).to_vec(), S::SosPmApcString),
                0x9c => (
                    match s {
                        S::OscString => vec![K::Osc],
                        S::SosPmApcString => vec![K::Str],
                        S::DcsPassthrough => vec![K::Unhook(false)],
                        _ => vec![],
                    },
                    S::Ground,
                ),
                _ => {
                    let mut w = abort_prefix(s).to_vec();
                    w.push(K::Exec);
                    (w, S::Ground)
                }
            };
            assert_eq!(k.0, want, "{s:?} {cp:#x}");
            assert_eq!(p.state, to, "{s:?} {cp:#x}");
        }
    }
}

#[test]
fn anywhere_c1_under_ignore_is_absent() {
    for s in ALL {
        for cp in 0x80u32..=0x9f {
            let mut p = parser_in(s, C1Policy::Ignore, false);
            let before = p.tail().bytes.to_vec();
            let mut k = Kinds::default();
            let mut buf = [0; 4];
            let ch = char::from_u32(cp).unwrap_or_default();
            p.advance(&mut k, ch.encode_utf8(&mut buf).as_bytes());
            assert!(k.0.is_empty());
            assert_eq!(p.state, s);
            assert_eq!(p.tail().bytes, &before[..], "dropped C1 leaves no trace");
        }
    }
}

#[test]
fn vt52_transitions() {
    let mut v = Vec::new();
    v.extend(c0_rows(S::Escape, EXEC, S::Escape));
    v.push(t(S::Escape, 0x20, 0x58, &[K::Esc], S::Ground));
    v.push(t(S::Escape, 0x59, 0x59, NONE, S::Vt52Line));
    v.push(t(S::Escape, 0x5a, 0x7e, &[K::Esc], S::Ground));
    v.extend(c0_rows(S::Vt52Line, EXEC, S::Vt52Line));
    v.push(t(S::Vt52Line, 0x20, 0x7e, NONE, S::Vt52Column));
    v.extend(c0_rows(S::Vt52Column, EXEC, S::Vt52Column));
    v.push(t(S::Vt52Column, 0x20, 0x7e, &[K::Vt52], S::Ground));
    v.extend(c0_rows(S::Ground, EXEC, S::Ground));
    v.push(t(S::Ground, 0x20, 0x7e, &[K::Print], S::Ground));
    for s in [S::Vt52Line, S::Vt52Column, S::Escape] {
        v.push(t(s, 0x7f, 0x7f, NONE, s));
        v.push(t(s, 0xa0, 0xff, NONE, s));
    }
    for row in &v {
        check(row, C1Policy::Execute, true);
    }
    for s in [S::Vt52Line, S::Vt52Column] {
        let mut p = parser_in(s, C1Policy::Ignore, true);
        let mut k = Kinds::default();
        p.advance(&mut k, b"\x18");
        assert_eq!(k.0, [K::Exec]);
        assert_eq!(p.state, S::Ground);
        let mut p = parser_in(s, C1Policy::Ignore, true);
        p.advance(&mut k, b"\x1b");
        assert_eq!(p.state, S::Escape);
    }
}

#[test]
fn params_record_values_and_flags() {
    let mut p = Parser::new(&Limits::default(), C1Policy::Ignore);
    let mut k = Kinds::default();
    p.advance(&mut k, b"\x1b[?1;:22:;");
    assert_eq!(p.private, Some(b'?'));
    let got: Vec<_> = (0..p.params.len())
        .map(|i| (p.params.get(i), p.params.is_sub(i)))
        .collect();
    assert_eq!(
        got,
        [
            (Some(1), false),
            (None, false),
            (Some(22), true),
            (None, true),
            (None, false)
        ]
    );
    // The tail is the canonical header: insignificant bytes are left out.
    let mut p = Parser::new(&Limits::default(), C1Policy::Ignore);
    p.advance(&mut k, b"\x1b[0007\x7f;99999999");
    assert_eq!(p.tail().bytes, b"\x1b[7;65535");
    let mut p = Parser::new(&Limits::default(), C1Policy::Ignore);
    p.advance(&mut k, b"\x1bP>1;;:2:$");
    assert_eq!(p.tail().bytes, b"\x1bP>1;;:2:$");
}

// ----- ASCII fast path versus slow path ------------------------------------

/// Records everything as text so that two runs can be compared; prints are
/// merged so the fast path's runs and the slow path's characters compare
/// equal.
#[derive(Default)]
struct Text {
    out: String,
    printing: bool,
    putting: bool,
}

impl Text {
    fn ev(&mut self, s: std::fmt::Arguments<'_>) {
        use std::fmt::Write;
        self.printing = false;
        self.putting = false;
        let _ = write!(self.out, "\n{s}");
    }
}

impl Perform for Text {
    fn print(&mut self, c: char) {
        if !self.printing {
            self.out.push_str("\nP:");
            self.printing = true;
            self.putting = false;
        }
        self.out.push(c);
    }
    fn execute(&mut self, c: u8) {
        self.ev(format_args!("X {c}"));
    }
    fn csi_dispatch(&mut self, c: &Csi<'_>) {
        self.ev(format_args!(
            "C {:?} {:?} {:?} {} {}",
            c.params, c.private, c.intermediates, c.final_byte, c.params_truncated
        ));
    }
    fn esc_dispatch(&mut self, i: &[u8], f: u8) {
        self.ev(format_args!("E {i:?} {f}"));
    }
    fn osc_dispatch(&mut self, o: &Osc<'_>) {
        self.ev(format_args!("O {:?} {:?}", o.payload, o.terminator));
    }
    fn dcs_hook(&mut self, d: &Dcs<'_>) {
        self.ev(format_args!(
            "H {:?} {:?} {}",
            d.params, d.intermediates, d.final_byte
        ));
    }
    fn dcs_put(&mut self, d: &[u8]) {
        // DCS data may arrive in chunks of any size: merge consecutive puts.
        if !self.putting {
            self.ev(format_args!("U:"));
            self.putting = true;
        }
        self.out.push_str(&String::from_utf8_lossy(d));
    }
    fn dcs_unhook(&mut self, a: bool) {
        self.ev(format_args!("N {a}"));
    }
    fn string_dispatch(&mut self, k: StringKind, d: &[u8]) {
        self.ev(format_args!("S {k:?} {d:?}"));
    }
}

/// Small deterministic generator (xorshift64).
fn stream(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed | 1;
    let pieces: [&[u8]; 12] = [
        b"hello world ",
        b"\x1b[1;31m",
        b"\r\n",
        "é€😀".as_bytes(),
        b"\x1b]0;t\x07",
        b"\xe2\x82",
        b"\x1bPq#0\x1b\\",
        b"\x7f",
        b"\xff",
        b"\x1b",
        b"0123456789abcdef0123",
        b"\t",
    ];
    let mut v = Vec::with_capacity(len + 32);
    while v.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let i = usize::try_from(x % 13).unwrap_or(0);
        match pieces.get(i) {
            Some(p) => v.extend_from_slice(p),
            None => v.push(x.to_le_bytes()[3]),
        }
    }
    v
}

#[test]
fn utf8_fast_path_equals_slow_path_for_every_lead_and_second_byte() {
    for c1 in [C1Policy::Ignore, C1Policy::Execute] {
        for b0 in 0x80..=0xffu8 {
            for b1 in 0..=0xffu8 {
                for tail in [&[0x80u8, 0xbf, 0x80][..], b"\x80", b""] {
                    let mut input = vec![b0, b1];
                    input.extend_from_slice(tail);
                    input.push(b'z');
                    let mut fast = Parser::new(&Limits::default(), c1);
                    let mut slow = fast.clone();
                    let (mut a, mut b) = (Text::default(), Text::default());
                    fast.advance(&mut a, &input);
                    slow.advance_slow(&mut b, &input);
                    assert_eq!(a.out, b.out, "{input:02x?}");
                }
            }
        }
    }
}

#[test]
fn fast_path_equals_slow_path() {
    let mut inputs: Vec<Vec<u8>> = (0..200).map(|s| stream(s * 7919 + 1, 600)).collect();
    inputs.push((0x20..0x7f).cycle().take(5000).collect());
    let corpus =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../vt-conformance/corpus/basic");
    if let Ok(dirs) = std::fs::read_dir(corpus) {
        for d in dirs.flatten() {
            if let Ok(b) = std::fs::read(d.path().join("stream.bin")) {
                inputs.push(b);
            }
        }
    }
    for (i, input) in inputs.iter().enumerate() {
        let mut fast = Parser::new(&Limits::default(), C1Policy::Ignore);
        let mut slow = fast.clone();
        let (mut a, mut b) = (Text::default(), Text::default());
        for chunk in input.chunks(97) {
            fast.advance(&mut a, chunk);
            slow.advance_slow(&mut b, chunk);
        }
        assert_eq!(a.out, b.out, "input {i}");
        assert_eq!(fast.tail(), slow.tail(), "input {i}");
    }
}
