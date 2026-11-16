//! Decoding the outer terminal's input (spec 9.4, 9.5; WP-TUIR): Kitty
//! keyboard or legacy sequences with a 25 ms escape timeout, SGR or X10
//! mouse, bracketed paste, focus events, and the prefix-key machine of 9.4.
//! Outer input is untrusted bytes: the decoder is strict, every buffer is
//! capped, and nothing it receives is ever written anywhere.
//!
//! Sources (public documentation only): xterm ctlseqs ("PC-Style Function
//! Keys", "VT220-Style Function Keys", "Mouse Tracking", "Bracketed Paste
//! Mode", "FocusIn/FocusOut", "Alt and Meta Keys"), the Kitty keyboard
//! protocol (sw.kovidgoyal.net/kitty/keyboard-protocol) and ECMA-48 5.4
//! (control-sequence syntax).
//!
//! Choices where the sources are silent (ours):
//! - A lone `ESC` is the Escape key once [`ESCAPE_TIMEOUT_MS`] passed with
//!   nothing after it; `ESC` followed by a key is that key with Alt.
//! - Control bytes map to the Kitty "legacy ctrl mapping" in reverse:
//!   `0x00` Ctrl+Space, `0x01`..`0x1a` Ctrl+letter (except Tab `0x09` and
//!   Enter `0x0d`), `0x1c` Ctrl+`\`, `0x1d` Ctrl+`]`, `0x1e` Ctrl+`^`,
//!   `0x1f` Ctrl+`_`, `0x7f` Backspace. `0x08` is Ctrl+H.
//! - The legacy modifier bit 8 (xterm's Meta) is reported as Super, which is
//!   what chords name.
//! - `CSI 29 ~` is Menu (xterm "Non-Function Keys"), never F16.
//! - 8-bit C1 bytes and invalid UTF-8 are dropped (counted as `Unknown`).
//! - An unterminated `OSC`/`DCS`/`APC`/`PM`/`SOS` string or an incomplete
//!   `CSI`/`SS3` that the escape timeout ends is the introducer with Alt,
//!   and the rest is decoded again as keys.

use std::time::{Duration, Instant};

use hermitty_core::keybind::Chord;
use hermitty_vt_core::input::{
    Key, KeyEvent, KeyEventKind, KeypadKey, Modifiers, MouseButton, MouseEvent, MouseEventKind,
    NamedKey,
};

/// The legacy escape timeout (spec 9.2's table).
pub const ESCAPE_TIMEOUT_MS: u64 = 25;

/// Most bytes of one paste event (spec 9.4: longer pastes arrive in several).
pub const MAX_PASTE_EVENT_BYTES: usize = 64 << 10;

/// Most parameter and intermediate bytes of one `CSI` sequence; a longer one
/// is dropped (our choice: no reply or key needs more than 40).
pub const MAX_CSI_BYTES: usize = 64;

/// Most body bytes of one `OSC`/`DCS`/`APC`/`PM`/`SOS` string kept; the rest
/// of a longer string is skipped up to its terminator.
pub const MAX_STRING_BYTES: usize = 4096;

/// Most code points of a Kitty associated-text field kept.
pub const MAX_KEY_TEXT_CHARS: usize = 16;

const ESC: u8 = 0x1b;

/// One decoded input event.
#[derive(Clone, Debug, PartialEq)]
pub enum OuterInput {
    /// A key.
    Key(KeyEvent),
    /// A mouse event in outer-screen cells.
    Mouse(MouseEvent),
    /// A bracketed paste (at most 64 KiB per event; longer pastes arrive
    /// in several).
    Paste(String),
    /// The outer terminal gained or lost focus.
    Focus(bool),
    /// A late probe reply or an unknown sequence (ignored, counted).
    Unknown,
}

// ------------------------------------------------------------------ tokenizer

/// Kind of a control string.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StrKind {
    Osc,
    Dcs,
    Apc,
    Pm,
    Sos,
}

/// One lexical unit of the outer terminal's byte stream. Ranges index the
/// slice given to [`next_token`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Tok {
    /// A Unicode scalar (C0 controls and DEL included).
    Char(char),
    /// A lone `ESC` (only when the input is known to have ended).
    Esc,
    /// `CSI`: private marker (`<`, `=`, `>`, `?` or 0), parameter bytes,
    /// intermediate byte (or 0), final byte.
    Csi {
        private: u8,
        params: std::ops::Range<usize>,
        inter: u8,
        fin: u8,
    },
    /// `SS3 x`.
    Ss3(u8),
    /// X10 mouse: `CSI M` and three raw bytes.
    X10([u8; 3]),
    /// A complete control string (terminated by `ST`, or `BEL` for OSC).
    Str {
        kind: StrKind,
        body: std::ops::Range<usize>,
    },
    /// A string longer than [`MAX_STRING_BYTES`] whose terminator has not
    /// arrived: the caller skips up to `ST`.
    StrOverflow,
    /// A malformed or over-long sequence, or a byte that is not UTF-8.
    Bad,
}

/// A token, whether `ESC` prefixed it as Alt, and its length in bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Lexed {
    pub alt: bool,
    pub tok: Tok,
    pub len: usize,
}

/// Lexes the token at the start of `buf`. `None` means "incomplete: wait for
/// more bytes". With `at_end` (the escape timeout fired) nothing is
/// incomplete: a partial sequence resolves to its introducer with Alt.
pub(crate) fn next_token(buf: &[u8], at_end: bool) -> Option<Lexed> {
    next_inner(buf, at_end, true)
}

fn lexed(alt: bool, tok: Tok, len: usize) -> Option<Lexed> {
    Some(Lexed { alt, tok, len })
}

