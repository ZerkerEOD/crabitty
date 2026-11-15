//! `parser` target: raw bytes into [`Parser`] with a checking [`Perform`].
//!
//! The checker enforces the parser contract of spec section 3 and the
//! [`Perform`] documentation: printable characters only reach `print`,
//! parameter and intermediate caps, final byte ranges, OSC payloads are
//! UTF-8 without controls, DCS data only between hook and unhook, VT52
//! actions only in VT52 mode, and string caps.

use hermitty_vt_core::config::{C1Policy, Limits, MAX_INTERMEDIATES, MAX_PARAMS};
use hermitty_vt_core::parser::{
    Csi, Dcs, Osc, Params, Parser, ParserMode, Perform, StringKind, Terminator,
};

use crate::reader::Reader;

/// One parser action, normalised so that chunking cannot change the
/// sequence: consecutive prints merge, consecutive DCS data merges.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Printed text (`print` and `print_ascii` merged).
    Print(String),
    /// `execute`.
    Execute(u8),
    /// `csi_dispatch`.
    Csi(Seq),
    /// `esc_dispatch`.
    Esc(Vec<u8>, u8),
    /// `osc_dispatch`.
    Osc(Vec<u8>, Terminator),
    /// `dcs_hook`.
    Hook(Seq),
    /// `dcs_put`, merged.
    Put(Vec<u8>),
    /// `dcs_unhook`.
    Unhook(bool),
    /// `string_dispatch`.
    Str(StringKind, Vec<u8>),
    /// `vt52_cursor_position`.
    Vt52Cup(u8, u8),
    /// A grammar switch the checker requested and the parser took.
    Mode(ParserMode),
}

/// Owned copy of a CSI or DCS header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seq {
    /// `(value, is_sub)` per parameter.
    pub params: Vec<(Option<u16>, bool)>,
    /// Private marker.
    pub private: Option<u8>,
    /// Intermediates.
    pub intermediates: Vec<u8>,
    /// Final byte.
    pub final_byte: u8,
    /// Truncation flag.
    pub truncated: bool,
}

fn params_vec(p: &Params) -> Vec<(Option<u16>, bool)> {
    (0..p.len()).map(|i| (p.get(i), p.is_sub(i))).collect()
}

/// Parser configuration decoded from one header byte.
#[derive(Clone, Debug)]
pub struct ParserConfig {
    /// Caps.
    pub limits: Limits,
    /// C1 policy.
    pub c1: C1Policy,
}

impl ParserConfig {
    /// Bit 0: C1 policy; bits 1-2: OSC cap; bits 3-4: SOS/PM/APC cap. Small
    /// caps make the overflow paths reachable with short inputs.
    pub fn from_byte(h: u8) -> Self {
        let caps = [256usize, 1024, 4096, 1 << 20];
        let limits = Limits {
            osc_max_bytes: caps[usize::from((h >> 1) & 3)],
            apc_max_bytes: caps[usize::from((h >> 3) & 3)],
            ..Limits::default()
        }
        .sanitized();
        let c1 = if h & 1 == 1 {
            C1Policy::Execute
        } else {
            C1Policy::Ignore
        };
        Self { limits, c1 }
    }

    /// A fresh parser.
    pub fn parser(&self) -> Parser {
        Parser::new(&self.limits, self.c1)
    }

    /// A fresh checker, optionally recording.
    pub fn recorder(&self, record: bool) -> Recorder {
        Recorder {
            actions: Vec::new(),
            record,
            mode: ParserMode::Ansi,
            request: None,
            hooked: false,
            c1: self.c1,
            osc_max: self.limits.osc_max_bytes,
            apc_max: self.limits.apc_max_bytes,
        }
    }
}

/// A [`Perform`] that checks every action and optionally records it.
///
/// It plays the executor's part in grammar switching: `CSI ? 2 l` (DECANM
/// reset) requests VT52 mode and VT52 `ESC <` requests ANSI mode, as the
/// real executor does (spec 3, "VT52").
#[derive(Clone, Debug)]
pub struct Recorder {
    /// Recorded actions.
    pub actions: Vec<Action>,
    record: bool,
    /// Grammar the parser is in, as far as this checker knows.
    pub mode: ParserMode,
    request: Option<ParserMode>,
    /// Inside a DCS (between hook and unhook).
    pub hooked: bool,
    c1: C1Policy,
    osc_max: usize,
    apc_max: usize,
}

