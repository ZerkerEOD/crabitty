//! File access for the log and recordings: a small trait over one flat
//! directory, a real implementation and an in-memory one with failpoints
//! for the crash tests.
//!
//! In the service the directories are `log/` and `recordings/` under the
//! working directory, which the launcher sets to the plugin's data
//! directory, the one directory its sandbox may write (Landlock on Linux,
//! the AppContainer's directory on Windows). The broker's `fs` interface
//! refuses that directory (it lies inside the application's data
//! directory, spec 7.6) and has no list, remove or sync, so it cannot
//! carry the log; see the plugins spec 12.2 amendment.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// One flat directory of files.
pub trait Store: Send {
    /// File names, sorted.
    fn list(&self) -> io::Result<Vec<String>>;
    /// A whole file.
    fn read(&self, name: &str) -> io::Result<Vec<u8>>;
    /// A file's length.
    fn len(&self, name: &str) -> io::Result<u64>;
    /// At most `len` bytes of a file from `offset` (fewer at its end).
    fn read_at(&self, name: &str, offset: u64, len: u64) -> io::Result<Vec<u8>> {
        let d = self.read(name)?;
        let start = usize::try_from(offset).unwrap_or(usize::MAX).min(d.len());
        let end = start
            .saturating_add(usize::try_from(len).unwrap_or(usize::MAX))
            .min(d.len());
        Ok(d[start..end].to_vec())
    }
    /// Appends (creating the file).
    fn append(&mut self, name: &str, data: &[u8]) -> io::Result<()>;
    /// Cuts a file to `len` bytes.
    fn truncate(&mut self, name: &str, len: u64) -> io::Result<()>;
    /// Writes `data` over the file's bytes from `offset` (within the file:
    /// its length does not change).
    fn overwrite(&mut self, name: &str, offset: u64, data: &[u8]) -> io::Result<()> {
        let all = self.read(name)?;
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        let end = start.saturating_add(data.len());
        if end > all.len() {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        self.truncate(name, offset)?;
        let mut rest = data.to_vec();
        rest.extend_from_slice(&all[end..]);
        self.append(name, &rest)
    }
    /// Removes a file.
    fn remove(&mut self, name: &str) -> io::Result<()>;
    /// Makes a file's data durable.
    fn sync(&mut self, name: &str) -> io::Result<()>;
    /// Makes the directory's entries durable (new and removed files).
    fn sync_dir(&mut self) -> io::Result<()>;
}

fn check_name(name: &str) -> io::Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if ok {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::InvalidInput, "bad file name"))
    }
}

/// Creates `dir` (and missing parents) as a private folder: 0700 on Unix,
/// and tightens it when it exists with wider rights.
pub fn private_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(dir)?;
    tighten(dir)
}

/// On Unix: a folder to 0700 and a file to 0600 when any group or other
/// right is set (owner rights are left as they are). A symbolic link is
/// left alone. Elsewhere nothing.
pub fn tighten(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let m = std::fs::symlink_metadata(path)?;
        let ft = m.file_type();
        if ft.is_symlink() {
            return Ok(());
        }
        let mode = m.permissions().mode() & 0o7777;
        let want = if ft.is_dir() { 0o700 } else { 0o600 };
        if mode & 0o077 != 0 || mode & 0o7000 != 0 {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(want))?;
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// A file for appending, created 0600 on Unix.
fn open_append(path: &Path) -> io::Result<File> {
    let mut o = OpenOptions::new();
    o.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)
}

/// A real directory.
#[derive(Debug)]
pub struct DirStore {
    dir: PathBuf,
    open: Option<(String, File)>,
}

impl DirStore {
    /// Over `dir`, created when missing. On Unix the folder is private
    /// (0700) and so is every file in it (0600): existing ones are
    /// tightened here.
    pub fn new(dir: impl Into<PathBuf>) -> io::Result<Self> {
        let dir = dir.into();
        private_dir(&dir)?;
        for e in std::fs::read_dir(&dir)? {
            let e = e?;
            if e.file_type()?.is_file() {
                tighten(&e.path())?;
            }
        }
        Ok(Self { dir, open: None })
    }

    /// Over an existing `dir` (the verifier: never creates anything).
    pub fn open_existing(dir: &Path) -> io::Result<Self> {
        if !dir.is_dir() {
            return Err(io::Error::new(io::ErrorKind::NotFound, "not a directory"));
        }
        Ok(Self {
            dir: dir.to_path_buf(),
            open: None,
        })
    }

    /// The directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn file(&mut self, name: &str) -> io::Result<&mut File> {
        check_name(name)?;
        if self.open.as_ref().is_none_or(|(n, _)| n != name) {
            let f = open_append(&self.dir.join(name))?;
            self.open = Some((name.to_owned(), f));
        }
        match &mut self.open {
            Some((_, f)) => Ok(f),
            None => Err(io::Error::other("no open file")),
        }
    }
}

