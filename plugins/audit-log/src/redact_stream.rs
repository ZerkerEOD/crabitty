//! Redaction of output before it is stored (FORMAT.md 9.1): command output
//! and recordings. Best effort: the rules of [`crate::redact`], written for
//! command lines, run on each line of output as a person would read it
//! (escape sequences skipped); a secret they do not recognise is stored.
//!
//! The stream is taken one byte at a time by a small state machine, so the
//! result is the same wherever the host split it into `data` events. A
//! line ends at `\n` or `\r` outside escape sequences. For each line the
//! redactor keeps the raw bytes and a text view (characters outside escape
//! sequences; C0 controls other than tab left out; each invalid UTF-8 byte
//! one U+FFFD) with, per text byte, where its character starts and ends in
//! the raw bytes. A match in the text is mapped back to the raw bytes from
//! the start of its first character to the end of its last, and replaced
//! by `[REDACTED:<rule>]`. Every other byte passes unchanged, invalid
//! UTF-8 included.
//!
//! Two modes:
//! - **Stored output** ([`StreamRedactor::new`]): only text and CSI
//!   sequences are kept. Control strings (OSC, DCS, SOS, PM, APC, and
//!   their 8-bit forms where the stream is not UTF-8 at that byte) are
//!   dropped whole with their terminator, also when unterminated (up to
//!   CAN, SUB, or the ESC that starts the next sequence), and counted as
//!   [`STRINGS`]. Escape sequences inside a match go with it.
//! - **Recordings** ([`StreamRedactor::for_recording`]): the stream must
//!   still replay, so every escape sequence is kept. Escape sequences and
//!   control bytes that sat inside a match follow its marker, in their
//!   order; only the characters of the match go. A control string is kept
//!   with its payload redacted on its own (a title or a link can hold a
//!   secret); a clipboard write (`OSC 52`) is left out whole and counted
//!   as [`CLIPBOARD`], since a replay must not write anyone's clipboard.
//!   Each held byte remembers the time of the event it came in
//!   ([`StreamRedactor::push_at`], [`StreamRedactor::take_points`]), so a
//!   recording replays at the times the program wrote.
//!
//! Bounds: a line is held up to [`LINE_TEXT`] bytes of text or
//! [`LINE_RAW`] raw bytes, then matched in windows that keep the last
//! [`OVERLAP`] bytes of text for the next one; the last [`OVERLAP`] bytes
//! of text already written are matched again with the next window as
//! context (never written twice), so a name written in one window still
//! marks its value in the next. A control string's payload is held the
//! same way. A line is held until it ends, however long that takes. In
//! stored-output mode the output is at most [`MAX_MARK`] times the input
//! plus [`MAX_MARK`] (a marker replaces at least one byte).

use std::ops::Range;

use crate::pieces::{self, Known, more_than_markers};
use crate::redact::{MARK_PREFIX, Redactor};

/// Text held for one line before it is matched in windows.
pub const LINE_TEXT: usize = 4096;
/// Raw bytes held for one line (escape sequences count here).
pub const LINE_RAW: usize = 16 * 1024;
/// Text kept from one window for the next.
pub const OVERLAP: usize = 512;
/// An escape sequence still open at a window stays held when it is shorter
/// than this; a longer one (an image, a long title) is written as it is.
pub const HOLD_ESC: usize = 64;
/// The longest marker (`[REDACTED:` + the longest rule name + `]`).
pub const MAX_MARK: usize = MARK_PREFIX.len() + 17 + 1;
/// Rules counted at most (the record's list).
pub const MAX_FIRED: usize = 64;
/// The name under which dropped control strings are counted (OSC, DCS,
/// SOS, PM and APC sequences: titles, folders, links, clipboard writes,
/// images; the history view shows none of them).
pub const STRINGS: &str = "strings";
/// The name under which a recording counts the clipboard writes it left
/// out.
pub const CLIPBOARD: &str = "clipboard";
/// The rule name of a multi-line private key block.
pub const PRIVATE_KEY: &str = "private-key";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum St {
    Ground,
    Esc,
    EscInter,
    Csi,
    /// A control string (OSC, DCS, SOS, PM, APC).
    Str,
    /// ESC inside a control string.
    StrEsc,
}

