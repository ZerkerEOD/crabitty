//! The capture scanner: a small resumable byte scanner that runs on a
//! pane's reader thread over every chunk while capture is on
//! (`docs/specs/plugins.md` section 26.2).
//!
//! It is not a terminal parser: it performs nothing. It follows the
//! engine's grammar just far enough to agree with it about the few things
//! capture needs, with byte offsets into the stream:
//! - OSC 133 marks A, B, C, D (D with its exit number), ended by BEL or
//!   ST; an OSC longer than the engine's `osc_max_bytes` is no mark, and an
//!   unterminated one ends where the engine ends it (CAN, SUB, an ESC that
//!   does not form ST, a C1 introducer under the `execute` policy);
//! - the alternate screen (DECSET/DECRST 47, 1047, 1049 anywhere in the
//!   parameter list, XTSAVE/XTRESTORE of those, RIS); marks on the
//!   alternate screen are no marks, as in the engine;
//! - VT52 mode (DECRST 2 until `ESC <`), in which no OSC or CSI exists;
//! - the SGR sequences in force since the last reset, and a line-drawing
//!   G0 designation;
//! - ground positions: where no escape sequence, string or unfinished
//!   UTF-8 sequence is open.
//!
//! The engine's rules it mirrors (vt-core `parser` and `term::osc`): UTF-8
//! is decoded before the state machine with maximal-subpart substitution
//! (Unicode chapter 3); a raw 0x80..=0x9F byte is invalid UTF-8, never C1;
//! C1 code points arrive UTF-8 encoded and are dropped as if absent under
//! the default policy (always in VT52 mode) or act as their 7-bit forms
//! under `execute`; DEL is ignored everywhere; inside an OSC, C0 controls
//! other than BEL, CAN, SUB and ESC are dropped; the OSC payload counts the
//! characters UTF-8 encoded (an invalid sequence is U+FFFD, three bytes).
//!
//! Fed any split of a stream it reaches the same state and reports the same
//! offsets as fed the whole. No allocation per chunk: findings go to a
//! caller's reused vector.

use crabitty_vt_core::grid::PromptKind;

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;
const DEL: u8 = 0x7f;
const REPLACEMENT: u32 = 0xfffd;

/// Most parameters of a CSI or DCS (vt-core `MAX_PARAMS`).
const MAX_PARAMS: u8 = 32;
/// Most intermediates of an escape sequence (vt-core `MAX_INTERMEDIATES`).
const MAX_INTERMEDIATES: u8 = 2;
/// Longest parameter text of an SGR sequence kept for the colour state.
const SGR_PARAMS_MAX: usize = 64;
/// Room for the kept SGR sequences: the colour state of a cut is at most
/// 256 bytes ([`crate::capture::MAX_SGR_BYTES`]) with a reset (`ESC [ m`) in
/// front and `ESC ( 0` after.
pub(crate) const SGR_KEEP: usize = crate::capture::MAX_SGR_BYTES - 6;

/// Something the scanner found, at stream offsets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Found {
    /// An OSC 133 mark on the primary screen.
    Mark(Mark),
    /// The alternate screen became active (`on`) or inactive, after the
    /// sequence ending at `at`.
    Alt {
        /// Active now.
        on: bool,
        /// The last ground position before the sequence.
        before: u64,
        /// The offset after the sequence.
        at: u64,
    },
}

/// One OSC 133 mark.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Mark {
    /// A, B, C or D.
    pub(crate) kind: PromptKind,
    /// D's exit number, as the engine parses it.
    pub(crate) exit: Option<i32>,
    /// The last ground position before the mark's introducer.
    pub(crate) before: u64,
    /// The offset after the mark's terminator.
    pub(crate) after: u64,
}

/// What the scanner is configured with: the engine's own settings, read
/// when capture is switched on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ScanConfig {
    /// The engine's OSC payload cap (`Limits::osc_max_bytes`).
    pub(crate) osc_max: usize,
    /// The engine executes C1 controls (`C1Policy::Execute`).
    pub(crate) c1_execute: bool,
}

