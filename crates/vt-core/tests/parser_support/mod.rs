//! Shared helpers for the parser integration tests: a recording `Perform`,
//! action normalisation, a deterministic PRNG, a stream generator and the
//! corpus loader. No dependencies.

#![allow(dead_code)]

use crabitty_vt_core::config::{C1Policy, Limits};
use crabitty_vt_core::parser::{
    Csi, Dcs, Osc, Parser, ParserMode, Perform, StringKind, Terminator,
};

/// One parser action with owned data. Consecutive prints and consecutive DCS
/// puts are merged, because the parser may deliver them in chunks of any size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Print(String),
    Execute(u8),
    Csi {
        params: Vec<(Option<u16>, bool)>,
        private: Option<u8>,
        intermediates: Vec<u8>,
        final_byte: u8,
        truncated: bool,
    },
    Esc(Vec<u8>, u8),
    Osc(Vec<u8>, Terminator),
    Hook {
        params: Vec<(Option<u16>, bool)>,
        private: Option<u8>,
        intermediates: Vec<u8>,
        final_byte: u8,
        truncated: bool,
    },
    Put(Vec<u8>),
    Unhook(bool),
    Str(StringKind, Vec<u8>),
    Vt52Cup(u8, u8),
}

fn params_of(p: &crabitty_vt_core::parser::Params) -> Vec<(Option<u16>, bool)> {
    (0..p.len()).map(|i| (p.get(i), p.is_sub(i))).collect()
}

/// A `Perform` that records every action. It also behaves like the executor
/// for grammar switches: `CSI ? 2 l` (DECANM reset) requests VT52 and VT52
/// `ESC <` requests ANSI, so mode changes are covered by the property tests.
#[derive(Default, Debug)]
pub struct Recorder {
    pub actions: Vec<Action>,
    /// Whether `print_ascii` was used at least once (fast path taken).
    pub ascii_runs: usize,
    pending_mode: Option<ParserMode>,
    in_vt52: bool,
    /// Emulate DECANM switching.
    pub switch_modes: bool,
}

impl Recorder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_mode_switching() -> Self {
        Self {
            switch_modes: true,
            ..Self::default()
        }
    }

    fn push_print(&mut self, s: &str) {
        if let Some(Action::Print(prev)) = self.actions.last_mut() {
            prev.push_str(s);
        } else {
            self.actions.push(Action::Print(s.to_owned()));
        }
    }
}

impl Perform for Recorder {
    fn print(&mut self, c: char) {
        let mut b = [0; 4];
        self.push_print(c.encode_utf8(&mut b));
    }

    fn print_ascii(&mut self, bytes: &[u8]) {
        assert!(!bytes.is_empty(), "empty ASCII run");
        assert!(
            bytes.iter().all(|b| (0x20..=0x7e).contains(b)),
            "non-printable byte in ASCII run: {bytes:?}"
        );
        self.ascii_runs += 1;
        let s: String = bytes.iter().map(|&b| char::from(b)).collect();
        self.push_print(&s);
    }

    fn execute(&mut self, control: u8) {
        assert_ne!(control, 0x1b, "ESC must never be executed");
        self.actions.push(Action::Execute(control));
    }

