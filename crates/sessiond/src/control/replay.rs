//! The replay guard: text the daemon just gave to a reader outside the
//! terminal, coming back from outside as a write.
//!
//! Whenever terminal text goes to an outside reader, its lines are noted
//! in the table of their session ([`Served`]). A write from outside that
//! holds one of those lines as a whole is held for a person, whatever
//! rights or grants the writer has.
//!
//! This is a narrow check, and only an aid. It catches a writer that
//! sends back a line as it read it, and nothing cleverer: a line changed
//! in any way, split over two writes, shorter than [`LINE_MIN`] bytes,
//! without a space, older than [`LINE_LIFE`] or pushed out by
//! [`LINES_MAX`] newer ones passes. It never decides that a write may go
//! without a person; it can only add a person.
//!
//! Both the served text and the write are chosen by whoever is outside,
//! so the work is bounded whatever they hold: noting is one pass over the
//! served text, a line is cut to [`LINE_MAX`] bytes, the table keeps at
//! most [`LINES_MAX`] lines, and a check compares at most
//! [`COMPARE_MAX`] bytes of kept lines against a write. A write that would
//! need more is held, as a hit would be.
//!
//! The table holds terminal text. It lives in memory only, is never
//! written anywhere, never logged and never printed by `Debug`; it goes
//! with its session. Nothing here has a clock: the time is passed in.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_session_proto::ids::PaneId;

/// Lines kept per session.
pub const LINES_MAX: usize = 512;
/// How long a served line is kept.
pub const LINE_LIFE: Duration = Duration::from_secs(60);
/// The shortest line kept, in bytes after normalising. It is also the
/// length of the window the check slides over a write.
pub const LINE_MIN: usize = 16;
/// A kept line is cut to this many bytes.
pub const LINE_MAX: usize = 1024;
/// The bytes of kept lines one check may compare against a write.
pub const COMPARE_MAX: usize = 1 << 20;

/// The sequences that open and close a bracketed paste.
const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";

/// A blank: a space, a tab, a line end, a vertical tab or a form feed.
const fn blank(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0b | 0x0c)
}

/// The normalised form of one piece of text, built byte by byte: every
/// run of blanks becomes one space, blanks at both ends go. At most `cap`
/// bytes are kept; the whole length and whether a space was seen are
/// counted all the same.
struct Norm {
    out: Vec<u8>,
    cap: usize,
    len: usize,
    space: bool,
    pending: bool,
}

impl Norm {
    fn new(cap: usize) -> Self {
        Self {
            out: Vec::new(),
            cap,
            len: 0,
            space: false,
            pending: false,
        }
    }

    fn push(&mut self, b: u8) {
        if blank(b) {
            self.pending = self.len > 0;
            return;
        }
        if self.pending {
            self.pending = false;
            self.space = true;
            self.emit(b' ');
        }
        self.emit(b);
    }

    fn emit(&mut self, b: u8) {
        if self.out.len() < self.cap {
            self.out.push(b);
        }
        self.len += 1;
    }

    /// The line to keep, when it is one: at least [`LINE_MIN`] bytes with
    /// a space, cut to [`LINE_MAX`]. Starts again empty.
    fn take_line(&mut self) -> Option<Vec<u8>> {
        let keep = self.len >= LINE_MIN && self.space;
        let out = std::mem::take(&mut self.out);
        self.len = 0;
        self.space = false;
        self.pending = false;
        keep.then_some(out)
    }
}

/// The paste brackets taken out of `bytes`, also where taking one out
/// makes another (one pass: a bracket is taken off the end of what was
/// kept as soon as it is complete).
fn unbracket(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    for &b in bytes {
        out.push(b);
        if b == b'~' && (out.ends_with(PASTE_START) || out.ends_with(PASTE_END)) {
            out.truncate(out.len() - PASTE_START.len());
        }
    }
    out
}

/// A write as the guard compares it: paste brackets out, then every run of
/// blanks (line ends too) one space, none at either end.
#[must_use]
pub fn normalise_write(bytes: &[u8]) -> Vec<u8> {
    let mut n = Norm::new(usize::MAX);
    for b in unbracket(bytes) {
        n.push(b);
    }
    n.out
}

/// A line as the guard keeps it, when it is kept: normalised, at least
/// [`LINE_MIN`] bytes with a space, cut to [`LINE_MAX`] bytes.
#[must_use]
pub fn kept_line(text: &str) -> Option<Vec<u8>> {
    let mut n = Norm::new(LINE_MAX);
    for &b in text.as_bytes() {
        n.push(b);
    }
    n.take_line()
}

/// One kept line.
struct Entry {
    line: Arc<[u8]>,
    pane: PaneId,
    at: Instant,
}

