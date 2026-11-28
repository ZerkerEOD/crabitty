//! The output store (FORMAT.md section 9): output files of frames, the
//! spool of running commands, rotation, and what budget and age retention
//! remove. Records are written by the recorder; this module only keeps
//! files.
//!
//! ```text
//! out/out-<index>-<day>.bin               frames (a new file at 64 MiB or a new UTC day)
//! out/spool/<run>-<pane>-<capture>.part   a running command's redacted output
//! out@<run>/…                             the same for a secondary instance
//! ```

use std::io;

use crate::clock;
use crate::frames::{self, FILE_HEADER};
use crate::okey::OutputKey;
use crate::store::Store;

/// The primary instance's output folder.
pub const OUT: &str = "out";
/// The spool folder inside an output folder.
pub const SPOOL: &str = "spool";
/// An output file is closed before it would grow past this.
pub const FILE_MAX: u64 = 64 << 20;
/// Bytes of one spool chunk at most (a batch of redacted output).
pub const MAX_CHUNK: usize = frames::MAX_PLAIN;
/// Bytes of a spool file read back at most.
pub const MAX_SPOOL: u64 = frames::MAX_PLAIN as u64 + (1 << 20);
/// Bytes of a spool's first chunk (what the command was) at most.
pub const MAX_META: usize = 32 * 1024;
/// Spool chunk flag: sealed.
const SEALED: u8 = 1;
/// Spool chunk flag: the first chunk, what the command was.
const META: u8 = 2;

/// The output folder of the chain folder `chain`: `out` for the main
/// chain, `out@<run>` for a secondary instance's `log2@<run>`.
pub fn folder_for(chain: &str) -> String {
    match chain.strip_prefix("log2@") {
        Some(run) => format!("{OUT}@{run}"),
        None => OUT.to_owned(),
    }
}

/// Whether `name` is an output folder's name.
pub fn is_out_folder(name: &str) -> bool {
    name == OUT
        || name
            .strip_prefix("out@")
            .is_some_and(crate::runinfo::is_run_id)
}

/// An output file name's parts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct OutName {
    /// Index, from 0.
    pub index: u64,
    /// UTC day number.
    pub day: u64,
}

impl OutName {
    /// `out-<index>-<YYYYMMDD>.bin`.
    pub fn file(&self) -> String {
        format!("out-{:010}-{}.bin", self.index, clock::yyyymmdd(self.day))
    }

    /// Parses a file name.
    pub fn parse(name: &str) -> Option<Self> {
        let rest = name.strip_prefix("out-")?.strip_suffix(".bin")?;
        let (i, d) = rest.split_once('-')?;
        if i.len() != 10 || !i.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        Some(Self {
            index: i.parse().ok()?,
            day: clock::parse_yyyymmdd(d)?,
        })
    }
}

/// The output files of a folder, oldest first, with their sizes.
pub fn files(store: &dyn Store) -> io::Result<Vec<(OutName, u64)>> {
    let mut v = Vec::new();
    for n in store.list()? {
        if let Some(o) = OutName::parse(&n) {
            v.push((o, store.len(&n)?));
        }
    }
    v.sort();
    Ok(v)
}

/// Where a frame went.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Written {
    /// The file.
    pub file: String,
    /// Where the frame starts.
    pub offset: u64,
    /// Its bytes in the file.
    pub stored: u64,
    /// Its id (32 hex digits).
    pub frame: String,
    /// `out_hash` (64 hex digits).
    pub hash: String,
    /// A new file was started for it.
    pub new_file: bool,
}

/// Whole files retention removes, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    /// The files, oldest first.
    pub files: Vec<String>,
    /// Their bytes.
    pub bytes: u64,
    /// `budget` or `age`.
    pub reason: &'static str,
}

/// A spool file's name for a command or slice.
pub fn spool_name(run: &str, pane: u64, capture: u64) -> String {
    format!("{run}-{pane}-{capture}.part")
}

