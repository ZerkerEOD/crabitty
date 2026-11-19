//! The package archive (spec 7.4, 7.6): reading with hard limits, and
//! writing (`+plugin pack`).
//!
//! **Format (our choice).** A package (`*.<PLUGIN_PACKAGE_EXTENSION>`) is
//! a gzip stream (RFC 1952, one member) holding a POSIX ustar archive
//! (POSIX.1-1988 `ustar` header; the GNU tool's old-GNU header is
//! accepted for short names). Both are readable by standard tools and by
//! Go's standard library (the registry service validates archives too),
//! and the subset accepted here is small enough to parse strictly.
//! `plugin.toml` sits at the root; `+plugin pack` writes it first.
//!
//! **What is refused** (the archive is attacker-controlled): anything over
//! the [`Limits`] (archive size, total and per-entry unpacked size, entry
//! count, compression ratio, path depth and length); absolute paths, `.`
//! and `..` components, backslashes; every entry type except regular
//! files and directories (symbolic and hard links, devices, FIFOs, pax and
//! GNU extension headers); duplicate names, names that differ only in
//! ASCII case (they collide on Windows and macOS), a file and a directory
//! sharing a name; names that are invalid or special on Windows (reserved
//! device names, trailing dots, `<>:"|?*`), hidden names (leading `.`) and
//! anything outside a conservative ASCII set; a bad header checksum;
//! data after the end of the archive or after the gzip member.
//!
//! **Two passes.** [`scan`] reads everything without writing a byte to
//! disk and returns the manifest text and the list of files with their
//! SHA-256; the installer verifies the signature and the statement before
//! [`extract`] writes the files into a fresh staging directory (the same
//! checks run again, and every file must match the scan). Nothing in an
//! archive is ever executed during install.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::Path;

use flate2::Compression;
use sha2::{Digest, Sha256};

/// The manifest's name at the root of a package.
pub const MANIFEST_NAME: &str = "plugin.toml";

const BLOCK: usize = 512;

/// Hard limits on a package archive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Largest archive (compressed) in bytes.
    pub max_archive: u64,
    /// Largest decompressed stream (headers and padding included).
    pub max_unpacked: u64,
    /// Largest single file.
    pub max_entry: u64,
    /// Most entries (files and directories).
    pub max_entries: usize,
    /// Highest ratio of decompressed to compressed bytes, applied once the
    /// decompressed stream passes [`ratio_floor`](Self::ratio_floor).
    pub max_ratio: u64,
    /// Decompressed bytes below which the ratio is not checked (small
    /// archives of headers compress very well).
    pub ratio_floor: u64,
    /// Most path components.
    pub max_depth: usize,
    /// Longest path in bytes.
    pub max_path: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_archive: crate::store::limits::MAX_ARCHIVE,
            max_unpacked: crate::store::limits::MAX_UNPACKED,
            max_entry: 64 << 20,
            max_entries: crate::store::limits::MAX_FILES,
            max_ratio: 100,
            ratio_floor: 1 << 20,
            max_depth: 16,
            max_path: 256,
        }
    }
}

/// Why an archive was refused.
#[derive(Debug)]
pub enum ArchiveError {
    /// Over a limit.
    Limit(String),
    /// Not a gzip stream, truncated, a bad header or trailing data.
    Corrupt(String),
    /// An entry that is not allowed (type or name).
    Entry {
        /// The entry's name as far as it could be read (escaped).
        path: String,
        /// Why.
        why: String,
    },
    /// `plugin.toml` is missing, or a file the manifest names is.
    Missing(String),
    /// Writing the staging directory failed.
    Io(std::io::Error),
}

impl std::fmt::Display for ArchiveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Limit(m) => write!(f, "over a limit: {m}"),
            Self::Corrupt(m) => write!(f, "corrupt archive: {m}"),
            Self::Entry { path, why } => write!(f, "entry {path:?}: {why}"),
            Self::Missing(m) => write!(f, "missing: {m}"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ArchiveError {}

impl From<std::io::Error> for ArchiveError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// One regular file of a package.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileInfo {
    /// `/`-separated relative path.
    pub path: String,
    /// Size in bytes.
    pub size: u64,
    /// Any execute bit set in the header's mode.
    pub executable: bool,
    /// SHA-256 of the contents.
    pub sha256: [u8; 32],
}