/// One stream's redaction state (one command, slice or recording).
#[derive(Clone, Debug)]
pub struct StreamRedactor {
    raw: Vec<u8>,
    text: Vec<u8>,
    starts: Vec<u32>,
    ends: Vec<u32>,
    esc: St,
    /// Where the open escape sequence starts in `raw`.
    esc_start: usize,
    /// The control string is an OSC (BEL ends it too).
    str_osc: bool,
    /// UTF-8 continuation bytes still due inside a control string (so a
    /// 0x9C there is text, not the 8-bit string terminator).
    str_utf8_need: u8,
    utf8: [u8; 4],
    utf8_len: u8,
    utf8_need: u8,
    utf8_start: usize,
    in_pem: bool,
    pem_marked: bool,
    pem_end: bool,
    fired: Vec<(String, u64)>,
    /// Text of this line already written (at most [`OVERLAP`] bytes),
    /// matched again with the next window.
    ctx: String,
    /// Recording mode: escape sequences and control strings are kept.
    keep: bool,
    /// The open control string's payload not yet written (recording mode).
    strbuf: Vec<u8>,
    /// The same as `ctx`, for the payload.
    str_ctx: String,
    /// The open control string is left out (a clipboard write).
    str_drop: bool,
    /// Whether the open control string is a clipboard write is known.
    str_decided: bool,
    /// Per raw byte, the time of the event it came in (recording mode).
    times: Vec<u64>,
    /// The time of the event being taken.
    now: u64,
    /// Where in the output a new time starts (recording mode).
    points: Vec<(usize, u64)>,
    last_point: Option<u64>,
    /// Matches noted for a scan of a stored recording ([`Self::probe`]).
    found: Option<Vec<Found>>,
    /// Recording mode: values the rules recognised lately, whose pieces
    /// are hidden too ([`crate::pieces`]).
    known: Option<Known>,
    /// A value was recognised since [`Self::take_recognised`].
    recognised: bool,
}

/// How long a recording keeps a recognised value to hide its pieces in
/// what follows, in milliseconds of the recording.
pub const KEEP_VALUE_MS: u64 = 10_000;

/// A match a scan found ([`StreamRedactor::probe`]): the times (as given
/// to [`StreamRedactor::push_at`]) of the events that hold its first and
/// last character, and the rule. The text is never kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    /// The event of the first character.
    pub first: u64,
    /// The event of the last character.
    pub last: u64,
    /// The rule (the marker's name).
    pub rule: String,
}

impl Default for StreamRedactor {
    fn default() -> Self {
        Self::new()
    }
}

/// How many bytes at the end of `b` are the start of a character that is
/// not complete yet.
fn incomplete_tail(b: &[u8]) -> usize {
    for back in 1..=b.len().min(3) {
        let x = b[b.len() - back];
        if x & 0xc0 == 0x80 {
            continue;
        }
        let need = match x {
            0xc2..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf4 => 4,
            _ => return 0,
        };
        return if need > back { back } else { 0 };
    }
    0
}

/// The last `n` bytes of `s` or fewer, from a character boundary.
fn tail_of(mut s: String, n: usize) -> String {
    if s.len() <= n {
        return s;
    }
    let mut from = s.len() - n;
    while !s.is_char_boundary(from) {
        from += 1;
    }
    s.split_off(from)
}

/// Matches `text`, of which `ctx` (already written) came just before:
/// the spans in `text` (one that starts inside `ctx` starts at 0; one
/// wholly inside `ctx` is left out) and where to stop writing. `last`:
/// everything goes now. Otherwise all but the last [`OVERLAP`] bytes go,
/// and a match is never cut: one that crosses that point goes whole, or
/// stays whole when it reaches the end of what is held.
fn plan(
    r: &Redactor,
    known: Option<&Known>,
    ctx: &str,
    text: &str,
    last: bool,
) -> (Vec<(Range<usize>, usize)>, usize) {
    let joined;
    let full = if ctx.is_empty() {
        text
    } else {
        joined = format!("{ctx}{text}");
        &joined
    };
    let mut found = r.find(full).spans;
    if let Some(k) = known.filter(|k| !k.is_empty()) {
        let extra: Vec<(Range<usize>, usize)> = k
            .pieces(full)
            .into_iter()
            .map(|(sp, rule)| (sp, r.rule_index(&rule).unwrap_or(0)))
            .collect();
        found = pieces::merge(found, extra);
    }
    let c = ctx.len();
    let spans: Vec<(Range<usize>, usize)> = found
        .into_iter()
        .filter(|(sp, _)| sp.end > c)
        .map(|(sp, ri)| (sp.start.saturating_sub(c)..sp.end - c, ri))
        .collect();
    let tl = text.len();
    if last {
        return (spans, tl);
    }
    let mut cut = tl.saturating_sub(OVERLAP);
    while cut > 0 && cut < tl && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    for (sp, _) in &spans {
        if sp.start < cut && sp.end > cut {
            cut = if sp.end < tl {
                sp.end
            } else if sp.start > 0 {
                sp.start
            } else {
                tl
            };
            break;
        }
    }
    (spans, cut)
}