/// What a spool file held.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Spooled {
    /// Its first chunk (what the command was), when readable.
    pub meta: Option<Vec<u8>>,
    /// The events of the chunks that could be read, in order.
    pub events: Vec<u8>,
    /// Chunks that could not be read (torn, or sealed with a key not held):
    /// reading stopped at the first.
    pub unreadable: bool,
}

/// An output folder and its spool.
pub struct OutStore {
    files: Box<dyn Store>,
    spool: Box<dyn Store>,
    chain_id: String,
    cur: Option<(OutName, u64)>,
    used: u64,
}

impl std::fmt::Debug for OutStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutStore")
            .field("cur", &self.cur)
            .field("used", &self.used)
            .finish_non_exhaustive()
    }
}

impl OutStore {
    /// Over `files` (the output folder) and `spool` (its spool folder),
    /// for the chain `chain_id` (16 hex digits).
    pub fn open(files: Box<dyn Store>, spool: Box<dyn Store>, chain_id: &str) -> io::Result<Self> {
        let mut s = Self {
            files,
            spool,
            chain_id: chain_id.to_owned(),
            cur: None,
            used: 0,
        };
        s.recount()?;
        Ok(s)
    }

    /// The chain id written into new files' headers.
    pub fn chain_id(&self) -> &str {
        &self.chain_id
    }

    /// The output files (reading frames).
    pub fn files_store(&self) -> &dyn Store {
        self.files.as_ref()
    }

    /// Counts the folder again (files and spool).
    pub fn recount(&mut self) -> io::Result<()> {
        let fs = files(self.files.as_ref())?;
        self.cur = fs.last().copied();
        let mut used: u64 = fs.iter().map(|(_, n)| *n).sum();
        for n in self.spool.list()? {
            used = used.saturating_add(self.spool.len(&n).unwrap_or(0));
        }
        self.used = used;
        Ok(())
    }

    /// Bytes of the files and the spool.
    pub fn used(&self) -> u64 {
        self.used
    }

    /// The file new frames go to, and its length.
    pub fn current(&self) -> Option<(OutName, u64)> {
        self.cur
    }

    /// Writes one frame of `plain` events, synced before this returns: a
    /// record may name it then. A failed write leaves the file as it was.
    pub fn write_frame(
        &mut self,
        plain: &[u8],
        key: Option<&OutputKey>,
        now_ms: u64,
    ) -> io::Result<Written> {
        let id = frames::new_id()?;
        let (bytes, hash) = frames::build_frame(&id, plain, &self.chain_id, key)?;
        let today = clock::day_of(now_ms);
        let mut new_file = false;
        let (name, len) = match self.cur {
            Some((n, len))
                if n.day == today
                    && (len <= FILE_HEADER as u64 || len + bytes.len() as u64 <= FILE_MAX) =>
            {
                (n, len)
            }
            other => {
                let n = OutName {
                    index: other.map_or(0, |(n, _)| n.index + 1),
                    day: today,
                };
                let f = n.file();
                if let Err(e) = self.files.append(&f, &frames::file_header(&self.chain_id)) {
                    let _ = self.files.remove(&f);
                    return Err(e);
                }
                new_file = true;
                self.cur = Some((n, FILE_HEADER as u64));
                self.used = self.used.saturating_add(FILE_HEADER as u64);
                (n, FILE_HEADER as u64)
            }
        };
        let f = name.file();
        if let Err(e) = self.files.append(&f, &bytes) {
            let _ = self.files.truncate(&f, len);
            return Err(e);
        }
        if let Err(e) = self.files.sync(&f) {
            let _ = self.files.truncate(&f, len);
            return Err(e);
        }
        if new_file {
            self.files.sync_dir()?;
        }
        let stored = bytes.len() as u64;
        self.cur = Some((name, len + stored));
        self.used = self.used.saturating_add(stored);
        Ok(Written {
            file: f,
            offset: len,
            stored,
            frame: frames::hex(&id),
            hash: frames::hex(&hash),
            new_file,
        })
    }