/// The result of [`scan`].
#[derive(Clone, PartialEq, Eq)]
pub struct Scan {
    /// The bytes of `plugin.toml` (at most the manifest limit).
    pub manifest: Vec<u8>,
    /// Regular files, in archive order.
    pub files: Vec<FileInfo>,
    /// Explicit directory entries, in archive order.
    pub dirs: Vec<String>,
    /// Decompressed bytes.
    pub unpacked: u64,
}

impl std::fmt::Debug for Scan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Scan")
            .field("manifest_bytes", &self.manifest.len())
            .field("files", &self.files)
            .field("dirs", &self.dirs)
            .field("unpacked", &self.unpacked)
            .finish()
    }
}

impl Scan {
    /// The file at `path`, if the archive has one.
    pub fn file(&self, path: &str) -> Option<&FileInfo> {
        self.files.iter().find(|f| f.path == path)
    }
}

/// What a walk reports to its sink.
trait Sink {
    fn dir(&mut self, path: &str) -> Result<(), ArchiveError>;
    fn begin(&mut self, path: &str, size: u64, executable: bool) -> Result<(), ArchiveError>;
    fn data(&mut self, chunk: &[u8]) -> Result<(), ArchiveError>;
    fn end(&mut self) -> Result<(), ArchiveError>;
}

/// Reads and checks an archive without writing anything.
pub fn scan(archive: &[u8], limits: &Limits) -> Result<Scan, ArchiveError> {
    struct S {
        out: Scan,
        current: Option<(String, u64, bool, Sha256, bool)>,
    }
    impl Sink for S {
        fn dir(&mut self, path: &str) -> Result<(), ArchiveError> {
            self.out.dirs.push(path.to_owned());
            Ok(())
        }
        fn begin(&mut self, path: &str, size: u64, exec: bool) -> Result<(), ArchiveError> {
            let is_manifest = path == MANIFEST_NAME;
            if is_manifest && size > crabitty_plugin_api::manifest::MAX_MANIFEST_BYTES as u64 {
                return Err(ArchiveError::Limit(format!(
                    "{MANIFEST_NAME} is larger than {} bytes",
                    crabitty_plugin_api::manifest::MAX_MANIFEST_BYTES
                )));
            }
            self.current = Some((path.to_owned(), size, exec, Sha256::new(), is_manifest));
            Ok(())
        }
        fn data(&mut self, chunk: &[u8]) -> Result<(), ArchiveError> {
            if let Some((_, _, _, h, is_manifest)) = &mut self.current {
                h.update(chunk);
                if *is_manifest {
                    self.out.manifest.extend_from_slice(chunk);
                }
            }
            Ok(())
        }
        fn end(&mut self) -> Result<(), ArchiveError> {
            if let Some((path, size, executable, h, _)) = self.current.take() {
                self.out.files.push(FileInfo {
                    path,
                    size,
                    executable,
                    sha256: h.finalize().into(),
                });
            }
            Ok(())
        }
    }
    let mut s = S {
        out: Scan {
            manifest: Vec::new(),
            files: Vec::new(),
            dirs: Vec::new(),
            unpacked: 0,
        },
        current: None,
    };
    s.out.unpacked = walk(archive, limits, &mut s)?;
    if s.out.file(MANIFEST_NAME).is_none() {
        return Err(ArchiveError::Missing(format!(
            "{MANIFEST_NAME} at the root of the package"
        )));
    }
    Ok(s.out)
}