impl StreamRedactor {
    /// A fresh stream of command output (control strings dropped).
    pub fn new() -> Self {
        Self::with_mode(false)
    }

    /// A fresh recording (every escape sequence kept; times kept).
    pub fn for_recording() -> Self {
        Self::with_mode(true)
    }

    fn with_mode(keep: bool) -> Self {
        Self {
            raw: Vec::new(),
            text: Vec::new(),
            starts: Vec::new(),
            ends: Vec::new(),
            esc: St::Ground,
            esc_start: 0,
            str_osc: false,
            str_utf8_need: 0,
            utf8: [0; 4],
            utf8_len: 0,
            utf8_need: 0,
            utf8_start: 0,
            in_pem: false,
            pem_marked: false,
            pem_end: false,
            fired: Vec::new(),
            ctx: String::new(),
            keep,
            strbuf: Vec::new(),
            str_ctx: String::new(),
            str_drop: false,
            str_decided: false,
            times: Vec::new(),
            now: 0,
            points: Vec::new(),
            last_point: None,
            found: None,
            known: keep.then(Known::new),
            recognised: false,
        }
    }

    /// Notes every match that is more than a marker written before, for a
    /// scan of a stored recording (recording mode).
    pub fn probe(&mut self) {
        self.found = Some(Vec::new());
    }

    /// The matches noted since the last call.
    pub fn take_found(&mut self) -> Vec<Found> {
        self.found.as_mut().map(std::mem::take).unwrap_or_default()
    }

    /// Recording mode: keeps a value the rules recognised, to hide its
    /// pieces (a value that is only markers, or shorter than four
    /// characters, is not kept).
    fn remember(&mut self, matched: &str, rule: &str) {
        let until = self.now.saturating_add(KEEP_VALUE_MS);
        if let Some(k) = self.known.as_mut()
            && more_than_markers(matched)
            && k.add(matched, rule, until)
        {
            self.recognised = true;
        }
    }

    /// Recording mode: whether a new value was recognised since the last
    /// call (the writer then hides its pieces in what it wrote already).
    pub fn take_recognised(&mut self) -> bool {
        std::mem::take(&mut self.recognised)
    }

    /// Recording mode: the values kept now.
    pub fn known(&self) -> Option<&Known> {
        self.known.as_ref()
    }

    fn note(&mut self, matched: &str, first: u64, last: u64, rule: &str) {
        if let Some(f) = self.found.as_mut()
            && more_than_markers(matched)
            && f.len() < 1 << 16
        {
            f.push(Found {
                first,
                last,
                rule: rule.to_owned(),
            });
        }
    }

    /// The rules that fired so far and how many markers each wrote, in
    /// order of first marker.
    pub fn fired(&self) -> &[(String, u64)] {
        &self.fired
    }

    /// The rules as the record lists them: `<rule>:<count>`.
    pub fn fired_list(&self) -> Vec<String> {
        self.fired.iter().map(|(r, n)| format!("{r}:{n}")).collect()
    }

    /// Bytes held (not yet written).
    pub fn held(&self) -> usize {
        self.raw.len() + self.strbuf.len()
    }

    /// Takes `input`, appending what is ready to `out`.
    pub fn push(&mut self, r: &Redactor, input: &[u8], out: &mut Vec<u8>) {
        for &b in input {
            self.byte(r, b, out);
        }
    }

    /// Takes `input` that came at `ms` (recording mode: each byte keeps
    /// its time until it is written).
    pub fn push_at(&mut self, r: &Redactor, ms: u64, input: &[u8], out: &mut Vec<u8>) {
        self.now = ms;
        if let Some(k) = self.known.as_mut() {
            k.expire(ms);
        }
        self.push(r, input, out);
    }

    /// Recording mode: where in the output written since the last call a
    /// new time starts, as `(offset in out, time)`; the first entry is at
    /// the first byte written. Empty in stored-output mode.
    pub fn take_points(&mut self) -> Vec<(usize, u64)> {
        self.last_point = None;
        std::mem::take(&mut self.points)
    }

    /// Writes everything held (the rules run on it) and starts again from
    /// the ground state: at a `cut` and at the end. A private key block
    /// in progress stays (it fails safe).
    pub fn finish(&mut self, r: &Redactor, out: &mut Vec<u8>) {
        self.flush_utf8();
        if self.keep && matches!(self.esc, St::Str | St::StrEsc) {
            self.str_flush(r, true);
        }
        self.line(r, out, false);
        self.esc = St::Ground;
        self.str_utf8_need = 0;
    }