fn next_inner(buf: &[u8], at_end: bool, allow_alt: bool) -> Option<Lexed> {
    let &b = buf.first()?;
    if b != ESC {
        return lex_char(buf, at_end).map(|(tok, len)| Lexed {
            alt: false,
            tok,
            len,
        });
    }
    let Some(&b1) = buf.get(1) else {
        return if at_end {
            lexed(false, Tok::Esc, 1)
        } else {
            None
        };
    };
    match b1 {
        b'[' => match lex_csi(buf, 2, at_end) {
            Some(r) => Some(r),
            None if at_end => lexed(true, Tok::Char('['), 2),
            None => None,
        },
        b'O' => match buf.get(2) {
            Some(&f) if (0x40..=0x7e).contains(&f) => lexed(false, Tok::Ss3(f), 3),
            Some(_) => lexed(true, Tok::Char('O'), 2),
            None if at_end => lexed(true, Tok::Char('O'), 2),
            None => None,
        },
        b']' | b'P' | b'_' | b'^' | b'X' => {
            let kind = match b1 {
                b']' => StrKind::Osc,
                b'P' => StrKind::Dcs,
                b'_' => StrKind::Apc,
                b'^' => StrKind::Pm,
                _ => StrKind::Sos,
            };
            match lex_string(buf, kind) {
                Some(r) => Some(r),
                None if at_end => lexed(true, Tok::Char(char::from(b1)), 2),
                None => None,
            }
        }
        ESC if allow_alt => {
            // `ESC ESC …`: Alt and whatever the second `ESC` starts; a third
            // `ESC` is not nested further (bounded recursion).
            match next_inner(&buf[1..], at_end, false) {
                Some(inner) => match inner.tok {
                    Tok::Char(_) | Tok::Esc | Tok::Csi { .. } | Tok::Ss3(_) if !inner.alt => {
                        lexed(true, inner.tok, inner.len + 1)
                    }
                    _ => lexed(false, Tok::Esc, 1),
                },
                None => None,
            }
        }
        ESC => lexed(false, Tok::Esc, 1),
        _ => match lex_char(&buf[1..], at_end) {
            Some((Tok::Char(c), len)) => lexed(true, Tok::Char(c), len + 1),
            Some(_) => lexed(false, Tok::Esc, 1),
            None => None,
        },
    }
}

/// One UTF-8 scalar (or a bad byte).
fn lex_char(buf: &[u8], at_end: bool) -> Option<(Tok, usize)> {
    let b = *buf.first()?;
    let need = match b {
        0x00..=0x7f => return Some((Tok::Char(char::from(b)), 1)),
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => return Some((Tok::Bad, 1)),
    };
    let avail = buf.len().min(need);
    // Every continuation byte present must be one.
    for (i, &c) in buf[1..avail].iter().enumerate() {
        if c & 0xc0 != 0x80 {
            return Some((Tok::Bad, i + 1));
        }
    }
    if avail < need {
        return if at_end {
            Some((Tok::Bad, avail))
        } else {
            None
        };
    }
    match std::str::from_utf8(&buf[..need]) {
        Ok(s) => s.chars().next().map(|c| (Tok::Char(c), need)),
        Err(_) => Some((Tok::Bad, need)),
    }
}

fn lex_csi(buf: &[u8], start: usize, at_end: bool) -> Option<Lexed> {
    let mut i = start;
    let private = match buf.get(i) {
        Some(&p @ (b'<' | b'=' | b'>' | b'?')) => {
            i += 1;
            p
        }
        Some(_) => 0,
        None => return None,
    };
    let pstart = i;
    let mut inter = 0u8;
    loop {
        let &c = buf.get(i)?;
        if i - start > MAX_CSI_BYTES {
            return lexed(false, Tok::Bad, i);
        }
        match c {
            0x30..=0x3f if inter == 0 => i += 1,
            0x20..=0x2f if inter == 0 => {
                inter = c;
                i += 1;
            }
            0x40..=0x7e => {
                let params = pstart..if inter == 0 { i } else { i - 1 };
                if c == b'M' && private == 0 && params.is_empty() && inter == 0 {
                    // X10 mouse: three raw bytes follow.
                    if buf.len() < i + 4 {
                        return if at_end {
                            lexed(false, Tok::Bad, buf.len())
                        } else {
                            None
                        };
                    }
                    let r = [buf[i + 1], buf[i + 2], buf[i + 3]];
                    return lexed(false, Tok::X10(r), i + 4);
                }
                return lexed(
                    false,
                    Tok::Csi {
                        private,
                        params,
                        inter,
                        fin: c,
                    },
                    i + 1,
                );
            }
            // Anything else ends the sequence as malformed; the offending byte
            // is decoded again on its own.
            _ => return lexed(false, Tok::Bad, i),
        }
    }
}

fn lex_string(buf: &[u8], kind: StrKind) -> Option<Lexed> {
    let start = 2;
    let mut i = start;
    while i < buf.len() {
        match buf[i] {
            0x07 if kind == StrKind::Osc => {
                return lexed(
                    false,
                    Tok::Str {
                        kind,
                        body: start..i,
                    },
                    i + 1,
                );
            }
            ESC => match buf.get(i + 1) {
                Some(b'\\') => {
                    return lexed(
                        false,
                        Tok::Str {
                            kind,
                            body: start..i,
                        },
                        i + 2,
                    );
                }
                // ESC not followed by `\` cancels the string (ECMA-48: a
                // string ends at ST; anything else is malformed).
                Some(_) => return lexed(false, Tok::Bad, i),
                None => break,
            },
            // CAN and SUB abort a string.
            0x18 | 0x1a => return lexed(false, Tok::Bad, i + 1),
            _ => i += 1,
        }
        if i - start > MAX_STRING_BYTES {
            return lexed(false, Tok::StrOverflow, i);
        }
    }
    None
}

