//! Fallback faces remembered across runs (daily-driver spec 14.3).
//!
//! Finding a fallback face costs a search on every start: the full
//! discovery for scripts, a search by code point for icons in the Private
//! Use Area. Until it finishes the cluster draws nothing, so a shell that
//! prints icons in its first prompt would show blank cells for a moment on
//! every start. The faces that drew such clusters are therefore written to
//! a small file in the user's cache directory, and the next start loads
//! them on a background thread right after the first frame, usually before
//! the shell prints its first prompt.
//!
//! The file is a cache, never configuration, and its content is untrusted:
//!
//! - Text, one record per line; anything that does not parse is skipped,
//!   and a file larger than [`MAX_BYTES`] is ignored.
//! - The whole file is ignored when its format line or the configured font
//!   families differ from the current ones.
//! - A face is opened only when its file still has the recorded size and
//!   modification time and (Linux) fontconfig still lists that file as a
//!   font; at most [`MAX_FACES`] faces, and a face must still map one of
//!   its code points.
//! - Written atomically (temporary file created exclusively, mode 0600,
//!   then renamed), at most [`MAX_ENTRIES`] code points, newest first.
//!
//! Format:
//!
//! ```text
//! font-fallback 1
//! families <hex>,<hex>
//! <code point hex> <face index> <file size> <mtime ns> <path hex>
//! ```
//!
//! Family names and paths are hex-encoded bytes (paths as the platform's
//! raw bytes), so no value can break the line structure.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use crate::FaceRecord;
use crate::face::file_stamp;
use crate::loaded::{Face, is_default_ignorable};
use crate::resolve::Location;

/// The first line; a new format gets a new number.
const FORMAT_LINE: &str = "font-fallback 1";
/// Code points kept at most.
pub(crate) const MAX_ENTRIES: usize = 1024;
/// A larger file is ignored (1,024 records of long paths fit easily).
const MAX_BYTES: u64 = 512 * 1024;
/// Faces loaded from the file at most (they count against the window's
/// extra fallback faces).
#[cfg_attr(
    not(all(
        any(target_os = "linux", target_os = "freebsd"),
        not(target_env = "ohos")
    )),
    allow(dead_code)
)]
pub(crate) const MAX_FACES: usize = 8;

/// One remembered code point and the face that drew it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) c: char,
    pub(crate) path: PathBuf,
    pub(crate) index: u32,
    pub(crate) len: u64,
    pub(crate) mtime_ns: i128,
}

impl Entry {
    pub(crate) fn of(c: char, record: &FaceRecord) -> Self {
        Self {
            c,
            path: record.path.clone(),
            index: record.index,
            len: record.len,
            mtime_ns: record.mtime_ns,
        }
    }

    #[cfg_attr(
        not(all(
            any(target_os = "linux", target_os = "freebsd"),
            not(target_env = "ohos")
        )),
        allow(dead_code)
    )]
    fn location(&self) -> Location {
        (self.path.clone(), self.index)
    }

    fn is_current(&self) -> bool {
        file_stamp(&self.path).is_ok_and(|s| s == (self.len, self.mtime_ns))
    }
}

/// Code points that fallback faces drew since the last call of
/// [`FontSystem::take_learned_fallbacks`](crate::FontSystem::take_learned_fallbacks),
/// to remember for the next start.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LearnedFallbacks {
    pub(crate) families: Vec<String>,
    pub(crate) entries: Vec<Entry>,
}

impl LearnedFallbacks {
    /// Code points learned.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Nothing learned.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Merges these code points into the file at `path` (newest first;
    /// records of other families, of another format, or of files that
    /// changed are dropped) and writes it atomically. Blocking: call it
    /// off the UI thread ([`store_in_background`](Self::store_in_background)).
    pub fn store(&self, path: &Path) -> std::io::Result<()> {
        let mut entries: Vec<Entry> = Vec::new();
        for e in &self.entries {
            if !entries.iter().any(|x| x.c == e.c) {
                entries.push(e.clone());
            }
        }
        for e in load(path, &self.families) {
            if entries.len() >= MAX_ENTRIES {
                break;
            }
            if !entries.iter().any(|x| x.c == e.c) && e.is_current() {
                entries.push(e);
            }
        }
        entries.truncate(MAX_ENTRIES);
        write_atomic(path, encode(&self.families, &entries).as_bytes())
    }

