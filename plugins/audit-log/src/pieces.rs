//! Pieces of values the rules recognised (FORMAT.md 7 and 9.1): a value
//! the rules found once is also hidden where a piece of it, four
//! characters or longer, stands nearby without its name. The terminal
//! echoes keys typed while a program still runs in pieces (the keys that
//! came while echo was off are never shown), so a secret typed ahead can
//! stand on the screen as `WORD=s3cr` or `cr3t` before the shell shows the
//! whole line, where a rule recognises it.
//!
//! Values are kept in memory only, at most [`MAX_VALUES`] of at most
//! [`MAX_VALUE`] bytes, each for as long as its holder says; nothing here
//! writes them anywhere.

use std::collections::HashSet;
use std::ops::Range;

use crate::redact::{MARK_PREFIX, Redactor};

/// The shortest piece hidden, in characters.
pub const MIN_PIECE: usize = 4;
/// Values kept at once (the oldest goes first).
pub const MAX_VALUES: usize = 32;
/// The longest value kept, in bytes (a longer one is kept cut to this).
pub const MAX_VALUE: usize = 256;

/// One value and the rule that recognised it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Value {
    /// The value's text.
    pub text: String,
    /// The rule's name (the marker of its pieces).
    pub rule: String,
    /// Kept until this time (the holder's clock).
    pub until: u64,
}

/// Values recognised recently.
#[derive(Clone, Debug, Default)]
pub struct Known {
    values: Vec<Value>,
    windows: HashSet<[u8; 4]>,
}

/// Whether `matched` holds anything but markers and spaces (a stored
/// marker matched again is no secret).
pub fn more_than_markers(matched: &str) -> bool {
    let mut rest = matched;
    loop {
        let Some(i) = rest.find(MARK_PREFIX) else {
            return rest.chars().any(|c| !c.is_whitespace());
        };
        if rest[..i].chars().any(|c| !c.is_whitespace()) {
            return true;
        }
        let after = &rest[i + MARK_PREFIX.len()..];
        match after.find(']') {
            Some(j)
                if after[..j]
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-') =>
            {
                rest = &after[j + 1..];
            }
            _ => return true,
        }
    }
}

/// The values the rules recognise in `text` with their rules: each match
/// of [`MIN_PIECE`] characters or more that is not only markers.
pub fn values_in(r: &Redactor, text: &str) -> Vec<(String, String)> {
    r.find(text)
        .spans
        .into_iter()
        .map(|(sp, ri)| (text[sp].to_owned(), r.rule_name(ri).to_owned()))
        .filter(|(v, _)| v.chars().count() >= MIN_PIECE && more_than_markers(v))
        .collect()
}

impl Known {
    /// Nothing kept.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether nothing is kept.
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// The values kept.
    pub fn values(&self) -> &[Value] {
        &self.values
    }

    /// Keeps `text` (recognised by `rule`) until `until`; returns whether
    /// it is new (not a piece of a value already kept, whose time is then
    /// extended).
    pub fn add(&mut self, text: &str, rule: &str, until: u64) -> bool {
        let mut cut = text.len().min(MAX_VALUE);
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        let text = &text[..cut];
        if text.chars().count() < MIN_PIECE {
            return false;
        }
        if let Some(v) = self.values.iter_mut().find(|v| v.text.contains(text)) {
            v.until = v.until.max(until);
            return false;
        }
        if self.values.len() >= MAX_VALUES {
            self.values.remove(0);
        }
        self.values.push(Value {
            text: text.to_owned(),
            rule: rule.to_owned(),
            until,
        });
        self.rebuild();
        true
    }

    /// Forgets the values kept until before `now`.
    pub fn expire(&mut self, now: u64) {
        let n = self.values.len();
        self.values.retain(|v| v.until >= now);
        if self.values.len() != n {
            self.rebuild();
        }
    }

    fn rebuild(&mut self) {
        self.windows.clear();
        for v in &self.values {
            for w in v.text.as_bytes().windows(4) {
                self.windows.insert([w[0], w[1], w[2], w[3]]);
            }
        }
    }