/// Parses `CSI` parameters: numbers separated by `;`, each with optional
/// `:` sub-parameters. Strict: at most 16 parameters of at most 4
/// sub-parameters, each at most 10 digits (`u32`), else `None`.
pub(crate) fn parse_params(bytes: &[u8]) -> Option<Vec<Vec<Option<u32>>>> {
    let mut out: Vec<Vec<Option<u32>>> = Vec::new();
    if bytes.is_empty() {
        return Some(out);
    }
    for part in bytes.split(|&b| b == b';') {
        if out.len() >= 16 {
            return None;
        }
        let mut subs = Vec::new();
        for sub in part.split(|&b| b == b':') {
            if subs.len() >= 4 {
                return None;
            }
            if sub.is_empty() {
                subs.push(None);
                continue;
            }
            if sub.len() > 10 || !sub.iter().all(u8::is_ascii_digit) {
                return None;
            }
            let mut v: u64 = 0;
            for &d in sub {
                v = v * 10 + u64::from(d - b'0');
            }
            subs.push(Some(u32::try_from(v).ok()?));
        }
        out.push(subs);
    }
    Some(out)
}

// ------------------------------------------------------------------ decoder

/// The decoder.
#[derive(Debug, Default)]
pub struct InputDecoder {
    /// Bytes not decoded yet (an incomplete sequence), bounded by the caps.
    buf: Vec<u8>,
    /// When the incomplete sequence in `buf` arrived.
    pending_since: Option<Instant>,
    /// Inside a bracketed paste: the text so far.
    paste: Option<Vec<u8>>,
    /// A chunk of the current paste was already emitted.
    paste_chunked: bool,
    /// Skipping an over-long control string up to its `ST`.
    skipping: bool,
    /// Unknown sequences and dropped bytes so far.
    unknown: u64,
}

const PASTE_END: &[u8] = b"\x1b[201~";

impl InputDecoder {
    /// Feeds bytes read from the outer terminal.
    pub fn feed(&mut self, bytes: &[u8], now: Instant) -> Vec<OuterInput> {
        let mut out = Vec::new();
        // A sequence left incomplete for longer than the timeout is resolved
        // before newer bytes are considered (the event loop may call
        // `timeout` late).
        if self.expired(now) {
            self.drain(true, &mut out);
        }
        self.buf.extend_from_slice(bytes);
        self.drain(false, &mut out);
        if self.buf.is_empty() {
            self.pending_since = None;
        } else if self.pending_since.is_none() {
            self.pending_since = Some(now);
        }
        out
    }

    /// Events due after the escape timeout.
    pub fn timeout(&mut self, now: Instant) -> Vec<OuterInput> {
        let mut out = Vec::new();
        if self.expired(now) {
            self.drain(true, &mut out);
            self.pending_since = None;
        }
        out
    }

    /// When [`timeout`](Self::timeout) should next be called, if bytes are
    /// waiting.
    #[must_use]
    pub fn deadline(&self) -> Option<Instant> {
        if self.paste.is_some() {
            return None;
        }
        self.pending_since
            .map(|t| t + Duration::from_millis(ESCAPE_TIMEOUT_MS))
    }

    /// Unknown sequences and dropped bytes decoded so far.
    #[must_use]
    pub fn unknown_count(&self) -> u64 {
        self.unknown
    }

    fn expired(&self, now: Instant) -> bool {
        self.paste.is_none()
            && self.pending_since.is_some_and(|t| {
                now.saturating_duration_since(t) >= Duration::from_millis(ESCAPE_TIMEOUT_MS)
            })
    }

    fn drain(&mut self, at_end: bool, out: &mut Vec<OuterInput>) {
        let mut pos = 0;
        let buf = std::mem::take(&mut self.buf);
        while pos < buf.len() {
            if self.paste.is_some() {
                match self.paste_bytes(&buf[pos..], out) {
                    Some(n) => pos += n,
                    None => break,
                }
                continue;
            }
            if self.skipping {
                match self.skip_string(&buf[pos..]) {
                    // A lone `ESC` at the end may begin `ST`: wait for more.
                    0 if self.skipping => break,
                    n => pos += n,
                }
                continue;
            }
            let Some(lx) = next_token(&buf[pos..], at_end) else {
                break;
            };
            let slice = &buf[pos..pos + lx.len];
            pos += lx.len;
            self.event(&lx, slice, out);
        }
        self.buf = buf[pos..].to_vec();
    }

    fn skip_string(&mut self, buf: &[u8]) -> usize {
        // Skip up to and including ST (or BEL, which ends an OSC).
        for i in 0..buf.len() {
            match buf[i] {
                0x07 | 0x18 | 0x1a => {
                    self.skipping = false;
                    return i + 1;
                }
                ESC => match buf.get(i + 1) {
                    Some(b'\\') => {
                        self.skipping = false;
                        return i + 2;
                    }
                    Some(_) => {
                        self.skipping = false;
                        return i;
                    }
                    None => return i,
                },
                _ => {}
            }
        }
        buf.len()
    }

    /// Consumes paste bytes; `None` when only a possible partial terminator
    /// is left (wait for more).
    fn paste_bytes(&mut self, buf: &[u8], out: &mut Vec<OuterInput>) -> Option<usize> {
        let paste = self.paste.get_or_insert_with(Vec::new);
        if let Some(end) = find(buf, PASTE_END) {
            paste.extend_from_slice(&buf[..end]);
            let p = self.paste.take().unwrap_or_default();
            if !(p.is_empty() && self.paste_chunked) {
                emit_paste(p, out);
            }
            self.paste_chunked = false;
            return Some(end + PASTE_END.len());
        }
        // Keep a possible partial terminator for the next feed.
        let keep = (1..PASTE_END.len())
            .rev()
            .find(|&k| k <= buf.len() && buf.ends_with(&PASTE_END[..k]))
            .unwrap_or(0);
        let take = buf.len() - keep;
        paste.extend_from_slice(&buf[..take]);
        while paste.len() >= MAX_PASTE_EVENT_BYTES {
            let cut = utf8_cut(paste, MAX_PASTE_EVENT_BYTES);
            let rest = paste.split_off(cut);
            let chunk = std::mem::replace(paste, rest);
            out.push(OuterInput::Paste(
                String::from_utf8_lossy(&chunk).into_owned(),
            ));
            self.paste_chunked = true;
        }
        (take > 0).then_some(take)
    }