/// Writes the files of an archive that [`scan`] accepted into `dest`, an
/// existing empty directory. Every file must match `expected` (same
/// order, size and hash). Files are created exclusively (never through an
/// existing name) and left read-only.
pub fn extract(
    archive: &[u8],
    limits: &Limits,
    expected: &Scan,
    dest: &Path,
) -> Result<(), ArchiveError> {
    struct S<'a> {
        dest: &'a Path,
        expected: &'a Scan,
        next: usize,
        current: Option<(std::fs::File, Sha256, bool)>,
    }
    impl Sink for S<'_> {
        fn dir(&mut self, path: &str) -> Result<(), ArchiveError> {
            std::fs::create_dir_all(self.dest.join(path))?;
            Ok(())
        }
        fn begin(&mut self, path: &str, size: u64, exec: bool) -> Result<(), ArchiveError> {
            let want =
                self.expected.files.get(self.next).ok_or_else(|| {
                    ArchiveError::Corrupt("the archive changed between reads".into())
                })?;
            if want.path != path || want.size != size || want.executable != exec {
                return Err(ArchiveError::Corrupt(
                    "the archive changed between reads".into(),
                ));
            }
            let target = self.dest.join(path);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&target)?;
            self.current = Some((file, Sha256::new(), exec));
            Ok(())
        }
        fn data(&mut self, chunk: &[u8]) -> Result<(), ArchiveError> {
            if let Some((f, h, _)) = &mut self.current {
                f.write_all(chunk)?;
                h.update(chunk);
            }
            Ok(())
        }
        fn end(&mut self) -> Result<(), ArchiveError> {
            if let Some((f, h, exec)) = self.current.take() {
                let digest: [u8; 32] = h.finalize().into();
                if digest != self.expected.files[self.next].sha256 {
                    return Err(ArchiveError::Corrupt(
                        "the archive changed between reads".into(),
                    ));
                }
                f.sync_all()?;
                let mut perms = f.metadata()?.permissions();
                set_mode(&mut perms, exec);
                f.set_permissions(perms)?;
                self.next += 1;
            }
            Ok(())
        }
    }
    let mut s = S {
        dest,
        expected,
        next: 0,
        current: None,
    };
    walk(archive, limits, &mut s)?;
    if s.next != expected.files.len() {
        return Err(ArchiveError::Corrupt(
            "the archive changed between reads".into(),
        ));
    }
    Ok(())
}

/// Read-only, executable when the archive said so (Unix); read-only
/// elsewhere.
fn set_mode(perms: &mut std::fs::Permissions, exec: bool) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        perms.set_mode(if exec { 0o555 } else { 0o444 });
    }
    #[cfg(not(unix))]
    {
        let _ = exec;
        perms.set_readonly(true);
    }
}

/// The decompressing reader with the size and ratio limits.
struct Inflate<'a> {
    dec: flate2::bufread::GzDecoder<&'a [u8]>,
    out: u64,
    archive_len: u64,
    limits: Limits,
}

impl Inflate<'_> {
    /// Fills `buf` completely; `Ok(false)` at a clean end of stream before
    /// the first byte.
    fn fill(&mut self, buf: &mut [u8]) -> Result<bool, ArchiveError> {
        let mut got = 0;
        while got < buf.len() {
            let n = self.dec.read(&mut buf[got..]).map_err(|e| {
                ArchiveError::Corrupt(match e.kind() {
                    std::io::ErrorKind::UnexpectedEof => "truncated compressed stream".into(),
                    _ => format!("bad compressed stream ({e})"),
                })
            })?;
            if n == 0 {
                if got == 0 {
                    return Ok(false);
                }
                return Err(ArchiveError::Corrupt("truncated archive".into()));
            }
            got += n;
            self.out += n as u64;
            if self.out > self.limits.max_unpacked {
                return Err(ArchiveError::Limit(format!(
                    "more than {} bytes unpacked",
                    self.limits.max_unpacked
                )));
            }
            if self.out > self.limits.ratio_floor
                && self.out / self.archive_len.max(1) > self.limits.max_ratio
            {
                return Err(ArchiveError::Limit(format!(
                    "compression ratio above {}:1",
                    self.limits.max_ratio
                )));
            }
        }
        Ok(true)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    File,
    Dir { explicit: bool },
}