    /// [`store`](Self::store) on a thread of its own; errors are ignored
    /// (the file is only a cache). Does nothing on platforms where the
    /// file is not read ([`SUPPORTED`]).
    pub fn store_in_background(self, path: PathBuf) {
        if !SUPPORTED || self.is_empty() {
            return;
        }
        let _ = std::thread::Builder::new()
            .name("font-fallback-store".into())
            .spawn(move || {
                let _ = self.store(&path);
            });
    }
}

/// Whether remembered faces are loaded on this platform (fontconfig
/// confirms that a remembered file is still an installed font).
pub(crate) const SUPPORTED: bool = cfg!(all(
    any(target_os = "linux", target_os = "freebsd"),
    not(target_env = "ohos")
));

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

#[cfg(unix)]
fn path_bytes(path: &Path) -> Option<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt;
    Some(path.as_os_str().as_bytes().to_vec())
}

#[cfg(not(unix))]
fn path_bytes(path: &Path) -> Option<Vec<u8>> {
    path.to_str().map(|s| s.as_bytes().to_vec())
}

#[cfg(unix)]
fn path_from(bytes: Vec<u8>) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    Some(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
}

#[cfg(not(unix))]
fn path_from(bytes: Vec<u8>) -> Option<PathBuf> {
    String::from_utf8(bytes).ok().map(PathBuf::from)
}

fn families_line(families: &[String]) -> String {
    let list: Vec<String> = families.iter().map(|f| hex(f.as_bytes())).collect();
    format!("families {}", list.join(","))
}

/// The file's text for `entries` remembered under `families`.
pub(crate) fn encode(families: &[String], entries: &[Entry]) -> String {
    let mut out = format!("{FORMAT_LINE}\n{}\n", families_line(families));
    for e in entries.iter().take(MAX_ENTRIES) {
        let Some(path) = path_bytes(&e.path) else {
            continue;
        };
        out.push_str(&format!(
            "{:x} {} {} {} {}\n",
            u32::from(e.c),
            e.index,
            e.len,
            e.mtime_ns,
            hex(&path)
        ));
    }
    out
}

/// The records of a file's bytes that belong to `families`: none when the
/// format or the families differ; lines that do not parse are skipped;
/// one record per code point (the first), at most [`MAX_ENTRIES`].
pub(crate) fn parse(bytes: &[u8], families: &[String]) -> Vec<Entry> {
    let mut lines = bytes.split(|b| *b == b'\n');
    if lines.next() != Some(FORMAT_LINE.as_bytes())
        || lines.next() != Some(families_line(families).as_bytes())
    {
        return Vec::new();
    }
    let mut out: Vec<Entry> = Vec::new();
    for line in lines {
        if out.len() >= MAX_ENTRIES {
            break;
        }
        let Some(e) = std::str::from_utf8(line).ok().and_then(parse_line) else {
            continue;
        };
        if !out.iter().any(|x| x.c == e.c) {
            out.push(e);
        }
    }
    out
}

fn parse_line(line: &str) -> Option<Entry> {
    let mut f = line.split(' ');
    let (cp, index, len, mtime, path) = (f.next()?, f.next()?, f.next()?, f.next()?, f.next()?);
    if f.next().is_some() || cp.len() > 6 {
        return None;
    }
    let c = char::from_u32(u32::from_str_radix(cp, 16).ok()?)?;
    let index: u32 = index.parse().ok()?;
    let path = path_from(unhex(path)?)?;
    if is_default_ignorable(c) || index > 0xFFFF || !path.is_absolute() {
        return None;
    }
    Some(Entry {
        c,
        path,
        index,
        len: len.parse().ok()?,
        mtime_ns: mtime.parse().ok()?,
    })
}

/// The records in the file at `path` for `families`; empty when it is
/// missing, not a regular file, too large or of another format.
pub(crate) fn load(path: &Path, families: &[String]) -> Vec<Entry> {
    // Checked before opening: opening a FIFO for reading would block.
    if !std::fs::metadata(path).is_ok_and(|m| m.is_file()) {
        return Vec::new();
    }
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return Vec::new();
    }
    let mut bytes = Vec::new();
    if file.take(MAX_BYTES + 1).read_to_end(&mut bytes).is_err() || bytes.len() as u64 > MAX_BYTES {
        return Vec::new();
    }
    parse(&bytes, families)
}

