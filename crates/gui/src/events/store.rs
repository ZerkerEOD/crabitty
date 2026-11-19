//! The GUI's event files (`docs/specs/remote-sessions.md` 14.3, 14.5,
//! 18.1, 18.2): `<state>/gui-events/` (0700) holds the outbox journals,
//! the event log and the `test` channel files.
//!
//! # One journal per GUI process, never shared
//!
//! The outbox survives a GUI restart exactly as the daemon's survives a
//! daemon restart (the journal is the notify crate's `Outbox`: written
//! before the first attempt, replayed on open, 0600 segments, atomic
//! compaction). Several GUI processes of one user may run (a second
//! instance with `--new-instance`, or the Windows shell next to a Linux
//! one in WSL sharing nothing but the directory), so the directory holds
//! up to [`SLOTS`] journals, `outbox-<n>/`, each guarded by an exclusive
//! advisory lock on `outbox-<n>.lock` (`File::try_lock`: `flock` on Unix,
//! `LockFileEx` on Windows) held for the process's life:
//! - a process opens the lowest slot whose lock it gets and never touches
//!   a journal whose lock it does not hold, so two processes never write
//!   one journal (no corruption) and never both hold one delivery (no
//!   double delivery: a delivery lives in exactly one journal);
//! - the lock goes with the process (also on a crash), so the next GUI
//!   takes the slot over and resumes its unsettled deliveries; the usual
//!   single-instance GUI always takes slot 0;
//! - at start a process also takes over every other slot whose lock is
//!   free and that still holds deliveries (a second instance that crashed):
//!   each pending delivery is enqueued into its own journal first, then
//!   settled in the old one. A crash in between enqueues it again on the
//!   next start, where the journal's per-(event, channel) deduplication
//!   answers `Duplicate`: still at most once per channel.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crabitty_notify::{Delivery, Enqueued, Event, Outbox, format_rfc3339};
use serde_json::{Map, Value, json};

/// Journals one directory holds (our choice: more GUI processes than
/// this evaluate their rules but cannot journal deliveries; they log it).
pub const SLOTS: usize = 8;
/// The event log is rotated when it would grow past this (14.5).
pub const ROTATE_BYTES: u64 = 10 << 20;
/// Files kept: the live one and four rotated ones (14.5).
pub const KEEP_FILES: usize = 5;

/// `<state>/gui-events`, created private.
pub fn events_dir(state: &Path) -> Result<PathBuf, String> {
    let dir = state.join("gui-events");
    private_dir(&dir)?;
    Ok(dir)
}

/// Creates `dir` (0700 on Unix) and refuses a symbolic link or a
/// directory another user could write.
pub fn private_dir(dir: &Path) -> Result<(), String> {
    match fs::symlink_metadata(dir) {
        Ok(m) if m.file_type().is_symlink() || !m.is_dir() => {
            return Err(format!("{} is not a directory", dir.display()));
        }
        Ok(m) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if m.mode() & 0o022 != 0 {
                    return Err(format!("{} is writable by others", dir.display()));
                }
            }
            let _ = m;
        }
        Err(_) => {
            fs::create_dir_all(dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
                    .map_err(|e| format!("{}: {e}", dir.display()))?;
            }
        }
    }
    Ok(())
}