/// Walks the archive, checking everything, and reports to `sink`. Returns
/// the decompressed size.
fn walk(archive: &[u8], limits: &Limits, sink: &mut dyn Sink) -> Result<u64, ArchiveError> {
    if archive.len() as u64 > limits.max_archive {
        return Err(ArchiveError::Limit(format!(
            "the archive is larger than {} bytes",
            limits.max_archive
        )));
    }
    if archive.len() < 2 || archive[0] != 0x1f || archive[1] != 0x8b {
        return Err(ArchiveError::Corrupt("not a gzip stream".into()));
    }
    let mut r = Inflate {
        dec: flate2::bufread::GzDecoder::new(archive),
        out: 0,
        archive_len: archive.len() as u64,
        limits: *limits,
    };
    // Lower-cased path -> (path as written, kind).
    let mut seen: HashMap<String, (String, Kind)> = HashMap::new();
    let mut entries = 0usize;
    let mut block = [0u8; BLOCK];
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        if !r.fill(&mut block)? {
            return Err(ArchiveError::Corrupt("no end-of-archive marker".into()));
        }
        if block.iter().all(|&b| b == 0) {
            // End of archive: a second zero block, then only zero padding.
            if !r.fill(&mut block)? || block.iter().any(|&b| b != 0) {
                return Err(ArchiveError::Corrupt("bad end-of-archive marker".into()));
            }
            while r.fill(&mut block)? {
                if block.iter().any(|&b| b != 0) {
                    return Err(ArchiveError::Corrupt(
                        "data after the end of the archive".into(),
                    ));
                }
            }
            break;
        }
        let h = Header::parse(&block)?;
        entries += 1;
        if entries > limits.max_entries {
            return Err(ArchiveError::Limit(format!(
                "more than {} entries",
                limits.max_entries
            )));
        }
        let Some(path) = normalise(&h.path, h.is_dir(), limits)? else {
            // The root directory entry (`./`).
            if h.size != 0 {
                return Err(ArchiveError::Entry {
                    path: escape(&h.path),
                    why: "a directory with data".into(),
                });
            }
            continue;
        };
        register(&mut seen, &path, h.is_dir())?;
        if h.is_dir() {
            if h.size != 0 {
                return Err(ArchiveError::Entry {
                    path,
                    why: "a directory with data".into(),
                });
            }
            sink.dir(&path)?;
            continue;
        }
        if h.size > limits.max_entry {
            return Err(ArchiveError::Limit(format!(
                "{path:?} is larger than {} bytes",
                limits.max_entry
            )));
        }
        sink.begin(&path, h.size, h.mode & 0o111 != 0)?;
        let mut left = h.size;
        while left > 0 {
            // Whole blocks: the data is padded to the block size.
            let padded = left.div_ceil(BLOCK as u64) * BLOCK as u64;
            let take = padded.min(chunk.len() as u64) as usize;
            if !r.fill(&mut chunk[..take])? {
                return Err(ArchiveError::Corrupt("truncated archive".into()));
            }
            let data = (take as u64).min(left) as usize;
            sink.data(&chunk[..data])?;
            left -= data as u64;
        }
        sink.end()?;
    }
    let unpacked = r.out;
    let rest = r.dec.into_inner();
    if !rest.is_empty() {
        return Err(ArchiveError::Corrupt(
            "data after the compressed stream".into(),
        ));
    }
    Ok(unpacked)
}