    fn count(&mut self, rule: &str, n: u64) {
        if let Some(e) = self.fired.iter_mut().find(|(x, _)| x == rule) {
            e.1 = e.1.saturating_add(n);
        } else if self.fired.len() < MAX_FIRED {
            self.fired.push((rule.to_owned(), n));
        }
    }

    /// One raw byte held.
    fn rp(&mut self, b: u8) {
        self.raw.push(b);
        if self.keep {
            self.times.push(self.now);
        }
    }

    fn raw_truncate(&mut self, n: usize) {
        self.raw.truncate(n);
        self.times.truncate(n);
    }

    fn point(&mut self, at: usize, t: u64) {
        if self.keep && self.last_point != Some(t) {
            self.points.push((at, t));
            self.last_point = Some(t);
        }
    }

    /// Writes `raw[from..to]`.
    fn put_raw(&mut self, from: usize, to: usize, out: &mut Vec<u8>) {
        if from >= to {
            return;
        }
        if self.keep {
            for j in from..to {
                let t = self.times.get(j).copied().unwrap_or(self.now);
                self.point(out.len(), t);
                out.push(self.raw[j]);
            }
        } else {
            out.extend_from_slice(&self.raw[from..to]);
        }
    }

    /// Writes a marker at the time of `raw[at]`.
    fn put_mark(&mut self, at: usize, rule: &str, out: &mut Vec<u8>) {
        let t = self.times.get(at).copied().unwrap_or(self.now);
        self.point(out.len(), t);
        out.extend_from_slice(MARK_PREFIX.as_bytes());
        out.extend_from_slice(rule.as_bytes());
        out.push(b']');
    }

    /// Recording mode: the bytes of `raw[a..e]` that are not characters of
    /// the text span `sp` (escape sequences, control bytes), in order.
    fn put_between(&mut self, sp: Range<usize>, a: usize, e: usize, out: &mut Vec<u8>) {
        let mut p = a;
        for i in sp {
            let (cs, ce) = (self.starts[i] as usize, self.ends[i] as usize);
            if cs > p {
                self.put_raw(p, cs, out);
            }
            p = p.max(ce);
        }
        if e > p {
            self.put_raw(p, e, out);
        }
    }

    fn push_text(&mut self, bytes: &[u8], start: usize, end: usize) {
        for &t in bytes {
            self.text.push(t);
            self.starts.push(start as u32);
            self.ends.push(end as u32);
        }
    }

    /// A pending UTF-8 sequence that did not complete: one U+FFFD per byte.
    fn flush_utf8(&mut self) {
        let n = usize::from(self.utf8_len);
        let s = self.utf8_start;
        for i in 0..n {
            self.push_text("\u{fffd}".as_bytes(), s + i, s + i + 1);
        }
        self.utf8_len = 0;
        self.utf8_need = 0;
    }