    /// Where in `text` a piece of a kept value of [`MIN_PIECE`]
    /// characters or more stands: merged byte ranges on character
    /// boundaries, each with the rule of the value it is a piece of.
    pub fn pieces(&self, text: &str) -> Vec<(Range<usize>, String)> {
        let t = text.as_bytes();
        let mut found: Vec<(Range<usize>, usize)> = Vec::new();
        if self.values.is_empty() || t.len() < 4 {
            return Vec::new();
        }
        let mut i = 0;
        while i + 4 <= t.len() {
            if !text.is_char_boundary(i)
                || !self.windows.contains(&[t[i], t[i + 1], t[i + 2], t[i + 3]])
            {
                i += 1;
                continue;
            }
            // The longest piece of any value starting here.
            let mut best: Option<(usize, usize)> = None;
            for (vi, v) in self.values.iter().enumerate() {
                let vb = v.text.as_bytes();
                for j in 0..vb.len() {
                    if vb[j] != t[i] {
                        continue;
                    }
                    let k = vb[j..]
                        .iter()
                        .zip(&t[i..])
                        .take_while(|(a, b)| a == b)
                        .count();
                    if best.is_none_or(|(bk, _)| k > bk) {
                        best = Some((k, vi));
                    }
                }
            }
            if let Some((k, vi)) = best {
                let mut end = i + k;
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                if text[i..end].chars().count() >= MIN_PIECE {
                    found.push((i..end, vi));
                    i = end;
                    continue;
                }
            }
            i += 1;
        }
        let mut merged: Vec<(Range<usize>, String)> = Vec::new();
        for (r, vi) in found {
            match merged.last_mut() {
                Some((m, _)) if r.start <= m.end => m.end = m.end.max(r.end),
                _ => merged.push((r, self.values[vi].rule.clone())),
            }
        }
        merged
    }
}

/// `a` and `b` (spans sorted by start), merged where they overlap or
/// touch; a merged span keeps the rule of the one that starts first.
pub fn merge<T: Clone>(
    a: Vec<(Range<usize>, T)>,
    b: Vec<(Range<usize>, T)>,
) -> Vec<(Range<usize>, T)> {
    let mut all: Vec<(Range<usize>, T)> = a.into_iter().chain(b).collect();
    all.sort_by_key(|(r, _)| r.start);
    let mut out: Vec<(Range<usize>, T)> = Vec::new();
    for (r, x) in all {
        match out.last_mut() {
            Some((m, _)) if r.start <= m.end => m.end = m.end.max(r.end),
            _ => out.push((r, x)),
        }
    }
    out
}

/// Reads a byte stream as text: escape sequences and control characters
/// are not text (line ends included, so text joins across them).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TextState {
    /// Text.
    #[default]
    Ground,
    /// After ESC.
    Esc,
    /// A CSI sequence.
    Csi,
    /// A control string (OSC, DCS, SOS, PM, APC).
    Str,
    /// ESC inside a control string.
    StrEsc,
}

impl TextState {
    /// Takes `c`; whether it is text a person reads.
    pub fn text(&mut self, c: char) -> bool {
        match *self {
            Self::Ground => match c {
                '\u{1b}' => {
                    *self = Self::Esc;
                    false
                }
                '\u{9b}' => {
                    *self = Self::Csi;
                    false
                }
                '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => {
                    *self = Self::Str;
                    false
                }
                c => !c.is_control(),
            },
            Self::Esc => {
                *self = match c {
                    '[' => Self::Csi,
                    ']' | 'P' | 'X' | '^' | '_' => Self::Str,
                    '\u{1b}' | ' '..='/' => Self::Esc,
                    _ => Self::Ground,
                };
                false
            }
            Self::Csi => {
                if ('\u{40}'..='\u{7e}').contains(&c) {
                    *self = Self::Ground;
                } else if c == '\u{1b}' {
                    *self = Self::Esc;
                }
                false
            }
            Self::Str => {
                match c {
                    '\u{7}' | '\u{9c}' | '\u{18}' | '\u{1a}' => *self = Self::Ground,
                    '\u{1b}' => *self = Self::StrEsc,
                    _ => {}
                }
                false
            }
            Self::StrEsc => {
                if c == '\\' {
                    *self = Self::Ground;
                    false
                } else {
                    // The ESC ended the string and starts a sequence.
                    *self = Self::Esc;
                    self.text(c)
                }
            }
        }
    }
}

/// The characters of `b` with where each starts and how long it is; a
/// byte that is not part of valid UTF-8 is left out (it is no text).
fn chars_of(b: &[u8]) -> Vec<(usize, usize, char)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let n = match b[i] {
            0x00..=0x7f => 1,
            0xc2..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf4 => 4,
            _ => 0,
        };
        if n > 0
            && i + n <= b.len()
            && let Ok(s) = std::str::from_utf8(&b[i..i + n])
            && let Some(c) = s.chars().next()
        {
            out.push((i, n, c));
            i += n;
        } else {
            i += 1;
        }
    }
    out
}