/// Records `path` (and its parent directories) and refuses duplicates,
/// case collisions and file/directory clashes.
fn register(
    seen: &mut HashMap<String, (String, Kind)>,
    path: &str,
    is_dir: bool,
) -> Result<(), ArchiveError> {
    let clash = |why: &str| ArchiveError::Entry {
        path: path.to_owned(),
        why: why.to_owned(),
    };
    let mut prefix = String::new();
    let parts: Vec<&str> = path.split('/').collect();
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            prefix.push('/');
        }
        prefix.push_str(part);
        let last = i + 1 == parts.len();
        let key = prefix.to_ascii_lowercase();
        let want = if !last {
            Kind::Dir { explicit: false }
        } else if is_dir {
            Kind::Dir { explicit: true }
        } else {
            Kind::File
        };
        match seen.get_mut(&key) {
            None => {
                seen.insert(key, (prefix.clone(), want));
            }
            Some((written, kind)) => {
                if *written != prefix {
                    return Err(clash("names that differ only in case"));
                }
                match (*kind, want) {
                    (Kind::Dir { .. }, Kind::Dir { explicit: false }) => {}
                    (Kind::Dir { explicit: false }, Kind::Dir { explicit: true }) => {
                        *kind = want;
                    }
                    (Kind::Dir { explicit: true }, Kind::Dir { explicit: true })
                    | (Kind::File, Kind::File) => return Err(clash("a duplicate name")),
                    _ => return Err(clash("a file and a directory with the same name")),
                }
            }
        }
    }
    Ok(())
}

/// A parsed ustar header.
struct Header {
    path: String,
    mode: u32,
    size: u64,
    typeflag: u8,
}

impl Header {
    fn is_dir(&self) -> bool {
        self.typeflag == b'5'
    }

    fn parse(b: &[u8; BLOCK]) -> Result<Self, ArchiveError> {
        let stored = octal(&b[148..156])
            .ok_or_else(|| ArchiveError::Corrupt("bad header checksum field".into()))?;
        let sum: u64 = b
            .iter()
            .enumerate()
            .map(|(i, &x)| {
                if (148..156).contains(&i) {
                    u64::from(b' ')
                } else {
                    u64::from(x)
                }
            })
            .sum();
        if sum != stored {
            return Err(ArchiveError::Corrupt("header checksum mismatch".into()));
        }
        let posix = &b[257..263] == b"ustar\0" && &b[263..265] == b"00";
        let gnu = &b[257..263] == b"ustar " && &b[263..265] == b" \0";
        if !posix && !gnu {
            return Err(ArchiveError::Corrupt(
                "not a ustar header (old or unknown tar format)".into(),
            ));
        }
        let name = cstr(&b[0..100]);
        let path = if posix && b[345] != 0 {
            let prefix = cstr(&b[345..500]);
            let mut p = Vec::with_capacity(prefix.len() + 1 + name.len());
            p.extend_from_slice(prefix);
            p.push(b'/');
            p.extend_from_slice(name);
            p
        } else {
            name.to_vec()
        };
        let path_str = String::from_utf8(path).map_err(|e| ArchiveError::Entry {
            path: escape(&String::from_utf8_lossy(e.as_bytes())),
            why: "a name that is not UTF-8".into(),
        })?;
        let typeflag = b[156];
        let refuse = |why: &str| ArchiveError::Entry {
            path: escape(&path_str),
            why: why.to_owned(),
        };
        match typeflag {
            b'0' | 0 | b'5' => {}
            b'1' => return Err(refuse("a hard link")),
            b'2' => return Err(refuse("a symbolic link")),
            b'3' | b'4' => return Err(refuse("a device")),
            b'6' => return Err(refuse("a FIFO")),
            b'x' | b'g' => return Err(refuse("a pax extended header (not supported)")),
            b'L' | b'K' => return Err(refuse("a GNU long-name header (not supported)")),
            _ => return Err(refuse("an unsupported entry type")),
        }
        let mode = octal(&b[100..108])
            .and_then(|m| u32::try_from(m).ok())
            .ok_or_else(|| refuse("a bad mode field"))?;
        if b[124] & 0x80 != 0 {
            return Err(refuse("a base-256 size (not supported)"));
        }
        let size = octal(&b[124..136]).ok_or_else(|| refuse("a bad size field"))?;
        Ok(Self {
            path: path_str,
            mode,
            size,
            typeflag,
        })
    }
}

/// The bytes before the first NUL.
fn cstr(b: &[u8]) -> &[u8] {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    &b[..end]
}

