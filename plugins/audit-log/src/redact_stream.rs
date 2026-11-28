//! Redaction of command output before it is stored (FORMAT.md section 9;
//! plugins spec 27.2). Best effort: the rules of [`crate::redact`], written
//! for command lines, run on each line of output as a person would read it
//! (escape sequences skipped); a secret they do not recognise is stored.
//!
//! The stream is taken one byte at a time by a small state machine, so the
//! result is the same wherever the host split it into `data` events. A
//! line ends at `\n` or `\r` outside escape sequences. For each line the
//! redactor keeps the raw bytes and a text view (characters outside escape
//! sequences; C0 controls other than tab left out; each invalid UTF-8 byte
//! one U+FFFD) with, per text byte, where its character starts and ends in
//! the raw bytes. A match in the text is mapped back to the raw bytes from
//! the start of its first character to the end of its last, escape
//! sequences inside it included, and replaced by `[REDACTED:<rule>]`. Every
//! other byte passes unchanged, invalid UTF-8 included.
//!
//! Bounds: a line is held up to [`LINE_TEXT`] bytes of text or
//! [`LINE_RAW`] raw bytes, then matched in windows that keep the last
//! [`OVERLAP`] bytes of text for the next one. The output is at most
//! [`MAX_MARK`] times the input plus [`MAX_MARK`] (a marker replaces at
//! least one byte).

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
/// The rule name of dropped clipboard writes (`OSC 52`).
pub const CLIPBOARD: &str = "clipboard";
/// The rule name of a multi-line private key block.
pub const PRIVATE_KEY: &str = "private-key";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum St {
    Ground,
    Esc,
    EscInter,
    Csi,
    Osc,
    OscEsc,
    Str,
    StrEsc,
}

/// One stream's redaction state (one command or slice).
#[derive(Clone, Debug)]
pub struct StreamRedactor {
    raw: Vec<u8>,
    text: Vec<u8>,
    starts: Vec<u32>,
    ends: Vec<u32>,
    esc: St,
    /// Where the open escape sequence starts in `raw`.
    esc_start: usize,
    osc_head: [u8; 3],
    osc_len: u8,
    osc_drop: bool,
    utf8: [u8; 4],
    utf8_len: u8,
    utf8_need: u8,
    utf8_start: usize,
    in_pem: bool,
    pem_marked: bool,
    pem_end: bool,
    fired: Vec<(String, u64)>,
}