    fn byte(&mut self, r: &Redactor, b: u8, out: &mut Vec<u8>) {
        let pos = self.raw.len();
        match self.esc {
            St::Ground => {
                if self.utf8_need > 0 {
                    if (0x80..=0xBF).contains(&b) {
                        self.rp(b);
                        self.utf8[usize::from(self.utf8_len)] = b;
                        self.utf8_len += 1;
                        self.utf8_need -= 1;
                        if self.utf8_need == 0 {
                            let n = usize::from(self.utf8_len);
                            let bytes = self.utf8;
                            match std::str::from_utf8(&bytes[..n]) {
                                Ok(c) => {
                                    let c = c.as_bytes().to_vec();
                                    self.push_text(&c, self.utf8_start, pos + 1);
                                    self.utf8_len = 0;
                                }
                                Err(_) => self.flush_utf8(),
                            }
                        }
                        self.check_full(r, out);
                        return;
                    }
                    self.flush_utf8();
                }
                let pos = self.raw.len();
                match b {
                    0x1b => {
                        self.rp(b);
                        self.esc = St::Esc;
                        self.esc_start = pos;
                    }
                    b'\n' | b'\r' => {
                        self.rp(b);
                        self.line(r, out, true);
                        return;
                    }
                    b'\t' | 0x20..=0x7e => {
                        self.rp(b);
                        self.push_text(&[b], pos, pos + 1);
                    }
                    0x00..=0x1f | 0x7f => self.rp(b),
                    0xc2..=0xf4 => {
                        self.rp(b);
                        self.utf8[0] = b;
                        self.utf8_len = 1;
                        self.utf8_need = match b {
                            0xc2..=0xdf => 1,
                            0xe0..=0xef => 2,
                            _ => 3,
                        };
                        self.utf8_start = pos;
                    }
                    // 8-bit OSC, DCS, SOS, PM, APC where the stream is not
                    // UTF-8 (a stray continuation byte): a control string.
                    0x90 | 0x98 | 0x9d | 0x9e | 0x9f => {
                        if self.keep {
                            self.esc_start = pos;
                            self.rp(b);
                        }
                        self.start_string(b == 0x9d);
                    }
                    _ => {
                        self.rp(b);
                        self.push_text("\u{fffd}".as_bytes(), pos, pos + 1);
                    }
                }
            }
            St::Esc => self.esc_byte(b),
            St::EscInter => {
                self.rp(b);
                match b {
                    0x1b => {
                        self.esc = St::Esc;
                        self.esc_start = pos;
                    }
                    0x20..=0x2f => {}
                    _ => self.esc = St::Ground,
                }
            }
            St::Csi => {
                self.rp(b);
                match b {
                    0x1b => {
                        self.esc = St::Esc;
                        self.esc_start = pos;
                    }
                    0x20..=0x3f | 0x00..=0x17 | 0x19 | 0x1c..=0x1f => {}
                    _ => self.esc = St::Ground,
                }
            }
            St::Str if self.keep => self.str_byte(r, b),
            St::Str => match b {
                0x07 if self.str_osc => self.esc = St::Ground,
                0x18 | 0x1a => self.esc = St::Ground,
                0x1b => self.esc = St::StrEsc,
                0x9c if self.str_utf8_need == 0 => self.esc = St::Ground,
                0x80..=0xbf if self.str_utf8_need > 0 => self.str_utf8_need -= 1,
                0xc2..=0xdf => self.str_utf8_need = 1,
                0xe0..=0xef => self.str_utf8_need = 2,
                0xf0..=0xf4 => self.str_utf8_need = 3,
                _ => self.str_utf8_need = 0,
            },
            St::StrEsc => {
                if self.keep {
                    self.str_flush(r, true);
                }
                if b == b'\\' {
                    if self.keep && !self.str_drop {
                        self.rp(0x1b);
                        self.rp(b);
                    }
                    self.esc = St::Ground;
                } else {
                    // The ESC ends the string and starts a new sequence.
                    self.esc_start = self.raw.len();
                    self.rp(0x1b);
                    self.esc = St::Esc;
                    self.esc_byte(b);
                }
            }
        }
        self.check_full(r, out);
    }

    /// A byte after ESC.
    fn esc_byte(&mut self, b: u8) {
        let pos = self.raw.len();
        self.rp(b);
        self.esc = match b {
            b'[' => St::Csi,
            b']' | b'P' | b'X' | b'^' | b'_' => {
                if !self.keep {
                    // Its ESC and introducer go too (an open sequence that
                    // short is always still held).
                    self.raw_truncate(self.esc_start.min(self.raw.len()));
                }
                self.start_string(b == b']');
                return;
            }
            0x20..=0x2f => St::EscInter,
            0x1b => {
                self.esc_start = pos;
                St::Esc
            }
            _ => St::Ground,
        };
    }

    /// A control string starts: in stored-output mode nothing of it is
    /// kept and it is counted; in recording mode its payload is gathered.
    fn start_string(&mut self, osc: bool) {
        self.esc = St::Str;
        self.str_osc = osc;
        self.str_utf8_need = 0;
        self.strbuf.clear();
        self.str_ctx.clear();
        self.str_drop = false;
        self.str_decided = false;
        if !self.keep {
            self.count(STRINGS, 1);
        }
    }

    /// Recording mode: a byte of a control string.
    fn str_byte(&mut self, r: &Redactor, b: u8) {
        let end = match b {
            0x07 => self.str_osc,
            0x18 | 0x1a => true,
            0x9c => self.str_utf8_need == 0,
            _ => false,
        };
        if b == 0x1b {
            self.esc = St::StrEsc;
            return;
        }
        if end {
            self.str_flush(r, true);
            if !self.str_drop {
                self.rp(b);
            }
            self.esc = St::Ground;
            return;
        }
        match b {
            0x80..=0xbf if self.str_utf8_need > 0 => self.str_utf8_need -= 1,
            0xc2..=0xdf => self.str_utf8_need = 1,
            0xe0..=0xef => self.str_utf8_need = 2,
            0xf0..=0xf4 => self.str_utf8_need = 3,
            _ => self.str_utf8_need = 0,
        }
        self.strbuf.push(b);
        if self.strbuf.len() >= LINE_TEXT {
            self.str_flush(r, false);
        }
    }