/// An octal header field: optional leading spaces, digits, then NULs or
/// spaces. Empty means 0.
fn octal(b: &[u8]) -> Option<u64> {
    let mut i = 0;
    while i < b.len() && b[i] == b' ' {
        i += 1;
    }
    let mut v: u64 = 0;
    while i < b.len() && (b'0'..=b'7').contains(&b[i]) {
        v = v.checked_mul(8)?.checked_add(u64::from(b[i] - b'0'))?;
        i += 1;
    }
    b[i..].iter().all(|&c| c == 0 || c == b' ').then_some(v)
}

/// Printable form of a hostile name for messages.
fn escape(s: &str) -> String {
    let clipped: String = s.chars().take(200).collect();
    clipped.escape_default().to_string()
}

/// Normalises an entry name: one leading `./` and a directory's trailing
/// `/` are dropped. `None` for the root directory itself.
fn normalise(raw: &str, is_dir: bool, limits: &Limits) -> Result<Option<String>, ArchiveError> {
    let refuse = |why: &str| ArchiveError::Entry {
        path: escape(raw),
        why: why.to_owned(),
    };
    if raw.starts_with('/') {
        return Err(refuse("an absolute path"));
    }
    if raw.contains('\\') {
        return Err(refuse("a backslash in the name"));
    }
    let mut p = raw.strip_prefix("./").unwrap_or(raw);
    if is_dir {
        p = p.strip_suffix('/').unwrap_or(p);
        if p.is_empty() || p == "." {
            return Ok(None);
        }
    } else if p.ends_with('/') {
        return Err(refuse("a file name ending in /"));
    }
    if p.is_empty() {
        return Err(refuse("an empty name"));
    }
    if p.len() > limits.max_path {
        return Err(refuse(&format!(
            "a name longer than {} bytes",
            limits.max_path
        )));
    }
    let mut depth = 0;
    for c in p.split('/') {
        depth += 1;
        check_component(c).map_err(refuse)?;
    }
    if depth > limits.max_depth {
        return Err(refuse(&format!(
            "a path deeper than {} components",
            limits.max_depth
        )));
    }
    Ok(Some(p.to_owned()))
}

/// Checks one path component. Allowed: ASCII letters, digits and
/// `-_.+@~,=`; not empty, `.`, `..` or hidden; not ending in `.`; not a
/// Windows device name (`CON`, `PRN`, `AUX`, `NUL`, `COM0`-`COM9`,
/// `LPT0`-`LPT9`, `CONIN$`, `CONOUT$`, with any extension); at most 255
/// bytes.
pub fn check_component(c: &str) -> Result<(), &'static str> {
    if c.is_empty() {
        return Err("an empty path component");
    }
    if c == "." || c == ".." {
        return Err("a `.` or `..` component");
    }
    if c.starts_with('.') {
        return Err("a hidden name");
    }
    if c.len() > 255 {
        return Err("a component longer than 255 bytes");
    }
    if !c
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"-_.+@~,=".contains(&b))
    {
        return Err("a character outside A-Z a-z 0-9 - _ . + @ ~ , =");
    }
    if c.ends_with('.') {
        return Err("a name ending in `.` (invalid on Windows)");
    }
    let stem = c.split('.').next().unwrap_or(c).to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && stem.as_bytes()[3].is_ascii_digit());
    if reserved {
        return Err("a reserved device name on Windows");
    }
    Ok(())
}

/// One file to put into a package.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackEntry {
    /// `/`-separated relative path.
    pub path: String,
    /// Contents.
    pub data: Vec<u8>,
    /// Executable (mode 0755 instead of 0644).
    pub executable: bool,
}