impl Recorder {
    fn push(&mut self, a: Action) {
        if !self.record {
            return;
        }
        match (self.actions.last_mut(), a) {
            (Some(Action::Print(s)), Action::Print(t)) => s.push_str(&t),
            (Some(Action::Put(s)), Action::Put(t)) => s.extend_from_slice(&t),
            (_, a) => self.actions.push(a),
        }
    }

    fn not_in_dcs(&self, what: &str) {
        assert!(!self.hooked, "{what} between dcs_hook and dcs_unhook");
    }

    fn check_seq(&self, params: &Params, private: Option<u8>, inter: &[u8], fin: u8) {
        assert!(params.len() <= MAX_PARAMS, "{} parameters", params.len());
        assert!(
            inter.len() <= MAX_INTERMEDIATES,
            "{} intermediates",
            inter.len()
        );
        assert!(
            inter.iter().all(|b| (0x20..=0x2F).contains(b)),
            "intermediate outside 0x20..=0x2F: {inter:?}"
        );
        assert!((0x40..=0x7E).contains(&fin), "final byte {fin:#x}");
        assert!(
            private.is_none_or(|p| b"<=>?".contains(&p)),
            "private marker {private:?}"
        );
    }

    fn seq(params: &Params, private: Option<u8>, inter: &[u8], fin: u8, t: bool) -> Seq {
        Seq {
            params: params_vec(params),
            private,
            intermediates: inter.to_vec(),
            final_byte: fin,
            truncated: t,
        }
    }
}

impl Perform for Recorder {
    fn print(&mut self, c: char) {
        assert!(!c.is_control(), "print({c:?}) of a control");
        self.not_in_dcs("print");
        self.push(Action::Print(c.to_string()));
    }

    fn print_ascii(&mut self, bytes: &[u8]) {
        assert!(
            bytes.iter().all(|b| (0x20..=0x7E).contains(b)),
            "print_ascii with a non-printable byte"
        );
        self.not_in_dcs("print_ascii");
        if !bytes.is_empty() {
            self.push(Action::Print(
                bytes.iter().map(|&b| char::from(b)).collect(),
            ));
        }
    }

    fn execute(&mut self, control: u8) {
        assert!(
            control != 0x1B && control != 0x7F,
            "execute({control:#x}): ESC and DEL never execute"
        );
        if control >= 0x80 {
            assert!(
                self.c1 == C1Policy::Execute && control <= 0x9F,
                "execute({control:#x}) under {:?}",
                self.c1
            );
        } else {
            assert!(control < 0x20, "execute({control:#x})");
        }
        // BEL, CAN and SUB are special inside strings (spec 3); their order
        // relative to unhook is not pinned down, so only other controls are
        // forbidden inside a DCS.
        if ![0x07, 0x18, 0x1A].contains(&control) {
            self.not_in_dcs("execute");
        }
        self.push(Action::Execute(control));
    }