    /// Cuts `file` back to `len` bytes (an unnamed frame at its end, or a
    /// frame whose record could not be written); never below its header.
    pub fn cut_back(&mut self, file: &str, len: u64) -> io::Result<()> {
        let len = len.max(FILE_HEADER as u64);
        let now = self.files.len(file)?;
        if now <= len {
            return Ok(());
        }
        self.files.truncate(file, len)?;
        self.recount()
    }

    /// What retention removes now, if anything: first the files older
    /// than `days` (`age`), else the oldest files while the folder is over
    /// `budget` bytes (`budget`), never the file frames go to.
    pub fn plan(&self, budget: u64, days: u64, now_ms: u64) -> io::Result<Option<Plan>> {
        let fs = files(self.files.as_ref())?;
        let today = clock::day_of(now_ms);
        let newest = fs.last().map(|(n, _)| *n);
        let pick = |pred: &dyn Fn(&OutName, u64) -> bool, reason| {
            let mut v = Vec::new();
            let mut bytes = 0u64;
            for (n, len) in &fs {
                if !pred(n, bytes) {
                    break;
                }
                v.push(n.file());
                bytes += len;
            }
            (!v.is_empty()).then_some(Plan {
                files: v,
                bytes,
                reason,
            })
        };
        // Age: any file whose day is past, the newest too (no frame is
        // written into it before the day changes anyway).
        if let Some(p) = pick(&|n, _| n.day + days.max(1) < today, "age") {
            return Ok(Some(p));
        }
        let used = self.used;
        Ok(pick(
            &|n, removed| Some(*n) != newest && used.saturating_sub(removed) > budget,
            "budget",
        ))
    }