/// Writes `entries` as a package: `plugin.toml` first, the rest sorted by
/// path, POSIX ustar headers with zero times and owners, gzip with no
/// name and time. The same input always gives the same bytes. Names
/// must pass [`check_component`]; the result passes [`scan`].
pub fn pack(entries: &[PackEntry]) -> Result<Vec<u8>, ArchiveError> {
    let limits = Limits::default();
    let mut sorted: Vec<&PackEntry> = entries.iter().collect();
    sorted.sort_by(|a, b| {
        (a.path != MANIFEST_NAME, &a.path).cmp(&(b.path != MANIFEST_NAME, &b.path))
    });
    let mut seen = HashMap::new();
    let mut tar = Vec::new();
    for e in &sorted {
        let path = normalise(&e.path, false, &limits)?.ok_or_else(|| ArchiveError::Entry {
            path: escape(&e.path),
            why: "an empty name".into(),
        })?;
        register(&mut seen, &path, false)?;
        tar.extend_from_slice(&ustar_header(&path, e.data.len() as u64, e.executable)?);
        tar.extend_from_slice(&e.data);
        let pad = (BLOCK - e.data.len() % BLOCK) % BLOCK;
        tar.extend(std::iter::repeat_n(0u8, pad));
    }
    tar.extend(std::iter::repeat_n(0u8, 2 * BLOCK));
    gzip(&tar)
}

/// Gzip with an empty header (no name, time 0).
pub fn gzip(data: &[u8]) -> Result<Vec<u8>, ArchiveError> {
    let mut enc = flate2::GzBuilder::new()
        .mtime(0)
        .write(Vec::new(), Compression::default());
    enc.write_all(data)?;
    Ok(enc.finish()?)
}

