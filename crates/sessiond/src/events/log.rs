//! `<state>/sessiond/events.log` (spec 14.5): JSON lines, rotated at
//! 10 MiB with 5 files kept, mode 0600.
//!
//! Every event's id, type, time, session and pane ids and the rules that
//! matched; every delivery attempt's channel, outcome and attempt count;
//! notes (drops, reloads). No titles, command text or excerpts unless
//! `notify.log_text = true`. Presence is never logged (12.4). A write that
//! fails is counted, never fatal.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use hermitty_notify::{Delivery, Event, format_rfc3339};
use serde_json::{Map, Value, json};

/// A log file is rotated when it would grow past this (14.5).
pub const ROTATE_BYTES: u64 = 10 << 20;
/// Files kept: the live one and four rotated ones (14.5).
pub const KEEP_FILES: usize = 5;

/// The event log.
#[derive(Debug)]
pub struct EventLog {
    path: PathBuf,
    file: Option<File>,
    size: u64,
    log_text: bool,
    failures: u64,
}

fn open_private(p: &Path) -> std::io::Result<File> {
    if fs::symlink_metadata(p).is_ok_and(|m| !m.is_file()) {
        return Err(std::io::Error::other("not a regular file"));
    }
    let mut o = OpenOptions::new();
    o.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(p)
}

impl EventLog {
    /// Opens (or creates) `path`; `log_text` adds titles and excerpts.
    #[must_use]
    pub fn open(path: &Path, log_text: bool) -> Self {
        let mut l = Self {
            path: path.to_path_buf(),
            file: None,
            size: 0,
            log_text,
            failures: 0,
        };
        l.reopen();
        l
    }

    fn reopen(&mut self) {
        match open_private(&self.path) {
            Ok(f) => {
                self.size = f.metadata().map_or(0, |m| m.len());
                self.file = Some(f);
            }
            Err(_) => {
                self.file = None;
                self.failures += 1;
            }
        }
    }

    /// Switches text logging (a reload of `notify.log_text`).
    pub fn set_log_text(&mut self, on: bool) {
        self.log_text = on;
    }

    /// Whether text is logged.
    #[must_use]
    pub fn log_text(&self) -> bool {
        self.log_text
    }

    /// Writes that failed so far.
    #[must_use]
    pub fn failures(&self) -> u64 {
        self.failures
    }

    /// The path of rotated file `n` (1 is the newest).
    #[must_use]
    pub fn rotated(&self, n: usize) -> PathBuf {
        let mut s = self.path.clone().into_os_string();
        s.push(format!(".{n}"));
        PathBuf::from(s)
    }

    fn rotate(&mut self) {
        self.file = None;
        let _ = fs::remove_file(self.rotated(KEEP_FILES - 1));
        for n in (1..KEEP_FILES - 1).rev() {
            let _ = fs::rename(self.rotated(n), self.rotated(n + 1));
        }
        let _ = fs::rename(&self.path, self.rotated(1));
        self.reopen();
    }

    fn write(&mut self, v: &Value) {
        let mut line = v.to_string();
        line.push('\n');
        if self.size > 0 && self.size + line.len() as u64 > ROTATE_BYTES {
            self.rotate();
        }
        if self.file.is_none() {
            self.reopen();
        }
        match self.file.as_mut().map(|f| f.write_all(line.as_bytes())) {
            Some(Ok(())) => self.size += line.len() as u64,
            _ => self.failures += 1,
        }
    }

    /// One event and the rules it matched.
    pub fn event(&mut self, e: &Event, rules: &[String]) {
        let mut v = json!({
            "t": "event",
            "id": e.id,
            "type": e.kind.as_type(),
            "time": format_rfc3339(e.time_ms),
            "rules": rules,
        });
        if let Some(s) = &e.session {
            v["session"] = s.id.into();
        }
        if let Some(p) = &e.pane {
            v["pane"] = p.id.into();
        }
        if self.log_text {
            let n = e.normalized(&hermitty_notify::EventLimits::default());
            let mut text = Map::new();
            if let Some(p) = &n.pane {
                text.insert("pane_title".into(), p.title.clone().into());
            }
            if let Some(t) = &n.tab {
                text.insert("tab_title".into(), t.title.clone().into());
            }
            for k in ["title", "body", "excerpt", "trigger"] {
                if let Some(x) = n.data.get(k) {
                    text.insert(k.into(), x.clone());
                }
            }
            v["text"] = Value::Object(text);
        }
        self.write(&v);
    }

    /// One delivery attempt: `outcome` is `delivered`, `retry`, `failed`
    /// or `gave-up`; `message` never holds a secret (the sinks' errors).
    pub fn delivery(&mut self, d: &Delivery, outcome: &str, message: Option<&str>) {
        let mut v = json!({
            "t": "delivery",
            "id": d.event.id,
            "type": d.event.kind.as_type(),
            "channel": d.channel,
            "rule": d.rule,
            "outcome": outcome,
            "attempt": d.attempt + 1,
            "time": format_rfc3339(now_ms()),
        });
        if let Some(m) = message {
            v["message"] = hermitty_notify::sanitize(m, 256).into();
        }
        if outcome == "gave-up" || outcome == "failed" {
            v["event"] = "delivery.failed".into();
        }
        self.write(&v);
    }

    /// An entry of the `log` channel (14.1: "append to the event log
    /// only").
    pub fn channel_entry(&mut self, d: &Delivery) {
        let mut v = json!({
            "t": "log-channel",
            "id": d.event.id,
            "type": d.event.kind.as_type(),
            "channel": d.channel,
            "rule": d.rule,
            "time": format_rfc3339(now_ms()),
        });
        if self.log_text {
            v["text"] = d.render().into();
        }
        self.write(&v);
    }

    /// A note: `what` is a fixed word (`dropped`, `reload`, …), `message`
    /// plain text without content.
    pub fn note(&mut self, what: &str, message: &str) {
        self.write(&json!({
            "t": "note",
            "what": what,
            "message": hermitty_notify::sanitize(message, 1024),
            "time": format_rfc3339(now_ms()),
        }));
    }
}

/// Wall clock in ms since the Unix epoch.
pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}
