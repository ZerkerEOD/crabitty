//! Byte stream to actions: UTF-8 decoding and the DEC-compatible escape
//! sequence state machine.
//!
//! Design (spec `docs/specs/vt-core.md`, "Parser"):
//! - UTF-8 is decoded **before** the state machine. Invalid or truncated
//!   sequences become U+FFFD per the Unicode Standard, chapter 3, "U+FFFD
//!   Substitution of Maximal Subparts". A raw 0x80..=0x9F byte is invalid
//!   UTF-8, never a C1 control.
//! - States follow vt100.net/emu/dec_ansi_parser: ground, escape,
//!   escape intermediate, CSI entry/param/intermediate/ignore, DCS
//!   entry/param/intermediate/passthrough/ignore, OSC string, and
//!   SOS/PM/APC string. CAN and SUB abort to ground from anywhere; ESC
//!   restarts.
//! - In ground, runs of printable ASCII are found by a word-at-a-time scan and
//!   delivered through [`Perform::print_ascii`] (the throughput fast path).
//!   Runs of CSI parameter bytes and of printable string data are consumed in
//!   tight loops too; every fast path has the effect of the byte-by-byte path.
//! - Every buffer is bounded by [`Limits`]; overflow discards the sequence.
//! - No allocation happens per byte; the OSC and string buffers grow lazily up
//!   to their caps and shrink back after a payload above 64 KiB.
//!
//! Where this parser departs from the published diagram, deliberately:
//! - `:` (0x3A) is a sub-parameter separator (ECMA-48 5.4.2, ITU T.416), not a
//!   path to CSI/DCS ignore.
//! - Code points from U+00A0 up are not folded onto GL (the diagram maps
//!   0xA0..=0xFF to 0x20..=0x7F for 8-bit terminals). They print in ground,
//!   are string data inside OSC, DCS and SOS/PM/APC, send a CSI or DCS header
//!   to its ignore state, and are ignored in the escape states.
//! - Inside DCS passthrough, C0 controls are ignored rather than passed on,
//!   and DEL is ignored inside OSC (spec: "Inside strings, C0 controls other
//!   than BEL, CAN, SUB and ESC are ignored"; "DEL is ignored everywhere").
//! - BEL terminates OSC (xterm ctlseqs, "Operating System Commands"); the
//!   diagram ignores it. BEL is ignored in DCS and SOS/PM/APC.
//! - A string is dispatched only on its terminator (ST, or BEL for OSC). An
//!   ESC that does not form ST, CAN, SUB or a C1 introducer aborts it: OSC and
//!   SOS/PM/APC are dropped and DCS ends with `dcs_unhook(true)`. The diagram
//!   instead runs `osc_end`/`unhook` on every exit.
//! - SOS, PM and APC are collected and dispatched (`string_dispatch`) rather
//!   than ignored.
//! - DCS data beyond [`Limits::dcs_max_bytes`] aborts the DCS
//!   (`dcs_unhook(true)`) and skips to the terminator, so that the parser tail
//!   stays bounded (spec section 7, "DECRQSS/XTGETTCAP data ... request
//!   ignored").

mod perform;
mod scan;
#[cfg(test)]
mod tests;

pub use perform::{Csi, Dcs, Osc, Params, Perform, StringKind, Terminator};

use crate::config::{C1Policy, Limits, MAX_INTERMEDIATES};

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;
const DEL: u8 = 0x7f;
const REPLACEMENT: u32 = 0xfffd;

/// Buffers that grew past this are released when their sequence ends.
const SHRINK_ABOVE: usize = 64 << 10;

/// Canonical tails for the two ignore states: replaying them re-enters the
/// state (`0` opens a parameter, `<` after a parameter is invalid).
const CSI_IGNORE_TAIL: &[u8] = b"\x1b[0<";
const DCS_IGNORE_TAIL: &[u8] = b"\x1bP0<";

/// Which grammar the parser follows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ParserMode {
    /// ECMA-48 / ANSI sequences. Default.
    #[default]
    Ansi,
    /// VT52 compatibility mode (DECANM reset; DEC private mode 2). `ESC <`
    /// returns to ANSI mode; the executor switches the parser.
    Vt52,
}

/// The bytes the parser has consumed since it last entered the ground state,
/// minus C0 controls it executed in place (spec "Daemon support").
///
/// Feeding `bytes` to a fresh parser at ground, attached to an executor in the
/// same state, reproduces this parser's state exactly; then, if `discarding`
/// is set, the restored parser must be told with
/// [`Parser::restore_tail`] that the current string already overflowed.
///
/// The bytes are an equivalent, canonical form of the raw input: bytes that
/// had no effect (ignored controls, DEL, dropped C1, leading zeros, digits
/// after a value saturated, excess separators) are left out, a C1 introducer
/// is written in its 7-bit form `ESC Fe`, decoded characters are written as
/// UTF-8 (invalid input as U+FFFD), and a CSI or DCS in its ignore state is
/// written as the shortest sequence that reaches that state. A partial UTF-8
/// sequence at the end is kept raw. Its length is bounded by the largest of
/// the OSC, SOS/PM/APC and DCS caps plus a few hundred bytes of header.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ParserTail<'a> {
    /// Raw pending bytes, including a partial UTF-8 sequence.
    pub bytes: &'a [u8],
    /// The current string sequence already exceeded its cap and is being
    /// skipped up to its terminator. `bytes` then holds only its introducer,
    /// followed by a pending ESC and a partial UTF-8 sequence if any.
    pub discarding: bool,
}