/// What a check found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// No kept line is in the write.
    Clear,
    /// The write holds a line served from `pane`.
    Hit {
        /// Where the line was served from.
        pane: PaneId,
    },
    /// The write would need more compare work than one check may do; it
    /// is held as a hit is. `pane`: where the last line compared was
    /// served from.
    Capped {
        /// Where the line compared last was served from.
        pane: PaneId,
    },
}

impl Verdict {
    /// The pane a held write's text was served from; `None` when the write
    /// is not held.
    #[must_use]
    pub const fn held(self) -> Option<PaneId> {
        match self {
            Self::Clear => None,
            Self::Hit { pane } | Self::Capped { pane } => Some(pane),
        }
    }
}

/// What a check found, and the work it did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Checked {
    /// The answer.
    pub verdict: Verdict,
    /// Bytes of kept lines compared against the write (at most
    /// [`COMPARE_MAX`]).
    pub compared: usize,
    /// Windows of the write looked up in the index.
    pub windows: usize,
}

/// The served lines of one session: at most [`LINES_MAX`], each for
/// [`LINE_LIFE`], newest last, with an index over their first
/// [`LINE_MIN`] bytes.
#[derive(Default)]
pub struct Served {
    next: u64,
    /// The lines by age: the key grows with every note.
    order: BTreeMap<u64, Entry>,
    /// Each line's key in `order`.
    lines: HashMap<Arc<[u8]>, u64>,
    /// The keys of the lines that start with these bytes.
    index: HashMap<[u8; LINE_MIN], Vec<u64>>,
}

impl std::fmt::Debug for Served {
    // The lines are terminal text: only their number is ever printed.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Served")
            .field("lines", &self.order.len())
            .finish_non_exhaustive()
    }
}

fn head(line: &[u8]) -> [u8; LINE_MIN] {
    let mut k = [0u8; LINE_MIN];
    k.copy_from_slice(&line[..LINE_MIN]);
    k
}

impl Served {
    /// How many lines are kept.
    #[must_use]
    pub fn len(&self) -> usize {
        self.order.len()
    }

    /// No line is kept.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    /// Takes line `key` out of the table: the work it took.
    fn remove(&mut self, key: u64) -> usize {
        let Some(e) = self.order.remove(&key) else {
            return 0;
        };
        self.lines.remove(&e.line);
        let k = head(&e.line);
        let mut work = 1;
        if let Some(bucket) = self.index.get_mut(&k) {
            work += bucket.len();
            bucket.retain(|x| *x != key);
            if bucket.is_empty() {
                self.index.remove(&k);
            }
        }
        work
    }

    /// Drops the lines that are [`LINE_LIFE`] old at `now`: the work it
    /// took.
    pub fn expire(&mut self, now: Instant) -> usize {
        let mut work = 0;
        while let Some((&key, e)) = self.order.first_key_value() {
            if now.saturating_duration_since(e.at) < LINE_LIFE {
                break;
            }
            work += self.remove(key);
        }
        work
    }

    /// Keeps `line` (already normalised and cut) as served from `pane` at
    /// `now`. A line kept already moves to the front. The work it took.
    fn keep(&mut self, line: Vec<u8>, pane: PaneId, now: Instant) -> usize {
        let mut work = line.len();
        let line: Arc<[u8]> = line.into();
        if let Some(&old) = self.lines.get(&line) {
            work += self.remove(old);
        }
        let key = self.next;
        self.next += 1;
        let k = head(&line);
        let bucket = self.index.entry(k).or_default();
        bucket.push(key);
        work += 1;
        self.lines.insert(Arc::clone(&line), key);
        self.order.insert(
            key,
            Entry {
                line,
                pane,
                at: now,
            },
        );
        while self.order.len() > LINES_MAX {
            let Some((&oldest, _)) = self.order.first_key_value() else {
                break;
            };
            work += self.remove(oldest);
        }
        work
    }

    /// Notes `text` served from `pane` at `now`: each of its lines (split
    /// at line feeds) that is long enough. One pass over the text; the
    /// work it took.
    pub fn note_text(&mut self, pane: PaneId, text: &str, now: Instant) -> usize {
        let mut work = self.expire(now);
        for piece in text.split('\n') {
            work += piece.len();
            if let Some(line) = kept_line(piece) {
                work += self.keep(line, pane, now);
            }
        }
        work
    }

    /// Keeps `line`, already as [`kept_line`] gives it, as served from
    /// `pane` at `now` (a line a plugin was handed off the actor's thread,
    /// `control::handed`). The work it took.
    pub fn note_kept(&mut self, pane: PaneId, line: Vec<u8>, now: Instant) -> usize {
        let work = self.expire(now);
        if line.len() < LINE_MIN {
            return work;
        }
        let line = if line.len() > LINE_MAX {
            line[..LINE_MAX].to_vec()
        } else {
            line
        };
        work + self.keep(line, pane, now)
    }