    fn csi_dispatch(&mut self, csi: &Csi<'_>) {
        self.not_in_dcs("csi_dispatch");
        assert_eq!(self.mode, ParserMode::Ansi, "CSI dispatched in VT52 mode");
        self.check_seq(csi.params, csi.private, csi.intermediates, csi.final_byte);
        if csi.private == Some(b'?')
            && csi.final_byte == b'l'
            && csi.intermediates.is_empty()
            && (0..csi.params.len()).any(|i| csi.params.get(i) == Some(2))
        {
            self.request = Some(ParserMode::Vt52);
        }
        self.push(Action::Csi(Self::seq(
            csi.params,
            csi.private,
            csi.intermediates,
            csi.final_byte,
            csi.params_truncated,
        )));
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], final_byte: u8) {
        self.not_in_dcs("esc_dispatch");
        match self.mode {
            ParserMode::Ansi => {
                assert!(
                    intermediates.len() <= MAX_INTERMEDIATES
                        && intermediates.iter().all(|b| (0x20..=0x2F).contains(b)),
                    "ESC intermediates {intermediates:?}"
                );
                assert!(
                    (0x30..=0x7E).contains(&final_byte),
                    "ESC final {final_byte:#x}"
                );
            }
            ParserMode::Vt52 => {
                // Spec 3 / Perform docs: VT52 `ESC F` has no intermediates.
                assert!(intermediates.is_empty(), "VT52 ESC with intermediates");
                if final_byte == b'<' {
                    self.request = Some(ParserMode::Ansi);
                }
            }
        }
        self.push(Action::Esc(intermediates.to_vec(), final_byte));
    }

    fn osc_dispatch(&mut self, osc: &Osc<'_>) {
        self.not_in_dcs("osc_dispatch");
        let p = osc.payload;
        assert!(p.len() <= self.osc_max, "OSC payload of {} bytes", p.len());
        let s = std::str::from_utf8(p).expect("OSC payload is not UTF-8");
        assert!(
            !p.iter().any(|&b| b < 0x20 || b == 0x7F),
            "OSC payload holds a C0 control or DEL"
        );
        if self.c1 == C1Policy::Ignore {
            assert!(
                !s.chars().any(|c| ('\u{80}'..='\u{9f}').contains(&c)),
                "OSC payload holds a C1 control under Ignore"
            );
        }
        let _ = (osc.command(), osc.fields().count());
        self.push(Action::Osc(p.to_vec(), osc.terminator));
    }

    fn dcs_hook(&mut self, dcs: &Dcs<'_>) {
        self.not_in_dcs("nested dcs_hook");
        self.check_seq(dcs.params, dcs.private, dcs.intermediates, dcs.final_byte);
        self.hooked = true;
        self.push(Action::Hook(Self::seq(
            dcs.params,
            dcs.private,
            dcs.intermediates,
            dcs.final_byte,
            dcs.params_truncated,
        )));
    }

    fn dcs_put(&mut self, data: &[u8]) {
        assert!(self.hooked, "dcs_put outside a DCS");
        if !data.is_empty() {
            self.push(Action::Put(data.to_vec()));
        }
    }

    fn dcs_unhook(&mut self, aborted: bool) {
        assert!(self.hooked, "dcs_unhook without dcs_hook");
        self.hooked = false;
        self.push(Action::Unhook(aborted));
    }

    fn string_dispatch(&mut self, kind: StringKind, payload: &[u8]) {
        self.not_in_dcs("string_dispatch");
        assert!(
            payload.len() <= self.apc_max,
            "{kind:?} payload of {} bytes",
            payload.len()
        );
        self.push(Action::Str(kind, payload.to_vec()));
    }

    fn vt52_cursor_position(&mut self, line: u8, column: u8) {
        self.not_in_dcs("vt52_cursor_position");
        assert_eq!(self.mode, ParserMode::Vt52, "ESC Y outside VT52 mode");
        self.push(Action::Vt52Cup(line, column));
    }

    fn take_mode_request(&mut self) -> Option<ParserMode> {
        let r = self.request.take();
        if let Some(m) = r {
            self.mode = m;
            self.push(Action::Mode(m));
        }
        r
    }
}

/// Feeds `bytes` in the given chunks.
pub fn feed_chunks(p: &mut Parser, rec: &mut Recorder, bytes: &[u8], cuts: &[usize]) {
    let mut start = 0;
    for &c in cuts {
        let c = c.clamp(start, bytes.len());
        p.advance(rec, &bytes[start..c]);
        start = c;
    }
    p.advance(rec, &bytes[start..]);
}

/// The tail and ground relations of spec 8 ("Parser tail").
pub fn check_tail(p: &Parser) {
    let tail = p.tail();
    if p.at_ground() {
        assert!(
            tail.bytes.is_empty() && !tail.discarding,
            "at ground with a pending tail"
        );
    }
}

/// Target body. Byte 0 selects the configuration; the rest is the stream,
/// fed once from ground, then again from wherever the parser stopped.
pub fn run(data: &[u8]) {
    let mut r = Reader::new(data);
    let cfg = ParserConfig::from_byte(r.u8());
    let stream = r.rest();
    let mut p = cfg.parser();
    assert!(p.at_ground(), "new parser not at ground");
    assert_eq!(p.c1_policy(), cfg.c1);
    let mut rec = cfg.recorder(false);
    p.advance(&mut rec, stream);
    assert_eq!(
        p.mode(),
        rec.mode,
        "parser mode differs from the requests taken"
    );
    check_tail(&p);
    p.advance(&mut rec, stream);
    check_tail(&p);
    p.reset();
    assert!(p.at_ground(), "reset did not return to ground");
    assert!(p.tail().bytes.is_empty() && !p.tail().discarding);
}