    fn csi_dispatch(&mut self, csi: &Csi<'_>) {
        assert!(csi.intermediates.len() <= 2);
        assert!((0x40..=0x7e).contains(&csi.final_byte));
        if self.switch_modes
            && csi.private == Some(b'?')
            && csi.final_byte == b'l'
            && csi.params.get(0) == Some(2)
        {
            self.pending_mode = Some(ParserMode::Vt52);
            self.in_vt52 = true;
        }
        self.actions.push(Action::Csi {
            params: params_of(csi.params),
            private: csi.private,
            intermediates: csi.intermediates.to_vec(),
            final_byte: csi.final_byte,
            truncated: csi.params_truncated,
        });
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], final_byte: u8) {
        assert!(intermediates.len() <= 2);
        if self.switch_modes && self.in_vt52 && final_byte == b'<' {
            self.pending_mode = Some(ParserMode::Ansi);
            self.in_vt52 = false;
        }
        self.actions
            .push(Action::Esc(intermediates.to_vec(), final_byte));
    }

    fn osc_dispatch(&mut self, osc: &Osc<'_>) {
        assert!(
            std::str::from_utf8(osc.payload).is_ok(),
            "OSC payload not UTF-8"
        );
        self.actions
            .push(Action::Osc(osc.payload.to_vec(), osc.terminator));
    }

    fn dcs_hook(&mut self, dcs: &Dcs<'_>) {
        self.actions.push(Action::Hook {
            params: params_of(dcs.params),
            private: dcs.private,
            intermediates: dcs.intermediates.to_vec(),
            final_byte: dcs.final_byte,
            truncated: dcs.params_truncated,
        });
    }

    fn dcs_put(&mut self, data: &[u8]) {
        if let Some(Action::Put(prev)) = self.actions.last_mut() {
            prev.extend_from_slice(data);
        } else {
            self.actions.push(Action::Put(data.to_vec()));
        }
    }

    fn dcs_unhook(&mut self, aborted: bool) {
        self.actions.push(Action::Unhook(aborted));
    }

    fn string_dispatch(&mut self, kind: StringKind, payload: &[u8]) {
        self.actions.push(Action::Str(kind, payload.to_vec()));
    }

    fn vt52_cursor_position(&mut self, line: u8, column: u8) {
        self.actions.push(Action::Vt52Cup(line, column));
    }

    fn take_mode_request(&mut self) -> Option<ParserMode> {
        self.pending_mode.take()
    }
}

/// Merges adjacent prints and adjacent puts (they may arrive in any chunking).
pub fn normalize(actions: &[Action]) -> Vec<Action> {
    let mut out: Vec<Action> = Vec::with_capacity(actions.len());
    for a in actions {
        match (out.last_mut(), a) {
            (Some(Action::Print(p)), Action::Print(s)) => p.push_str(s),
            (Some(Action::Put(p)), Action::Put(s)) => p.extend_from_slice(s),
            _ => out.push(a.clone()),
        }
    }
    out
}

/// Parses `bytes` in one call with a fresh parser.
pub fn parse(bytes: &[u8]) -> Vec<Action> {
    parse_with(&Limits::default(), C1Policy::Ignore, bytes)
}

pub fn parse_with(limits: &Limits, c1: C1Policy, bytes: &[u8]) -> Vec<Action> {
    let mut p = Parser::new(limits, c1);
    let mut r = Recorder::new();
    p.advance(&mut r, bytes);
    normalize(&r.actions)
}

/// Xorshift64* PRNG: deterministic, no dependency.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// Uniform-ish in `0..n` (`n > 0`).
    pub fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }

    pub fn byte(&mut self) -> u8 {
        self.next_u64() as u8
    }

    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

fn push_params(rng: &mut Rng, out: &mut Vec<u8>) {
    let n = rng.below(40);
    for i in 0..n {
        if i > 0 {
            out.push(if rng.below(5) == 0 { b':' } else { b';' });
        }
        match rng.below(6) {
            0 => {}
            1 => out.extend_from_slice(b"65536"),
            2 => out.extend_from_slice(b"0000123456789"),
            _ => out.extend_from_slice(rng.below(300).to_string().as_bytes()),
        }
    }
}

fn push_string_body(rng: &mut Rng, out: &mut Vec<u8>, max: usize) {
    let n = rng.below(max);
    for _ in 0..n {
        match rng.below(12) {
            0 => out.extend_from_slice("é".as_bytes()),
            1 => out.push(rng.byte() & 0x1f),
            2 => out.push(0x7f),
            3 => out.push(rng.byte()),
            _ => out.push(b' ' + (rng.below(95) as u8)),
        }
    }
}

