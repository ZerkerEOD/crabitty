//! The files of the window registry (`docs/specs/window-restore.md` 2.5,
//! 2.7): a private folder with, per process, one record file and one lock
//! file the process keeps locked for as long as it lives.
//!
//! The checks are those of the session daemon's saved layouts, written
//! again here because this crate cannot depend on the daemon: a file is
//! opened without following a link and without blocking, must be a
//! regular file of this user with no bit for anyone else, and is read up
//! to a cap. A write goes to a temporary file first and is renamed into
//! place, so a crash leaves the old record or the new one.
//!
//! What a check is made of is the system's: `sys_unix` (modes and owners)
//! on Linux and macOS, `sys_windows` (no reparse point, the profile's
//! access list) on Windows, which says beside each check what it does
//! and does not hold.
//!
//! No function here logs anything, and no error it returns holds a path
//! or a byte of a record.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::{Document, InstanceId, MAX_AGE_MS, Refusal, decode, encode};

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod sys_unix;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use sys_unix as sys;
#[cfg(windows)]
mod sys_windows;
#[cfg(windows)]
use sys_windows as sys;

use sys::{Owner, read_private, take_lock};
#[cfg(windows)]
pub(crate) use sys::{is_reparse, open_read};
pub(crate) use sys::{sync_dir, write_tmp};

/// The folder's name under the state folder.
pub const FOLDER: &str = "windows";
/// Entries of the folder one scan reads; it stops there.
pub const SCAN_MAX: usize = 64;
/// A temporary file older than this was left by a write that died.
pub const TMP_MAX_AGE: Duration = Duration::from_secs(60 * 60);

const REG: &str = "reg";
const LOCK: &str = "lock";

fn refused(why: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why)
}

/// The registry's folder.
#[derive(Clone, Debug)]
pub struct Store {
    dir: PathBuf,
    uid: Owner,
    /// The user a record file must belong to: `uid`, except in a test.
    record_uid: Owner,
}

/// What a scan found.
#[derive(Debug, Default)]
pub struct Scan {
    /// Records whose process is gone and that may be brought back, newest
    /// first. Each holds its lock until it is dropped.
    pub orphans: Vec<Orphan>,
    /// Why records were refused, one entry per record, for the log. A
    /// refused record was deleted, except one of a newer format.
    pub refused: Vec<Refusal>,
    /// Records of processes that are running.
    pub running: usize,
    /// Records deleted because they were older than 30 days.
    pub expired: usize,
    /// Records deleted because another record names them as restored.
    pub dropped: usize,
    /// The folder had no more entries than the scan reads. When `false`
    /// some records were not seen, among them possibly one that names an
    /// orphan of this scan as restored.
    pub complete: bool,
}

/// One process's two files, with the lock held.
#[derive(Debug)]
pub struct Claim {
    dir: PathBuf,
    id: InstanceId,
    /// Held locked until this value is dropped.
    _lock: File,
}

/// A record whose process is gone. The lock is held, so no other process
/// can take the same record while this value lives.
#[derive(Debug)]
pub struct Orphan {
    doc: Document,
    claim: Claim,
}

enum Loaded {
    Record(Box<Document>),
    Refused(Refusal),
    Missing,
}

impl Store {
    /// The registry's folder under `state_dir`, made if missing (mode
    /// 0700). An existing folder must be a real folder of this user with
    /// no bit for anyone else. On Windows: made if missing, and neither it
    /// nor the two folders above it may be a reparse point (`sys_windows`).
    pub fn open(state_dir: &Path) -> io::Result<Self> {
        let dir = state_dir.join(FOLDER);
        let uid = sys::own();
        sys::open_folder(state_dir, &dir, uid)?;
        Ok(Self {
            dir,
            uid,
            record_uid: uid,
        })
    }

    /// As [`open`](Self::open), but a record file must belong to `uid`
    /// instead of this user (a test of the owner check; those tests run on
    /// Linux).
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn with_record_uid(mut self, uid: u32) -> Self {
        self.record_uid = uid;
        self
    }

    /// The folder (a test puts files into it; those tests run on Linux
    /// and Windows).
    #[cfg(all(test, any(target_os = "linux", windows)))]
    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    fn path(&self, id: InstanceId, ext: &str) -> PathBuf {
        self.dir.join(format!("{}.{ext}", id.to_hex()))
    }

