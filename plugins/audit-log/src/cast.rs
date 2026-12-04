//! Session recordings in asciicast v2 (asciinema's published format
//! description, docs.asciinema.org/manual/asciicast/v2/): a header object,
//! then one `[time, code, data]` array per line, `time` in seconds since
//! the start. This writer emits `"o"` (output), `"r"` (resize,
//! `COLSxROWS`) and `"m"` (marker) events; never `"i"` (input).
//!
//! Output is redacted before it is written by a recording-mode
//! [`StreamRedactor`]: the rules run on each line as a person would read
//! it (escape sequences taken out), wherever the events split it, and
//! every escape sequence is kept so the recording still replays. A line
//! is held until it ends (`\n` or `\r`), the recording ends, or it is
//! longer than the redactor's window; a resize does not end it. Each
//! output event keeps the time its bytes came, so held bytes are written
//! later but replay when the program wrote them (never before an event
//! already written). The file is bounded; past the limit a marker says so
//! and the rest is counted, not written.

use std::io::{self, BufRead, Read};

use crate::redact::Redactor;
use crate::redact_stream::{Found, StreamRedactor};
use crate::store::Store;

/// The longest line [`scan`] reads; a longer one is skipped and counted.
pub const MAX_SCAN_LINE: u64 = 4 << 20;

/// Default size limit of one recording.
pub const DEFAULT_MAX: u64 = 64 << 20;

/// One recording.
#[derive(Debug)]
pub struct CastWriter {
    /// File name.
    pub name: String,
    /// Bytes written.
    pub bytes: u64,
    /// Output bytes dropped after the limit.
    pub dropped: u64,
    /// The limit was reached.
    pub truncated: bool,
    max: u64,
    sr: StreamRedactor,
    last_ms: u64,
    /// Where in the file the event that held the last command-start mark
    /// (OSC 133 C) begins.
    c_mark: Option<u64>,
    /// Characters hidden afterwards in what was written ([`Self::scrub`]).
    pub scrubbed: u64,
}

/// The most of a recording's end that is read again to hide the pieces of
/// a value recognised later ([`CastWriter::scrub`]).
pub const SCRUB_MAX: u64 = 4 << 20;

fn time(ms: u64) -> String {
    format!("{}.{:03}", ms / 1000, ms % 1000)
}

fn json_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

impl CastWriter {
    /// Starts a recording: writes the header.
    pub fn start(
        store: &mut dyn Store,
        name: &str,
        cols: u16,
        rows: u16,
        timestamp_s: u64,
        max: u64,
    ) -> io::Result<Self> {
        let header = format!(
            "{{\"version\":2,\"width\":{},\"height\":{},\"timestamp\":{timestamp_s}}}\n",
            cols.max(1),
            rows.max(1)
        );
        store.append(name, header.as_bytes())?;
        Ok(Self {
            name: name.to_owned(),
            bytes: header.len() as u64,
            dropped: 0,
            truncated: false,
            max: max.max(header.len() as u64 + 256),
            sr: StreamRedactor::for_recording(),
            last_ms: 0,
            c_mark: None,
            scrubbed: 0,
        })
    }

    fn event(&mut self, store: &mut dyn Store, ms: u64, code: &str, data: &str) -> io::Result<()> {
        let ms = ms.max(self.last_ms);
        let line = format!("[{}, {}, {}]\n", time(ms), json_str(code), json_str(data));
        if self.truncated {
            self.dropped += data.len() as u64;
            return Ok(());
        }
        // Room for the marker is always kept.
        if self.bytes + line.len() as u64 + 96 > self.max {
            self.truncated = true;
            self.dropped += data.len() as u64;
            let m = format!(
                "[{}, \"m\", \"recording stopped: size limit reached\"]\n",
                time(ms)
            );
            store.append(&self.name, m.as_bytes())?;
            self.bytes += m.len() as u64;
            return Ok(());
        }
        store.append(&self.name, line.as_bytes())?;
        self.bytes += line.len() as u64;
        self.last_ms = ms;
        Ok(())
    }

