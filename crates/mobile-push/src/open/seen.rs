//! `<state>/mobile/push-seen.json` and its lock (mobile spec 6.3, 8.3,
//! 11.3): the event ids shown in the last 24 hours, at most 512, so a
//! push delivered twice (by two relays, by the provider retrying, or by
//! the provider and the app's inbox poll) is shown once.
//!
//! The app and the iOS extension may run at the same time, so every
//! read-modify-write holds an advisory lock on `push-seen.lock` (an
//! exclusive `flock`-style lock through `std::fs::File::lock`). A lock
//! that cannot be had within [`LOCK_WAIT`], or a damaged file, leaves the
//! event unrecorded and shown ([`Seen::Unavailable`]): duplicate
//! suppression is off then, never the notification.
//!
//! ```json
//! {"v":1,"seen":[{"id":"01KAB3CDEFGHJKMNPQRSTVWXYZ","at":1800000000000}]}
//! ```

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::files;

/// The file's name under `<state>/mobile/`.
pub const SEEN_FILE: &str = "push-seen.json";
/// The lock file's name under `<state>/mobile/`.
pub const LOCK_FILE: &str = "push-seen.lock";
/// Most ids kept (6.3).
pub const MAX_SEEN: usize = 512;
/// Ids are kept this long (6.3).
pub const KEEP_MS: u64 = 24 * 60 * 60 * 1000;
/// Longest id kept (an event ULID is 26 characters; notices use `n-` and
/// 32 hex digits).
pub const MAX_ID: usize = 64;
/// The file's size cap (512 entries of at most 64 + 40 bytes).
pub const SEEN_FILE_MAX: usize = 64 << 10;
/// How long a caller waits for the other process's lock.
pub const LOCK_WAIT: Duration = Duration::from_millis(500);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    id: String,
    at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SeenFile {
    v: u32,
    seen: Vec<Entry>,
}

/// What [`check_and_record`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seen {
    /// Not seen before; now recorded.
    New,
    /// Seen in the last 24 hours.
    Duplicate,
    /// The file or its lock could not be used: shown, not recorded.
    Unavailable,
}

fn id_ok(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_ID && id.bytes().all(|c| c.is_ascii_graphic())
}

fn parse(b: &[u8]) -> Option<SeenFile> {
    if !crabitty_relay_client::answers::json_shape_ok(b, 3) {
        return None;
    }
    let f: SeenFile = serde_json::from_slice(b).ok()?;
    (f.v == 1 && f.seen.len() <= MAX_SEEN && f.seen.iter().all(|e| id_ok(&e.id))).then_some(f)
}

/// Holds the lock file's exclusive lock until dropped.
struct Locked(fs::File);