impl Store for DirStore {
    fn list(&self) -> io::Result<Vec<String>> {
        let mut v = Vec::new();
        for e in std::fs::read_dir(&self.dir)? {
            let e = e?;
            if e.file_type()?.is_file()
                && let Some(n) = e.file_name().to_str()
                && check_name(n).is_ok()
            {
                v.push(n.to_owned());
            }
        }
        v.sort();
        Ok(v)
    }

    fn read(&self, name: &str) -> io::Result<Vec<u8>> {
        check_name(name)?;
        std::fs::read(self.dir.join(name))
    }

    fn len(&self, name: &str) -> io::Result<u64> {
        check_name(name)?;
        Ok(std::fs::metadata(self.dir.join(name))?.len())
    }

    fn read_at(&self, name: &str, offset: u64, len: u64) -> io::Result<Vec<u8>> {
        use std::io::{Read, Seek, SeekFrom};
        check_name(name)?;
        let mut f = File::open(self.dir.join(name))?;
        let size = f.metadata()?.len();
        let len = len.min(size.saturating_sub(offset));
        f.seek(SeekFrom::Start(offset.min(size)))?;
        let mut out = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
        f.take(len).read_to_end(&mut out)?;
        Ok(out)
    }

    fn append(&mut self, name: &str, data: &[u8]) -> io::Result<()> {
        // One write call per record: a crash leaves a prefix of it at most.
        self.file(name)?.write_all(data)
    }

    fn truncate(&mut self, name: &str, len: u64) -> io::Result<()> {
        check_name(name)?;
        self.open = None;
        let f = OpenOptions::new().write(true).open(self.dir.join(name))?;
        f.set_len(len)?;
        f.sync_data()
    }

    fn overwrite(&mut self, name: &str, offset: u64, data: &[u8]) -> io::Result<()> {
        use std::io::{Seek, SeekFrom};
        check_name(name)?;
        let mut f = OpenOptions::new().write(true).open(self.dir.join(name))?;
        let size = f.metadata()?.len();
        if offset.saturating_add(data.len() as u64) > size {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        f.seek(SeekFrom::Start(offset))?;
        f.write_all(data)
    }

    fn remove(&mut self, name: &str) -> io::Result<()> {
        check_name(name)?;
        if self.open.as_ref().is_some_and(|(n, _)| n == name) {
            self.open = None;
        }
        std::fs::remove_file(self.dir.join(name))
    }

    fn sync(&mut self, name: &str) -> io::Result<()> {
        self.file(name)?.sync_data()
    }

    fn sync_dir(&mut self) -> io::Result<()> {
        #[cfg(unix)]
        {
            File::open(&self.dir)?.sync_all()
        }
        #[cfg(not(unix))]
        {
            // Windows cannot open a directory for flushing without
            // backup semantics; NTFS journals the entries.
            Ok(())
        }
    }
}

/// When an in-memory store fails (the crash tests).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Failpoint {
    /// Total bytes appended before the "crash": the append that crosses it
    /// writes only the bytes up to it and fails; every later call fails.
    pub after_bytes: Option<u64>,
    /// Appended bytes not yet synced are lost at the crash
    /// ([`MemStore::crash`]).
    pub lose_unsynced: bool,
    /// Only the crossing append fails (disk full): the store keeps
    /// working afterwards.
    pub transient: bool,
}

#[derive(Debug, Default)]
struct MemInner {
    files: BTreeMap<String, Vec<u8>>,
    synced: BTreeMap<String, usize>,
    written: u64,
    fail: Failpoint,
    dead: bool,
    syncs: u64,
}

/// Files in memory, shared between clones (so a test can "restart" the
/// writer over the files a crashed one left).
#[derive(Clone, Debug, Default)]
pub struct MemStore(Arc<Mutex<MemInner>>);

