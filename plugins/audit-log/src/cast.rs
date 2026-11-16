//! Session recordings in asciicast v2 (asciinema's published format
//! description, docs.asciinema.org/manual/asciicast/v2/): a header object,
//! then one `[time, code, data]` array per line, `time` in seconds since
//! the start. This writer emits `"o"` (output), `"r"` (resize,
//! `COLSxROWS`) and `"m"` (marker) events; never `"i"` (input).
//!
//! Output is redacted before it is written, line by line: bytes are held
//! until a line feed, 4 KiB, or a pause of more than 0.5 s, so a secret
//! printed in two chunks of one line is still seen as one string. The file
//! is bounded; past the limit a marker says so and the rest is counted,
//! not written.

use std::io;

use crate::redact::Redactor;
use crate::store::Store;

/// Default size limit of one recording.
pub const DEFAULT_MAX: u64 = 64 << 20;
/// Held bytes are flushed after this pause.
pub const FLUSH_PAUSE_MS: u64 = 500;
/// Held bytes are flushed beyond this.
pub const MAX_CARRY: usize = 4096;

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
    carry: Vec<u8>,
    carry_ms: u64,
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
            carry: Vec::new(),
            carry_ms: 0,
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

    /// Emits held bytes up to `upto` (exclusive), keeping an incomplete
    /// UTF-8 sequence at the end.
    fn emit(
        &mut self,
        store: &mut dyn Store,
        red: &Redactor,
        upto: usize,
        ms: u64,
    ) -> io::Result<()> {
        let mut end = upto.min(self.carry.len());
        if let Err(e) = std::str::from_utf8(&self.carry[..end])
            && e.error_len().is_none()
        {
            // Incomplete sequence at the end: hold it (at most 3 bytes).
            end = e.valid_up_to();
        }
        if end == 0 {
            return Ok(());
        }
        let chunk: Vec<u8> = self.carry.drain(..end).collect();
        let text = String::from_utf8_lossy(&chunk);
        let red = red.redact(&text);
        self.event(store, ms, "o", &red.text)
    }

    /// Output bytes at `offset_ms` since the start.
    pub fn output(
        &mut self,
        store: &mut dyn Store,
        red: &Redactor,
        offset_ms: u64,
        data: &[u8],
    ) -> io::Result<()> {
        if !self.carry.is_empty() && offset_ms.saturating_sub(self.carry_ms) > FLUSH_PAUSE_MS {
            let ms = self.carry_ms;
            self.emit(store, red, self.carry.len(), ms)?;
        }
        if self.carry.is_empty() {
            self.carry_ms = offset_ms;
        }
        self.carry.extend_from_slice(data);
        if let Some(nl) = self.carry.iter().rposition(|&b| b == b'\n') {
            self.emit(store, red, nl + 1, offset_ms)?;
            // What is left came with this chunk.
            self.carry_ms = offset_ms;
        }
        while self.carry.len() > MAX_CARRY {
            let before = self.carry.len();
            self.emit(store, red, MAX_CARRY, offset_ms)?;
            self.carry_ms = offset_ms;
            if self.carry.len() == before {
                break;
            }
        }
        Ok(())
    }

    /// The pane was resized.
    pub fn resize(
        &mut self,
        store: &mut dyn Store,
        red: &Redactor,
        offset_ms: u64,
        cols: u16,
        rows: u16,
    ) -> io::Result<()> {
        let ms = self.carry_ms;
        self.emit(store, red, self.carry.len(), ms)?;
        self.event(store, offset_ms, "r", &format!("{cols}x{rows}"))
    }

    /// Ends the recording: flushes held bytes (an incomplete UTF-8
    /// sequence at the very end is written as U+FFFD).
    pub fn finish(&mut self, store: &mut dyn Store, red: &Redactor) -> io::Result<()> {
        let ms = self.carry_ms;
        self.emit(store, red, self.carry.len(), ms)?;
        if !self.carry.is_empty() {
            let rest: Vec<u8> = std::mem::take(&mut self.carry);
            let text = String::from_utf8_lossy(&rest).into_owned();
            self.event(store, ms, "o", &red.redact(&text).text)?;
        }
        store.sync(&self.name)
    }

    /// Bytes held for line buffering.
    pub fn held(&self) -> usize {
        self.carry.len()
    }
}