    /// Writes redacted bytes as output events, one per time they came at.
    /// An event never ends inside a UTF-8 character (invalid UTF-8 is
    /// written as U+FFFD, as before).
    fn write_out(&mut self, store: &mut dyn Store, out: &[u8]) -> io::Result<()> {
        let points = self.sr.take_points();
        if out.is_empty() {
            return Ok(());
        }
        let mut cuts: Vec<(usize, u64)> = Vec::with_capacity(points.len());
        for (at, ms) in points {
            let mut at = at.min(out.len());
            // A character's bytes stay in one event.
            let mut n = 0;
            while at < out.len() && n < 3 && out[at] & 0xc0 == 0x80 {
                at += 1;
                n += 1;
            }
            match cuts.last_mut() {
                Some(last) if last.0 >= at => last.1 = last.1.max(ms),
                _ => cuts.push((at, ms)),
            }
        }
        if cuts.first().is_none_or(|c| c.0 > 0) {
            let ms = self.last_ms;
            cuts.insert(0, (0, ms));
        }
        for i in 0..cuts.len() {
            let (from, ms) = cuts[i];
            let to = cuts.get(i + 1).map_or(out.len(), |c| c.0);
            if from < to {
                let text = String::from_utf8_lossy(&out[from..to]).into_owned();
                if text.contains("\u{1b}]133;C") {
                    self.c_mark = Some(self.bytes);
                }
                self.event(store, ms, "o", &text)?;
            }
        }
        Ok(())
    }

    /// Output bytes at `offset_ms` since the start.
    pub fn output(
        &mut self,
        store: &mut dyn Store,
        red: &Redactor,
        offset_ms: u64,
        data: &[u8],
    ) -> io::Result<()> {
        let mut out = Vec::new();
        let from = self.c_mark;
        self.sr.push_at(red, offset_ms, data, &mut out);
        self.write_out(store, &out)?;
        if self.sr.take_recognised() {
            self.scrub(store, from)?;
        }
        Ok(())
    }

    /// The pane was resized. A line still held stays held (its secret is
    /// not cut in two) and is written after the resize.
    pub fn resize(
        &mut self,
        store: &mut dyn Store,
        _red: &Redactor,
        offset_ms: u64,
        cols: u16,
        rows: u16,
    ) -> io::Result<()> {
        self.event(store, offset_ms, "r", &format!("{cols}x{rows}"))
    }

    /// Ends the recording: writes what is held, redacted (an incomplete
    /// UTF-8 sequence at the very end is written as U+FFFD).
    pub fn finish(&mut self, store: &mut dyn Store, red: &Redactor) -> io::Result<()> {
        let mut out = Vec::new();
        let from = self.c_mark;
        self.sr.finish(red, &mut out);
        self.write_out(store, &out)?;
        if self.sr.take_recognised() {
            self.scrub(store, from)?;
        }
        store.sync(&self.name)
    }

