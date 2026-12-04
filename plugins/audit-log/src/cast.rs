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

use std::io;

use crate::redact::Redactor;
use crate::redact_stream::StreamRedactor;
use crate::store::Store;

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
}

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
        self.sr.push_at(red, offset_ms, data, &mut out);
        self.write_out(store, &out)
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
        self.sr.finish(red, &mut out);
        self.write_out(store, &out)?;
        store.sync(&self.name)
    }

    /// Bytes held for line buffering.
    pub fn held(&self) -> usize {
        self.sr.held()
    }
}