    /// Notes rows served from `pane` at `now`: each row on its own, and
    /// each line that runs over several rows (`wrapped`: the line goes on
    /// in the next row) also as the whole line. One pass over the rows;
    /// the work it took.
    pub fn note_rows<'a>(
        &mut self,
        pane: PaneId,
        rows: impl IntoIterator<Item = (&'a str, bool)>,
        now: Instant,
    ) -> usize {
        let mut work = self.expire(now);
        let mut whole = Norm::new(LINE_MAX);
        let mut parts = 0usize;
        for (text, wrapped) in rows {
            let mut one = Norm::new(LINE_MAX);
            for &b in text.as_bytes() {
                one.push(b);
                whole.push(b);
            }
            work += 2 * text.len();
            parts += 1;
            if let Some(line) = one.take_line() {
                work += self.keep(line, pane, now);
            }
            if !wrapped {
                if let Some(line) = whole.take_line()
                    && parts > 1
                {
                    work += self.keep(line, pane, now);
                }
                parts = 0;
            }
        }
        if parts > 1
            && let Some(line) = whole.take_line()
        {
            work += self.keep(line, pane, now);
        }
        work
    }

    /// Whether `write` (as the pane would get it) holds a kept line as a
    /// whole, at `now`. Lines [`LINE_LIFE`] old are dropped first.
    ///
    /// The check slides a window of [`LINE_MIN`] bytes over the
    /// normalised write, looks each window up in the index and compares
    /// the lines found there. When the bytes compared would pass
    /// [`COMPARE_MAX`], it stops and answers [`Verdict::Capped`].
    pub fn check(&mut self, write: &[u8], now: Instant) -> Checked {
        self.expire(now);
        let mut c = Checked {
            verdict: Verdict::Clear,
            compared: 0,
            windows: 0,
        };
        if self.order.is_empty() {
            return c;
        }
        let w = normalise_write(write);
        if w.len() < LINE_MIN {
            return c;
        }
        for i in 0..=w.len() - LINE_MIN {
            c.windows += 1;
            let Some(bucket) = self.index.get(&head(&w[i..])) else {
                continue;
            };
            let rest = &w[i..];
            for key in bucket {
                let Some(e) = self.order.get(key) else {
                    continue;
                };
                let cost = e.line.len();
                if c.compared + cost > COMPARE_MAX {
                    c.verdict = Verdict::Capped { pane: e.pane };
                    return c;
                }
                c.compared += cost;
                if rest.starts_with(&e.line) {
                    c.verdict = Verdict::Hit { pane: e.pane };
                    return c;
                }
            }
        }
        c
    }
}

/// The fuzz body of target `replay_guard`: served text and writes from the
/// input, in turns. Every check stays within its cost cap, and a write
/// that holds a kept line as a whole is always held.
///
/// The input is cut at each byte 0xFF into steps. A step's first byte says
/// what it is: the low two bits name the pane, the next two choose between
/// text served as output, rows served, and a write; the high four move the
/// clock on by that many half seconds. Served text holds no escape byte,
/// as terminal text never does.
pub fn fuzz_replay_guard(data: &[u8]) {
    let mut now = Instant::now();
    let mut table = Served::default();
    for chunk in data.split(|b| *b == 0xFF) {
        let Some((&op, rest)) = chunk.split_first() else {
            continue;
        };
        now += Duration::from_millis(u64::from(op >> 4) * 500);
        let pane = PaneId(u64::from(op & 0x3));
        let served: Vec<u8> = rest.iter().copied().filter(|b| *b != 0x1b).collect();
        let text = String::from_utf8_lossy(&served);
        match op & 0xC {
            0x0 => {
                table.note_text(pane, &text, now);
            }
            0x4 => {
                let rows: Vec<(&str, bool)> =
                    text.split('\n').map(|r| (r, r.len() % 3 == 0)).collect();
                table.note_rows(pane, rows, now);
            }
            _ => {
                let c = table.check(rest, now);
                assert!(c.compared <= COMPARE_MAX, "over the cost cap");
                assert!(c.windows <= rest.len(), "more windows than bytes");
                // The first line of the step, served and then put inside a
                // write as it was kept: always held.
                let first = text.split('\n').next().unwrap_or_default();
                if let Some(line) = kept_line(first) {
                    table.note_text(pane, first, now);
                    let mut w = b"x ".to_vec();
                    w.extend_from_slice(&line);
                    w.extend_from_slice(b"\r\n y");
                    let c = table.check(&w, now);
                    assert!(c.verdict.held().is_some(), "a kept line was not held");
                    assert!(c.compared <= COMPARE_MAX, "over the cost cap");
                }
            }
        }
        assert!(table.len() <= LINES_MAX, "more lines than the table keeps");
    }
}

#[cfg(test)]
mod tests;