    fn event(&mut self, lx: &Lexed, slice: &[u8], out: &mut Vec<OuterInput>) {
        let mods = if lx.alt {
            Modifiers::ALT
        } else {
            Modifiers::NONE
        };
        let ev = match &lx.tok {
            Tok::Char(c) => Some(OuterInput::Key(char_key(*c, mods))),
            Tok::Esc => Some(OuterInput::Key(named(
                NamedKey::Escape,
                mods,
                KeyEventKind::Press,
            ))),
            Tok::Csi {
                private,
                params,
                inter,
                fin,
            } => {
                let body = &slice[params.start..params.end];
                if *private == 0 && *inter == 0 && *fin == b'~' && body == b"200" {
                    self.paste = Some(Vec::new());
                    return;
                }
                csi_event(*private, body, *inter, *fin, mods)
            }
            Tok::Ss3(f) => ss3_key(*f, mods).map(OuterInput::Key),
            Tok::X10(r) => x10_mouse(*r).map(OuterInput::Mouse),
            Tok::StrOverflow => {
                self.skipping = true;
                None
            }
            Tok::Str { .. } | Tok::Bad => None,
        };
        match ev {
            Some(OuterInput::Unknown) | None => {
                self.unknown += 1;
                out.push(OuterInput::Unknown);
            }
            Some(e) => out.push(e),
        }
    }
}

/// The largest cut at or below `max` that does not split a UTF-8 sequence
/// (or `max` when no boundary is near, for invalid input).
fn utf8_cut(b: &[u8], max: usize) -> usize {
    let mut cut = max.min(b.len());
    let mut back = 0;
    while cut > 0 && cut < b.len() && b[cut] & 0xc0 == 0x80 && back < 3 {
        cut -= 1;
        back += 1;
    }
    if cut == 0 { max.min(b.len()) } else { cut }
}