    /// Takes the two files of a new process: makes its lock file and
    /// locks it. Fails when another process holds that id.
    pub fn claim(&self, id: InstanceId) -> io::Result<Claim> {
        match take_lock(&self.path(id, LOCK), self.uid)? {
            Some(lock) => Ok(Claim {
                dir: self.dir.clone(),
                id,
                _lock: lock,
            }),
            None => Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "the record belongs to a running process",
            )),
        }
    }

    /// Looks through the folder once (at most [`SCAN_MAX`] entries).
    ///
    /// A record whose lock is held belongs to a running process: it is
    /// read for the records it names as restored and otherwise left
    /// alone. A record whose lock is free is an orphan. An orphan that
    /// fails a check is deleted and its reason listed; one of a newer
    /// format is left until it is 30 days old; one older than 30 days,
    /// one that another record names as restored, and one with no window
    /// are deleted. The others are returned with their locks held.
    /// Temporary files older than an hour and lock files with no record
    /// are removed.
    pub fn scan(&self, now_ms: u64) -> io::Result<Scan> {
        let now = SystemTime::now();
        let mut regs = BTreeSet::new();
        let mut locks = BTreeSet::new();
        let mut scan = Scan {
            complete: true,
            ..Scan::default()
        };
        for (n, entry) in fs::read_dir(&self.dir)?.enumerate() {
            if n == SCAN_MAX {
                scan.complete = false;
                break;
            }
            let Ok(entry) = entry else { continue };
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.starts_with('.') && name.ends_with(".tmp") {
                remove_if_old(&entry.path(), now, TMP_MAX_AGE);
                continue;
            }
            let Some((stem, ext)) = name.split_once('.') else {
                continue;
            };
            let Some(id) = InstanceId::from_hex(stem) else {
                continue;
            };
            match ext {
                REG => {
                    regs.insert(id);
                }
                LOCK => {
                    locks.insert(id);
                }
                _ => {}
            }
        }

        // A lock file with no record: its process died before its first
        // write, or its record was deleted and the lock file was not.
        for id in locks.difference(&regs) {
            let path = self.path(*id, LOCK);
            if !older_than(&path, now, TMP_MAX_AGE) {
                continue;
            }
            if let Ok(Some(_lock)) = take_lock(&path, self.uid)
                && !self.path(*id, REG).exists()
            {
                let _ = fs::remove_file(&path);
            }
        }

        let mut adopted = BTreeSet::new();
        let mut free = Vec::new();
        for id in &regs {
            let lock = match take_lock(&self.path(*id, LOCK), self.uid) {
                Ok(lock) => lock,
                Err(_) => {
                    // Whether a process holds this record cannot be told:
                    // it is neither offered nor deleted.
                    scan.refused.push(Refusal::Malformed("its lock file"));
                    continue;
                }
            };
            let loaded = self.load(*id);
            if let Loaded::Record(doc) = &loaded {
                adopted.extend(doc.adopted.iter().copied());
            }
            match lock {
                None => scan.running += 1,
                Some(lock) => free.push((
                    Claim {
                        dir: self.dir.clone(),
                        id: *id,
                        _lock: lock,
                    },
                    loaded,
                )),
            }
        }

        for (claim, loaded) in free {
            let id = claim.id;
            match loaded {
                Loaded::Missing => {
                    let _ = claim.remove();
                }
                Loaded::Refused(why @ Refusal::Newer(_)) => {
                    scan.refused.push(why);
                    let age = Duration::from_millis(MAX_AGE_MS);
                    if older_than(&self.path(id, REG), now, age) {
                        let _ = claim.remove();
                    }
                }
                Loaded::Refused(why) => {
                    scan.refused.push(why);
                    let _ = claim.remove();
                }
                Loaded::Record(doc) => {
                    if now_ms.saturating_sub(doc.written_ms) > MAX_AGE_MS {
                        scan.expired += 1;
                        let _ = claim.remove();
                    } else if adopted.contains(&id) {
                        scan.dropped += 1;
                        let _ = claim.remove();
                    } else if doc.windows.is_empty() {
                        // Kept only while it still guards a record it
                        // names as restored.
                        if !doc.adopted.iter().any(|a| regs.contains(a)) {
                            let _ = claim.remove();
                        }
                    } else {
                        scan.orphans.push(Orphan { doc: *doc, claim });
                    }
                }
            }
        }
        scan.orphans
            .sort_by_key(|o| std::cmp::Reverse(o.doc.written_ms));
        Ok(scan)
    }

    /// Deletes every record whose process is gone, read or not (the
    /// setting was turned off). Records of running processes stay.
    /// Returns how many were deleted.
    pub fn delete_orphans(&self) -> io::Result<usize> {
        let mut n = 0;
        // Deleting changes the folder, so the names are collected first.
        let mut ids = BTreeSet::new();
        for entry in fs::read_dir(&self.dir)?.take(SCAN_MAX) {
            let Ok(entry) = entry else { continue };
            let name = entry.file_name();
            let Some((stem, ext)) = name.to_str().and_then(|s| s.split_once('.')) else {
                continue;
            };
            if let Some(id) = InstanceId::from_hex(stem)
                && (ext == REG || ext == LOCK)
            {
                ids.insert(id);
            }
        }
        for id in ids {
            if let Ok(Some(lock)) = take_lock(&self.path(id, LOCK), self.uid) {
                let had = self.path(id, REG).exists();
                let claim = Claim {
                    dir: self.dir.clone(),
                    id,
                    _lock: lock,
                };
                if claim.remove().is_ok() && had {
                    n += 1;
                }
            }
        }
        Ok(n)
    }

    /// Reads and checks one record file.
    fn load(&self, id: InstanceId) -> Loaded {
        let bytes = match read_private(&self.path(id, REG), self.record_uid) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Loaded::Missing,
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                return Loaded::Refused(Refusal::Malformed(reason_of(&e)));
            }
            Err(_) => return Loaded::Refused(Refusal::Malformed("not readable")),
        };
        match decode(&bytes) {
            Ok(doc) if doc.instance == id => Loaded::Record(Box::new(doc)),
            Ok(_) => Loaded::Refused(Refusal::Malformed("its name")),
            Err(why) => Loaded::Refused(why),
        }
    }
}

