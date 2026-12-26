//! Transcripts (remote-sessions spec 17.3): JSON lines of at most 1 MiB,
//! read as they are appended; each format has its own parser
//! ([`crate::claude`], [`crate::codex`]) that turns a line into normalised
//! entries `{role, kind, text, time}` (text at most 64 KiB), kept in a ring
//! of 2 000 per agent session. Unknown record types are ignored and
//! counted, malformed lines too.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

/// Longest line read; a longer one is skipped whole and counted.
pub const MAX_LINE: usize = 1 << 20;
/// Longest entry text kept.
pub const MAX_TEXT: usize = 64 << 10;
/// Entries kept per agent session.
pub const RING: usize = 2000;

pub use crate::schema::{Entry, Kind, Role};

/// One normalised transcript entry before it has a sequence number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Draft {
    /// Who.
    pub role: Role,
    /// What.
    pub kind: Kind,
    /// Sanitised text, at most [`MAX_TEXT`] bytes.
    pub text: String,
    /// The tool's name for calls and results (sanitised, at most 64 bytes).
    pub tool: Option<String>,
    /// Milliseconds since the epoch, when the record carries a time.
    pub time_ms: Option<u64>,
}

impl Draft {
    /// A draft with sanitised, capped text.
    pub fn new(role: Role, kind: Kind, text: &str, time_ms: Option<u64>) -> Self {
        Self {
            role,
            kind,
            text: crate::sanitize::text(text, MAX_TEXT),
            tool: None,
            time_ms,
        }
    }

    /// With a tool name.
    #[must_use]
    pub fn tool(mut self, name: &str) -> Self {
        let t = crate::sanitize::line(name, 64);
        self.tool = (!t.is_empty()).then_some(t);
        self
    }
}

/// What a line was.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Parsed {
    /// Entries (possibly none: a record with nothing to show).
    Entries(Vec<Draft>),
    /// A record of a type this parser does not know.
    Unknown,
    /// Not a JSON object of the expected shape.
    Malformed,
}

/// Facts a record names about its agent session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Meta {
    /// The agent's session id.
    pub session_id: Option<String>,
    /// The working directory.
    pub cwd: Option<String>,
    /// The record's time (ms since the epoch); of a file's first record,
    /// when the agent session began.
    pub time_ms: Option<u64>,
}

/// One transcript's entries and counters.
#[derive(Clone, Debug, Default)]
pub struct Ring {
    entries: VecDeque<Entry>,
    next: u64,
    /// Records of unknown types.
    pub unknown: u64,
    /// Lines that were not records.
    pub malformed: u64,
    /// Lines over [`MAX_LINE`].
    pub oversize: u64,
}

impl Ring {
    /// Appends entries (the oldest go beyond [`RING`]); returns the
    /// sequence number of the first appended one.
    pub fn push(&mut self, drafts: Vec<Draft>) -> u64 {
        let first = self.next;
        for d in drafts {
            if self.entries.len() == RING {
                self.entries.pop_front();
            }
            self.entries.push_back(Entry {
                seq: self.next,
                role: d.role,
                kind: d.kind,
                text: d.text,
                tool: d.tool,
                time_ms: d.time_ms,
            });
            self.next += 1;
        }
        first
    }

    /// The next sequence number.
    pub fn next_seq(&self) -> u64 {
        self.next
    }

    /// Number of entries held.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether nothing is held.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Entries with `seq >= from`, oldest first.
    pub fn since(&self, from: u64) -> impl Iterator<Item = &Entry> {
        self.entries.iter().filter(move |e| e.seq >= from)
    }

    /// The last `n` entries' first sequence number.
    pub fn tail_start(&self, n: usize) -> u64 {
        let skip = self.entries.len().saturating_sub(n);
        self.entries.get(skip).map_or(self.next, |e| e.seq)
    }

    /// Counts a parse outcome and keeps its entries.
    pub fn take(&mut self, p: Parsed) -> Option<u64> {
        match p {
            Parsed::Entries(d) if d.is_empty() => None,
            Parsed::Entries(d) => Some(self.push(d)),
            Parsed::Unknown => {
                self.unknown += 1;
                None
            }
            Parsed::Malformed => {
                self.malformed += 1;
                None
            }
        }
    }
}

/// Splits appended bytes into complete lines; a line longer than
/// [`MAX_LINE`] is dropped whole (its rest skipped up to the next newline)
/// and counted.
#[derive(Clone, Debug, Default)]
pub struct Lines {
    buf: Vec<u8>,
    skipping: bool,
    /// Lines dropped for their length.
    pub dropped: u64,
}

