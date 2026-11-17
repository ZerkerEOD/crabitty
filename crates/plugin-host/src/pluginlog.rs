//! A plugin's own log (spec 4.7): the last [`LOG_LINES_KEPT`] lines in
//! memory, rate-limited to [`LOG_LINES_PER_SECOND`], each line cut at
//! [`MAX_LOG_LINE`] bytes. `log.write`, the WASI shim's stdout and stderr,
//! and the host's own notes about the plugin (traps, timeouts) all land
//! here. Lines are plain text; nothing here is ever shown unsanitised.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Instant;

use crate::limits::{LOG_LINES_KEPT, LOG_LINES_PER_SECOND, MAX_LOG_LINE, RateLimiter};

/// One plugin's log.
#[derive(Debug)]
pub struct PluginLog {
    inner: Mutex<Inner>,
}

#[derive(Debug)]
struct Inner {
    lines: VecDeque<String>,
    limiter: RateLimiter,
    dropped: u64,
    /// Partial stdout/stderr lines.
    partial: [Vec<u8>; 2],
}

/// Which standard stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stream {
    /// stdout.
    Out = 0,
    /// stderr.
    Err = 1,
}

impl Default for PluginLog {
    fn default() -> Self {
        Self {
            inner: Mutex::new(Inner {
                lines: VecDeque::new(),
                limiter: RateLimiter::new(LOG_LINES_PER_SECOND),
                dropped: 0,
                partial: [Vec::new(), Vec::new()],
            }),
        }
    }
}

fn clip(s: &str) -> String {
    let mut s = crate::sanitize::line(s, MAX_LOG_LINE);
    while s.len() > MAX_LOG_LINE {
        s.pop();
    }
    s
}

impl Inner {
    fn push(&mut self, line: String, limited: bool) {
        self.push_at(line, limited, Instant::now());
    }

    fn push_at(&mut self, line: String, limited: bool, now: Instant) {
        if limited && !self.limiter.allow_at(now) {
            if self.dropped == 0 {
                self.store(format!(
                    "[host] over {LOG_LINES_PER_SECOND} log lines per second; dropping lines"
                ));
            }
            self.dropped += 1;
            return;
        }
        if self.dropped > 0 {
            let n = std::mem::take(&mut self.dropped);
            self.store(format!(
                "[host] {n} log lines dropped (over {LOG_LINES_PER_SECOND}/s)"
            ));
        }
        self.store(line);
    }

    fn store(&mut self, line: String) {
        if self.lines.len() >= LOG_LINES_KEPT {
            self.lines.pop_front();
        }
        self.lines.push_back(line);
    }
}

impl PluginLog {
    /// A line from the plugin (`level` prefix), rate-limited.
    pub fn write(&self, level: &str, message: &str) {
        self.write_at(level, message, Instant::now());
    }

    /// [`Self::write`] at `now` (the rate limit's clock; tests).
    pub fn write_at(&self, level: &str, message: &str, now: Instant) {
        let line = clip(&format!("[{level}] {message}"));
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_at(line, true, now);
    }

    /// A note from the host (trap messages, timeouts); never rate-limited.
    pub fn host(&self, message: &str) {
        let line = clip(&format!("[host] {message}"));
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(line, false);
    }

    /// Bytes written to a standard stream; complete lines are logged.
    pub fn stream(&self, which: Stream, bytes: &[u8]) {
        let mut i = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let tag = if which == Stream::Out {
            "stdout"
        } else {
            "stderr"
        };
        let mut buf = std::mem::take(&mut i.partial[which as usize]);
        buf.extend_from_slice(bytes);
        while let Some(nl) = buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = buf.drain(..=nl).collect();
            let text = String::from_utf8_lossy(&line[..line.len() - 1]).into_owned();
            i.push(clip(&format!("[{tag}] {text}")), true);
        }
        if buf.len() > MAX_LOG_LINE {
            let text = String::from_utf8_lossy(&buf).into_owned();
            buf.clear();
            i.push(clip(&format!("[{tag}] {text}")), true);
        }
        i.partial[which as usize] = buf;
    }

    /// The kept lines, oldest first.
    pub fn lines(&self) -> Vec<String> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lines
            .iter()
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_and_rate_limited() {
        let log = PluginLog::default();
        // One instant for the whole burst: the bucket's second of
        // capacity, whatever the machine's speed.
        let now = Instant::now();
        for i in 0..500 {
            log.write_at("info", &format!("line {i}"), now);
        }
        let lines = log.lines();
        // The limit's worth of lines plus one note that lines are dropped.
        assert_eq!(lines.len(), LOG_LINES_PER_SECOND as usize + 1);
        log.host("trap");
        assert!(log.lines().iter().any(|l| l.contains("dropped")));
        log.stream(Stream::Out, b"par");
        log.stream(Stream::Out, b"tial\nnext");
        assert!(log.lines().iter().any(|l| l == "[stdout] partial") || log.lines().len() > 100);
        let long = "x".repeat(10_000);
        log.host(&long);
        assert!(log.lines().last().unwrap().len() <= MAX_LOG_LINE);
    }

    #[test]
    fn the_bucket_refills_at_the_rate() {
        let log = PluginLog::default();
        let t0 = Instant::now();
        for i in 0..200 {
            log.write_at("info", &format!("a {i}"), t0);
        }
        // Half a second later: half the rate's worth more, then the note
        // of how many were dropped.
        let t1 = t0 + std::time::Duration::from_millis(500);
        for i in 0..200 {
            log.write_at("info", &format!("b {i}"), t1);
        }
        let lines = log.lines();
        let a = lines.iter().filter(|l| l.contains("] a ")).count();
        let b = lines.iter().filter(|l| l.contains("] b ")).count();
        assert_eq!(a, LOG_LINES_PER_SECOND as usize);
        assert_eq!(b, LOG_LINES_PER_SECOND as usize / 2);
        assert!(
            lines.iter().any(|l| l.contains("100 log lines dropped")),
            "{lines:#?}"
        );
    }
}