/// The static reason inside an error made by [`refused`].
fn reason_of(e: &io::Error) -> &'static str {
    const REASONS: [&str; 6] = [
        "a link",
        "not a regular file",
        "another user's file",
        "open to other users",
        "too large",
        "the folder",
    ];
    let text = e.to_string();
    REASONS
        .into_iter()
        .find(|r| *r == text)
        .unwrap_or("not readable")
}

impl Claim {
    /// The process's id.
    #[must_use]
    pub fn id(&self) -> InstanceId {
        self.id
    }

    fn path(&self, ext: &str) -> PathBuf {
        self.dir.join(format!("{}.{ext}", self.id.to_hex()))
    }

    /// Replaces the record file with `bytes` (a whole encoded record):
    /// temporary file, flush to disk, rename, flush of the folder.
    pub fn write(&self, bytes: &[u8]) -> io::Result<()> {
        let name = format!("{}.{REG}", self.id.to_hex());
        let tmp = write_tmp(&self.dir, &name, bytes)?;
        let done = fs::rename(&tmp, self.dir.join(&name)).and_then(|()| sync_dir(&self.dir));
        if done.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        done
    }

    /// Deletes the record file, then the lock file, and lets go of the
    /// lock.
    pub fn remove(self) -> io::Result<()> {
        let gone = |r: io::Result<()>| match r {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
        gone(fs::remove_file(self.path(REG)))?;
        gone(fs::remove_file(self.path(LOCK)))
    }
}

impl Orphan {
    /// The record's id.
    #[must_use]
    pub fn id(&self) -> InstanceId {
        self.doc.instance
    }

    /// The record.
    #[must_use]
    pub fn document(&self) -> &Document {
        &self.doc
    }

    /// Writes the record back with its count of started restores one
    /// higher, and returns the new count. Call before the first window of
    /// a restore opens, so that a restore that kills the process is
    /// counted.
    pub fn bump_attempts(&mut self) -> io::Result<u32> {
        let mut doc = self.doc.clone();
        doc.attempts = doc.attempts.saturating_add(1);
        let bytes = encode(&doc).map_err(|_| refused("not encodable"))?;
        self.claim.write(&bytes)?;
        self.doc = doc;
        Ok(self.doc.attempts)
    }

    /// Deletes the record's two files.
    pub fn delete(self) -> io::Result<()> {
        self.claim.remove()
    }
}

fn older_than(path: &Path, now: SystemTime, age: Duration) -> bool {
    fs::symlink_metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|at| now.duration_since(at).ok())
        .is_some_and(|d| d > age)
}

/// Removes a left-over temporary file once it is old enough. Only a
/// regular file is removed.
fn remove_if_old(path: &Path, now: SystemTime, age: Duration) {
    let regular = fs::symlink_metadata(path).is_ok_and(|m| m.is_file());
    if regular && older_than(path, now, age) {
        let _ = fs::remove_file(path);
    }
}