/// Parser states (vt100.net/emu/dec_ansi_parser), plus the two VT52 cursor
/// address states.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Ground,
    Escape,
    EscapeIntermediate,
    CsiEntry,
    CsiParam,
    CsiIntermediate,
    CsiIgnore,
    DcsEntry,
    DcsParam,
    DcsIntermediate,
    DcsPassthrough,
    DcsIgnore,
    OscString,
    SosPmApcString,
    /// VT52 `ESC Y`, waiting for the line.
    Vt52Line,
    /// VT52 `ESC Y line`, waiting for the column.
    Vt52Column,
}

impl State {
    /// States terminated by ST (control strings).
    fn is_string(self) -> bool {
        matches!(
            self,
            State::OscString | State::SosPmApcString | State::DcsPassthrough | State::DcsIgnore
        )
    }

    /// States whose tail is the live payload buffer (it is not rebuilt).
    fn has_live_tail(self) -> bool {
        matches!(
            self,
            State::OscString | State::SosPmApcString | State::DcsPassthrough
        )
    }
}

/// Incremental UTF-8 decoder state (Unicode Table 3-7). `need` continuation
/// bytes remain; the next one must lie in `lo..=hi`; the `len` pending bytes
/// are kept in `bytes` for the tail.
#[derive(Clone, Copy, Debug, Default)]
struct Utf8 {
    cp: u32,
    need: u8,
    len: u8,
    lo: u8,
    hi: u8,
    bytes: [u8; 3],
}

/// The escape-sequence parser. Owns no terminal state.
#[derive(Clone, Debug)]
pub struct Parser {
    mode: ParserMode,
    c1: C1Policy,
    osc_max: usize,
    apc_max: usize,
    dcs_max: usize,
    state: State,
    utf8: Utf8,
    params: Params,
    /// A current parameter has been opened (by a digit or a separator).
    param_open: bool,
    /// The current parameter is beyond `MAX_PARAMS` and is dropped.
    param_dropped: bool,
    /// Some parameter was dropped.
    truncated: bool,
    private: Option<u8>,
    intermediates: [u8; MAX_INTERMEDIATES],
    intermediates_len: u8,
    /// More than `MAX_INTERMEDIATES` in an escape sequence: not dispatched.
    intermediates_overflow: bool,
    string_kind: StringKind,
    /// An ESC arrived inside a string; ST if the next character is `\`. The
    /// ESC is the last byte of a live tail.
    string_esc: bool,
    /// DCS data bytes passed so far.
    dcs_len: usize,
    vt52_line: u8,
    /// The pending tail (see [`ParserTail`]).
    ///
    /// Inside OSC, SOS/PM/APC and DCS passthrough it is live while bytes are
    /// processed: the introducer (or DCS header) followed by the payload, so
    /// the OSC and SOS/PM/APC payload is `tail[2..]` and is not stored twice.
    /// In every other state it is rebuilt from the parsed state when
    /// [`Parser::advance`] returns, which keeps the per-byte path free of tail
    /// bookkeeping. Pending UTF-8 bytes are appended last (`tail_pending`) and
    /// removed again when the next call starts.
    tail: Vec<u8>,
    tail_pending: u8,
    discarding: bool,
}

impl Parser {
    /// A parser at ground with the given caps and C1 policy.
    pub fn new(limits: &Limits, c1: C1Policy) -> Self {
        Self {
            mode: ParserMode::Ansi,
            c1,
            osc_max: limits.osc_max_bytes,
            apc_max: limits.apc_max_bytes,
            dcs_max: limits.dcs_max_bytes,
            state: State::Ground,
            utf8: Utf8::default(),
            params: Params::new(),
            param_open: false,
            param_dropped: false,
            truncated: false,
            private: None,
            intermediates: [0; MAX_INTERMEDIATES],
            intermediates_len: 0,
            intermediates_overflow: false,
            string_kind: StringKind::Apc,
            string_esc: false,
            dcs_len: 0,
            vt52_line: 0,
            tail: Vec::new(),
            tail_pending: 0,
            discarding: false,
        }
    }

    /// Consumes `bytes`, calling `performer` for every action. Accepts any
    /// input, split anywhere; never panics.
    pub fn advance<P: Perform>(&mut self, performer: &mut P, bytes: &[u8]) {
        self.advance_impl::<P, false>(performer, bytes);
    }

    /// [`Parser::advance`] that also tells the performer, before each step,
    /// where it is ([`Perform::track`]): for an output capture, which needs
    /// the offsets of some dispatches. The same actions as `advance`.
    pub fn advance_tracked<P: Perform>(&mut self, performer: &mut P, bytes: &[u8]) {
        self.advance_impl::<P, true>(performer, bytes);
    }