/// Hides the pieces of `known`'s values in the output `events` of one
/// stored command: the text of every `data` event is read as a person
/// reads it, joined across events and line ends; each run of hidden
/// characters within an event becomes the marker of its value's rule.
/// Returns how many markers each rule wrote.
pub fn hide_in_output(known: &Known, events: &mut [crate::frames::OutEvent]) -> Vec<(String, u64)> {
    use crate::frames::OutEvent;
    if known.is_empty() {
        return Vec::new();
    }
    let mut view = String::new();
    // Per byte of the view: (event, byte start of its character, length).
    let mut at: Vec<(usize, usize, usize)> = Vec::new();
    let mut st = TextState::default();
    for (ei, e) in events.iter().enumerate() {
        let OutEvent::Data { bytes, .. } = e else {
            continue;
        };
        for (i, n, c) in chars_of(bytes) {
            if st.text(c) {
                view.push(c);
                for _ in 0..c.len_utf8() {
                    at.push((ei, i, n));
                }
            }
        }
    }
    // Per event: hidden byte ranges with their rule.
    let mut hide: std::collections::BTreeMap<usize, Vec<(Range<usize>, String)>> =
        std::collections::BTreeMap::new();
    for (sp, rule) in known.pieces(&view) {
        for &(ei, i, n) in &at[sp] {
            let v = hide.entry(ei).or_default();
            match v.last_mut() {
                Some((r, _)) if r.end >= i => r.end = r.end.max(i + n),
                _ => v.push((i..i + n, rule.clone())),
            }
        }
    }
    let mut fired: Vec<(String, u64)> = Vec::new();
    for (ei, runs) in hide {
        let OutEvent::Data { bytes, .. } = &mut events[ei] else {
            continue;
        };
        let mut out = Vec::with_capacity(bytes.len());
        let mut pos = 0;
        for (r, rule) in runs {
            out.extend_from_slice(&bytes[pos..r.start]);
            out.extend_from_slice(MARK_PREFIX.as_bytes());
            out.extend_from_slice(rule.as_bytes());
            out.push(b']');
            pos = r.end;
            match fired.iter_mut().find(|(x, _)| *x == rule) {
                Some(f) => f.1 += 1,
                None => fired.push((rule, 1)),
            }
        }
        out.extend_from_slice(&bytes[pos..]);
        *bytes = out;
    }
    fired
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pieces_of_four_or_more_are_found_and_shorter_ones_are_not() {
        let mut k = Known::new();
        assert!(k.add("Zq7mWx3kPv9Lt", "env-assignment", 10));
        let t = "WORD=Zq7mWx3kPv9Lt and Zq7 and q7mW. 3kPv";
        let p: Vec<&str> = k.pieces(t).iter().map(|(r, _)| &t[r.clone()]).collect();
        assert_eq!(p, ["Zq7mWx3kPv9Lt", "q7mW", "3kPv"]);
        assert!(k.pieces("abc Zq7 m").is_empty());
        // A piece of a kept value extends it; it is not kept twice.
        assert!(!k.add("Wx3kPv", "env-assignment", 20));
        assert_eq!(k.values().len(), 1);
        assert_eq!(k.values()[0].until, 20);
        k.expire(21);
        assert!(k.is_empty());
    }

    #[test]
    fn values_and_bounds() {
        let r = Redactor::builtin();
        assert_eq!(
            values_in(&r, "export PASSWORD=Zq7mWx3k ok"),
            [("Zq7mWx3k".to_owned(), "env-assignment".to_owned())]
        );
        // Markers matched again, and values shorter than four characters,
        // are not values.
        assert!(values_in(&r, "PASSWORD=[REDACTED:env-assignment]").is_empty());
        assert!(values_in(&r, "PASSWORD=abc").is_empty());
        let mut k = Known::new();
        for i in 0..MAX_VALUES + 3 {
            k.add(&format!("value-{i:04}"), "r", 1);
        }
        assert_eq!(k.values().len(), MAX_VALUES);
        assert_eq!(k.values()[0].text, "value-0003");
        k.add(&"é".repeat(400), "r", 1);
        assert!(k.values().last().unwrap().text.len() <= MAX_VALUE);
    }

    #[test]
    fn pieces_keep_character_boundaries() {
        let mut k = Known::new();
        k.add("héllo-wörld", "r", 1);
        let t = "xx llo-wö yy";
        let p: Vec<&str> = k.pieces(t).iter().map(|(r, _)| &t[r.clone()]).collect();
        assert_eq!(p, ["llo-wö"]);
    }
}