/// A random stream built from fragments that exercise every state.
pub fn generate(rng: &mut Rng, fragments: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for _ in 0..fragments {
        match rng.below(22) {
            0..=3 => {
                let n = rng.below(40);
                out.extend((0..n).map(|_| b' ' + (rng.below(95) as u8)));
            }
            4 => out.extend_from_slice(
                rng.pick(&["é", "€", "😀", "\u{10ffff}", "\u{a0}"])
                    .as_bytes(),
            ),
            5 => out.push(rng.byte()),
            6 => out.push(rng.byte() & 0x1f),
            7 | 8 => {
                out.extend_from_slice(b"\x1b[");
                if rng.below(3) == 0 {
                    out.push(*rng.pick(b"<=>?"));
                }
                push_params(rng, &mut out);
                for _ in 0..rng.below(4) {
                    out.push(0x20 + rng.below(16) as u8);
                }
                if rng.below(8) == 0 {
                    out.push(rng.byte() & 0x1f);
                }
                out.push(0x40 + rng.below(63) as u8);
            }
            9 => {
                out.extend_from_slice(b"\x1b]");
                out.extend_from_slice(rng.below(200).to_string().as_bytes());
                out.push(b';');
                push_string_body(rng, &mut out, 120);
                out.extend_from_slice(rng.pick(&[
                    &b"\x07"[..],
                    b"\x1b\\",
                    b"\xc2\x9c",
                    b"\x18",
                    b"\x1bx",
                ]));
            }
            10 => {
                out.extend_from_slice(b"\x1bP");
                push_params(rng, &mut out);
                for _ in 0..rng.below(3) {
                    out.push(0x20 + rng.below(16) as u8);
                }
                out.push(0x40 + rng.below(63) as u8);
                push_string_body(rng, &mut out, 120);
                out.extend_from_slice(rng.pick(&[&b"\x1b\\"[..], b"\x07", b"\x1a", b"\x1b[m"]));
            }
            11 => {
                out.push(0x1b);
                out.push(*rng.pick(b"X^_"));
                push_string_body(rng, &mut out, 120);
                out.extend_from_slice(rng.pick(&[&b"\x1b\\"[..], b"\x18", b"\xc2\x9c"]));
            }
            12 => {
                out.push(0x1b);
                for _ in 0..rng.below(4) {
                    out.push(0x20 + rng.below(16) as u8);
                }
                out.push(0x30 + rng.below(79) as u8);
            }
            13 => {
                // C1 controls as UTF-8, including introducers.
                out.push(0xc2);
                out.push(0x80 + rng.below(32) as u8);
            }
            14 => out.extend_from_slice(rng.pick(&[&b"\x18"[..], b"\x1a", b"\x1b", b"\x7f"])),
            15 => {
                // Invalid or truncated UTF-8.
                out.extend_from_slice(rng.pick(&[
                    &b"\xe2\x82"[..],
                    b"\xf0\x9f\x98",
                    b"\xc0\x80",
                    b"\xed\xa0\x80",
                    b"\xf4\x90\x80\x80",
                    b"\xff",
                    b"\x80\xbf",
                ]));
            }
            16 => out.extend_from_slice(b"\x1b[?2l"),
            17 => {
                // VT52-shaped sequences (meaningful after `CSI ? 2 l`).
                out.extend_from_slice(rng.pick(&[&b"\x1bY"[..], b"\x1bA", b"\x1b<", b"\x1bY ("]));
                out.push(0x20 + rng.below(90) as u8);
            }
            18 => out.extend_from_slice(b"\x1b<"),
            19 => {
                let n = rng.below(60);
                out.extend_from_slice(b"\x1b[38:2::10:20:30;48;5;");
                out.extend_from_slice(n.to_string().as_bytes());
                out.push(b'm');
            }
            20 => out.extend_from_slice("\u{85}\u{9b}31m\u{9d}0;t\u{9c}\u{90}q\u{9c}".as_bytes()),
            _ => out.extend_from_slice(b"\r\n"),
        }
    }
    out
}

/// Every `stream.bin` in the conformance corpus, with its case path.
pub fn corpus_streams() -> Vec<(String, Vec<u8>)> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../vt-conformance/corpus");
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            let path = e.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.file_name().is_some_and(|n| n == "stream.bin") {
                let bytes = std::fs::read(&path).expect("read corpus stream");
                out.push((path.display().to_string(), bytes));
            }
        }
    }
    out.sort();
    assert!(!out.is_empty(), "no corpus streams found");
    out
}

/// Small caps so that the overflow paths run often in property tests.
pub fn small_limits() -> Limits {
    Limits {
        osc_max_bytes: 40,
        apc_max_bytes: 30,
        dcs_max_bytes: 50,
        ..Limits::default()
    }
}