fn emit_paste(p: Vec<u8>, out: &mut Vec<OuterInput>) {
    if p.is_empty() {
        out.push(OuterInput::Paste(String::new()));
        return;
    }
    let mut rest = &p[..];
    while !rest.is_empty() {
        let cut = utf8_cut(rest, MAX_PASTE_EVENT_BYTES);
        out.push(OuterInput::Paste(
            String::from_utf8_lossy(&rest[..cut]).into_owned(),
        ));
        rest = &rest[cut..];
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn named(k: NamedKey, mods: Modifiers, kind: KeyEventKind) -> KeyEvent {
    KeyEvent {
        key: Key::Named(k),
        mods,
        kind,
        shifted: None,
        base_layout: None,
        text: String::new(),
    }
}

/// A key from one byte or scalar of legacy input.
fn char_key(c: char, alt: Modifiers) -> KeyEvent {
    let ctrl = |k: char| KeyEvent {
        key: Key::Char(k),
        mods: alt | Modifiers::CTRL,
        kind: KeyEventKind::Press,
        shifted: None,
        base_layout: None,
        text: String::new(),
    };
    match c {
        '\r' => named(NamedKey::Enter, alt, KeyEventKind::Press),
        '\t' => named(NamedKey::Tab, alt, KeyEventKind::Press),
        '\x7f' => named(NamedKey::Backspace, alt, KeyEventKind::Press),
        '\x1b' => named(NamedKey::Escape, alt, KeyEventKind::Press),
        '\0' => ctrl(' '),
        '\x01'..='\x1a' => ctrl(char::from(c as u8 - 1 + b'a')),
        '\x1c' => ctrl('\\'),
        '\x1d' => ctrl(']'),
        '\x1e' => ctrl('^'),
        '\x1f' => ctrl('_'),
        c if c.is_ascii_uppercase() => KeyEvent {
            key: Key::Char(c.to_ascii_lowercase()),
            mods: alt | Modifiers::SHIFT,
            kind: KeyEventKind::Press,
            shifted: Some(c),
            base_layout: None,
            text: c.to_string(),
        },
        c => KeyEvent {
            key: Key::Char(c),
            mods: alt,
            kind: KeyEventKind::Press,
            shifted: None,
            base_layout: None,
            // C1 controls and other non-printables never become text.
            text: if c.is_control() {
                String::new()
            } else {
                c.to_string()
            },
        },
    }
}

/// xterm's modifier parameter (1 + Shift 1, Alt 2, Ctrl 4, Meta 8) to our
/// bits; Meta is reported as Super.
fn xterm_mods(p: u32) -> Modifiers {
    let bits = p.saturating_sub(1) as u8 & 0x0f;
    let mut m = bits & 0x07;
    if bits & 0x08 != 0 {
        m |= Modifiers::SUPER.0;
    }
    Modifiers(m)
}

/// Kitty's modifier wire value (1 + bits).
fn kitty_mods(p: u32) -> Modifiers {
    Modifiers(u8::try_from(p.saturating_sub(1)).unwrap_or(0))
}

fn kitty_kind(e: Option<u32>) -> Option<KeyEventKind> {
    Some(match e.unwrap_or(1) {
        1 => KeyEventKind::Press,
        2 => KeyEventKind::Repeat,
        3 => KeyEventKind::Release,
        _ => return None,
    })
}

fn letter_key(f: u8) -> Option<NamedKey> {
    Some(match f {
        b'A' => NamedKey::Up,
        b'B' => NamedKey::Down,
        b'C' => NamedKey::Right,
        b'D' => NamedKey::Left,
        b'H' => NamedKey::Home,
        b'F' => NamedKey::End,
        b'E' => NamedKey::Keypad(KeypadKey::Begin),
        b'P' => NamedKey::F(1),
        b'Q' => NamedKey::F(2),
        b'R' => NamedKey::F(3),
        b'S' => NamedKey::F(4),
        _ => return None,
    })
}

fn tilde_key(n: u32) -> Option<NamedKey> {
    Some(match n {
        1 | 7 => NamedKey::Home,
        2 => NamedKey::Insert,
        3 => NamedKey::Delete,
        4 | 8 => NamedKey::End,
        5 => NamedKey::PageUp,
        6 => NamedKey::PageDown,
        11..=15 => NamedKey::F((n - 10) as u8),
        17..=21 => NamedKey::F((n - 11) as u8),
        23..=26 => NamedKey::F((n - 12) as u8),
        28 => NamedKey::F(15),
        29 => NamedKey::Menu,
        31..=34 => NamedKey::F((n - 14) as u8),
        _ => return None,
    })
}

/// The Kitty keyboard protocol's functional keys sent as `CSI code u`.
fn kitty_code_key(code: u32) -> Option<Key> {
    use KeypadKey as K;
    use NamedKey as N;
    let n = match code {
        27 => N::Escape,
        13 => N::Enter,
        9 => N::Tab,
        127 => N::Backspace,
        57358 => N::CapsLock,
        57359 => N::ScrollLock,
        57360 => N::NumLock,
        57361 => N::PrintScreen,
        57362 => N::Pause,
        57363 => N::Menu,
        57376..=57398 => N::F((code - 57376 + 13) as u8),
        57399..=57408 => N::Keypad(K::Digit((code - 57399) as u8)),
        57409 => N::Keypad(K::Decimal),
        57410 => N::Keypad(K::Divide),
        57411 => N::Keypad(K::Multiply),
        57412 => N::Keypad(K::Subtract),
        57413 => N::Keypad(K::Add),
        57414 => N::Keypad(K::Enter),
        57415 => N::Keypad(K::Equal),
        57416 => N::Keypad(K::Separator),
        57417 => N::Keypad(K::Left),
        57418 => N::Keypad(K::Right),
        57419 => N::Keypad(K::Up),
        57420 => N::Keypad(K::Down),
        57421 => N::Keypad(K::PageUp),
        57422 => N::Keypad(K::PageDown),
        57423 => N::Keypad(K::Home),
        57424 => N::Keypad(K::End),
        57425 => N::Keypad(K::Insert),
        57426 => N::Keypad(K::Delete),
        57427 => N::Keypad(K::Begin),
        57428 => N::MediaPlay,
        57429 => N::MediaPause,
        57430 => N::MediaPlayPause,
        57431 => N::MediaReverse,
        57432 => N::MediaStop,
        57433 => N::MediaFastForward,
        57434 => N::MediaRewind,
        57435 => N::MediaTrackNext,
        57436 => N::MediaTrackPrevious,
        57437 => N::MediaRecord,
        57438 => N::LowerVolume,
        57439 => N::RaiseVolume,
        57440 => N::MuteVolume,
        57441 => N::LeftShift,
        57442 => N::LeftControl,
        57443 => N::LeftAlt,
        57444 => N::LeftSuper,
        57445 => N::LeftHyper,
        57446 => N::LeftMeta,
        57447 => N::RightShift,
        57448 => N::RightControl,
        57449 => N::RightAlt,
        57450 => N::RightSuper,
        57451 => N::RightHyper,
        57452 => N::RightMeta,
        57453 => N::IsoLevel3Shift,
        57454 => N::IsoLevel5Shift,
        _ => {
            let c = char::from_u32(code)?;
            if c.is_control() || (0xe000..=0xf8ff).contains(&code) {
                return None;
            }
            return Some(Key::Char(c));
        }
    };
    Some(Key::Named(n))
}

fn printable(c: char) -> Option<char> {
    (!c.is_control()).then_some(c)
}

fn csi_event(private: u8, body: &[u8], inter: u8, fin: u8, alt: Modifiers) -> Option<OuterInput> {
    if inter != 0 {
        return Some(OuterInput::Unknown);
    }
    let params = parse_params(body)?;
    let p = |i: usize, s: usize| params.get(i).and_then(|v| v.get(s).copied().flatten());
    match (private, fin) {
        (b'<', b'M' | b'm') => return sgr_mouse(&params, fin == b'm').map(OuterInput::Mouse),
        (0, b'I') if params.is_empty() => return Some(OuterInput::Focus(true)),
        (0, b'O') if params.is_empty() => return Some(OuterInput::Focus(false)),
        (0, _) => {}
        _ => return Some(OuterInput::Unknown),
    }
    let with_alt = |mut ev: KeyEvent| {
        ev.mods = ev.mods | alt;
        OuterInput::Key(ev)
    };
    match fin {
        b'u' => kitty_u(&params).map(with_alt),
        b'~' => {
            let n = p(0, 0)?;
            if n == 27 {
                // xterm modifyOtherKeys: CSI 27 ; mod ; code ~
                let m = xterm_mods(p(1, 0).unwrap_or(1));
                let key = kitty_code_key(p(2, 0)?)?;
                return Some(with_alt(text_key(key, m, KeyEventKind::Press, None, None)));
            }
            let key = tilde_key(n)?;
            let m = p(1, 0).map_or(Modifiers::NONE, kitty_or_xterm);
            let kind = kitty_kind(p(1, 1))?;
            Some(with_alt(named(key, m, kind)))
        }
        b'Z' => {
            let m = p(1, 0).map_or(Modifiers::NONE, kitty_or_xterm);
            Some(with_alt(named(
                NamedKey::Tab,
                m | Modifiers::SHIFT,
                kitty_kind(p(1, 1))?,
            )))
        }
        f => {
            let key = letter_key(f)?;
            // `CSI x` or `CSI 1 ; m[:e] x`.
            if params.len() > 2 || p(0, 0).is_some_and(|v| v != 1) {
                return Some(OuterInput::Unknown);
            }
            let m = p(1, 0).map_or(Modifiers::NONE, kitty_or_xterm);
            Some(with_alt(named(key, m, kitty_kind(p(1, 1))?)))
        }
    }
}

/// The modifier parameter of functional keys: xterm and Kitty agree on
/// Shift, Alt and Ctrl; Kitty's 8 is Super, which is also how xterm's Meta
/// is reported. Higher Kitty bits (Hyper, Meta, locks) are kept.
fn kitty_or_xterm(p: u32) -> Modifiers {
    let k = kitty_mods(p);
    if k.0 & !0x0f == 0 { xterm_mods(p) } else { k }
}

fn text_key(
    key: Key,
    mods: Modifiers,
    kind: KeyEventKind,
    shifted: Option<char>,
    base: Option<char>,
) -> KeyEvent {
    let mut ev = KeyEvent {
        key,
        mods,
        kind,
        shifted,
        base_layout: base,
        text: String::new(),
    };
    if let Key::Char(c) = key
        && kind != KeyEventKind::Release
        && !mods.contains(Modifiers::CTRL)
        && !mods.contains(Modifiers::ALT)
        && !mods.contains(Modifiers::SUPER)
    {
        let t = if mods.contains(Modifiers::SHIFT) {
            shifted.unwrap_or_else(|| c.to_uppercase().next().unwrap_or(c))
        } else {
            c
        };
        if let Some(t) = printable(t) {
            ev.text.push(t);
        }
    }
    ev
}

/// `CSI code[:shifted[:base]] ; mods[:event] ; text u`.
fn kitty_u(params: &[Vec<Option<u32>>]) -> Option<KeyEvent> {
    if params.len() > 3 {
        return None;
    }
    let first = params.first()?;
    let key = kitty_code_key(first.first().copied().flatten()?)?;
    let shifted = first
        .get(1)
        .copied()
        .flatten()
        .and_then(char::from_u32)
        .and_then(printable);
    let base = first
        .get(2)
        .copied()
        .flatten()
        .and_then(char::from_u32)
        .and_then(printable);
    let m = params
        .get(1)
        .and_then(|v| v.first().copied().flatten())
        .map_or(Modifiers::NONE, kitty_mods);
    let kind = kitty_kind(params.get(1).and_then(|v| v.get(1).copied().flatten()))?;
    let mut ev = text_key(key, m, kind, shifted, base);
    if let Key::Named(_) = key {
        ev.text.clear();
    }
    if let Some(t) = params.get(2) {
        // Associated text: code points separated by `:`, controls dropped.
        let mut text = String::new();
        for cp in t.iter().take(MAX_KEY_TEXT_CHARS) {
            if let Some(c) = cp.and_then(char::from_u32).and_then(printable) {
                text.push(c);
            }
        }
        ev.text = text;
    }
    Some(ev)
}

fn ss3_key(f: u8, alt: Modifiers) -> Option<KeyEvent> {
    let k = match f {
        b'M' => NamedKey::Keypad(KeypadKey::Enter),
        f => letter_key(f)?,
    };
    Some(named(k, alt, KeyEventKind::Press))
}

fn mouse_button(code: u32) -> Option<(Option<MouseButton>, bool)> {
    // Returns (button, motion).
    let motion = code & 32 != 0;
    let low = code & 3;
    let b = match code & (64 | 128) {
        0 => match low {
            0 => Some(MouseButton::Left),
            1 => Some(MouseButton::Middle),
            2 => Some(MouseButton::Right),
            _ => None,
        },
        64 => Some(match low {
            0 => MouseButton::WheelUp,
            1 => MouseButton::WheelDown,
            2 => MouseButton::WheelLeft,
            _ => MouseButton::WheelRight,
        }),
        128 => match low {
            0 => Some(MouseButton::Back),
            1 => Some(MouseButton::Forward),
            _ => return None,
        },
        _ => return None,
    };
    Some((b, motion))
}

fn mouse_mods(code: u32) -> Modifiers {
    let mut m = 0;
    if code & 4 != 0 {
        m |= Modifiers::SHIFT.0;
    }
    if code & 8 != 0 {
        m |= Modifiers::ALT.0;
    }
    if code & 16 != 0 {
        m |= Modifiers::CTRL.0;
    }
    Modifiers(m)
}

/// `CSI < b ; x ; y M|m` (1-based coordinates).
fn sgr_mouse(params: &[Vec<Option<u32>>], release: bool) -> Option<MouseEvent> {
    if params.len() != 3 || params.iter().any(|p| p.len() != 1) {
        return None;
    }
    let code = params[0][0]?;
    let x = params[1][0]?;
    let y = params[2][0]?;
    if x == 0 || y == 0 || code > 255 {
        return None;
    }
    let (button, motion) = mouse_button(code)?;
    let kind = if motion {
        MouseEventKind::Motion
    } else if release {
        MouseEventKind::Release
    } else {
        MouseEventKind::Press
    };
    if button.is_none() && !motion && !release {
        return None;
    }
    Some(MouseEvent {
        kind,
        button,
        col: u16::try_from(x - 1).unwrap_or(u16::MAX),
        row: u16::try_from(y - 1).unwrap_or(u16::MAX),
        pixel: (0, 0),
        mods: mouse_mods(code),
    })
}

/// `CSI M Cb Cx Cy`, each byte offset by 32. Coordinates the encoding cannot
/// carry (a byte below 33, which some terminals send past column 223) drop
/// the event (spec 9.2).
fn x10_mouse(r: [u8; 3]) -> Option<MouseEvent> {
    if r.iter().any(|&b| b < 32) || r[1] < 33 || r[2] < 33 {
        return None;
    }
    let code = u32::from(r[0] - 32);
    let (button, motion) = mouse_button(code)?;
    let kind = if motion {
        MouseEventKind::Motion
    } else if button.is_none() {
        MouseEventKind::Release
    } else {
        MouseEventKind::Press
    };
    Some(MouseEvent {
        kind,
        button,
        col: u16::from(r[1] - 33),
        row: u16::from(r[2] - 33),
        pixel: (0, 0),
        mods: mouse_mods(code),
    })
}

// ------------------------------------------------------------------ prefix keys

/// Ids of the client's own actions, bound after the prefix by default but
/// not in the GUI's registry (spec 9.4): the in-terminal client handles
/// them itself.
pub const CLIENT_ACTION_IDS: &[&str] = &[
    "detach",
    "rename_session",
    "monitor_activity",
    "monitor_silence",
    "copy_mode",
    "copy_mode_search",
    "session_picker",
    "redraw",
    "key_help",
];

/// The default keys after the prefix (spec 9.4) and their action ids. The
/// ids are the GUI's built-in action ids where one exists, so the palette
/// and the client agree; the rest are [`CLIENT_ACTION_IDS`]. Digits select
/// tabs 1-based as `goto_tab` counts them, `0` the tenth (our choice).
pub const DEFAULT_PREFIX_KEYS: &[(&str, &str)] = &[
    ("d", "detach"),
    ("c", "new_tab"),
    ("n", "next_tab"),
    ("p", "previous_tab"),
    ("1", "goto_tab:1"),
    ("2", "goto_tab:2"),
    ("3", "goto_tab:3"),
    ("4", "goto_tab:4"),
    ("5", "goto_tab:5"),
    ("6", "goto_tab:6"),
    ("7", "goto_tab:7"),
    ("8", "goto_tab:8"),
    ("9", "goto_tab:9"),
    ("0", "goto_tab:10"),
    ("%", "split_right"),
    ("\"", "split_down"),
    ("left", "focus_pane:left"),
    ("right", "focus_pane:right"),
    ("up", "focus_pane:up"),
    ("down", "focus_pane:down"),
    ("o", "next_pane"),
    ("ctrl+left", "resize_pane:left"),
    ("ctrl+right", "resize_pane:right"),
    ("ctrl+up", "resize_pane:up"),
    ("ctrl+down", "resize_pane:down"),
    ("z", "toggle_zoom"),
    ("x", "close_pane"),
    ("&", "close_tab"),
    (",", "rename_tab"),
    ("$", "rename_session"),
    ("b", "park_pane"),
    ("j", "toggle_tray"),
    ("J", "restore_parked"),
    ("M", "monitor_activity"),
    ("S", "monitor_silence"),
    ("g", "job_foreground"),
    ("[", "copy_mode"),
    ("/", "copy_mode_search"),
    ("s", "session_picker"),
    (":", "open_palette"),
    ("r", "redraw"),
    ("?", "key_help"),
];

/// Most entries of a prefix table (defaults plus `[client.prefix_keys]`).
pub const MAX_PREFIX_KEYS: usize = 256;

/// A key after the prefix. Keys that differ only by Shift are told apart by
/// the character they produce (`J` against `j`, `%` against `5`), which
/// legacy encoding carries; other chords match as [`Chord`] does.
#[derive(Clone, Debug, PartialEq, Eq)]
enum PrefixKey {
    /// A printable character as typed (`%`, `J`).
    Text(char),
    /// A chord (`ctrl+left`, `left`).
    Chord(Chord),
}

impl PrefixKey {
    fn parse(s: &str) -> Option<Self> {
        let mut it = s.chars();
        if let (Some(c), None) = (it.next(), it.next())
            && !c.is_control()
            && c != ' '
        {
            return Some(Self::Text(c));
        }
        Chord::parse(s).ok().map(Self::Chord)
    }

    fn matches(&self, ev: &KeyEvent) -> bool {
        match self {
            Self::Text(c) => {
                let extra = ev.mods.0 & (Modifiers::CTRL.0 | Modifiers::ALT.0 | Modifiers::SUPER.0);
                extra == 0
                    && (ev.text.chars().eq(std::iter::once(*c))
                        || (ev.text.is_empty()
                            && match ev.key {
                                Key::Char(k) if ev.mods.contains(Modifiers::SHIFT) => {
                                    ev.shifted == Some(*c)
                                        || (ev.shifted.is_none()
                                            && k.to_uppercase().eq(std::iter::once(*c)))
                                }
                                Key::Char(k) => k == *c,
                                Key::Named(_) => false,
                            }))
            }
            Self::Chord(ch) => ch.matches(ev),
        }
    }
}

/// A bad `[client.prefix_keys]` entry or prefix chord.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrefixKeyError(pub String);

impl std::fmt::Display for PrefixKeyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invalid prefix key {:?}", self.0)
    }
}