    /// A value was recognised: its pieces (four characters or more) are
    /// hidden in what this recording already wrote since the event that
    /// held the last command-start mark before it (`from`; the whole file
    /// without one), at most the last [`SCRUB_MAX`] bytes. The text is
    /// read as a person reads it (escape sequences and control characters
    /// skipped, line ends too), across events; each hidden character
    /// becomes as many `*` as its bytes in the file, so the file keeps its
    /// size and every event keeps its time and its escape sequences.
    pub fn scrub(&mut self, store: &mut dyn Store, from: Option<u64>) -> io::Result<()> {
        let Some(known) = self.sr.known().filter(|k| !k.is_empty()).cloned() else {
            return Ok(());
        };
        let len = self.bytes;
        let start = from.unwrap_or(0).max(len.saturating_sub(SCRUB_MAX));
        let mut region = store.read_at(&self.name, start, len - start)?;
        // From a line start.
        let skip = if from.is_some_and(|f| f == start) {
            0
        } else {
            match region.iter().position(|&b| b == b'\n') {
                Some(i) => i + 1,
                None => return Ok(()),
            }
        };
        let text = String::from_utf8_lossy(&region[skip..]).into_owned();
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        // Each output event: where its data starts in the line, the data,
        // and per character of the joined text, (event, char index).
        let mut events: Vec<(usize, String)> = Vec::new();
        let mut view = String::new();
        let mut at: Vec<(usize, usize)> = Vec::new();
        let mut esc = crate::pieces::TextState::default();
        for (li, l) in lines.iter().enumerate() {
            if !l.contains(", \"o\", ") {
                continue;
            }
            let Ok(serde_json::Value::Array(a)) = serde_json::from_str(l.trim_end()) else {
                continue;
            };
            let Some(data) = a.get(2).and_then(|d| d.as_str()) else {
                continue;
            };
            let ei = events.len();
            events.push((li, data.to_owned()));
            for (ci, c) in data.chars().enumerate() {
                if esc.text(c) {
                    view.push(c);
                    for _ in 0..c.len_utf8() {
                        at.push((ei, ci));
                    }
                }
            }
        }
        let mut hide: Vec<std::collections::BTreeSet<usize>> =
            vec![Default::default(); events.len()];
        let mut n = 0u64;
        for (sp, _) in known.pieces(&view) {
            for &(ei, ci) in &at[sp] {
                if hide[ei].insert(ci) {
                    n += 1;
                }
            }
        }
        if n == 0 {
            return Ok(());
        }
        let mut new_lines: Vec<String> = lines.iter().map(|l| (*l).to_owned()).collect();
        for (ei, (li, data)) in events.iter().enumerate() {
            if hide[ei].is_empty() {
                continue;
            }
            let mut d = String::with_capacity(data.len());
            for (ci, c) in data.chars().enumerate() {
                if hide[ei].contains(&ci) {
                    let w = json_str(&c.to_string()).len() - 2;
                    d.extend(std::iter::repeat_n('*', w));
                } else {
                    d.push(c);
                }
            }
            let old = &lines[*li];
            let p = old.find(", \"o\", ").map_or(0, |p| p + 7);
            let nl = if old.ends_with('\n') { "\n" } else { "" };
            let line = format!("{}{}]{nl}", &old[..p], json_str(&d));
            // Same size, or the line is left as it was (never happens: a
            // text character is never escaped longer than `*`s).
            if line.len() == old.len() {
                new_lines[*li] = line;
            }
        }
        let new: String = new_lines.concat();
        if new.len() != region.len() - skip {
            return Ok(());
        }
        region.truncate(skip);
        region.extend_from_slice(new.as_bytes());
        store.overwrite(&self.name, start + skip as u64, &region[skip..])?;
        self.scrubbed += n;
        Ok(())
    }

    /// Bytes held for line buffering.
    pub fn held(&self) -> usize {
        self.sr.held()
    }
}

/// What [`scan`] found in one stored recording.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Scan {
    /// Lines read (the header is line 1).
    pub lines: u64,
    /// Lines that were not a recording's event or header (skipped).
    pub skipped: u64,
    /// Matches that are more than a marker written when it was recorded,
    /// by the file's line numbers of their first and last character.
    pub found: Vec<Found>,
}

/// Reads a stored recording and runs the rules on its output events the
/// way a recording is redacted now, without writing anything: what a
/// recording made by an earlier writer still holds that the rules match.
/// The matched text is never returned, only where it is and the rule.
pub fn scan(red: &Redactor, mut file: impl BufRead) -> io::Result<Scan> {
    let mut sr = StreamRedactor::for_recording();
    sr.probe();
    let mut res = Scan::default();
    let mut line = Vec::new();
    let mut sink = Vec::new();
    loop {
        line.clear();
        let n = file
            .by_ref()
            .take(MAX_SCAN_LINE)
            .read_until(b'\n', &mut line)?;
        if n == 0 {
            break;
        }
        res.lines += 1;
        if line.last() != Some(&b'\n') && n as u64 == MAX_SCAN_LINE {
            // Too long: skip to the end of this line.
            res.skipped += 1;
            let mut rest = Vec::new();
            while file
                .by_ref()
                .take(MAX_SCAN_LINE)
                .read_until(b'\n', &mut rest)?
                > 0
            {
                if rest.last() == Some(&b'\n') {
                    break;
                }
                rest.clear();
            }
            continue;
        }
        if res.lines == 1 {
            continue;
        }
        let event: Option<(String, String)> = serde_json::from_slice::<serde_json::Value>(&line)
            .ok()
            .and_then(|v| {
                let a = v.as_array()?;
                Some((
                    a.get(1)?.as_str()?.to_owned(),
                    a.get(2)?.as_str()?.to_owned(),
                ))
            });
        match event {
            Some((code, data)) if code == "o" => {
                sink.clear();
                sr.push_at(red, res.lines, data.as_bytes(), &mut sink);
                sr.take_points();
            }
            Some(_) => {}
            None => res.skipped += 1,
        }
    }
    sink.clear();
    sr.finish(red, &mut sink);
    res.found = sr.take_found();
    Ok(res)
}