impl Default for StreamRedactor {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamRedactor {
    /// A fresh stream.
    pub fn new() -> Self {
        Self {
            raw: Vec::new(),
            text: Vec::new(),
            starts: Vec::new(),
            ends: Vec::new(),
            esc: St::Ground,
            esc_start: 0,
            osc_head: [0; 3],
            osc_len: 0,
            osc_drop: false,
            utf8: [0; 4],
            utf8_len: 0,
            utf8_need: 0,
            utf8_start: 0,
            in_pem: false,
            pem_marked: false,
            pem_end: false,
            fired: Vec::new(),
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
        self.raw.len()
    }

    /// Takes `input`, appending what is ready to `out`.
    pub fn push(&mut self, r: &Redactor, input: &[u8], out: &mut Vec<u8>) {
        for &b in input {
            self.byte(r, b, out);
        }
    }

    /// Writes everything held (the rules run on it) and starts again from
    /// the ground state: at a `cut` and at the end. A private key block
    /// in progress stays (it fails safe).
    pub fn finish(&mut self, r: &Redactor, out: &mut Vec<u8>) {
        self.flush_utf8();
        self.line(r, out, false);
        self.esc = St::Ground;
        self.osc_drop = false;
        self.osc_len = 0;
    }

    fn count(&mut self, rule: &str, n: u64) {
        if let Some(e) = self.fired.iter_mut().find(|(x, _)| x == rule) {
            e.1 = e.1.saturating_add(n);
        } else if self.fired.len() < MAX_FIRED {
            self.fired.push((rule.to_owned(), n));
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
                        self.raw.push(b);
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
                        self.raw.push(b);
                        self.esc = St::Esc;
                        self.esc_start = pos;
                    }
                    b'\n' | b'\r' => {
                        self.raw.push(b);
                        self.line(r, out, true);
                        return;
                    }
                    b'\t' | 0x20..=0x7e => {
                        self.raw.push(b);
                        self.push_text(&[b], pos, pos + 1);
                    }
                    0x00..=0x1f | 0x7f => self.raw.push(b),
                    0xc2..=0xf4 => {
                        self.raw.push(b);
                        self.utf8[0] = b;
                        self.utf8_len = 1;
                        self.utf8_need = match b {
                            0xc2..=0xdf => 1,
                            0xe0..=0xef => 2,
                            _ => 3,
                        };
                        self.utf8_start = pos;
                    }
                    _ => {
                        self.raw.push(b);
                        self.push_text("\u{fffd}".as_bytes(), pos, pos + 1);
                    }
                }
            }
            St::Esc => self.esc_byte(b),
            St::EscInter => {
                self.raw.push(b);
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
                self.raw.push(b);
                match b {
                    0x1b => {
                        self.esc = St::Esc;
                        self.esc_start = pos;
                    }
                    0x20..=0x3f | 0x00..=0x17 | 0x19 | 0x1c..=0x1f => {}
                    _ => self.esc = St::Ground,
                }
            }
            St::Osc => match b {
                0x07 | 0x18 | 0x1a => {
                    if !self.osc_drop {
                        self.raw.push(b);
                    }
                    self.osc_drop = false;
                    self.esc = St::Ground;
                }
                0x1b => {
                    if !self.osc_drop {
                        self.raw.push(b);
                    }
                    self.esc = St::OscEsc;
                }
                _ => {
                    if self.osc_drop {
                        return;
                    }
                    self.raw.push(b);
                    if usize::from(self.osc_len) < self.osc_head.len() {
                        self.osc_head[usize::from(self.osc_len)] = b;
                        self.osc_len += 1;
                        if usize::from(self.osc_len) == self.osc_head.len()
                            && &self.osc_head == b"52;"
                            && self.esc_start <= self.raw.len()
                        {
                            // A clipboard write: dropped whole (never held
                            // longer than HOLD_ESC, so its start is here).
                            self.raw.truncate(self.esc_start);
                            self.osc_drop = true;
                            self.count(CLIPBOARD, 1);
                        }
                    }
                }
            },
            St::OscEsc => {
                if b == b'\\' {
                    if !self.osc_drop {
                        self.raw.push(b);
                    }
                    self.osc_drop = false;
                    self.esc = St::Ground;
                } else {
                    // The ESC began a new sequence (a dropped OSC did not
                    // keep it).
                    if self.osc_drop {
                        self.raw.push(0x1b);
                    }
                    let at = self.raw.len() - 1;
                    self.osc_drop = false;
                    self.esc = St::Esc;
                    self.esc_start = at;
                    self.esc_byte(b);
                }
            }
            St::Str => {
                self.raw.push(b);
                match b {
                    0x1b => self.esc = St::StrEsc,
                    0x18 | 0x1a => self.esc = St::Ground,
                    _ => {}
                }
            }
            St::StrEsc => {
                if b == b'\\' {
                    self.raw.push(b);
                    self.esc = St::Ground;
                } else {
                    self.esc = St::Esc;
                    self.esc_start = self.raw.len() - 1;
                    self.esc_byte(b);
                }
            }
        }
        self.check_full(r, out);
    }

    /// A byte after ESC.
    fn esc_byte(&mut self, b: u8) {
        let pos = self.raw.len();
        self.raw.push(b);
        self.esc = match b {
            b'[' => St::Csi,
            b']' => {
                self.osc_len = 0;
                self.osc_drop = false;
                St::Osc
            }
            b'P' | b'X' | b'^' | b'_' => St::Str,
            0x20..=0x2f => St::EscInter,
            0x1b => {
                self.esc_start = pos;
                St::Esc
            }
            _ => St::Ground,
        };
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
        spans: &[(std::ops::Range<usize>, usize)],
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
            out.extend_from_slice(&self.raw[at..a]);
            out.extend_from_slice(MARK_PREFIX.as_bytes());
            out.extend_from_slice(r.rule_name(*ri).as_bytes());
            out.push(b']');
            at = e;
        }
        out.extend_from_slice(&self.raw[at..src]);
        self.drop_front(cut, src);
    }

    fn drop_front(&mut self, cut: usize, src: usize) {
        self.raw.drain(..src);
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
    fn count_spans(&mut self, r: &Redactor, spans: &[(std::ops::Range<usize>, usize)], cut: usize) {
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
            if !self.pem_marked && !self.text.is_empty() {
                self.pem_marked = true;
                self.mark(PRIVATE_KEY, out);
            }
            let src = self.complete_end();
            let cut = self.text.len();
            self.drop_front(cut, src);
            return;
        }
        let text = String::from_utf8_lossy(&self.text).into_owned();
        let found = r.find(&text);
        let tl = self.text.len();
        let mut cut = tl.saturating_sub(OVERLAP);
        while cut > 0 && cut < tl && !text.is_char_boundary(cut) {
            cut -= 1;
        }
        for (sp, _) in &found.spans {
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
        self.count_spans(r, &found.spans, cut);
        let spans = found.spans;
        self.emit(r, &spans, cut, src, out);
    }

    fn mark(&mut self, rule: &str, out: &mut Vec<u8>) {
        out.extend_from_slice(MARK_PREFIX.as_bytes());
        out.extend_from_slice(rule.as_bytes());
        out.push(b']');
        self.count(rule, 1);
    }

    /// A line ends (`ended`: at `\n` or `\r`, the last raw byte), or the
    /// stream is cut or ends: the rules run on what is held and all of it
    /// is written.
    fn line(&mut self, r: &Redactor, out: &mut Vec<u8>, ended: bool) {
        if self.in_pem {
            if self.pem_end || self.text_has(b"-----END").is_some() {
                self.in_pem = false;
            }
            if !self.pem_marked && !self.text.is_empty() {
                self.mark(PRIVATE_KEY, out);
            }
            if ended && let Some(&t) = self.raw.last() {
                out.push(t);
            }
            self.pem_marked = false;
            self.pem_end = false;
            let (cut, src) = (self.text.len(), self.raw.len());
            self.drop_front(cut, src);
            return;
        }
        let text = String::from_utf8_lossy(&self.text).into_owned();
        let found = r.find(&text);
        if let Some(b) = text.find("-----BEGIN ")
            && text[b..].contains("PRIVATE KEY")
            && !text[b..].contains("-----END")
        {
            self.in_pem = true;
        }
        let (cut, src) = (self.text.len(), self.raw.len());
        self.count_spans(r, &found.spans, cut);
        self.emit(r, &found.spans, cut, src, out);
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

#[cfg(test)]
mod tests {
    use super::*;

    fn red(input: &[u8]) -> String {
        String::from_utf8_lossy(&redact_all(&Redactor::builtin(), input).0).into_owned()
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
    fn clipboard_writes_are_dropped() {
        assert_eq!(red(b"a\x1b]52;c;c2VjcmV0\x07b\n"), "ab\n");
        assert_eq!(red(b"a\x1b]52;c;eA==\x1b\\b\n"), "ab\n");
        assert_eq!(red(b"a\x1b]0;title\x07b\n"), "a\x1b]0;title\x07b\n");
    }
}