impl Default for ScanConfig {
    fn default() -> Self {
        Self {
            osc_max: 1 << 20,
            c1_execute: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum St {
    Ground,
    Escape,
    EscInter,
    Csi,
    CsiIgnore,
    DcsHeader,
    /// DCS passthrough or DCS ignore: both end only at their terminator.
    DcsString,
    Osc,
    SosPmApc,
    Vt52Line,
    Vt52Column,
}

impl St {
    fn is_string(self) -> bool {
        matches!(self, St::DcsString | St::Osc | St::SosPmApc)
    }
}

/// Incremental UTF-8 decoder (Unicode Table 3-7), as the engine's.
#[derive(Clone, Copy, Debug, Default)]
struct Utf8 {
    cp: u32,
    need: u8,
    lo: u8,
    hi: u8,
}

/// Where the payload of an OSC is in deciding whether it is a mark.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OscParse {
    /// The command number: its value and digit count; `false` once it
    /// cannot be 133.
    Number(u32, u8, bool),
    /// After `133;`: the kind field, its one byte when seen.
    Kind(Option<PromptKind>, bool),
    /// After `133;D;`: the exit field (`i32::from_str`).
    Exit(ExitParse),
    /// Decided: a mark (with its exit) or nothing.
    Done(Option<(PromptKind, Option<i32>)>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ExitParse {
    /// A sign was given (`-` when `neg`).
    sign: bool,
    neg: bool,
    digits: bool,
    value: i64,
    bad: bool,
}

impl ExitParse {
    fn result(self) -> Option<i32> {
        if self.bad || !self.digits {
            return None;
        }
        let v = if self.neg { -self.value } else { self.value };
        i32::try_from(v).ok()
    }
}

/// The scanner's whole state. `Clone` is a saved state (a checkpoint).
#[derive(Clone, Debug)]
pub(crate) struct Scanner {
    cfg: ScanConfig,
    /// The stream offset of the next byte.
    pos: u64,
    st: St,
    utf8: Utf8,
    vt52: bool,
    string_esc: bool,
    // Escape and CSI headers.
    inter: [u8; MAX_INTERMEDIATES as usize],
    inter_len: u8,
    inter_overflow: bool,
    private: Option<u8>,
    params: u8,
    param_open: bool,
    param_dropped: bool,
    cur_val: u16,
    cur_present: bool,
    cur_sub: bool,
    first_param: Option<u16>,
    /// Alternate-screen modes of a DEC private list, in order (1: 47,
    /// 2: 1047, 3: 1049, 4: 2).
    modes: [u8; MAX_PARAMS as usize],
    modes_len: u8,
    /// The parameter text of a CSI (for SGR).
    ptext: [u8; SGR_PARAMS_MAX],
    ptext_len: u8,
    ptext_overflow: bool,
    // OSC.
    osc_len: usize,
    osc_discarding: bool,
    osc_parse: OscParse,
    osc_before: u64,
    // Screen.
    /// Which alternate-screen mode is set: 0 none, 1 47, 2 1047, 3 1049.
    alt_mode: u8,
    /// XTSAVE values of 47, 1047, 1049: 0 never saved, 1 reset, 2 set.
    alt_saved: [u8; 3],
    // Colour state.
    sgr: [u8; SGR_KEEP],
    sgr_len: u16,
    g0_line: bool,
    // Ground positions.
    last_ground: u64,
    /// The last bytes of the current ground run (up to three), for the
    /// unfinished UTF-8 test across chunks.
    gtail: [u8; 3],
    gtail_len: u8,
}

/// A target for [`Scanner::scan_find`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Find {
    /// The position after the first byte that found something.
    Event,
    /// The position after the first newline in ground.
    GroundNewline,
    /// The first ground position.
    Ground,
}

impl Scanner {
    /// A scanner at ground, at stream offset `pos`.
    pub(crate) fn new(cfg: ScanConfig, pos: u64) -> Self {
        Self {
            cfg,
            pos,
            st: St::Ground,
            utf8: Utf8::default(),
            vt52: false,
            string_esc: false,
            inter: [0; MAX_INTERMEDIATES as usize],
            inter_len: 0,
            inter_overflow: false,
            private: None,
            params: 0,
            param_open: false,
            param_dropped: false,
            cur_val: 0,
            cur_present: false,
            cur_sub: false,
            first_param: None,
            modes: [0; MAX_PARAMS as usize],
            modes_len: 0,
            ptext: [0; SGR_PARAMS_MAX],
            ptext_len: 0,
            ptext_overflow: false,
            osc_len: 0,
            osc_discarding: false,
            osc_parse: OscParse::Done(None),
            osc_before: pos,
            alt_mode: 0,
            alt_saved: [0; 3],
            sgr: [0; SGR_KEEP],
            sgr_len: 0,
            g0_line: false,
            last_ground: pos,
            gtail: [0; 3],
            gtail_len: 0,
        }
    }

    /// Starts from what the engine shows when capture is switched on: the
    /// alternate-screen mode bit in force (47, 1047 or 1049; 0 for the
    /// primary screen), VT52 mode, and the parser's pending tail, fed
    /// without reporting (vt-core `ParserTail`: replaying it rebuilds the
    /// parser's state; `discarding` marks an OSC that already overflowed).
    pub(crate) fn sync_with(&mut self, alt_mode: u16, vt52: bool, tail: &[u8], discarding: bool) {
        self.alt_mode = match alt_mode {
            47 => 1,
            1047 => 2,
            1049 => 3,
            _ => 0,
        };
        self.vt52 = vt52;
        let mut sink = Vec::new();
        let pos = self.pos;
        self.scan(tail, &mut sink);
        self.pos = pos;
        self.last_ground = pos;
        self.osc_before = pos;
        if discarding && self.st == St::Osc {
            self.osc_discarding = true;
        }
    }

    /// Moves the scanner to offset `pos` of another count (a saved state
    /// scanned again over kept bytes): the last ground position is known
    /// only when it is here.
    pub(crate) fn rebase(&mut self, pos: u64) {
        self.pos = pos;
        self.last_ground = if self.at_ground() { pos } else { u64::MAX };
        self.osc_before = pos;
    }

    /// The stream offset of the next byte.
    pub(crate) fn pos(&self) -> u64 {
        self.pos
    }

    /// Whether the alternate screen is active.
    pub(crate) fn alt(&self) -> bool {
        self.alt_mode != 0
    }

    /// Whether the position now is a ground position: no sequence, no
    /// string, no unfinished UTF-8 sequence.
    pub(crate) fn at_ground(&self) -> bool {
        self.st == St::Ground
            && self.utf8.need == 0
            && !utf8_open(&self.gtail[..self.gtail_len as usize], &[])
    }

    /// The last ground position at or before the current one.
    pub(crate) fn last_ground(&self) -> u64 {
        if self.at_ground() {
            self.pos
        } else {
            self.last_ground
        }
    }

    /// The colour state in force: a reset, the SGR sequences since the
    /// last reset, and `ESC ( 0` when the line-drawing set is in G0. At
    /// most [`crate::capture::MAX_SGR_BYTES`].
    pub(crate) fn sgr_prefix(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(b"\x1b[m");
        out.extend_from_slice(&self.sgr[..self.sgr_len as usize]);
        if self.g0_line {
            out.extend_from_slice(b"\x1b(0");
        }
    }

    /// Scans `bytes`, the stream's next bytes, appending what it finds.
    pub(crate) fn scan(&mut self, bytes: &[u8], out: &mut Vec<Found>) {
        let _ = self.run(bytes, out, None);
    }

    /// Scans `bytes` up to the first position that is `target`, and stops
    /// there (the state is then exactly that position's). Returns the
    /// offset into `bytes`, or `None` (all of `bytes` scanned).
    pub(crate) fn scan_find(
        &mut self,
        bytes: &[u8],
        out: &mut Vec<Found>,
        target: Find,
    ) -> Option<usize> {
        self.run(bytes, out, Some(target))
    }

    fn run(&mut self, bytes: &[u8], out: &mut Vec<Found>, find: Option<Find>) -> Option<usize> {
        let base = self.pos;
        let found_before = out.len();
        let mut i = 0usize;
        while i < bytes.len() {
            if self.st == St::Ground && self.utf8.need == 0 {
                if find == Some(Find::Ground) {
                    // The next character boundary of this ground run.
                    let mut j = i;
                    while j < bytes.len() && j < i + 3 && self.open_before(bytes, j) {
                        j += 1;
                    }
                    if !self.open_before(bytes, j) {
                        self.finish_ground_run(bytes, j);
                        self.pos = base + j as u64;
                        return Some(j);
                    }
                }
                // The ground fast path: only ESC (and, under `execute`, a
                // C1 lead byte; when looking for one, a newline) can matter.
                let rest = &bytes[i..];
                let hit = match (find, self.cfg.c1_execute) {
                    (Some(Find::GroundNewline), false) => find2(rest, ESC, b'\n'),
                    (Some(Find::GroundNewline), true) => find3(rest, ESC, b'\n', 0xc2),
                    (_, false) => find1(rest, ESC),
                    (_, true) => find2(rest, ESC, 0xc2),
                };
                let Some(off) = hit else {
                    self.finish_ground_run(bytes, bytes.len());
                    break;
                };
                let at = i + off;
                let b = bytes[at];
                if b == b'\n' {
                    i = at + 1;
                    self.finish_ground_run(bytes, i);
                    self.pos = base + i as u64;
                    return Some(i);
                }
                // About to leave ground (or to decode a possible C1).
                // An ASCII byte before it closes any character.
                if (at > 0 && bytes[at - 1] < 0x80) || !self.open_before(bytes, at) {
                    self.last_ground = base + at as u64;
                }
                self.gtail_len = 0;
                i = at;
                if b == ESC {
                    // A whole plain CSI in this chunk: one step.
                    if let Some(end) = self.csi_fast(&bytes[i..]) {
                        i += end;
                        continue;
                    }
                    self.pos = base + i as u64;
                    self.enter_escape();
                    i += 1;
                    continue;
                }
                // 0xC2 under `execute`: decode it the slow way.
            }
            let b = bytes[i];
            self.pos = base + i as u64;
            // A string's printable run (the engine's fast path does the
            // same per byte).
            if self.utf8.need == 0 && !self.string_esc && (0x20..=0x7e).contains(&b) {
                match self.st {
                    St::Osc => {
                        let n = printable_run(&bytes[i..]);
                        self.osc_push_run(&bytes[i..i + n]);
                        i += n;
                        continue;
                    }
                    St::SosPmApc | St::DcsString => {
                        i += printable_run(&bytes[i..]);
                        continue;
                    }
                    _ => {}
                }
            }
            self.pos = base + i as u64 + 1;
            self.byte(b, out);
            i += 1;
            if find == Some(Find::Event) && out.len() > found_before {
                if self.at_ground() {
                    self.last_ground = self.pos;
                }
                return Some(i);
            }
            if self.st == St::Ground && self.utf8.need == 0 {
                self.gtail_len = 0;
                // Ground again (or a newline executed in ground while a
                // character was unfinished, under `execute`).
                if find == Some(Find::Ground) || (find == Some(Find::GroundNewline) && b == b'\n') {
                    self.pos = base + i as u64;
                    return Some(i);
                }
            }
        }
        // The last ground position is kept where a sequence begins or a
        // finding ends, never at a chunk's end: so it is the same however
        // the stream is split ([`Scanner::last_ground`] answers the
        // position now when it is one).
        self.pos = base + bytes.len() as u64;
        None
    }

    /// The ground run of `bytes` up to `end` was scanned: keeps its last
    /// bytes for the unfinished-UTF-8 test.
    fn finish_ground_run(&mut self, bytes: &[u8], end: usize) {
        let take = end.min(3);
        let mut t = [0u8; 6];
        let old = self.gtail_len as usize;
        t[..old].copy_from_slice(&self.gtail[..old]);
        t[old..old + take].copy_from_slice(&bytes[end - take..end]);
        let n = old + take;
        let keep = n.min(3);
        self.gtail[..keep].copy_from_slice(&t[n - keep..n]);
        self.gtail_len = keep as u8;
    }

    /// Whether an unfinished UTF-8 sequence is open just before `at` in a
    /// ground run.
    fn open_before(&self, bytes: &[u8], at: usize) -> bool {
        let from = at.saturating_sub(4);
        utf8_open(&self.gtail[..self.gtail_len as usize], &bytes[from..at])
    }

    /// A CSI from ground that lies wholly in `b` (which starts with its
    /// ESC) and holds nothing but parameter, intermediate and final bytes:
    /// handled in one step, with the same effect as byte by byte. Returns
    /// its length; `None` leaves it to the byte-by-byte path (anything
    /// else, and the rare sequences whose parameters matter beyond the
    /// first: modes, soft resets).
    #[inline]
    fn csi_fast(&mut self, b: &[u8]) -> Option<usize> {
        if self.vt52 || b.len() < 3 || b[1] != b'[' {
            return None;
        }
        let mut j = 2;
        let private = b[j];
        let private = if (0x3c..=0x3f).contains(&private) {
            j += 1;
            Some(private)
        } else {
            None
        };
        let params = j;
        // The first parameter, as the engine reads it, in the same pass.
        let mut first: Option<u16> = None;
        let mut in_first = true;
        let mut only_resets = true;
        while j < b.len() {
            let c = b[j];
            match c {
                b'0'..=b'9' => {
                    if in_first {
                        first = Some(
                            first
                                .unwrap_or(0)
                                .saturating_mul(10)
                                .saturating_add(u16::from(c - b'0')),
                        );
                    }
                    only_resets &= c == b'0';
                }
                b';' => in_first = false,
                b':' => {
                    in_first = false;
                    only_resets = false;
                }
                _ => break,
            }
            j += 1;
        }
        let text_end = j;
        while j < b.len() && (0x20..=0x2f).contains(&b[j]) {
            j += 1;
        }
        let inter = j - text_end;
        if inter > MAX_INTERMEDIATES as usize || j >= b.len() || !(0x40..=0x7e).contains(&b[j]) {
            return None;
        }
        match (private, inter, b[j]) {
            (None, 0, b'm') => {
                self.first_param = first;
                if first.unwrap_or(0) == 0 {
                    self.sgr_len = 0;
                }
                let text = &b[params..text_end];
                if !only_resets && text.len() <= SGR_PARAMS_MAX {
                    self.ptext[..text.len()].copy_from_slice(text);
                    self.ptext_len = text.len() as u8;
                    self.ptext_overflow = false;
                    self.sgr_keep();
                }
            }
            // Modes and resets: byte by byte.
            (Some(b'?'), _, _) | (None, 1, b'p') => return None,
            _ => {}
        }
        Some(j + 1)
    }

    // ----- the slow path: one byte through the decoder and the states -----

    fn byte(&mut self, b: u8, out: &mut Vec<Found>) {
        if self.utf8.need != 0 {
            if (self.utf8.lo..=self.utf8.hi).contains(&b) {
                self.utf8.cp = (self.utf8.cp << 6) | u32::from(b & 0x3f);
                self.utf8.need -= 1;
                if self.utf8.need == 0 {
                    let cp = self.utf8.cp;
                    self.utf8 = Utf8::default();
                    self.char(cp, out);
                } else {
                    self.utf8.lo = 0x80;
                    self.utf8.hi = 0xbf;
                }
                return;
            }
            self.utf8 = Utf8::default();
            self.char(REPLACEMENT, out);
        }
        let (need, lo, hi, init) = match b {
            0x00..=0x7f => {
                self.char(u32::from(b), out);
                return;
            }
            0xc2..=0xdf => (1, 0x80, 0xbf, b & 0x1f),
            0xe0 => (2, 0xa0, 0xbf, b & 0x0f),
            0xe1..=0xec | 0xee..=0xef => (2, 0x80, 0xbf, b & 0x0f),
            0xed => (2, 0x80, 0x9f, b & 0x0f),
            0xf0 => (3, 0x90, 0xbf, b & 0x07),
            0xf1..=0xf3 => (3, 0x80, 0xbf, b & 0x07),
            0xf4 => (3, 0x80, 0x8f, b & 0x07),
            _ => {
                self.char(REPLACEMENT, out);
                return;
            }
        };
        self.utf8 = Utf8 {
            cp: u32::from(init),
            need,
            lo,
            hi,
        };
    }

    fn char(&mut self, cp: u32, out: &mut Vec<Found>) {
        if cp == u32::from(DEL) {
            return;
        }
        let c1 = (0x80..=0x9f).contains(&cp);
        if c1 && (!self.cfg.c1_execute || self.vt52) {
            return;
        }
        if self.string_esc {
            self.string_esc = false;
            if cp == u32::from(b'\\') {
                self.finish_string(out);
                return;
            }
            // An ESC that does not form ST aborts the string and starts
            // an escape sequence that this character continues.
            self.enter_escape();
        }
        if c1 {
            self.c1(cp as u8, out);
        } else if cp < 0x80 {
            self.ascii(cp as u8, out);
        } else {
            self.non_ascii(cp);
        }
    }

    fn c1(&mut self, c: u8, out: &mut Vec<Found>) {
        match c {
            0x90 => self.enter_header(St::DcsHeader),
            0x9b => self.enter_header(St::Csi),
            0x9d => self.enter_osc(),
            0x98 | 0x9e | 0x9f => self.enter_string(St::SosPmApc),
            0x9c => {
                if self.st.is_string() {
                    self.finish_string(out);
                } else {
                    self.enter_ground();
                }
            }
            _ => self.enter_ground(),
        }
    }

    fn ascii(&mut self, b: u8, out: &mut Vec<Found>) {
        match b {
            CAN | SUB => {
                self.enter_ground();
                return;
            }
            ESC => {
                if self.st.is_string() {
                    self.string_esc = true;
                } else {
                    self.enter_escape();
                }
                return;
            }
            _ => {}
        }
        match self.st {
            St::Ground => {}
            St::Escape => {
                if self.vt52 {
                    self.vt52_escape(b);
                } else {
                    self.escape(b);
                }
            }
            St::EscInter => match b {
                0x00..=0x1f => {}
                0x20..=0x2f => self.collect_inter(b),
                _ => {
                    if !self.inter_overflow {
                        self.esc_dispatch(b);
                    }
                    self.enter_ground();
                }
            },
            St::Csi => self.csi(b, out),
            St::CsiIgnore => {
                if (0x40..=0x7e).contains(&b) {
                    self.enter_ground();
                }
            }
            St::DcsHeader => match b {
                0x00..=0x1f => {}
                0x40..=0x7e => self.st = St::DcsString,
                0x20..=0x2f => {
                    if self.inter_len < MAX_INTERMEDIATES {
                        self.inter_len += 1;
                    } else {
                        self.enter_string(St::DcsString);
                    }
                }
                0x3c..=0x3f
                    if self.params == 0 && self.private.is_none() && self.inter_len == 0 =>
                {
                    self.private = Some(b);
                }
                0x30..=0x3b if self.inter_len == 0 => self.param(b),
                _ => self.enter_string(St::DcsString),
            },
            St::DcsString | St::SosPmApc => {}
            St::Osc => match b {
                BEL => self.finish_string(out),
                0x20.. => self.osc_push_run(&[b]),
                _ => {}
            },
            St::Vt52Line => {
                if b >= 0x20 {
                    self.st = St::Vt52Column;
                }
            }
            St::Vt52Column => {
                if b >= 0x20 {
                    self.enter_ground();
                }
            }
        }
    }

    fn non_ascii(&mut self, cp: u32) {
        match self.st {
            St::Csi => self.st = St::CsiIgnore,
            St::DcsHeader => self.enter_string(St::DcsString),
            St::Osc => {
                // The payload holds the character UTF-8 encoded; none of
                // it can be part of a mark's fields.
                let n = char::from_u32(cp).map_or(3, char::len_utf8);
                self.osc_push_other(n);
            }
            _ => {}
        }
    }

    fn escape(&mut self, b: u8) {
        match b {
            0x00..=0x1f => {}
            0x20..=0x2f => {
                self.collect_inter(b);
                self.st = St::EscInter;
            }
            b'[' => self.enter_header(St::Csi),
            b']' => self.enter_osc(),
            b'P' => self.enter_header(St::DcsHeader),
            b'X' | b'^' | b'_' => self.enter_string(St::SosPmApc),
            _ => {
                self.esc_dispatch(b);
                self.enter_ground();
            }
        }
    }

    fn vt52_escape(&mut self, b: u8) {
        match b {
            0x00..=0x1f => {}
            b'Y' => self.st = St::Vt52Line,
            _ => {
                if b == b'<' {
                    self.vt52 = false;
                }
                self.enter_ground();
            }
        }
    }

    fn collect_inter(&mut self, b: u8) {
        match self.inter.get_mut(self.inter_len as usize) {
            Some(slot) => {
                *slot = b;
                self.inter_len += 1;
            }
            None => self.inter_overflow = true,
        }
    }

    fn esc_dispatch(&mut self, b: u8) {
        match (&self.inter[..self.inter_len as usize], b) {
            ([], b'c') => self.ris(),
            ([b'('], b'0') => self.g0_line = true,
            ([b'('], b'B') => self.g0_line = false,
            _ => {}
        }
    }

    fn ris(&mut self) {
        self.alt_mode = 0;
        self.alt_saved = [0; 3];
        self.sgr_len = 0;
        self.g0_line = false;
    }

    // ----- CSI -----

    fn csi(&mut self, b: u8, out: &mut Vec<Found>) {
        match b {
            0x00..=0x1f => {}
            0x40..=0x7e => {
                self.close_param();
                self.csi_dispatch(b, out);
                self.enter_ground();
            }
            0x20..=0x2f => {
                if self.inter_len < MAX_INTERMEDIATES {
                    self.inter[self.inter_len as usize] = b;
                    self.inter_len += 1;
                } else {
                    self.st = St::CsiIgnore;
                }
            }
            0x3c..=0x3f
                if self.params == 0
                    && !self.param_open
                    && self.private.is_none()
                    && self.inter_len == 0 =>
            {
                self.private = Some(b);
            }
            0x30..=0x3b if self.inter_len == 0 => {
                self.param(b);
                if self.ptext_len as usize >= SGR_PARAMS_MAX {
                    self.ptext_overflow = true;
                } else {
                    self.ptext[self.ptext_len as usize] = b;
                    self.ptext_len += 1;
                }
            }
            _ => self.st = St::CsiIgnore,
        }
    }

    /// A parameter byte (digit, `;` or `:`), as the engine counts them.
    fn param(&mut self, b: u8) {
        if !self.param_open {
            self.open_param(false);
        }
        if b <= b'9' {
            if !self.param_dropped {
                self.cur_val = self
                    .cur_val
                    .saturating_mul(10)
                    .saturating_add(u16::from(b - b'0'));
                self.cur_present = true;
            }
        } else {
            self.open_param(b == b':');
        }
    }

    fn open_param(&mut self, sub: bool) {
        self.close_param();
        self.param_open = true;
        if self.params < MAX_PARAMS {
            self.params += 1;
            self.param_dropped = false;
            self.cur_val = 0;
            self.cur_present = false;
            self.cur_sub = sub && self.params > 1;
        } else {
            self.param_dropped = true;
        }
    }

    /// Ends the current parameter: its value is final.
    fn close_param(&mut self) {
        if !self.param_open || self.param_dropped {
            return;
        }
        let index = self.params - 1;
        if index == 0 {
            self.first_param = self.cur_present.then_some(self.cur_val);
        }
        if !self.cur_sub && self.cur_present {
            let code = match self.cur_val {
                47 => 1,
                1047 => 2,
                1049 => 3,
                2 => 4,
                _ => 0,
            };
            if code != 0 && (self.modes_len as usize) < self.modes.len() {
                self.modes[self.modes_len as usize] = code;
                self.modes_len += 1;
            }
        }
        // Closed: a later close (the final byte) changes nothing.
        self.cur_present = false;
        self.cur_sub = true;
    }

    fn csi_dispatch(&mut self, f: u8, out: &mut Vec<Found>) {
        match (self.private, &self.inter[..self.inter_len as usize], f) {
            (None, [], b'm') => self.sgr_seen(),
            (Some(b'?'), [], b'h') => self.dec_modes(Some(true), out),
            (Some(b'?'), [], b'l') => self.dec_modes(Some(false), out),
            (Some(b'?'), [], b's') => {
                for k in 0..self.modes_len as usize {
                    if let Some(i) = self.modes[k].checked_sub(1).filter(|i| *i < 3) {
                        self.alt_saved[i as usize] = if self.alt_mode == i + 1 { 2 } else { 1 };
                    }
                }
            }
            (Some(b'?'), [], b'r') => self.dec_modes(None, out),
            (None, [b'!'], b'p') if self.first_param.unwrap_or(0) == 0 => self.soft_reset(),
            (None, [b'"'], b'p') if (61..=65).contains(&self.first_param.unwrap_or(0)) => {
                self.soft_reset();
            }
            _ => {}
        }
    }

    /// DECSTR: normal rendition, default character sets.
    fn soft_reset(&mut self) {
        self.sgr_len = 0;
        self.g0_line = false;
    }

    /// DECSET (`Some(true)`), DECRST (`Some(false)`) or XTRESTORE (`None`)
    /// of the listed modes, in order.
    fn dec_modes(&mut self, set: Option<bool>, out: &mut Vec<Found>) {
        let was = self.alt();
        let mut to_vt52 = false;
        for k in 0..self.modes_len as usize {
            let code = self.modes[k];
            if code == 4 {
                // DECANM: reset selects VT52 mode (XTRESTORE of it is
                // never a reset: it was saved in ANSI mode).
                if set == Some(false) {
                    to_vt52 = true;
                }
                continue;
            }
            let on = match set {
                Some(on) => on,
                None => match self.alt_saved[code as usize - 1] {
                    0 => continue,
                    v => v == 2,
                },
            };
            if on {
                self.alt_mode = code;
            } else {
                self.alt_mode = 0;
            }
        }
        if to_vt52 {
            self.vt52 = true;
        }
        if was != self.alt() {
            out.push(Found::Alt {
                on: self.alt(),
                before: self.last_ground,
                at: self.pos,
            });
        }
    }

    /// An SGR sequence ended: kept for the colour state.
    fn sgr_seen(&mut self) {
        let text = &self.ptext[..self.ptext_len as usize];
        if self.first_param.unwrap_or(0) == 0 {
            self.sgr_len = 0;
        }
        if self.ptext_overflow || text.iter().all(|b| matches!(b, b'0' | b';')) {
            return;
        }
        self.sgr_keep();
    }

    /// Keeps the SGR whose parameter text is in `ptext`.
    fn sgr_keep(&mut self) {
        let text = &self.ptext[..self.ptext_len as usize];
        let n = text.len() + 3;
        if n > SGR_KEEP {
            return;
        }
        let mut len = self.sgr_len as usize;
        // Make room by dropping the oldest whole sequences (each ends with
        // the only `m` it holds).
        while len + n > SGR_KEEP {
            let Some(end) = self.sgr[..len].iter().position(|b| *b == b'm') else {
                len = 0;
                break;
            };
            self.sgr.copy_within(end + 1..len, 0);
            len -= end + 1;
        }
        self.sgr[len..len + 2].copy_from_slice(b"\x1b[");
        self.sgr[len + 2..len + 2 + text.len()].copy_from_slice(text);
        self.sgr[len + n - 1] = b'm';
        self.sgr_len = (len + n) as u16;
    }

    // ----- OSC -----

    fn osc_push_run(&mut self, run: &[u8]) {
        if self.osc_discarding {
            return;
        }
        if self.osc_len + run.len() > self.cfg.osc_max {
            self.osc_discarding = true;
            return;
        }
        self.osc_len += run.len();
        if !matches!(self.osc_parse, OscParse::Done(_)) {
            for &b in run {
                self.osc_parse_byte(b);
                if matches!(self.osc_parse, OscParse::Done(_)) {
                    break;
                }
            }
        }
    }

    fn osc_push_other(&mut self, n: usize) {
        if self.osc_discarding {
            return;
        }
        if self.osc_len + n > self.cfg.osc_max {
            self.osc_discarding = true;
            return;
        }
        self.osc_len += n;
        if !matches!(self.osc_parse, OscParse::Done(_)) {
            self.osc_parse_byte(0xff);
        }
    }

    fn osc_parse_byte(&mut self, b: u8) {
        self.osc_parse = match self.osc_parse {
            OscParse::Number(v, n, ok) => match b {
                b';' => {
                    if ok && n > 0 && v == 133 {
                        OscParse::Kind(None, true)
                    } else {
                        OscParse::Done(None)
                    }
                }
                b'0'..=b'9' if ok && n < 5 => {
                    OscParse::Number(v * 10 + u32::from(b - b'0'), n + 1, true)
                }
                _ => OscParse::Number(v, n, false),
            },
            OscParse::Kind(k, ok) => match (b, k) {
                (b';', Some(PromptKind::CommandEnd)) if ok => OscParse::Exit(ExitParse {
                    sign: false,
                    neg: false,
                    digits: false,
                    value: 0,
                    bad: false,
                }),
                (b';', k) => OscParse::Done(k.filter(|_| ok).map(|k| (k, None))),
                (_, None) if ok => match kind_of(b) {
                    Some(k) => OscParse::Kind(Some(k), true),
                    None => OscParse::Kind(None, false),
                },
                _ => OscParse::Kind(k, false),
            },
            OscParse::Exit(mut e) => {
                match b {
                    b';' => {
                        return self.osc_parse =
                            OscParse::Done(Some((PromptKind::CommandEnd, e.result())));
                    }
                    b'+' | b'-' if !e.sign && !e.digits && !e.bad => {
                        e.sign = true;
                        e.neg = b == b'-';
                    }
                    b'0'..=b'9' if !e.bad => {
                        e.digits = true;
                        e.value = e.value * 10 + i64::from(b - b'0');
                        if e.value > i64::from(i32::MAX) + 1 {
                            e.bad = true;
                        }
                    }
                    _ => e.bad = true,
                }
                OscParse::Exit(e)
            }
            done @ OscParse::Done(_) => done,
        };
    }

    /// The OSC's payload ended: what it says, if it is a mark.
    fn osc_result(&self) -> Option<(PromptKind, Option<i32>)> {
        match self.osc_parse {
            OscParse::Done(r) => r,
            OscParse::Kind(Some(k), true) => Some((k, None)),
            OscParse::Exit(e) => Some((PromptKind::CommandEnd, e.result())),
            _ => None,
        }
    }

    // ----- transitions -----

    fn clear_sequence(&mut self) {
        self.inter_len = 0;
        self.inter_overflow = false;
        self.private = None;
        self.params = 0;
        self.param_open = false;
        self.param_dropped = false;
        self.cur_val = 0;
        self.cur_present = false;
        self.cur_sub = false;
        self.first_param = None;
        self.modes_len = 0;
        self.ptext_len = 0;
        self.ptext_overflow = false;
        self.string_esc = false;
    }

    fn enter_ground(&mut self) {
        self.st = St::Ground;
        self.string_esc = false;
        self.gtail_len = 0;
    }

    fn enter_escape(&mut self) {
        self.clear_sequence();
        self.st = St::Escape;
    }

    fn enter_header(&mut self, st: St) {
        self.clear_sequence();
        self.st = st;
    }

    fn enter_string(&mut self, st: St) {
        self.clear_sequence();
        self.st = st;
    }

    fn enter_osc(&mut self) {
        // The introducer began where the escape began; the ground position
        // before it is the last one seen.
        self.osc_before = self.last_ground;
        self.clear_sequence();
        self.st = St::Osc;
        self.osc_len = 0;
        self.osc_discarding = false;
        self.osc_parse = OscParse::Number(0, 0, true);
    }

    fn finish_string(&mut self, out: &mut Vec<Found>) {
        if self.st == St::Osc
            && !self.osc_discarding
            && !self.alt()
            && let Some((kind, exit)) = self.osc_result()
        {
            out.push(Found::Mark(Mark {
                kind,
                exit,
                before: self.osc_before,
                after: self.pos,
            }));
        }
        self.enter_ground();
    }
}

fn kind_of(b: u8) -> Option<PromptKind> {
    Some(match b {
        b'A' => PromptKind::PromptStart,
        b'B' => PromptKind::CommandStart,
        b'C' => PromptKind::OutputStart,
        b'D' => PromptKind::CommandEnd,
        _ => return None,
    })
}

/// Whether the bytes `a` then `b` end inside a UTF-8 sequence that is not
/// finished yet (a lead byte with fewer continuation bytes after it than it
/// announces). Conservative: a malformed ending may read as unfinished.
pub(crate) fn utf8_open(a: &[u8], b: &[u8]) -> bool {
    let len = a.len() + b.len();
    let at = |i: usize| if i < a.len() { a[i] } else { b[i - a.len()] };
    let mut cont = 0usize;
    while cont < 4 && cont < len {
        let c = at(len - 1 - cont);
        if c & 0xc0 != 0x80 {
            let need = match c {
                0xc2..=0xdf => 1,
                0xe0..=0xef => 2,
                0xf0..=0xf4 => 3,
                _ => 0,
            };
            return cont < need;
        }
        cont += 1;
    }
    false
}

/// The leading run of printable ASCII.
fn printable_run(s: &[u8]) -> usize {
    s.iter().take_while(|b| (0x20..=0x7e).contains(*b)).count()
}

/// The first byte of `h` equal to `a` or `b`: 32 bytes a round with a
/// loop of fixed length and no early exit, which the compiler turns into
/// vector compares; the exact place is found in the block that has one.
#[inline]
fn find_word(h: &[u8], a: u8, b: Option<u8>) -> Option<usize> {
    let bb = b.unwrap_or(a);
    let (blocks, rest) = h.as_chunks::<32>();
    let mut base = 0;
    for blk in blocks {
        let hit = blk
            .iter()
            .fold(0u8, |m, &x| m | u8::from(x == a) | u8::from(x == bb));
        if hit != 0 {
            return blk
                .iter()
                .position(|&x| x == a || x == bb)
                .map(|p| base + p);
        }
        base += 32;
    }
    rest.iter()
        .position(|&x| x == a || x == bb)
        .map(|p| base + p)
}

#[inline]
fn find1(h: &[u8], a: u8) -> Option<usize> {
    find_word(h, a, None)
}

#[inline]
fn find2(h: &[u8], a: u8, b: u8) -> Option<usize> {
    find_word(h, a, Some(b))
}

#[inline]
fn find3(h: &[u8], a: u8, b: u8, c: u8) -> Option<usize> {
    h.iter().position(|&x| x == a || x == b || x == c)
}