    /// Recording mode: the payload held of the open control string is
    /// redacted on its own and held as raw bytes of the line (`last`: the
    /// string ends; otherwise the last [`OVERLAP`] bytes stay). Its
    /// invalid UTF-8 becomes U+FFFD. A clipboard write is left out whole,
    /// its introducer included.
    fn str_flush(&mut self, r: &Redactor, last: bool) {
        if !self.str_decided && (last || self.strbuf.len() >= 3) {
            self.str_decided = true;
            if self.str_osc && self.strbuf.starts_with(b"52;") {
                self.str_drop = true;
                let s = self.esc_start.min(self.raw.len());
                self.raw_truncate(s);
                self.count(CLIPBOARD, 1);
            }
        }
        if self.str_drop {
            self.strbuf.clear();
            return;
        }
        let hold = if last {
            0
        } else {
            incomplete_tail(&self.strbuf)
        };
        let body = self.strbuf.len() - hold;
        let text = String::from_utf8_lossy(&self.strbuf[..body]).into_owned();
        let tail = self.strbuf[body..].to_vec();
        let ctx = std::mem::take(&mut self.str_ctx);
        let (spans, cut) = plan(r, self.known.as_ref(), &ctx, &text, last);
        let mut written: Vec<u8> = Vec::with_capacity(cut);
        let mut at = 0;
        for (sp, ri) in &spans {
            if sp.end > cut {
                break;
            }
            written.extend_from_slice(&text.as_bytes()[at..sp.start]);
            written.extend_from_slice(MARK_PREFIX.as_bytes());
            written.extend_from_slice(r.rule_name(*ri).as_bytes());
            written.push(b']');
            let name = r.rule_name(*ri).to_owned();
            self.count(&name, 1);
            let now = self.now;
            self.note(&text[sp.clone()], now, now, &name);
            self.remember(&text[sp.clone()], &name);
            at = sp.end;
        }
        written.extend_from_slice(&text.as_bytes()[at..cut]);
        for b in written {
            self.rp(b);
        }
        if !last {
            let mut c = ctx;
            c.push_str(&text[..cut]);
            self.str_ctx = tail_of(c, OVERLAP);
        }
        let mut rest = text.as_bytes()[cut..].to_vec();
        rest.extend_from_slice(&tail);
        self.strbuf = rest;
    }

    fn check_full(&mut self, r: &Redactor, out: &mut Vec<u8>) {
        if self.text.len() >= LINE_TEXT || self.raw.len() >= LINE_RAW {
            self.window(r, out);
        }
    }

    /// Where in `raw` everything complete ends: before a short open escape
    /// sequence or an unfinished character.
    fn complete_end(&self) -> usize {
        let mut end = self.raw.len();
        if self.esc != St::Ground && self.raw.len() - self.esc_start.min(self.raw.len()) < HOLD_ESC
        {
            end = end.min(self.esc_start);
        }
        if self.utf8_len > 0 {
            end = end.min(self.utf8_start);
        }
        end
    }

    /// Writes `raw[..src]` with the spans before `cut` (text positions)
    /// replaced, then drops what was written from the buffers.
    fn emit(
        &mut self,
        r: &Redactor,
        spans: &[(Range<usize>, usize)],
        cut: usize,
        src: usize,
        out: &mut Vec<u8>,
    ) {
        let mut at = 0usize;
        for (sp, ri) in spans {
            if sp.end > cut {
                break;
            }
            let a = self.starts[sp.start] as usize;
            let e = self.ends[sp.end - 1] as usize;
            if a < at || e > src {
                continue;
            }
            if self.known.is_some() {
                let m = String::from_utf8_lossy(&self.text[sp.clone()]).into_owned();
                self.remember(&m, r.rule_name(*ri));
            }
            if self.found.is_some() {
                let m = String::from_utf8_lossy(&self.text[sp.clone()]).into_owned();
                let first = self.times.get(a).copied().unwrap_or(self.now);
                let last = self
                    .times
                    .get(e.saturating_sub(1))
                    .copied()
                    .unwrap_or(self.now);
                self.note(&m, first, last, r.rule_name(*ri));
            }
            self.put_raw(at, a, out);
            self.put_mark(a, r.rule_name(*ri), out);
            if self.keep {
                self.put_between(sp.clone(), a, e, out);
            }
            at = e;
        }
        self.put_raw(at, src, out);
        self.drop_front(cut, src);
    }

    fn drop_front(&mut self, cut: usize, src: usize) {
        self.raw.drain(..src);
        if self.keep {
            self.times.drain(..src.min(self.times.len()));
        }
        self.text.drain(..cut);
        self.starts.drain(..cut);
        self.ends.drain(..cut);
        let s = src as u32;
        for v in self.starts.iter_mut().chain(self.ends.iter_mut()) {
            *v = v.saturating_sub(s);
        }
        self.esc_start = self.esc_start.saturating_sub(src);
        self.utf8_start = self.utf8_start.saturating_sub(src);
    }