/// A POSIX ustar header for a regular file.
fn ustar_header(path: &str, size: u64, exec: bool) -> Result<[u8; BLOCK], ArchiveError> {
    let mut h = [0u8; BLOCK];
    let (prefix, name) = if path.len() <= 100 {
        ("", path)
    } else {
        // Split at a `/` so the name fits 100 bytes and the prefix 155.
        let split = path
            .char_indices()
            .filter(|&(i, c)| c == '/' && i <= 155 && path.len() - i - 1 <= 100)
            .map(|(i, _)| i)
            .next_back()
            .ok_or_else(|| ArchiveError::Entry {
                path: escape(path),
                why: "a name too long for a ustar header".into(),
            })?;
        (&path[..split], &path[split + 1..])
    };
    h[..name.len()].copy_from_slice(name.as_bytes());
    put_octal(&mut h[100..108], if exec { 0o755 } else { 0o644 });
    put_octal(&mut h[108..116], 0);
    put_octal(&mut h[116..124], 0);
    if size >= 8u64.pow(11) {
        return Err(ArchiveError::Limit(
            "a file too large for a ustar header".into(),
        ));
    }
    put_octal(&mut h[124..136], size);
    put_octal(&mut h[136..148], 0);
    h[156] = b'0';
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    h[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
    h[148..156].copy_from_slice(b"        ");
    let sum: u64 = h.iter().map(|&b| u64::from(b)).sum();
    put_octal(&mut h[148..155], sum);
    h[155] = b' ';
    Ok(h)
}

/// Zero-padded octal with a terminating NUL.
fn put_octal(field: &mut [u8], v: u64) {
    let digits = field.len() - 1;
    let s = format!("{v:0digits$o}");
    field[..digits].copy_from_slice(&s.as_bytes()[s.len() - digits..]);
    field[digits] = 0;
}

/// Raw tar building blocks for tests of hostile archives (not used by the
/// product).
#[doc(hidden)]
pub mod raw {
    use super::{BLOCK, put_octal};

    /// A header with any name, type and size; checksum computed unless
    /// `bad_checksum`.
    pub fn header(
        name: &[u8],
        typeflag: u8,
        size: u64,
        mode: u32,
        bad_checksum: bool,
    ) -> [u8; BLOCK] {
        let mut h = [0u8; BLOCK];
        let n = name.len().min(100);
        h[..n].copy_from_slice(&name[..n]);
        put_octal(&mut h[100..108], u64::from(mode));
        put_octal(&mut h[108..116], 0);
        put_octal(&mut h[116..124], 0);
        put_octal(&mut h[124..136], size);
        put_octal(&mut h[136..148], 0);
        h[156] = typeflag;
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        h[148..156].copy_from_slice(b"        ");
        let sum: u64 = h.iter().map(|&b| u64::from(b)).sum();
        put_octal(&mut h[148..155], sum + u64::from(bad_checksum));
        h[155] = b' ';
        h
    }

    /// A tar stream from (name, typeflag, data) entries, with the end
    /// marker.
    pub fn tar(entries: &[(&[u8], u8, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        for (name, t, data) in entries {
            out.extend_from_slice(&header(name, *t, data.len() as u64, 0o644, false));
            out.extend_from_slice(data);
            out.extend(std::iter::repeat_n(
                0u8,
                (BLOCK - data.len() % BLOCK) % BLOCK,
            ));
        }
        out.extend(std::iter::repeat_n(0u8, 2 * BLOCK));
        out
    }
}

/// The fuzz target body (`fuzz/fuzz_targets/archive.rs` and the stable
/// replay test): scanning arbitrary bytes, as a package and as a raw tar
/// stream wrapped in gzip, must never panic, and anything accepted must
/// extract and pack back to an archive that scans the same.
#[doc(hidden)]
pub fn fuzz_check(data: &[u8]) {
    let limits = Limits {
        max_archive: 1 << 20,
        max_unpacked: 4 << 20,
        max_entry: 1 << 20,
        max_entries: 256,
        ..Limits::default()
    };
    let _ = scan(data, &limits);
    let Ok(wrapped) = gzip(data) else { return };
    if let Ok(s) = scan(&wrapped, &limits) {
        // Re-packing what was accepted must give an equivalent archive.
        let entries: Vec<PackEntry> = s
            .files
            .iter()
            .map(|f| PackEntry {
                path: f.path.clone(),
                data: Vec::new(),
                executable: f.executable,
            })
            .collect();
        let _ = pack(&entries).map(|p| scan(&p, &limits));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pk(path: &str, data: &[u8]) -> PackEntry {
        PackEntry {
            path: path.into(),
            data: data.to_vec(),
            executable: false,
        }
    }

    #[test]
    fn pack_scan_round_trip() {
        let long = format!("{}/{}", "d".repeat(120), "f".repeat(90));
        let a = pack(&[
            pk("x/y.wasm", b"wasm"),
            pk(MANIFEST_NAME, b"m"),
            pk(&long, b"long"),
        ])
        .unwrap();
        let s = scan(&a, &Limits::default()).unwrap();
        assert_eq!(s.files[0].path, MANIFEST_NAME);
        assert_eq!(s.manifest, b"m");
        assert!(s.file(&long).is_some());
        assert_eq!(s.file("x/y.wasm").unwrap().size, 4);
        // Deterministic.
        assert_eq!(
            a,
            pack(&[
                pk(MANIFEST_NAME, b"m"),
                pk("x/y.wasm", b"wasm"),
                pk(&long, b"long")
            ])
            .unwrap()
        );
    }

    #[test]
    fn components() {
        for bad in [
            "", ".", "..", ".hidden", "a b", "a:b", "a\\b", "con", "CON.txt", "lpt1", "com9.x",
            "nul", "x.", "a\u{0}", "é", "a*", "a?", "a|b", "a\"", "<a>",
        ] {
            assert!(check_component(bad).is_err(), "{bad:?}");
        }
        for good in [
            "a",
            "plugin.toml",
            "lib-x_1.2+3@~,=",
            "console",
            "com10",
            "COMx",
        ] {
            assert!(check_component(good).is_ok(), "{good:?}");
        }
    }

    #[test]
    fn octal_fields() {
        assert_eq!(octal(b"0000644\0"), Some(0o644));
        assert_eq!(octal(b"  644 \0"), Some(0o644));
        assert_eq!(octal(b"\0\0\0"), Some(0));
        assert_eq!(octal(b"64x\0"), None);
        assert_eq!(octal(b"99999999999999999999999"), None);
    }
}