    #[inline(always)]
    fn advance_impl<P: Perform, const TRACK: bool>(&mut self, performer: &mut P, bytes: &[u8]) {
        self.unsync_tail();
        let mut rest = bytes;
        let mut ground = usize::MAX;
        while let Some((&b, after)) = rest.split_first() {
            if TRACK {
                // A step that begins in ground dispatches nothing the
                // tracker records (it can only begin a sequence): it only
                // moves the ground offset. Every other step is told.
                let at = bytes.len() - rest.len();
                if self.state == State::Ground {
                    if self.utf8.need == 0 {
                        ground = at;
                    }
                } else {
                    performer.track(at + 1, ground);
                }
            }
            if self.utf8.need == 0 {
                if b < 0x80 {
                    rest = self.ascii_fast(performer, b, rest, after);
                    continue;
                }
                // A complete, well-formed sequence in ground: decode it in
                // one step (same result as the byte-by-byte decoder).
                if self.state == State::Ground
                    && let Some((cp, n)) = decode_complete(rest)
                {
                    rest = rest.get(n..).unwrap_or(&[]);
                    if cp >= 0xa0 {
                        rest = Self::print_run(performer, cp, rest);
                    } else {
                        self.char(performer, cp);
                    }
                    continue;
                }
            }
            self.byte(performer, b);
            rest = after;
        }
        if TRACK {
            // The last ground offset of the call, also when its last step
            // began in ground.
            if self.state == State::Ground && self.utf8.need == 0 {
                ground = bytes.len();
            }
            performer.track(bytes.len(), ground);
        }
        self.sync_tail();
    }