    /// Counts the markers of the spans that end at or before `cut`, by
    /// the rule each marker names.
    fn count_spans(&mut self, r: &Redactor, spans: &[(Range<usize>, usize)], cut: usize) {
        for (sp, ri) in spans {
            if sp.end <= cut {
                let name = r.rule_name(*ri).to_owned();
                self.count(&name, 1);
            }
        }
    }

    fn text_has(&self, needle: &[u8]) -> Option<usize> {
        self.text.windows(needle.len()).position(|w| w == needle)
    }

    /// The buffer is full: match what is held, write all but the last
    /// [`OVERLAP`] bytes of text.
    fn window(&mut self, r: &Redactor, out: &mut Vec<u8>) {
        if self.in_pem {
            if self.text_has(b"-----END").is_some() {
                self.pem_end = true;
            }
            self.note_pem();
            if !self.pem_marked && !self.text.is_empty() {
                self.pem_marked = true;
                self.mark(PRIVATE_KEY, out);
            }
            let src = self.complete_end();
            let cut = self.text.len();
            self.drop_front(cut, src);
            self.ctx.clear();
            return;
        }
        let text = String::from_utf8_lossy(&self.text).into_owned();
        let ctx = std::mem::take(&mut self.ctx);
        let (spans, mut cut) = plan(r, self.known.as_ref(), &ctx, &text, false);
        let tl = text.len();
        let mut src = if cut >= tl {
            self.complete_end()
        } else {
            self.starts[cut] as usize
        };
        if src == 0 {
            // No progress otherwise (a line made mostly of escape
            // sequences): everything complete goes now.
            cut = tl;
            src = self.complete_end();
            if src == 0 {
                src = self.raw.len();
            }
        }
        // Markers written now are counted; the rest are found again in
        // the next window.
        self.count_spans(r, &spans, cut);
        self.emit(r, &spans, cut, src, out);
        let mut c = ctx;
        c.push_str(&text[..cut]);
        self.ctx = tail_of(c, OVERLAP);
    }

    /// A line (or window) of a private key block is replaced whole: a
    /// scan notes it like a match.
    fn note_pem(&mut self) {
        if self.found.is_some() && !self.text.is_empty() {
            let t = String::from_utf8_lossy(&self.text).into_owned();
            let first = self.times.first().copied().unwrap_or(self.now);
            let last = self.times.last().copied().unwrap_or(self.now);
            self.note(&t, first, last, PRIVATE_KEY);
        }
    }

    fn mark(&mut self, rule: &str, out: &mut Vec<u8>) {
        let t = self.now;
        self.point(out.len(), t);
        out.extend_from_slice(MARK_PREFIX.as_bytes());
        out.extend_from_slice(rule.as_bytes());
        out.push(b']');
        self.count(rule, 1);
    }

    /// A line ends (`ended`: at `\n` or `\r`, the last raw byte), or the
    /// stream is cut or ends: the rules run on what is held and all of it
    /// is written.
    fn line(&mut self, r: &Redactor, out: &mut Vec<u8>, ended: bool) {
        let ctx = std::mem::take(&mut self.ctx);
        if self.in_pem {
            if self.pem_end || self.text_has(b"-----END").is_some() {
                self.in_pem = false;
            }
            self.note_pem();
            if !self.pem_marked && !self.text.is_empty() {
                self.mark(PRIVATE_KEY, out);
            }
            if ended && !self.raw.is_empty() {
                let n = self.raw.len();
                self.put_raw(n - 1, n, out);
            }
            self.pem_marked = false;
            self.pem_end = false;
            let (cut, src) = (self.text.len(), self.raw.len());
            self.drop_front(cut, src);
            return;
        }
        let text = String::from_utf8_lossy(&self.text).into_owned();
        let (spans, _) = plan(r, self.known.as_ref(), &ctx, &text, true);
        if let Some(b) = text.find("-----BEGIN ")
            && text[b..].contains("PRIVATE KEY")
            && !text[b..].contains("-----END")
        {
            self.in_pem = true;
        }
        let (cut, src) = (self.text.len(), self.raw.len());
        self.count_spans(r, &spans, cut);
        self.emit(r, &spans, cut, src, out);
    }
}

