//! The data folder (FORMAT.md section 1): private folders and files, the
//! lock that makes one instance the writer of the main chain, the chains
//! (`log/` sealed version 1, `log2/` the main version 2 chain, `log2@<run>/`
//! the chain of an instance that could not take the lock), and the link of
//! a new version 2 chain to the version 1 log before it.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use crate::chain;
use crate::clock;
use crate::log;
use crate::record::{self, body2::Link};
use crate::runinfo;
use crate::store::{self, DirStore, Store};
use crate::verify::{self, Mode, Options};

/// The lock file, in the data folder and in each secondary chain's folder.
pub const LOCK: &str = "LOCK";
/// The sealed version 1 chain.
pub const V1_CHAIN: &str = "log";
/// The main version 2 chain.
pub const V2_CHAIN: &str = "log2";
/// Recordings.
pub const RECORDINGS: &str = "recordings";
/// Bytes of a lock file read back for diagnosis.
pub const MAX_HOLDER: usize = 256;
/// The most of a version 1 log read to link it; a bigger one is linked
/// without being checked.
pub const MAX_BRIDGE_BYTES: u64 = 256 << 20;

/// The folder of a secondary instance's chain.
pub fn secondary_chain(run: &str) -> String {
    format!("{V2_CHAIN}@{run}")
}

/// Whether `name` is a chain folder's name.
pub fn is_chain_name(name: &str) -> bool {
    name == V1_CHAIN
        || name == V2_CHAIN
        || name.strip_prefix("log2@").is_some_and(runinfo::is_run_id)
}

/// The chain folders of `data` (real folders, not links): `log`, `log2`,
/// then every `log2@<run>` by name.
pub fn chains(data: &Path) -> io::Result<Vec<String>> {
    let mut v = Vec::new();
    for e in std::fs::read_dir(data)? {
        let e = e?;
        if e.file_type()?.is_dir()
            && let Some(n) = e.file_name().to_str()
            && is_chain_name(n)
        {
            v.push(n.to_owned());
        }
    }
    v.sort_by_key(|n| (n != V1_CHAIN, n != V2_CHAIN, n.clone()));
    Ok(v)
}