impl MemStore {
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }

    fn with<T>(&self, f: impl FnOnce(&mut MemInner) -> T) -> T {
        let mut g = self.0.lock().unwrap_or_else(|p| p.into_inner());
        f(&mut g)
    }

    /// Arms a failpoint.
    pub fn set_failpoint(&self, fp: Failpoint) {
        self.with(|m| {
            m.fail = fp;
            m.written = 0;
        });
    }

    /// Simulates the process dying (and, with `lose_unsynced`, the machine:
    /// unsynced data is lost); afterwards the store works again for the
    /// next writer.
    pub fn crash(&self) {
        self.with(|m| {
            if m.fail.lose_unsynced {
                let synced = m.synced.clone();
                for (n, data) in m.files.iter_mut() {
                    data.truncate(synced.get(n).copied().unwrap_or(0));
                }
            }
            m.dead = false;
            m.fail = Failpoint::default();
        });
    }

    /// Whether the failpoint fired.
    pub fn dead(&self) -> bool {
        self.with(|m| m.dead)
    }

    /// Number of syncs so far.
    pub fn syncs(&self) -> u64 {
        self.with(|m| m.syncs)
    }

    /// Replaces a file's content (tamper tests).
    pub fn put(&self, name: &str, data: Vec<u8>) {
        self.with(|m| {
            m.synced.insert(name.to_owned(), data.len());
            m.files.insert(name.to_owned(), data);
        });
    }

    fn alive(m: &MemInner) -> io::Result<()> {
        if m.dead {
            Err(io::Error::other("failpoint: crashed"))
        } else {
            Ok(())
        }
    }
}

impl Store for MemStore {
    fn list(&self) -> io::Result<Vec<String>> {
        self.with(|m| {
            Self::alive(m)?;
            Ok(m.files.keys().cloned().collect())
        })
    }

    fn read(&self, name: &str) -> io::Result<Vec<u8>> {
        self.with(|m| {
            Self::alive(m)?;
            m.files
                .get(name)
                .cloned()
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
        })
    }

    fn len(&self, name: &str) -> io::Result<u64> {
        self.read(name).map(|d| d.len() as u64)
    }

    fn append(&mut self, name: &str, data: &[u8]) -> io::Result<()> {
        check_name(name)?;
        self.with(|m| {
            Self::alive(m)?;
            let mut take = data.len();
            if let Some(limit) = m.fail.after_bytes {
                let left = limit.saturating_sub(m.written) as usize;
                if left < take {
                    take = left;
                    m.dead = true;
                }
            }
            m.written += take as u64;
            m.files
                .entry(name.to_owned())
                .or_default()
                .extend_from_slice(&data[..take]);
            if m.dead && m.fail.transient {
                m.dead = false;
                m.fail = Failpoint::default();
                return Err(io::Error::other("failpoint: write failed"));
            }
            if m.dead {
                Err(io::Error::other("failpoint: crashed mid-write"))
            } else {
                Ok(())
            }
        })
    }

    fn truncate(&mut self, name: &str, len: u64) -> io::Result<()> {
        self.with(|m| {
            Self::alive(m)?;
            let f = m
                .files
                .get_mut(name)
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
            f.truncate(len as usize);
            let l = f.len();
            m.synced.insert(name.to_owned(), l);
            Ok(())
        })
    }

    fn remove(&mut self, name: &str) -> io::Result<()> {
        self.with(|m| {
            Self::alive(m)?;
            m.synced.remove(name);
            m.files
                .remove(name)
                .map(|_| ())
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
        })
    }

    fn sync(&mut self, name: &str) -> io::Result<()> {
        self.with(|m| {
            Self::alive(m)?;
            m.syncs += 1;
            let l = m.files.get(name).map_or(0, Vec::len);
            m.synced.insert(name.to_owned(), l);
            Ok(())
        })
    }

    fn sync_dir(&mut self) -> io::Result<()> {
        self.with(|m| Self::alive(m))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_confined() {
        let mut s = MemStore::new();
        for bad in ["", "../x", "a/b", ".hidden", "a\\b", "a b"] {
            assert!(s.append(bad, b"x").is_err(), "{bad}");
        }
        let dir = std::env::temp_dir().join(format!("audit-store-{}", std::process::id()));
        let mut d = DirStore::new(&dir).unwrap();
        assert!(d.append("../escape", b"x").is_err());
        d.append("a.jsonl", b"one\n").unwrap();
        d.append("a.jsonl", b"two\n").unwrap();
        d.sync("a.jsonl").unwrap();
        d.sync_dir().unwrap();
        assert_eq!(d.read("a.jsonl").unwrap(), b"one\ntwo\n");
        d.truncate("a.jsonl", 4).unwrap();
        d.append("a.jsonl", b"three\n").unwrap();
        assert_eq!(d.read("a.jsonl").unwrap(), b"one\nthree\n");
        assert_eq!(d.list().unwrap(), vec!["a.jsonl".to_owned()]);
        d.remove("a.jsonl").unwrap();
        assert!(d.list().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failpoint_tears_a_write() {
        let mut s = MemStore::new();
        s.set_failpoint(Failpoint {
            after_bytes: Some(5),
            ..Failpoint::default()
        });
        s.append("f", b"abc").unwrap();
        assert!(s.append("f", b"defg").is_err());
        assert!(s.dead());
        assert!(s.read("f").is_err());
        s.crash();
        assert_eq!(s.read("f").unwrap(), b"abcde");
    }
}