/// Redacts a whole stream at once (tests and the fuzz target compare it
/// with any split of the same bytes).
pub fn redact_all(r: &Redactor, input: &[u8]) -> (Vec<u8>, Vec<(String, u64)>) {
    let mut s = StreamRedactor::new();
    let mut out = Vec::new();
    s.push(r, input, &mut out);
    s.finish(r, &mut out);
    (out, s.fired)
}

/// Redacts a whole stream at once in recording mode.
pub fn redact_all_recording(r: &Redactor, input: &[u8]) -> Vec<u8> {
    let mut s = StreamRedactor::for_recording();
    let mut out = Vec::new();
    s.push(r, input, &mut out);
    s.finish(r, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn red(input: &[u8]) -> String {
        String::from_utf8_lossy(&redact_all(&Redactor::builtin(), input).0).into_owned()
    }

    fn rec(input: &[u8]) -> String {
        String::from_utf8_lossy(&redact_all_recording(&Redactor::builtin(), input)).into_owned()
    }

    #[test]
    fn plain_lines_pass_and_secrets_go() {
        assert_eq!(red(b"hello\nworld\r\n"), "hello\nworld\r\n");
        assert_eq!(
            red(b"export API_KEY=abc\n"),
            "export API_KEY=[REDACTED:env-assignment]\n"
        );
        assert_eq!(
            red(b"TOKEN=\x1b[31mab\x1b[0mcd ok\n"),
            "TOKEN=\x1b[31m[REDACTED:env-assignment] ok\n"
        );
    }

    #[test]
    fn control_strings_are_dropped() {
        assert_eq!(red(b"a\x1b]52;c;c2VjcmV0\x07b\n"), "ab\n");
        assert_eq!(red(b"a\x1b]52;c;eA==\x1b\\b\n"), "ab\n");
        assert_eq!(red(b"a\x1b]0;title\x07b\n"), "ab\n");
        assert_eq!(red(b"a\x1bPq#0\x1b[1mb\n"), "a\x1b[1mb\n");
    }

    #[test]
    fn a_recording_keeps_escape_sequences_and_hides_the_characters() {
        // Sequences inside the match follow its marker, in order.
        assert_eq!(
            rec(b"TOKEN=\x1b[31mab\x1b[1mcd\x1b[0m ok\n"),
            "TOKEN=\x1b[31m[REDACTED:env-assignment]\x1b[1m\x1b[0m ok\n"
        );
        // A folder report between the name and the value stays.
        assert_eq!(
            rec(b"PASSWORD\x1b]7;file://h/x\x07=abc\r\n"),
            "PASSWORD\x1b]7;file://h/x\x07=[REDACTED:env-assignment]\r\n"
        );
        // A title's payload is redacted on its own; ST and BEL stay.
        assert_eq!(
            rec(b"\x1b]0;TOKEN=abc\x1b\\x\n"),
            "\x1b]0;TOKEN=[REDACTED:env-assignment]\x1b\\x\n"
        );
        // A clipboard write is left out whole.
        assert_eq!(rec(b"a\x1b]52;c;c2VjcmV0\x07b\n"), "ab\n");
        // A multi-byte character next to a match stays whole.
        assert_eq!(
            rec("é TOKEN=ab\u{2603}c é\n".as_bytes()),
            "é TOKEN=[REDACTED:env-assignment] é\n"
        );
    }

    #[test]
    fn a_recording_keeps_the_time_of_each_byte() {
        let r = Redactor::builtin();
        let mut s = StreamRedactor::for_recording();
        let mut out = Vec::new();
        s.push_at(&r, 10, b"$ ", &mut out);
        s.push_at(&r, 20, b"ls", &mut out);
        assert!(out.is_empty(), "held until the line ends");
        s.push_at(&r, 30, b"\r\n", &mut out);
        assert_eq!(out, b"$ ls\r\n");
        assert_eq!(s.take_points(), [(0, 10), (2, 20), (4, 30)]);
        s.push_at(&r, 40, b"TOKEN=ab", &mut out);
        s.push_at(&r, 50, b"cd\n", &mut out);
        assert_eq!(&out[6..], b"TOKEN=[REDACTED:env-assignment]\n");
        // The marker takes the time of the secret's first character.
        assert_eq!(s.take_points(), [(6, 40), (37, 50)]);
    }

    #[test]
    fn helpers() {
        assert_eq!(incomplete_tail(b"ab"), 0);
        assert_eq!(incomplete_tail(b"a\xe2\x98"), 2);
        assert_eq!(incomplete_tail("a\u{2603}".as_bytes()), 0);
        assert_eq!(incomplete_tail(b"a\xf0"), 1);
        assert_eq!(tail_of("aé".to_owned(), 2), "é");
        assert_eq!(tail_of("aéb".to_owned(), 2), "b");
    }
}