/// Writes `bytes` to `path` atomically: a temporary file in the same
/// directory, created exclusively with mode 0600 (an existing file or
/// symlink of that name is never followed), then renamed over `path`.
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::other("cache path has no directory"))?;
    std::fs::create_dir_all(dir)?;
    let name = path
        .file_name()
        .ok_or_else(|| std::io::Error::other("cache path has no file name"))?;
    let mut tmp_name = name.to_os_string();
    tmp_name.push(format!(
        ".tmp{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let tmp = dir.join(tmp_name);
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut f = options.open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// The faces remembered in the file at `path` for `families`, opened:
/// see the module documentation for the checks. Runs on a discovery
/// thread.
pub(crate) fn remembered(path: &Path, families: &[String]) -> Vec<(FaceRecord, Face)> {
    #[cfg(all(
        any(target_os = "linux", target_os = "freebsd"),
        not(target_env = "ohos")
    ))]
    {
        remembered_with(path, families, crate::sys::fontconfig::lists_files)
    }
    #[cfg(not(all(
        any(target_os = "linux", target_os = "freebsd"),
        not(target_env = "ohos")
    )))]
    {
        let _ = (path, families);
        Vec::new()
    }
}

/// [`remembered`] with the check that a file is an installed font passed
/// in (`listed`: one answer per path).
#[cfg_attr(
    not(all(
        any(target_os = "linux", target_os = "freebsd"),
        not(target_env = "ohos")
    )),
    allow(dead_code)
)]
pub(crate) fn remembered_with(
    path: &Path,
    families: &[String],
    listed: impl FnOnce(&[PathBuf]) -> Vec<bool>,
) -> Vec<(FaceRecord, Face)> {
    // Distinct faces, newest first, each with its code points.
    let mut faces: Vec<(Entry, Vec<char>)> = Vec::new();
    for e in load(path, families) {
        let same =
            |f: &Entry| f.location() == e.location() && (f.len, f.mtime_ns) == (e.len, e.mtime_ns);
        match faces.iter_mut().find(|(f, _)| same(f)) {
            Some((_, chars)) => chars.push(e.c),
            None => faces.push((e.clone(), vec![e.c])),
        }
    }
    // Only the group with the file's current stamp survives, so each
    // location is opened once.
    faces.retain(|(e, _)| e.is_current());
    faces.truncate(MAX_FACES);
    let paths: Vec<PathBuf> = faces.iter().map(|(e, _)| e.path.clone()).collect();
    let listed = listed(&paths);
    let mut out = Vec::new();
    for ((e, chars), ok) in faces.into_iter().zip(listed) {
        if !ok {
            continue;
        }
        let Ok(record) = FaceRecord::from_path(&e.path, e.index, "") else {
            continue;
        };
        if (record.len, record.mtime_ns) != (e.len, e.mtime_ns) {
            continue;
        }
        let Ok(face) = Face::open(&e.path, e.index) else {
            continue;
        };
        if chars.iter().any(|c| face.glyph(*c).is_some()) {
            out.push((record, face));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn font(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("testdata/fonts")
            .join(name)
    }

    fn entry(c: char, name: &str) -> Entry {
        let record = FaceRecord::from_path(font(name), 0, "").unwrap();
        Entry::of(c, &record)
    }

    fn families() -> Vec<String> {
        vec!["Test Mono".into(), "Odd,\nName".into()]
    }

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "text-remember-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn all_listed(paths: &[PathBuf]) -> Vec<bool> {
        vec![true; paths.len()]
    }

    #[test]
    fn round_trip() {
        let entries = vec![
            entry('\u{F0E7}', "TestSymbols-Regular.ttf"),
            entry('α', "TestFallback-Regular.ttf"),
            entry('\u{F0001}', "TestSymbols-Regular.ttf"),
        ];
        let text = encode(&families(), &entries);
        assert_eq!(parse(text.as_bytes(), &families()), entries);
        // Another family list, or another format, drops everything.
        assert!(parse(text.as_bytes(), &["Test Mono".into()]).is_empty());
        assert!(parse(&text.as_bytes()[1..], &families()).is_empty());
    }

    #[test]
    fn store_merges_newest_first_and_writes_privately() {
        let d = dir("store");
        let path = d.join("cache");
        let first = LearnedFallbacks {
            families: families(),
            entries: vec![entry('α', "TestFallback-Regular.ttf")],
        };
        first.store(&path).unwrap();
        let second = LearnedFallbacks {
            families: families(),
            entries: vec![
                entry('\u{F0E7}', "TestSymbols-Regular.ttf"),
                entry('α', "TestSymbols-Regular.ttf"),
            ],
        };
        second.store(&path).unwrap();
        let got = load(&path, &families());
        assert_eq!(got, second.entries, "the newer record of α wins");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // No temporary file is left behind.
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 1);
        // Changed families: the old records are dropped on the next write.
        LearnedFallbacks {
            families: vec!["Other".into()],
            entries: vec![entry('β', "TestFallback-Regular.ttf")],
        }
        .store(&path)
        .unwrap();
        assert!(load(&path, &families()).is_empty());
        assert_eq!(load(&path, &["Other".into()]).len(), 1);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_store_is_bounded() {
        let d = dir("bound");
        let path = d.join("cache");
        let e = entry('a', "TestSymbols-Regular.ttf");
        let entries: Vec<Entry> = (0..(MAX_ENTRIES as u32 + 100))
            .map(|i| Entry {
                c: char::from_u32(0xE000 + i).unwrap(),
                ..e.clone()
            })
            .collect();
        LearnedFallbacks {
            families: families(),
            entries,
        }
        .store(&path)
        .unwrap();
        assert_eq!(load(&path, &families()).len(), MAX_ENTRIES);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn garbage_is_ignored() {
        let header = format!("{FORMAT_LINE}\n{}\n", families_line(&families()));
        let good = encode(&families(), &[entry('α', "TestFallback-Regular.ttf")]);
        let good_line = good.lines().nth(2).unwrap().to_owned();
        let bad_lines = [
            "",
            "zz 0 1 2 2f",
            "110000 0 1 2 2f",
            "d800 0 1 2 2f",
            "fe0f 0 1 2 2f",
            "1234567 0 1 2 2f",
            "41 70000 1 2 2f",
            "41 0 -1 2 2f",
            "41 0 1 x 2f",
            "41 0 1 2 2",
            "41 0 1 2 zz",
            "41 0 1 2 616263",
            "41 0 1 2 2f 2f",
            "41  0 1 2 2f",
            "\u{FFFD}\u{0}",
        ];
        let mut text = header.clone();
        for l in bad_lines {
            text.push_str(l);
            text.push('\n');
        }
        text.push_str(&good_line);
        text.push('\n');
        let mut bytes = text.into_bytes();
        bytes.extend_from_slice(&[0xFF, 0xFE, b'\n', 0x00]);
        let got = parse(&bytes, &families());
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].c, 'α');
        // Pseudo-random bytes after a valid header and on their own never
        // panic.
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        for round in 0..200 {
            let mut junk = if round % 2 == 0 {
                header.clone().into_bytes()
            } else {
                Vec::new()
            };
            for _ in 0..(round * 7) {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                junk.push(b"0123456789abcdef \n/-x"[(x % 21) as usize]);
            }
            let _ = parse(&junk, &families());
        }
    }

    #[test]
    fn remembered_faces_are_checked_before_opening() {
        let d = dir("faces");
        let path = d.join("cache");
        let symbols = entry('\u{F0E7}', "TestSymbols-Regular.ttf");
        let fallback = entry('α', "TestFallback-Regular.ttf");
        // A record whose file changed since (another size).
        let stale = Entry {
            c: 'β',
            len: fallback.len + 1,
            ..fallback.clone()
        };
        // A face that does not map its code point.
        let wrong = entry('\u{E999}', "TestMono-Bold.ttf");
        LearnedFallbacks {
            families: families(),
            entries: vec![symbols.clone(), stale, wrong, fallback.clone()],
        }
        .store(&path)
        .unwrap();
        let faces = remembered_with(&path, &families(), all_listed);
        let paths: Vec<_> = faces.iter().map(|(r, _)| r.path.clone()).collect();
        assert_eq!(paths, vec![symbols.path.clone(), fallback.path.clone()]);
        // Not listed as an installed font: not opened.
        assert!(remembered_with(&path, &families(), |p| vec![false; p.len()]).is_empty());
        // Other families: nothing.
        assert!(remembered_with(&path, &["Other".into()], all_listed).is_empty());
        std::fs::remove_dir_all(&d).unwrap();
    }
}