impl std::error::Error for PrefixKeyError {}

/// The prefix chord and the table of keys after it.
#[derive(Clone, Debug)]
pub struct PrefixBindings {
    prefix: Option<Chord>,
    keys: Vec<(PrefixKey, String)>,
}

impl Default for PrefixBindings {
    fn default() -> Self {
        Self::defaults()
    }
}

impl PrefixBindings {
    /// `ctrl+b` and [`DEFAULT_PREFIX_KEYS`].
    #[must_use]
    pub fn defaults() -> Self {
        let keys = DEFAULT_PREFIX_KEYS
            .iter()
            .filter_map(|(k, a)| Some((PrefixKey::parse(k)?, (*a).to_owned())))
            .collect();
        Self {
            prefix: Chord::parse(crate::app::DEFAULT_PREFIX).ok(),
            keys,
        }
    }

    /// Sets the prefix chord; `"none"` disables the prefix.
    ///
    /// # Errors
    /// The chord does not parse.
    pub fn set_prefix(&mut self, chord: &str) -> Result<(), PrefixKeyError> {
        if chord.trim().eq_ignore_ascii_case("none") {
            self.prefix = None;
            return Ok(());
        }
        self.prefix = Some(Chord::parse(chord).map_err(|_| PrefixKeyError(chord.to_owned()))?);
        Ok(())
    }