    /// Ground state, no UTF-8 pending: `first` (U+00A0 or above) was just
    /// decoded. Decodes the complete, well-formed sequences of further
    /// code points from U+00A0 up that follow, and hands them all to
    /// [`Perform::print_chars`] in batches. Stops before anything else
    /// (ASCII, C1, an ill-formed or incomplete sequence), which the caller
    /// handles as before. Returns the unconsumed input.
    #[inline]
    fn print_run<'a, P: Perform>(p: &mut P, first: u32, mut rest: &'a [u8]) -> &'a [u8] {
        const RUN: usize = 64;
        let mut buf = ['\0'; RUN];
        let mut n = 0;
        let mut cp = first;
        loop {
            if let Some(slot) = buf.get_mut(n) {
                *slot = char::from_u32(cp).unwrap_or(char::REPLACEMENT_CHARACTER);
                n += 1;
            }
            if n == RUN {
                p.print_chars(&buf);
                n = 0;
            }
            match rest.first() {
                Some(&b) if b >= 0xc2 => {}
                _ => break,
            }
            match decode_complete(rest) {
                Some((next, len)) if next >= 0xa0 => {
                    cp = next;
                    rest = rest.get(len..).unwrap_or(&[]);
                }
                _ => break,
            }
        }
        if let Some(run) = buf.get(..n)
            && !run.is_empty()
        {
            p.print_chars(run);
        }
        rest
    }

    /// One ASCII byte with no UTF-8 pending, plus any run of bytes after it
    /// that a tight loop can take. Returns the unconsumed input.
    #[inline(always)]
    fn ascii_fast<'a, P: Perform>(
        &mut self,
        p: &mut P,
        b: u8,
        rest: &'a [u8],
        after: &'a [u8],
    ) -> &'a [u8] {
        match self.state {
            State::Ground => {
                let run = scan::printable_run(rest);
                if run > 0
                    && let Some((printable, after_run)) = rest.split_at_checked(run)
                {
                    p.print_ascii(printable);
                    return after_run;
                }
                // A C0 control or DEL. CAN and SUB in ground only execute.
                match b {
                    ESC => self.enter_escape(),
                    DEL => {}
                    _ => p.execute(b),
                }
                after
            }
            State::Escape if b == b'[' && self.mode == ParserMode::Ansi => {
                // Escape was entered with a cleared sequence and no
                // intermediates, so CSI entry needs no further reset.
                self.state = State::CsiEntry;
                after
            }
            State::CsiEntry | State::CsiParam | State::CsiIntermediate
                if (0x40..=0x7e).contains(&b) =>
            {
                self.csi(p, b);
                after
            }
            State::CsiEntry | State::CsiParam if (0x30..=0x3b).contains(&b) => {
                self.state = State::CsiParam;
                let n = rest
                    .iter()
                    .take_while(|c| (0x30..=0x3b).contains(*c))
                    .count();
                let (run, after_run) = rest.split_at_checked(n).unwrap_or((rest, &[]));
                for &c in run {
                    self.param(c);
                }
                after_run
            }
            State::OscString | State::SosPmApcString
                if !self.string_esc && (0x20..=0x7e).contains(&b) =>
            {
                let n = scan::printable_run(rest);
                let (run, after_run) = rest.split_at_checked(n).unwrap_or((rest, &[]));
                self.string_push(run);
                after_run
            }
            State::DcsPassthrough if !self.string_esc && (0x20..=0x7e).contains(&b) => {
                let n = scan::printable_run(rest);
                let (run, after_run) = rest.split_at_checked(n).unwrap_or((rest, &[]));
                self.dcs_put(p, run, true);
                after_run
            }
            _ => {
                self.char(p, u32::from(b));
                after
            }
        }
    }

    /// The slow path only: every byte through the decoder and the state
    /// machine. Tests compare it with [`Parser::advance`].
    #[cfg(test)]
    pub(crate) fn advance_slow<P: Perform>(&mut self, performer: &mut P, bytes: &[u8]) {
        self.unsync_tail();
        for &b in bytes {
            self.byte(performer, b);
        }
        self.sync_tail();
    }

    /// Whether the parser is in ground with no partial UTF-8 pending.
    pub fn at_ground(&self) -> bool {
        self.tail.is_empty() && !self.discarding
    }

    /// Returns to ground immediately, dropping any partial sequence (used by
    /// RIS issued out of band). Mode and policy are kept.
    pub fn reset(&mut self) {
        self.utf8 = Utf8::default();
        self.tail_pending = 0;
        self.enter_ground();
        self.clear_sequence();
    }

    /// Current grammar.
    pub fn mode(&self) -> ParserMode {
        self.mode
    }

    /// Switches grammar. Takes effect for the next byte.
    pub fn set_mode(&mut self, mode: ParserMode) {
        self.mode = mode;
    }

    /// C1 policy in force.
    pub fn c1_policy(&self) -> C1Policy {
        self.c1
    }

    /// The pending tail, for snapshots.
    pub fn tail(&self) -> ParserTail<'_> {
        ParserTail {
            bytes: &self.tail,
            discarding: self.discarding,
        }
    }

    /// Restores a tail exported by [`Parser::tail`] into a parser at ground:
    /// feeds `tail.bytes`, then marks the current string as overflowed if
    /// `tail.discarding`. No dispatch can complete while replaying a tail.
    ///
    /// The tail is untrusted (it comes from a snapshot): any bytes are
    /// accepted. `discarding` is honoured only if the bytes leave the parser
    /// inside an OSC or SOS/PM/APC string.
    pub fn restore_tail<P: Perform>(&mut self, performer: &mut P, tail: ParserTail<'_>) {
        self.advance(performer, tail.bytes);
        if tail.discarding && matches!(self.state, State::OscString | State::SosPmApcString) {
            self.unsync_tail();
            self.discard_string();
            self.sync_tail();
        }
    }

    // ----- Tail -----------------------------------------------------------

    /// Removes the pending UTF-8 bytes appended by [`Parser::sync_tail`].
    #[inline]
    fn unsync_tail(&mut self) {
        if self.tail_pending != 0 {
            let n = usize::from(self.tail_pending);
            self.tail.truncate(self.tail.len().saturating_sub(n));
            self.tail_pending = 0;
        }
    }

    /// Makes the tail exact for an observer between calls.
    #[inline]
    fn sync_tail(&mut self) {
        match self.state {
            State::Ground => self.tail.clear(),
            State::OscString | State::SosPmApcString | State::DcsPassthrough => {}
            State::Escape => self.set_tail(&[ESC]),
            State::EscapeIntermediate => {
                self.set_tail(&[ESC]);
                let n = usize::from(self.intermediates_len);
                self.tail
                    .extend_from_slice(self.intermediates.get(..n).unwrap_or(&[]));
                if self.intermediates_overflow {
                    // Any third intermediate has the same effect.
                    self.tail.push(b' ');
                }
            }
            State::CsiEntry | State::CsiParam | State::CsiIntermediate => self.write_header(b'['),
            State::DcsEntry | State::DcsParam | State::DcsIntermediate => self.write_header(b'P'),
            State::CsiIgnore => self.set_tail(CSI_IGNORE_TAIL),
            State::DcsIgnore => {
                self.set_tail(DCS_IGNORE_TAIL);
                if self.string_esc {
                    self.tail.push(ESC);
                }
            }
            State::Vt52Line => self.set_tail(b"\x1bY"),
            State::Vt52Column => {
                self.set_tail(b"\x1bY");
                self.tail.push(self.vt52_line.saturating_add(0x20));
            }
        }
        let n = usize::from(self.utf8.len);
        if n != 0 {
            self.tail
                .extend_from_slice(self.utf8.bytes.get(..n).unwrap_or(&[]));
        }
        self.tail_pending = self.utf8.len;
    }

    /// Writes the canonical form of the CSI or DCS header parsed so far:
    /// `ESC intro`, the private marker, the parameters (values in decimal,
    /// `;` or `:` before each one after the first, one extra `;` if values
    /// were dropped) and the intermediates. Replaying it rebuilds exactly the
    /// same header state.
    fn write_header(&mut self, intro: u8) {
        self.set_tail(&[ESC, intro]);
        if let Some(m) = self.private {
            self.tail.push(m);
        }
        for i in 0..self.params.len() {
            if i > 0 {
                self.tail
                    .push(if self.params.is_sub(i) { b':' } else { b';' });
            }
            if let Some(v) = self.params.get(i) {
                push_decimal(&mut self.tail, v);
            }
        }
        if self.truncated {
            self.tail.push(b';');
        }
        let n = usize::from(self.intermediates_len);
        self.tail
            .extend_from_slice(self.intermediates.get(..n).unwrap_or(&[]));
    }

    fn set_tail(&mut self, bytes: &[u8]) {
        self.tail.clear();
        self.release_tail();
        self.tail.extend_from_slice(bytes);
    }

    fn release_tail(&mut self) {
        if self.tail.capacity() > SHRINK_ABOVE {
            self.tail
                .shrink_to(SHRINK_ABOVE.min(self.tail.len().max(64)));
        }
    }

    // ----- UTF-8 decoding -------------------------------------------------

    /// One input byte through the UTF-8 decoder (Unicode Table 3-7; maximal
    /// subpart substitution).
    fn byte<P: Perform>(&mut self, p: &mut P, b: u8) {
        if self.utf8.need != 0 {
            if (self.utf8.lo..=self.utf8.hi).contains(&b) {
                self.utf8.cp = (self.utf8.cp << 6) | u32::from(b & 0x3f);
                self.utf8.need -= 1;
                if self.utf8.need == 0 {
                    let cp = self.utf8.cp;
                    self.utf8 = Utf8::default();
                    self.char(p, cp);
                } else {
                    self.utf8.lo = 0x80;
                    self.utf8.hi = 0xbf;
                    if let Some(slot) = self.utf8.bytes.get_mut(usize::from(self.utf8.len)) {
                        *slot = b;
                    }
                    self.utf8.len += 1;
                }
                return;
            }
            // The pending bytes are a maximal subpart: one U+FFFD, then this
            // byte starts afresh.
            self.utf8 = Utf8::default();
            self.char(p, REPLACEMENT);
        }
        let (need, lo, hi, init) = match b {
            0x00..=0x7f => {
                self.char(p, u32::from(b));
                return;
            }
            0xc2..=0xdf => (1, 0x80, 0xbf, b & 0x1f),
            0xe0 => (2, 0xa0, 0xbf, b & 0x0f),
            0xe1..=0xec | 0xee..=0xef => (2, 0x80, 0xbf, b & 0x0f),
            0xed => (2, 0x80, 0x9f, b & 0x0f),
            0xf0 => (3, 0x90, 0xbf, b & 0x07),
            0xf1..=0xf3 => (3, 0x80, 0xbf, b & 0x07),
            0xf4 => (3, 0x80, 0x8f, b & 0x07),
            // 0x80..=0xC1 and 0xF5..=0xFF never start a sequence.
            _ => {
                self.char(p, REPLACEMENT);
                return;
            }
        };
        self.utf8 = Utf8 {
            cp: u32::from(init),
            need,
            len: 1,
            lo,
            hi,
            bytes: [b, 0, 0],
        };
    }

    // ----- State machine --------------------------------------------------

    /// One decoded code point (never a surrogate, at most U+10FFFF).
    fn char<P: Perform>(&mut self, p: &mut P, cp: u32) {
        if cp == u32::from(DEL) {
            return;
        }
        let c1 = (0x80..=0x9f).contains(&cp);
        if c1 && (self.c1 == C1Policy::Ignore || self.mode == ParserMode::Vt52) {
            // Dropped as if absent, including inside sequences.
            return;
        }
        if self.string_esc {
            self.string_esc = false;
            if self.state.has_live_tail() {
                self.tail.pop();
            }
            if cp == u32::from(b'\\') {
                self.finish_string(p, Terminator::St);
                return;
            }
            // An ESC that does not form ST aborts the string and begins an
            // escape sequence; this character continues it.
            self.abort_string(p);
            self.enter_escape();
        }
        let low = (cp & 0xff) as u8;
        if c1 {
            self.c1(p, low);
        } else if cp < 0x80 {
            self.ascii(p, low);
        } else {
            self.non_ascii(p, cp);
        }
    }

    /// C1 under [`C1Policy::Execute`] in ANSI mode: the "anywhere"
    /// transitions of the diagram (ECMA-48 5.3: C1 is equivalent to `ESC Fe`).
    fn c1<P: Perform>(&mut self, p: &mut P, c: u8) {
        match c {
            0x90 => {
                self.abort_string(p);
                self.enter_header(State::DcsEntry);
            }
            0x9b => {
                self.abort_string(p);
                self.enter_header(State::CsiEntry);
            }
            0x9d => {
                self.abort_string(p);
                self.enter_string(State::OscString, b']');
            }
            0x98 | 0x9e | 0x9f => {
                self.abort_string(p);
                self.enter_sos_pm_apc(c - 0x40);
            }
            0x9c => {
                if self.state.is_string() {
                    self.finish_string(p, Terminator::St);
                } else {
                    self.enter_ground();
                }
            }
            _ => {
                self.abort_string(p);
                self.enter_ground();
                p.execute(c);
            }
        }
    }

    /// A 7-bit code point other than DEL.
    fn ascii<P: Perform>(&mut self, p: &mut P, b: u8) {
        match b {
            CAN | SUB => {
                self.abort_string(p);
                self.enter_ground();
                p.execute(b);
                return;
            }
            ESC => {
                if self.state.is_string() {
                    self.string_esc = true;
                    if self.state.has_live_tail() {
                        self.tail.push(ESC);
                    }
                } else {
                    self.enter_escape();
                }
                return;
            }
            _ => {}
        }
        match self.state {
            State::Ground => {
                if b < 0x20 {
                    p.execute(b);
                } else {
                    p.print(char::from(b));
                }
            }
            State::Escape => match self.mode {
                ParserMode::Ansi => self.escape(p, b),
                ParserMode::Vt52 => self.vt52_escape(p, b),
            },
            State::EscapeIntermediate => self.escape_intermediate(p, b),
            State::CsiEntry | State::CsiParam | State::CsiIntermediate => self.csi(p, b),
            State::CsiIgnore => match b {
                0x00..=0x1f => p.execute(b),
                0x40..=0x7e => self.enter_ground(),
                _ => {}
            },
            State::DcsEntry | State::DcsParam | State::DcsIntermediate => self.dcs_header(p, b),
            State::DcsPassthrough => {
                if b >= 0x20 {
                    self.dcs_put(p, &[b], true);
                }
            }
            State::DcsIgnore => {}
            State::OscString => match b {
                BEL => self.finish_string(p, Terminator::Bel),
                0x20.. => self.string_push(&[b]),
                _ => {}
            },
            State::SosPmApcString => {
                if b >= 0x20 {
                    self.string_push(&[b]);
                }
            }
            State::Vt52Line | State::Vt52Column => self.vt52_address(p, b),
        }
    }

    /// A code point from U+00A0 up (C1 is handled before).
    fn non_ascii<P: Perform>(&mut self, p: &mut P, cp: u32) {
        let ch = char::from_u32(cp).unwrap_or(char::REPLACEMENT_CHARACTER);
        let mut buf = [0; 4];
        match self.state {
            State::Ground => p.print(ch),
            State::CsiEntry | State::CsiParam | State::CsiIntermediate => self.enter_csi_ignore(),
            State::DcsEntry | State::DcsParam | State::DcsIntermediate => self.enter_dcs_ignore(),
            State::DcsPassthrough => self.dcs_put(p, ch.encode_utf8(&mut buf).as_bytes(), false),
            State::OscString | State::SosPmApcString => {
                self.string_push(ch.encode_utf8(&mut buf).as_bytes());
            }
            State::Escape
            | State::EscapeIntermediate
            | State::CsiIgnore
            | State::DcsIgnore
            | State::Vt52Line
            | State::Vt52Column => {}
        }
    }

    /// Escape state, ANSI grammar.
    fn escape<P: Perform>(&mut self, p: &mut P, b: u8) {
        match b {
            0x00..=0x1f => p.execute(b),
            0x20..=0x2f => {
                self.collect_escape_intermediate(b);
                self.state = State::EscapeIntermediate;
            }
            b'[' => self.enter_header(State::CsiEntry),
            b']' => self.enter_string(State::OscString, b),
            b'P' => self.enter_header(State::DcsEntry),
            b'X' | b'^' | b'_' => self.enter_sos_pm_apc(b),
            _ => {
                p.esc_dispatch(&[], b);
                self.enter_ground();
                self.poll_mode(p);
            }
        }
    }

    fn escape_intermediate<P: Perform>(&mut self, p: &mut P, b: u8) {
        match b {
            0x00..=0x1f => p.execute(b),
            0x20..=0x2f => self.collect_escape_intermediate(b),
            _ => {
                if !self.intermediates_overflow {
                    p.esc_dispatch(self.intermediates(), b);
                }
                self.enter_ground();
                self.poll_mode(p);
            }
        }
    }

    fn collect_escape_intermediate(&mut self, b: u8) {
        if !self.push_intermediate(b) {
            self.intermediates_overflow = true;
        }
    }

    /// Stores an intermediate; false if [`MAX_INTERMEDIATES`] are stored.
    fn push_intermediate(&mut self, b: u8) -> bool {
        match self
            .intermediates
            .get_mut(usize::from(self.intermediates_len))
        {
            Some(slot) => {
                *slot = b;
                self.intermediates_len += 1;
                true
            }
            None => false,
        }
    }

    fn intermediates(&self) -> &[u8] {
        self.intermediates
            .get(..usize::from(self.intermediates_len))
            .unwrap_or(&[])
    }

    /// CSI entry, param and intermediate.
    fn csi<P: Perform>(&mut self, p: &mut P, b: u8) {
        match (self.state, b) {
            (_, 0x00..=0x1f) => p.execute(b),
            (_, 0x40..=0x7e) => {
                let csi = Csi {
                    params: &self.params,
                    private: self.private,
                    intermediates: self.intermediates(),
                    final_byte: b,
                    params_truncated: self.truncated,
                };
                p.csi_dispatch(&csi);
                self.enter_ground();
                self.poll_mode(p);
            }
            (_, 0x20..=0x2f) => {
                if self.push_intermediate(b) {
                    self.state = State::CsiIntermediate;
                } else {
                    self.enter_csi_ignore();
                }
            }
            (State::CsiEntry, 0x3c..=0x3f) => {
                self.private = Some(b);
                self.state = State::CsiParam;
            }
            (State::CsiEntry | State::CsiParam, 0x30..=0x3b) => {
                self.param(b);
                self.state = State::CsiParam;
            }
            // 0x3C..=0x3F after the first byte, or 0x30..=0x3F after an
            // intermediate.
            _ => self.enter_csi_ignore(),
        }
    }

    /// DCS entry, param and intermediate. C0 is ignored here (diagram).
    fn dcs_header<P: Perform>(&mut self, p: &mut P, b: u8) {
        match (self.state, b) {
            (_, 0x00..=0x1f) => {}
            (_, 0x40..=0x7e) => {
                let dcs = Dcs {
                    params: &self.params,
                    private: self.private,
                    intermediates: self.intermediates(),
                    final_byte: b,
                    params_truncated: self.truncated,
                };
                p.dcs_hook(&dcs);
                // The live tail of passthrough starts with the header.
                self.write_header(b'P');
                self.tail.push(b);
                self.dcs_len = 0;
                self.state = State::DcsPassthrough;
            }
            (_, 0x20..=0x2f) => {
                if self.push_intermediate(b) {
                    self.state = State::DcsIntermediate;
                } else {
                    self.enter_dcs_ignore();
                }
            }
            (State::DcsEntry, 0x3c..=0x3f) => {
                self.private = Some(b);
                self.state = State::DcsParam;
            }
            (State::DcsEntry | State::DcsParam, 0x30..=0x3b) => {
                self.param(b);
                self.state = State::DcsParam;
            }
            _ => self.enter_dcs_ignore(),
        }
    }

    /// A parameter byte: digit, `;` or `:` (ECMA-48 5.4.2).
    #[inline]
    fn param(&mut self, b: u8) {
        if !self.param_open {
            self.open_param(false);
        }
        if b <= b'9' {
            if !self.param_dropped {
                self.params.push_digit(b.wrapping_sub(b'0'));
            }
        } else {
            self.open_param(b == b':');
        }
    }

    fn open_param(&mut self, sub: bool) {
        self.param_open = true;
        if self.params.open(sub) {
            self.param_dropped = false;
        } else {
            self.param_dropped = true;
            self.truncated = true;
        }
    }

    /// Passes DCS data on. Data beyond the cap aborts the DCS: if `split` is
    /// set (ASCII data) the part that still fits is passed first, exactly as
    /// byte-by-byte delivery would; a multi-byte character is never split.
    fn dcs_put<P: Perform>(&mut self, p: &mut P, data: &[u8], split: bool) {
        let room = self.dcs_max.saturating_sub(self.dcs_len);
        if data.len() <= room {
            self.dcs_len += data.len();
            self.tail.extend_from_slice(data);
            p.dcs_put(data);
            return;
        }
        if split
            && room > 0
            && let Some(head) = data.get(..room)
        {
            p.dcs_put(head);
        }
        p.dcs_unhook(true);
        self.enter_dcs_ignore();
    }

    /// Appends OSC or SOS/PM/APC payload, or starts discarding on overflow.
    fn string_push(&mut self, data: &[u8]) {
        if self.discarding {
            return;
        }
        let max = if self.state == State::OscString {
            self.osc_max
        } else {
            self.apc_max
        };
        let len = self.tail.len().saturating_sub(2).saturating_add(data.len());
        if len > max {
            self.discard_string();
        } else {
            self.tail.extend_from_slice(data);
        }
    }

    /// Enters the discard state of an OSC or SOS/PM/APC: the tail keeps the
    /// introducer and a pending ESC; the payload goes.
    fn discard_string(&mut self) {
        self.discarding = true;
        self.tail.truncate(2);
        if self.string_esc {
            self.tail.push(ESC);
        }
        self.release_tail();
    }

    /// ST (or BEL for OSC) ended the current string.
    fn finish_string<P: Perform>(&mut self, p: &mut P, terminator: Terminator) {
        match self.state {
            State::OscString => {
                if !self.discarding {
                    p.osc_dispatch(&Osc {
                        payload: self.tail.get(2..).unwrap_or(&[]),
                        terminator,
                    });
                }
            }
            State::SosPmApcString => {
                if !self.discarding {
                    p.string_dispatch(self.string_kind, self.tail.get(2..).unwrap_or(&[]));
                }
            }
            State::DcsPassthrough => p.dcs_unhook(false),
            _ => {}
        }
        self.enter_ground();
    }

    /// Leaving a string any other way than through its terminator.
    fn abort_string<P: Perform>(&mut self, p: &mut P) {
        if self.state == State::DcsPassthrough {
            p.dcs_unhook(true);
        }
    }

    /// VT52 escape (VT100 User Guide, "VT52 Compatible Mode"): `ESC Y` starts
    /// a direct cursor address; every other final is dispatched alone.
    fn vt52_escape<P: Perform>(&mut self, p: &mut P, b: u8) {
        match b {
            0x00..=0x1f => p.execute(b),
            b'Y' => self.state = State::Vt52Line,
            _ => {
                p.esc_dispatch(&[], b);
                self.enter_ground();
                self.poll_mode(p);
            }
        }
    }

    /// VT52 `ESC Y line column`, each encoded as value + 0x20.
    fn vt52_address<P: Perform>(&mut self, p: &mut P, b: u8) {
        if b < 0x20 {
            p.execute(b);
            return;
        }
        let v = b - 0x20;
        if self.state == State::Vt52Line {
            self.vt52_line = v;
            self.state = State::Vt52Column;
        } else {
            p.vt52_cursor_position(self.vt52_line, v);
            self.enter_ground();
            self.poll_mode(p);
        }
    }

    fn poll_mode<P: Perform>(&mut self, p: &mut P) {
        if let Some(mode) = p.take_mode_request() {
            self.mode = mode;
        }
    }

    // ----- Transitions ----------------------------------------------------

    fn clear_sequence(&mut self) {
        self.params = Params::new();
        self.param_open = false;
        self.param_dropped = false;
        self.truncated = false;
        self.private = None;
        self.intermediates_len = 0;
        self.intermediates_overflow = false;
        self.string_esc = false;
        self.discarding = false;
        self.dcs_len = 0;
    }

    fn enter_ground(&mut self) {
        self.state = State::Ground;
        self.string_esc = false;
        self.discarding = false;
        self.tail.clear();
        self.release_tail();
    }

    fn enter_escape(&mut self) {
        self.clear_sequence();
        self.state = State::Escape;
    }

    /// CSI entry or DCS entry. The tail is rebuilt when `advance` returns.
    fn enter_header(&mut self, state: State) {
        self.clear_sequence();
        self.state = state;
    }

    /// OSC or SOS/PM/APC: the live tail starts with the 7-bit introducer.
    fn enter_string(&mut self, state: State, fe: u8) {
        self.clear_sequence();
        self.set_tail(&[ESC, fe]);
        self.state = state;
    }

    fn enter_sos_pm_apc(&mut self, fe: u8) {
        self.string_kind = match fe {
            b'X' => StringKind::Sos,
            b'^' => StringKind::Pm,
            _ => StringKind::Apc,
        };
        self.enter_string(State::SosPmApcString, fe);
    }

    fn enter_csi_ignore(&mut self) {
        self.clear_sequence();
        self.state = State::CsiIgnore;
    }

    fn enter_dcs_ignore(&mut self) {
        self.clear_sequence();
        self.tail.clear();
        self.release_tail();
        self.state = State::DcsIgnore;
    }
}