/// Opens a private file for appending (0600; never through a link).
pub fn open_private(p: &Path) -> std::io::Result<File> {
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

/// The slot lock file of journal `n`.
fn lock_path(dir: &Path, n: usize) -> PathBuf {
    dir.join(format!("outbox-{n}.lock"))
}

/// The journal directory of slot `n`.
pub fn journal_path(dir: &Path, n: usize) -> PathBuf {
    dir.join(format!("outbox-{n}"))
}

/// Takes slot `n`'s lock if free (the file stays open: the lock lives as
/// long as it).
fn try_slot(dir: &Path, n: usize) -> Option<File> {
    let p = lock_path(dir, n);
    let mut o = OpenOptions::new();
    o.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    if fs::symlink_metadata(&p).is_ok_and(|m| !m.is_file()) {
        return None;
    }
    let f = o.open(&p).ok()?;
    f.try_lock().ok()?;
    Some(f)
}

/// This process's journal and the lock that makes it its own.
#[derive(Debug)]
pub struct Journal {
    /// The journal.
    pub outbox: Outbox,
    /// Its slot.
    pub slot: usize,
    /// Pending deliveries taken over from other slots at open.
    pub adopted: usize,
    _lock: File,
}

/// Opens the lowest free slot's journal and takes over orphaned ones
/// (module documentation). `None` when every slot is held or the
/// directory is unusable (the reason is returned for the log).
pub fn open_journal(dir: &Path, now: SystemTime) -> Result<Journal, String> {
    let (slot, lock) = (0..SLOTS)
        .find_map(|n| try_slot(dir, n).map(|l| (n, l)))
        .ok_or_else(|| format!("all {SLOTS} outbox slots are held by other processes"))?;
    let mut outbox = Outbox::open_with(
        &journal_path(dir, slot),
        crabitty_notify::OutboxLimits::default(),
        now,
    )?;
    let mut adopted = 0;
    for n in (0..SLOTS).filter(|n| *n != slot) {
        if !journal_path(dir, n).is_dir() {
            continue;
        }
        let Some(other_lock) = try_slot(dir, n) else {
            continue;
        };
        let opened = Outbox::open_with(
            &journal_path(dir, n),
            crabitty_notify::OutboxLimits::default(),
            now,
        );
        if let Ok(mut other) = opened {
            adopted += adopt(&mut outbox, &mut other, now);
        }
        drop(other_lock);
    }
    Ok(Journal {
        outbox,
        slot,
        adopted,
        _lock: lock,
    })
}

/// Moves every pending delivery of `from` into `to` (enqueue first, then
/// settle in `from`); returns how many `to` now holds.
pub fn adopt(to: &mut Outbox, from: &mut Outbox, now: SystemTime) -> usize {
    let far = now + Duration::from_secs(400 * 24 * 3600);
    let mut n = 0;
    for l in from.take_due(far, usize::MAX) {
        match to.enqueue(l.delivery, now) {
            Ok(Enqueued::Queued(_)) => n += 1,
            Ok(Enqueued::Duplicate) => {}
            // Rate-limited or full: left pending in the old journal for a
            // later start.
            Ok(Enqueued::Dropped { .. }) | Err(_) => continue,
        }
        let _ = from.complete(l.seq, &Ok(()), now);
    }
    n
}

/// `<state>/gui-events/events.log` (spec 14.5, as the daemon's): JSON
/// lines, rotated at 10 MiB, 5 files, 0600; event ids, types, times, pane
/// ids and matched rules; deliveries' channel, outcome and attempt; no
/// titles, command text or excerpts unless `notify.log_text`. Presence is
/// never logged. A write that fails is counted, never fatal.
#[derive(Debug)]
pub struct EventLog {
    path: Option<PathBuf>,
    file: Option<File>,
    size: u64,
    log_text: bool,
    /// Writes that failed.
    pub failures: u64,
}

impl EventLog {
    /// Opens (or creates) `path`; `None`: a log that writes nothing.
    pub fn open(path: Option<PathBuf>, log_text: bool) -> Self {
        let mut l = Self {
            path,
            file: None,
            size: 0,
            log_text,
            failures: 0,
        };
        l.reopen();
        l
    }

    fn reopen(&mut self) {
        let Some(p) = &self.path else { return };
        match open_private(p) {
            Ok(f) => {
                self.size = f.metadata().map(|m| m.len()).unwrap_or(0);
                self.file = Some(f);
            }
            Err(_) => {
                self.file = None;
                self.failures += 1;
            }
        }
    }

    /// `notify.log_text`.
    pub fn set_log_text(&mut self, on: bool) {
        self.log_text = on;
    }

    fn rotated(p: &Path, n: usize) -> PathBuf {
        let mut s = p.as_os_str().to_owned();
        s.push(format!(".{n}"));
        PathBuf::from(s)
    }

    fn write(&mut self, v: &Value) {
        let Some(p) = self.path.clone() else { return };
        let mut line = v.to_string();
        line.push('\n');
        if self.size + line.len() as u64 > ROTATE_BYTES {
            self.file = None;
            for n in (1..KEEP_FILES).rev() {
                let from = if n == 1 {
                    p.clone()
                } else {
                    Self::rotated(&p, n - 1)
                };
                let _ = fs::rename(&from, Self::rotated(&p, n));
            }
            self.reopen();
        }
        if self.file.is_none() {
            self.reopen();
        }
        match self.file.as_mut().map(|f| f.write_all(line.as_bytes())) {
            Some(Ok(())) => self.size += line.len() as u64,
            _ => {
                self.failures += 1;
                self.file = None;
            }
        }
    }

    fn now() -> String {
        format_rfc3339(super::now_ms())
    }

    /// An event and the rules that matched it.
    pub fn event(&mut self, e: &Event, rules: &[String]) {
        let mut v = Map::new();
        v.insert("time".into(), Self::now().into());
        v.insert("what".into(), "event".into());
        v.insert("id".into(), e.id.clone().into());
        v.insert("type".into(), e.kind.as_type().into());
        v.insert("origin".into(), e.origin.to_string().into());
        if let Some(p) = &e.pane {
            v.insert("pane".into(), p.id.into());
        }
        v.insert("rules".into(), json!(rules));
        if self.log_text {
            let shown = e.normalized(&crabitty_notify::EventLimits::default());
            if let Some(p) = &shown.pane {
                v.insert("pane_title".into(), p.title.clone().into());
            }
            v.insert("data".into(), Value::Object(shown.data));
        }
        self.write(&Value::Object(v));
    }

    /// One delivery attempt's outcome (`message` already free of URL
    /// paths and secrets).
    pub fn delivery(&mut self, d: &Delivery, outcome: &str, message: Option<&str>) {
        let mut v = json!({
            "time": Self::now(),
            "what": "delivery",
            "id": d.event.id,
            "channel": d.channel,
            "rule": d.rule,
            "outcome": outcome,
            "attempt": d.attempt + 1,
        });
        if let (Some(m), Some(o)) = (message, v.as_object_mut()) {
            o.insert("message".into(), crabitty_notify::sanitize(m, 1024).into());
        }
        self.write(&v);
    }

    /// The `log` channel kind's entry: the delivery's text only with
    /// `log_text`.
    pub fn channel_entry(&mut self, d: &Delivery) {
        let mut v = json!({
            "time": Self::now(),
            "what": "log-channel",
            "id": d.event.id,
            "channel": d.channel,
            "type": d.event.kind.as_type(),
        });
        if self.log_text
            && let Some(o) = v.as_object_mut()
        {
            o.insert("text".into(), d.render().into());
        }
        self.write(&v);
    }

    /// A note (drops, reloads, problems).
    pub fn note(&mut self, what: &str, message: &str) {
        self.write(&json!({
            "time": Self::now(),
            "what": what,
            "message": crabitty_notify::sanitize(message, 1024),
        }));
    }
}

/// The envelope's host id (12.1): the local daemon's (`<state>/sessiond/
/// host-id`, read only, never written here) when it is valid, so a local
/// pane's events and the local daemon's name the same host; else this
/// directory's own random id, created once (a new file renamed over the
/// name). No random source: a fixed id of zeros (never fatal for the GUI).
pub fn host_id(state: &Path, own_dir: &Path) -> String {
    let valid = |b: &[u8]| {
        b.len() == 16
            && b.iter()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    };
    for p in [
        state.join("sessiond").join("host-id"),
        own_dir.join("host-id"),
    ] {
        if fs::symlink_metadata(&p).is_ok_and(|m| m.is_file() && m.len() == 16)
            && let Ok(b) = fs::read(&p)
            && valid(&b)
        {
            return String::from_utf8_lossy(&b).into_owned();
        }
    }
    let mut raw = [0u8; 8];
    if getrandom::getrandom(&mut raw).is_err() {
        return "0".repeat(16);
    }
    let id: String = raw.iter().map(|x| format!("{x:02x}")).collect();
    let tmp = own_dir.join(format!("host-id.{}.tmp", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let write = || -> std::io::Result<()> {
        let mut o = OpenOptions::new();
        o.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(0o600);
        }
        o.open(&tmp)?.write_all(id.as_bytes())?;
        fs::rename(&tmp, own_dir.join("host-id"))
    };
    if write().is_err() {
        let _ = fs::remove_file(&tmp);
    }
    id
}