    /// Binds `key` after the prefix to `action` (an action id, possibly
    /// with an argument); `"none"` removes the binding. The caller checks
    /// the id against the registry and [`CLIENT_ACTION_IDS`].
    ///
    /// # Errors
    /// The key does not parse, the action is empty, over 256 bytes or holds
    /// control characters, or the table is full.
    pub fn bind(&mut self, key: &str, action: &str) -> Result<(), PrefixKeyError> {
        let k = PrefixKey::parse(key).ok_or_else(|| PrefixKeyError(key.to_owned()))?;
        if action.is_empty() || action.len() > 256 || action.chars().any(char::is_control) {
            return Err(PrefixKeyError(action.to_owned()));
        }
        self.keys.retain(|(old, _)| *old != k);
        if action != "none" {
            if self.keys.len() >= MAX_PREFIX_KEYS {
                return Err(PrefixKeyError(key.to_owned()));
            }
            self.keys.push((k, action.to_owned()));
        }
        Ok(())
    }

    /// The action bound to a key after the prefix.
    #[must_use]
    pub fn lookup(&self, ev: &KeyEvent) -> Option<&str> {
        self.keys
            .iter()
            .find(|(k, _)| k.matches(ev))
            .map(|(_, a)| a.as_str())
    }

    /// Whether `ev` is the prefix chord.
    #[must_use]
    pub fn is_prefix(&self, ev: &KeyEvent) -> bool {
        self.prefix.is_some_and(|p| p.matches(ev))
    }
}