/// Decodes one complete, well-formed multi-byte UTF-8 sequence at the start
/// of `s` (Unicode Table 3-7). `None` if it is ill-formed or incomplete; the
/// byte-by-byte decoder then handles it.
#[inline]
fn decode_complete(s: &[u8]) -> Option<(u32, usize)> {
    let cont = |b: u8| u32::from(b & 0x3f);
    match *s {
        [b0 @ 0xc2..=0xdf, b1 @ 0x80..=0xbf, ..] => {
            Some(((u32::from(b0 & 0x1f) << 6) | cont(b1), 2))
        }
        [b0 @ 0xe0..=0xef, b1, b2 @ 0x80..=0xbf, ..] => {
            let (lo, hi) = match b0 {
                0xe0 => (0xa0, 0xbf),
                0xed => (0x80, 0x9f),
                _ => (0x80, 0xbf),
            };
            (lo..=hi).contains(&b1).then(|| {
                let cp = (u32::from(b0 & 0x0f) << 12) | (cont(b1) << 6) | cont(b2);
                (cp, 3)
            })
        }
        [b0 @ 0xf0..=0xf4, b1, b2 @ 0x80..=0xbf, b3 @ 0x80..=0xbf, ..] => {
            let (lo, hi) = match b0 {
                0xf0 => (0x90, 0xbf),
                0xf4 => (0x80, 0x8f),
                _ => (0x80, 0xbf),
            };
            (lo..=hi).contains(&b1).then(|| {
                let cp =
                    (u32::from(b0 & 0x07) << 18) | (cont(b1) << 12) | (cont(b2) << 6) | cont(b3);
                (cp, 4)
            })
        }
        _ => None,
    }
}

/// Appends `v` in decimal without allocating.
fn push_decimal(out: &mut Vec<u8>, v: u16) {
    let mut digits = [0u8; 5];
    let mut n = v;
    let mut i = digits.len();
    loop {
        i -= 1;
        if let Some(d) = digits.get_mut(i) {
            *d = b'0' + (n % 10) as u8;
        }
        n /= 10;
        if n == 0 || i == 0 {
            break;
        }
    }
    out.extend_from_slice(digits.get(i..).unwrap_or(&[]));
}