/// Tightens the data folder and everything of ours in it: chain folders,
/// output folders and their spools, recordings and their files, the lock
/// (Unix; elsewhere nothing).
pub fn tighten_all(data: &Path) -> io::Result<()> {
    store::tighten(data)?;
    for e in std::fs::read_dir(data)? {
        let e = e?;
        let ft = e.file_type()?;
        let Some(n) = e.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if ft.is_file() && n == LOCK {
            store::tighten(&e.path())?;
        } else if ft.is_dir()
            && (is_chain_name(&n) || n == RECORDINGS || crate::outstore::is_out_folder(&n))
        {
            store::tighten(&e.path())?;
            for f in std::fs::read_dir(e.path())? {
                let f = f?;
                let ft = f.file_type()?;
                if ft.is_file() {
                    store::tighten(&f.path())?;
                } else if ft.is_dir() && f.file_name() == crate::outstore::SPOOL {
                    // An output folder's spool.
                    store::tighten(&f.path())?;
                    for g in std::fs::read_dir(f.path())? {
                        let g = g?;
                        if g.file_type()?.is_file() {
                            store::tighten(&g.path())?;
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// A held lock; the kernel releases it when the file is closed or the
/// process ends.
#[derive(Debug)]
pub struct Lock {
    file: File,
    path: PathBuf,
}

impl Lock {
    /// The lock file.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// What trying the lock gave.
#[derive(Debug)]
pub enum Taken {
    /// Ours.
    Held(Lock),
    /// Another process holds it; what its lock file says, cleaned (never
    /// on Windows, where a locked file cannot be read).
    Busy(Option<String>),
}

/// A lock file's text as diagnosis: printable ASCII only, at most 128
/// characters; never trusted.
pub fn holder_text(raw: &[u8]) -> Option<String> {
    let s: String = raw
        .iter()
        .take(MAX_HOLDER)
        .map(|&b| b as char)
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .collect();
    let s = s.trim();
    (!s.is_empty()).then(|| record::clip(s, 128))
}

/// `ERROR_LOCK_VIOLATION` (winerror.h): a read of a range another open
/// file holds locked.
const LOCK_VIOLATION: i32 = 33;

/// Tries to take the lock `dir/LOCK` without waiting. On success the file
/// says `note` (diagnosis only).
pub fn try_lock(dir: &Path, note: &str) -> io::Result<Taken> {
    let path = dir.join(LOCK);
    if std::fs::symlink_metadata(&path).is_ok_and(|m| !m.file_type().is_file()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the lock is not a plain file",
        ));
    }
    let mut o = OpenOptions::new();
    o.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    let mut file = o.open(&path)?;
    store::tighten(&path)?;
    match file.try_lock() {
        Ok(()) => {
            file.set_len(0)?;
            file.write_all(note.as_bytes())?;
            let _ = file.sync_data();
            Ok(Taken::Held(Lock { file, path }))
        }
        Err(TryLockError::WouldBlock) => {
            let mut raw = Vec::new();
            match (&file).take(MAX_HOLDER as u64).read_to_end(&mut raw) {
                Ok(_) => Ok(Taken::Busy(holder_text(&raw))),
                // Windows: the holder's lock covers the whole file, and
                // nobody else may read a locked range
                // (`ERROR_LOCK_VIOLATION`): the holder is not known.
                Err(e) if cfg!(windows) && e.raw_os_error() == Some(LOCK_VIOLATION) => {
                    Ok(Taken::Busy(None))
                }
                Err(e) => Err(e),
            }
        }
        Err(TryLockError::Error(e)) => Err(e),
    }
}

/// Which instance this is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Instance {
    /// Holds the data folder's lock: writes `log2/`.
    Primary,
    /// Could not take it: writes `log2@<run>/`.
    Secondary {
        /// The holder as its lock file names it.
        holder: Option<String>,
    },
}

impl Instance {
    /// The name written into `session` records.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Secondary { .. } => "secondary",
        }
    }

    /// The holder named in a secondary instance's records.
    pub fn holder(&self) -> Option<&str> {
        match self {
            Self::Primary => None,
            Self::Secondary { holder } => holder.as_deref(),
        }
    }
}

/// An opened data folder.
#[derive(Debug)]
pub struct Opened {
    /// The chain this instance writes (folder name).
    pub chain: String,
    /// Its store.
    pub store: DirStore,
    /// Primary or secondary.
    pub instance: Instance,
    /// The link a new chain writes in its `chain` record.
    pub link: Link,
    /// The sealed version 1 chain, for the primary's retention.
    pub sealed: Option<DirStore>,
    /// The lock, held as long as this value lives.
    pub lock: Lock,
}

/// Opens the data folder: makes it private, takes its lock (or a
/// secondary chain's), and for a primary that starts `log2/` links the
/// version 1 log. Nothing is written into `log/`.
pub fn open(data: &Path, run: &str, now_ms: u64) -> io::Result<Opened> {
    store::private_dir(data)?;
    tighten_all(data)?;
    let note = format!(
        "pid {}, started {}",
        std::process::id(),
        clock::format_utc(now_ms)
    );
    match try_lock(data, &note)? {
        Taken::Held(lock) => {
            let store = DirStore::new(data.join(V2_CHAIN))?;
            let v1 = data.join(V1_CHAIN);
            let sealed = if std::fs::symlink_metadata(&v1).is_ok_and(|m| m.is_dir()) {
                Some(DirStore::new(&v1)?)
            } else {
                None
            };
            let link = if log::segments(&store)?.is_empty() {
                bridge(sealed.as_ref().map(|s| s as &dyn Store))?
            } else {
                Link::none()
            };
            Ok(Opened {
                chain: V2_CHAIN.to_owned(),
                store,
                instance: Instance::Primary,
                link,
                sealed,
                lock,
            })
        }
        Taken::Busy(holder) => {
            let name = secondary_chain(run);
            let dir = data.join(&name);
            let store = DirStore::new(&dir)?;
            let Taken::Held(lock) = try_lock(&dir, &note)? else {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "another process writes this run's log folder",
                ));
            };
            Ok(Opened {
                chain: name,
                store,
                instance: Instance::Secondary { holder },
                link: Link::none(),
                sealed: None,
                lock,
            })
        }
    }
}

/// The chain folders of secondary instances that have ended (`log2@<run>`,
/// other than `own`), each with its lock now held by the caller: a live
/// secondary holds its folder's `LOCK` for the life of its writer, so a
/// lock that can be taken means nobody writes there. The caller drops the
/// lock when done.
pub fn ended_secondaries(data: &Path, own: &str) -> io::Result<Vec<(String, Lock)>> {
    let mut out = Vec::new();
    for name in chains(data)? {
        if name == own || !name.starts_with("log2@") {
            continue;
        }
        let note = format!("pid {}, trimming an ended chain", std::process::id());
        if let Ok(Taken::Held(lock)) = try_lock(&data.join(&name), &note) {
            out.push((name, lock));
        }
    }
    Ok(out)
}

/// Removes an ended secondary's chain folder whole: its segment files,
/// its lock file and the folder (the caller holds the lock).
pub fn remove_chain_folder(dir: &Path) -> io::Result<()> {
    let mut st = DirStore::open_existing(dir)?;
    for s in log::segments(&st)? {
        st.remove(&s.file())?;
    }
    let _ = std::fs::remove_file(dir.join(LOCK));
    st.sync_dir()?;
    // Anything else in it (not ours) keeps the folder.
    let _ = std::fs::remove_dir(dir);
    Ok(())
}

/// The link to a sealed version 1 log: its last record by position, and
/// its state as the verifier finds it (bounded by [`MAX_BRIDGE_BYTES`]).
pub fn bridge(v1: Option<&dyn Store>) -> io::Result<Link> {
    let Some(st) = v1 else {
        return Ok(Link::none());
    };
    let segs = log::segments(st)?;
    if segs.is_empty() {
        return Ok(Link::none());
    }
    let (previous_seq, previous_hash) = match log::last_record(st)? {
        Some((r, h)) => (Some(r.seq), Some(chain::hex(&h))),
        None => (None, None),
    };
    let mut total = 0u64;
    for s in &segs {
        total = total.saturating_add(st.len(&s.file())?);
    }
    let previous_state = if total > MAX_BRIDGE_BYTES {
        format!("not checked: {} MiB is over the limit", total >> 20)
    } else {
        let mut all = Vec::with_capacity(segs.len());
        for s in &segs {
            all.push((s.file(), st.read(&s.file())?));
        }
        verify::verify_segments(&all, Mode::Directory, &Options::default()).state_words()
    };
    Ok(Link {
        previous: Some(V1_CHAIN.to_owned()),
        previous_seq,
        previous_hash,
        previous_state,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chain_names() {
        assert!(is_chain_name("log"));
        assert!(is_chain_name("log2"));
        assert!(is_chain_name("log2@0123456789abcdef"));
        for bad in [
            "log3",
            "log2@",
            "log2@0123",
            "log2@0123456789ABCDEF",
            "../log2",
        ] {
            assert!(!is_chain_name(bad), "{bad}");
        }
        assert_eq!(holder_text(b"pid 7\n\x1b[31m"), Some("pid 7[31m".into()));
        assert_eq!(holder_text(b"\x00\x01"), None);
    }
}