/// What the prefix machine made of a key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrefixOutcome {
    /// Not for the client: encode it for the focused pane.
    Forward(KeyEvent),
    /// The prefix was pressed: wait for the next key (the status line shows
    /// the prefix indicator).
    Armed,
    /// A bound key after the prefix: run this action id.
    Action(String),
    /// An unbound key after the prefix: nothing happens.
    Cancelled,
    /// Swallowed (a release or modifier key while armed, or the release of a
    /// key the machine consumed).
    Ignored,
}

/// Swallowed releases remembered at most (Kitty event types only).
const MAX_SWALLOWED: usize = 8;

/// The prefix-key state machine (spec 9.4).
#[derive(Clone, Debug, Default)]
pub struct PrefixMachine {
    bindings: PrefixBindings,
    armed: bool,
    swallow: Vec<Key>,
}

fn is_modifier_key(k: &Key) -> bool {
    use NamedKey as N;
    matches!(
        k,
        Key::Named(
            N::LeftShift
                | N::LeftControl
                | N::LeftAlt
                | N::LeftSuper
                | N::LeftHyper
                | N::LeftMeta
                | N::RightShift
                | N::RightControl
                | N::RightAlt
                | N::RightSuper
                | N::RightHyper
                | N::RightMeta
                | N::IsoLevel3Shift
                | N::IsoLevel5Shift
                | N::CapsLock
                | N::NumLock
        )
    )
}

impl PrefixMachine {
    /// A machine over `bindings`.
    #[must_use]
    pub fn new(bindings: PrefixBindings) -> Self {
        Self {
            bindings,
            armed: false,
            swallow: Vec::new(),
        }
    }

    /// The prefix is armed.
    #[must_use]
    pub fn armed(&self) -> bool {
        self.armed
    }

    /// Disarms (on focus loss, detach prompts).
    pub fn reset(&mut self) {
        self.armed = false;
    }

    /// The bindings.
    #[must_use]
    pub fn bindings(&self) -> &PrefixBindings {
        &self.bindings
    }

    /// Feeds one decoded key.
    pub fn key(&mut self, ev: KeyEvent) -> PrefixOutcome {
        if ev.kind == KeyEventKind::Release {
            if let Some(i) = self.swallow.iter().position(|k| *k == ev.key) {
                self.swallow.remove(i);
                return PrefixOutcome::Ignored;
            }
            return if self.armed {
                PrefixOutcome::Ignored
            } else {
                PrefixOutcome::Forward(ev)
            };
        }
        if !self.armed {
            if self.bindings.is_prefix(&ev) {
                if ev.kind == KeyEventKind::Press {
                    self.armed = true;
                    self.remember(ev.key);
                    return PrefixOutcome::Armed;
                }
                return PrefixOutcome::Ignored;
            }
            return PrefixOutcome::Forward(ev);
        }
        if is_modifier_key(&ev.key) || ev.kind == KeyEventKind::Repeat {
            return PrefixOutcome::Ignored;
        }
        self.armed = false;
        self.remember(ev.key);
        if self.bindings.is_prefix(&ev) {
            // The prefix twice sends the prefix key itself.
            return PrefixOutcome::Forward(ev);
        }
        match self.bindings.lookup(&ev) {
            Some(a) => PrefixOutcome::Action(a.to_owned()),
            None => PrefixOutcome::Cancelled,
        }
    }

    fn remember(&mut self, k: Key) {
        if self.swallow.len() >= MAX_SWALLOWED {
            self.swallow.remove(0);
        }
        self.swallow.push(k);
    }
}