impl Lines {
    /// Feeds bytes; returns the lines completed by them (without the
    /// newline; a trailing `\r` removed).
    pub fn push(&mut self, mut bytes: &[u8]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        while !bytes.is_empty() {
            match bytes.iter().position(|b| *b == b'\n') {
                Some(i) => {
                    if self.skipping {
                        self.skipping = false;
                    } else if self.buf.len() + i > MAX_LINE {
                        self.dropped += 1;
                        self.buf.clear();
                    } else {
                        self.buf.extend_from_slice(&bytes[..i]);
                        let mut line = std::mem::take(&mut self.buf);
                        if line.last() == Some(&b'\r') {
                            line.pop();
                        }
                        if !line.is_empty() {
                            out.push(line);
                        }
                    }
                    bytes = &bytes[i + 1..];
                }
                None => {
                    if !self.skipping {
                        if self.buf.len() + bytes.len() > MAX_LINE {
                            self.dropped += 1;
                            self.buf.clear();
                            self.skipping = true;
                        } else {
                            self.buf.extend_from_slice(bytes);
                        }
                    }
                    bytes = &[];
                }
            }
        }
        out
    }

    /// Forgets a partial line (the file was replaced).
    pub fn reset(&mut self) {
        self.buf.clear();
        self.skipping = false;
    }
}

/// A transcript format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    /// Claude Code session files (`~/.claude/projects/<dir>/<id>.jsonl`).
    Claude,
    /// Codex rollouts (`~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl`).
    Codex,
}

impl Format {
    /// Parses one line.
    pub fn parse(self, line: &[u8]) -> (Parsed, Meta) {
        match self {
            Self::Claude => crate::claude::parse_line(line),
            Self::Codex => crate::codex::parse_line(line),
        }
    }
}

/// A compact one-line summary of a tool's JSON input (at most `max`
/// bytes): the field that names what the tool acts on when there is one
/// (`command`, `file_path`, `path`, `url`, `pattern`, `query`,
/// `description`), else the object as compact JSON.
pub fn summarise_input(v: &serde_json::Value, max: usize) -> String {
    const KEYS: &[&str] = &[
        "command",
        "cmd",
        "file_path",
        "path",
        "notebook_path",
        "url",
        "pattern",
        "query",
        "description",
        "prompt",
    ];
    if let serde_json::Value::Object(m) = v {
        for k in KEYS {
            match m.get(*k) {
                Some(serde_json::Value::String(s)) => {
                    return crate::sanitize::line(&format!("{k}: {s}"), max);
                }
                Some(serde_json::Value::Array(a)) if a.iter().all(|x| x.is_string()) => {
                    let words: Vec<&str> = a.iter().filter_map(|x| x.as_str()).collect();
                    return crate::sanitize::line(&format!("{k}: {}", words.join(" ")), max);
                }
                _ => {}
            }
        }
    }
    if let serde_json::Value::String(s) = v {
        return crate::sanitize::line(s, max);
    }
    let mut s = v.to_string();
    if s.len() > max * 2 {
        let mut cut = max * 2;
        while !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
    }
    crate::sanitize::line(&s, max)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_split_across_pushes_and_drop_oversize() {
        let mut l = Lines::default();
        assert!(l.push(b"{\"a\":").is_empty());
        assert_eq!(
            l.push(b"1}\r\n{\"b\":2}\n\n{"),
            vec![b"{\"a\":1}".to_vec(), b"{\"b\":2}".to_vec()]
        );
        // The partial `{` above plus a full line's worth is over the limit.
        let big = vec![b'x'; MAX_LINE];
        assert!(l.push(&big).is_empty());
        assert_eq!(l.dropped, 1);
        assert!(l.push(&big).is_empty());
        assert_eq!(l.dropped, 1, "the rest of a dropped line is skipped");
        assert_eq!(l.push(b"tail\nok\n"), vec![b"ok".to_vec()]);
        // A line of exactly the limit is kept.
        let mut l = Lines::default();
        let mut exact = vec![b'y'; MAX_LINE];
        exact.push(b'\n');
        assert_eq!(l.push(&exact).len(), 1);
    }

    #[test]
    fn ring_keeps_the_last_entries() {
        let mut r = Ring::default();
        for i in 0..(RING + 5) {
            r.push(vec![Draft::new(
                Role::User,
                Kind::Text,
                &i.to_string(),
                None,
            )]);
        }
        assert_eq!(r.len(), RING);
        assert_eq!(r.since(0).next().unwrap().seq, 5);
        assert_eq!(r.next_seq(), (RING + 5) as u64);
        assert_eq!(r.tail_start(10), (RING - 5) as u64);
        assert_eq!(r.since(r.next_seq() - 1).count(), 1);
    }

    #[test]
    fn summaries() {
        let v = serde_json::json!({"command": "rm -rf /tmp/x\n\u{1b}[2J", "timeout": 5});
        assert_eq!(summarise_input(&v, 100), "command: rm -rf /tmp/x [2J");
        let v = serde_json::json!({"a": [1, 2, 3]});
        assert_eq!(summarise_input(&v, 100), "{\"a\":[1,2,3]}");
        let v = serde_json::json!({"cmd": ["bash", "-lc", "ls"]});
        assert_eq!(summarise_input(&v, 100), "cmd: bash -lc ls");
        assert!(summarise_input(&serde_json::json!({"x": "y".repeat(10_000)}), 50).len() <= 50);
    }
}