    /// Removes whole files (after their `output-retention` record was
    /// synced).
    pub fn remove(&mut self, names: &[String]) -> io::Result<()> {
        for n in names {
            match self.files.remove(n) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        self.files.sync_dir()?;
        self.recount()
    }

    /// Appends one chunk to spool file `name`: chunk number `n` (0 is the
    /// first chunk, `meta`), sealed with `key` when given.
    pub fn spool_append(
        &mut self,
        name: &str,
        n: u32,
        plain: &[u8],
        meta: bool,
        key: Option<&OutputKey>,
    ) -> io::Result<()> {
        let (flag, payload) = match key {
            Some(k) => {
                let s = k.seal_spool(name, n, plain);
                if s.is_empty() {
                    return Err(io::Error::other("the output could not be sealed"));
                }
                (SEALED, s)
            }
            None => (0, plain.to_vec()),
        };
        let flag = flag | if meta { META } else { 0 };
        let mut c = Vec::with_capacity(5 + payload.len());
        c.extend_from_slice(&((1 + payload.len()) as u32).to_le_bytes());
        c.push(flag);
        c.extend_from_slice(&payload);
        let before = self.spool.len(name).unwrap_or(0);
        if let Err(e) = self.spool.append(name, &c) {
            let _ = self.spool.truncate(name, before);
            return Err(e);
        }
        self.used = self.used.saturating_add(c.len() as u64);
        Ok(())
    }

    /// Reads spool file `name` (bounded), opening sealed chunks with `key`.
    pub fn spool_read(&self, name: &str, key: Option<&OutputKey>) -> io::Result<Spooled> {
        let data = self.spool.read_at(name, 0, MAX_SPOOL)?;
        let mut out = Spooled::default();
        let mut at = 0usize;
        let mut n = 0u32;
        while at < data.len() {
            let Some(len) = data
                .get(at..at + 4)
                .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]) as usize)
            else {
                out.unreadable = true;
                break;
            };
            if len == 0 || len > MAX_CHUNK + 64 || at + 4 + len > data.len() {
                out.unreadable = true;
                break;
            }
            let flag = data[at + 4];
            let payload = &data[at + 5..at + 4 + len];
            let plain = if flag & SEALED != 0 {
                match key.and_then(|k| k.open_spool(name, n, payload)) {
                    Some(p) => p,
                    None => {
                        out.unreadable = true;
                        break;
                    }
                }
            } else {
                payload.to_vec()
            };
            if flag & META != 0 {
                if n == 0 && plain.len() <= MAX_META {
                    out.meta = Some(plain);
                }
            } else if out.events.len() + plain.len() <= frames::MAX_PLAIN {
                out.events.extend_from_slice(&plain);
            } else {
                out.unreadable = true;
                break;
            }
            at += 4 + len;
            n += 1;
        }
        Ok(out)
    }

    /// Removes spool file `name`.
    pub fn spool_remove(&mut self, name: &str) -> io::Result<()> {
        let len = self.spool.len(name).unwrap_or(0);
        match self.spool.remove(name) {
            Ok(()) => {
                self.used = self.used.saturating_sub(len);
                Ok(())
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// The spool files left (a crash).
    pub fn spools(&self) -> io::Result<Vec<String>> {
        Ok(self
            .spool
            .list()?
            .into_iter()
            .filter(|n| n.ends_with(".part"))
            .collect())
    }
}

/// When the output file `file` was removed: the time of the oldest
/// `output-retention` record of the chain in `log` whose `through_file` is
/// that file or a later one and whose `folder` is `folder` (`None`: the
/// chain's own output folder; `Some("out@<run>")`: an ended secondary's,
/// named in the main chain). Reads at most 256 MiB of the chain, newest
/// segments first.
pub fn removed_on(log: &dyn Store, folder: Option<&str>, file: &str) -> io::Result<Option<u64>> {
    let Some(want) = OutName::parse(file) else {
        return Ok(None);
    };
    let mut found = None;
    let mut read = 0u64;
    for s in crate::log::segments(log)?.iter().rev() {
        let data = log.read(&s.file())?;
        read += data.len() as u64;
        for l in data.split(|&b| b == b'\n') {
            if let Ok(r) = crate::record::parse_line(l)
                && r.kind == "output-retention"
                && r.str("folder") == folder
                && r.str("through_file")
                    .and_then(OutName::parse)
                    .is_some_and(|t| t.index >= want.index)
                && found.is_none_or(|t| r.t < t)
            {
                found = Some(r.t);
            }
        }
        if read > 256 << 20 {
            break;
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MemStore;

    #[test]
    fn names() {
        let n = OutName {
            index: 3,
            day: 20_773,
        };
        assert_eq!(n.file(), "out-0000000003-20261116.bin");
        assert_eq!(OutName::parse(&n.file()), Some(n));
        assert_eq!(OutName::parse("out-3-20261116.bin"), None);
        assert_eq!(folder_for("log2"), "out");
        assert_eq!(folder_for("log2@0123456789abcdef"), "out@0123456789abcdef");
        assert!(is_out_folder("out@0123456789abcdef"));
        assert!(!is_out_folder("out@x"));
    }

    #[test]
    fn spool_round_trip_and_a_torn_end() {
        let sp = MemStore::new();
        let mut s = OutStore::open(
            Box::new(MemStore::new()),
            Box::new(sp.clone()),
            "0123456789abcdef",
        )
        .unwrap();
        let k = OutputKey::from_bytes([3; 32]);
        s.spool_append("a.part", 0, b"meta", true, Some(&k))
            .unwrap();
        s.spool_append("a.part", 1, b"one", false, Some(&k))
            .unwrap();
        s.spool_append("a.part", 2, b"two", false, Some(&k))
            .unwrap();
        let r = s.spool_read("a.part", Some(&k)).unwrap();
        assert_eq!(
            (r.meta.as_deref(), r.events.as_slice(), r.unreadable),
            (Some(&b"meta"[..]), &b"onetwo"[..], false)
        );
        let r = s.spool_read("a.part", None).unwrap();
        assert!(r.unreadable && r.events.is_empty());
        let mut d = sp.read("a.part").unwrap();
        d.pop();
        sp.put("a.part", d);
        let r = s.spool_read("a.part", Some(&k)).unwrap();
        assert_eq!((r.events.as_slice(), r.unreadable), (&b"one"[..], true));
    }
}