impl Drop for Locked {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn lock(state_dir: &Path) -> Option<Locked> {
    let p = files::path(state_dir, LOCK_FILE);
    files::create_dir(p.parent()?).ok()?;
    if fs::symlink_metadata(&p).is_ok_and(|m| !m.file_type().is_file()) {
        return None;
    }
    let mut opts = fs::OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let f = opts.open(&p).ok()?;
    let end = Instant::now() + LOCK_WAIT;
    loop {
        match f.try_lock() {
            Ok(()) => return Some(Locked(f)),
            Err(fs::TryLockError::WouldBlock) if Instant::now() < end => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => return None,
        }
    }
}

/// Records `id` (an event of time `at_ms`) as seen at `now_ms` unless it
/// was seen in the last 24 hours. Entries older than 24 hours are
/// dropped, and the oldest beyond [`MAX_SEEN`].
#[must_use]
pub fn check_and_record(state_dir: &Path, id: &str, at_ms: u64, now_ms: u64) -> Seen {
    record_inner(state_dir, id, at_ms, now_ms, None)
}

/// A dead-man's-switch notice is sealed once per watch and delivered at
/// every outage with the same bytes, so its id alone cannot tell a repeat
/// of one outage from the next outage: deliveries of one id whose times
/// are less than this apart are one outage (the provider's push and the
/// inbox entry of the same firing, a provider retry); further apart, a new
/// outage (a recovery lies between two firings).
pub const NOTICE_REPEAT_MS: u64 = 15 * 60 * 1000;

/// Records the notice `id` delivered for a firing at `event_ms` (the
/// inbox entry's `fired_at`, or the arrival time of a push): a duplicate
/// only when the same id was recorded for a firing less than
/// [`NOTICE_REPEAT_MS`] away.
#[must_use]
pub fn check_and_record_notice(state_dir: &Path, id: &str, event_ms: u64, now_ms: u64) -> Seen {
    record_inner(state_dir, id, event_ms, now_ms, Some(NOTICE_REPEAT_MS))
}

fn record_inner(
    state_dir: &Path,
    id: &str,
    at_ms: u64,
    now_ms: u64,
    repeat_ms: Option<u64>,
) -> Seen {
    if !id_ok(id) {
        return Seen::Unavailable;
    }
    let Some(_guard) = lock(state_dir) else {
        return Seen::Unavailable;
    };
    let p = files::path(state_dir, SEEN_FILE);
    let mut f = match files::read(&p, SEEN_FILE_MAX) {
        Ok(None) => SeenFile {
            v: 1,
            seen: Vec::new(),
        },
        Ok(Some(b)) => match parse(&b) {
            Some(f) => f,
            None => return Seen::Unavailable,
        },
        Err(_) => return Seen::Unavailable,
    };
    let cutoff = now_ms.saturating_sub(KEEP_MS);
    f.seen.retain(|e| e.at >= cutoff);
    let dup = f
        .seen
        .iter()
        .any(|e| e.id == id && repeat_ms.is_none_or(|w| e.at.abs_diff(at_ms) < w));
    if dup {
        return Seen::Duplicate;
    }
    // Kept by the later of the event's time and now, so an event dated a
    // little ahead is not forgotten early and an old one stays a day; a
    // notice by its firing's time (the repeat window compares those).
    f.seen.push(Entry {
        id: id.to_owned(),
        at: if repeat_ms.is_some() {
            at_ms
        } else {
            at_ms.max(now_ms)
        },
    });
    if f.seen.len() > MAX_SEEN {
        f.seen.sort_by_key(|e| e.at);
        let extra = f.seen.len() - MAX_SEEN;
        f.seen.drain(..extra);
    }
    let Ok(b) = serde_json::to_vec(&f) else {
        return Seen::Unavailable;
    };
    match files::write_atomic(&p, &b) {
        Ok(()) => Seen::New,
        Err(_) => Seen::Unavailable,
    }
}

/// Whether `id` was seen in the last 24 hours (no lock taken, nothing
/// written; a damaged or missing file answers `false`).
#[must_use]
pub fn was_seen(state_dir: &Path, id: &str, now_ms: u64) -> bool {
    let Ok(Some(b)) = files::read(&files::path(state_dir, SEEN_FILE), SEEN_FILE_MAX) else {
        return false;
    };
    let cutoff = now_ms.saturating_sub(KEEP_MS);
    parse(&b).is_some_and(|f| f.seen.iter().any(|e| e.id == id && e.at >= cutoff))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000_000;

    fn temp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("mpush-seen-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn records_once_and_forgets_after_a_day() {
        let d = temp("once");
        assert_eq!(check_and_record(&d, "a", NOW, NOW), Seen::New);
        assert_eq!(check_and_record(&d, "a", NOW, NOW + 1), Seen::Duplicate);
        assert!(was_seen(&d, "a", NOW));
        assert_eq!(check_and_record(&d, "b", NOW, NOW), Seen::New);
        assert_eq!(check_and_record(&d, "a", NOW, NOW + KEEP_MS + 1), Seen::New);
        assert_eq!(check_and_record(&d, "", NOW, NOW), Seen::Unavailable);
        assert_eq!(check_and_record(&d, "x y", NOW, NOW), Seen::Unavailable);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_notice_repeats_within_one_firing_only() {
        let d = temp("notice");
        assert_eq!(check_and_record_notice(&d, "n-1", NOW, NOW), Seen::New);
        // The same firing again (the inbox entry, a provider retry).
        assert_eq!(
            check_and_record_notice(&d, "n-1", NOW - 3_000, NOW + 60_000),
            Seen::Duplicate
        );
        // A second outage of the same host later the same day shows.
        let later = NOW + 2 * 60 * 60 * 1000;
        assert_eq!(check_and_record_notice(&d, "n-1", later, later), Seen::New);
        assert_eq!(
            check_and_record_notice(&d, "n-1", later + 1, later + 1),
            Seen::Duplicate
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn keeps_at_most_512_dropping_the_oldest() {
        let d = temp("cap");
        for i in 0..(MAX_SEEN as u64 + 10) {
            assert_eq!(
                check_and_record(&d, &format!("e{i}"), NOW + i, NOW + i),
                Seen::New
            );
        }
        let b = fs::read(files::path(&d, SEEN_FILE)).unwrap();
        let f = parse(&b).unwrap();
        assert_eq!(f.seen.len(), MAX_SEEN);
        assert!(!f.seen.iter().any(|e| e.id == "e0"));
        assert!(was_seen(&d, &format!("e{}", MAX_SEEN + 9), NOW));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_damaged_file_is_never_repaired() {
        let d = temp("damaged");
        files::write_atomic(&files::path(&d, SEEN_FILE), b"{\"v\":1}").unwrap();
        assert_eq!(check_and_record(&d, "a", NOW, NOW), Seen::Unavailable);
        assert_eq!(
            fs::read(files::path(&d, SEEN_FILE)).unwrap(),
            b"{\"v\":1}",
            "left as found"
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_lock_serialises_two_writers() {
        let d = temp("lock");
        // A second process's lock is modelled by another open file
        // description holding it: the caller waits, then gives up.
        let held = lock(&d).unwrap();
        let start = Instant::now();
        assert_eq!(check_and_record(&d, "a", NOW, NOW), Seen::Unavailable);
        assert!(start.elapsed() >= LOCK_WAIT);
        drop(held);
        assert_eq!(check_and_record(&d, "a", NOW, NOW), Seen::New);
        // Many threads race on one id: exactly one records it.
        let wins = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let (d, wins) = (d.clone(), std::sync::Arc::clone(&wins));
                std::thread::spawn(move || {
                    if check_and_record(&d, "race", NOW, NOW) == Seen::New {
                        wins.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(wins.load(std::sync::atomic::Ordering::SeqCst), 1);
        let _ = fs::remove_dir_all(&d);
    }
}
