//! Per-plugin storage (spec 6.7): key-value entries and files in
//! `<data>/plugins/<id>/data`, 16 MiB per plugin including both.
//!
//! Confinement. Every path a plugin names is relative, `/`-separated and
//! made of plain components (no `.`, `..`, empty, hidden, drive, backslash
//! or NUL components; at most 16 deep, 255 bytes per component). Every
//! existing component on the way is checked with `symlink_metadata` and a
//! symbolic link (or, on Windows, any reparse point) is refused, so a
//! path never leaves the directory. A component plugin has no other file
//! API (no WASI preopens), so it cannot create a link itself; a link
//! planted by another process running as the user is out of scope (spec
//! 2.4), and is refused anyway.
//!
//! Key-value entries live in the hidden directory `.kv/` (plugins cannot
//! name hidden components, so the two never collide), one file per key
//! named by the key's hex encoding, replaced atomically.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

/// Per-plugin quota, both kinds together.
pub const QUOTA: u64 = 16 << 20;
/// Longest key (bytes).
pub const MAX_KEY: usize = 256;
/// Largest value.
pub const MAX_VALUE: usize = 64 << 10;
/// Most keys listed.
pub const MAX_KEYS_LISTED: usize = 10_000;
/// Largest file read at once.
pub const MAX_READ: u64 = 8 << 20;
/// Deepest path.
pub const MAX_DEPTH: usize = 16;

const KV_DIR: &str = ".kv";

/// Why a storage call failed (mapped to the WIT `error`).
#[derive(Debug, PartialEq, Eq)]
pub enum StorageError {
    /// A malformed path, key or size.
    Invalid(String),
    /// Not found.
    Gone,
    /// The quota is full.
    Quota,
    /// I/O (message for the log).
    Io(String),
}

impl From<std::io::Error> for StorageError {
    fn from(e: std::io::Error) -> Self {
        if e.kind() == std::io::ErrorKind::NotFound {
            Self::Gone
        } else {
            Self::Io(e.to_string())
        }
    }
}

/// One plugin's storage.
#[derive(Debug)]
pub struct Storage {
    root: PathBuf,
    quota: u64,
    used: Option<u64>,
}

/// Checks a plugin-supplied relative path; returns its components.
pub fn check_path(path: &str, allow_root: bool) -> Result<Vec<&str>, StorageError> {
    let bad = |why: &str| Err(StorageError::Invalid(format!("path {path:?}: {why}")));
    if path.is_empty() {
        return if allow_root {
            Ok(Vec::new())
        } else {
            bad("empty")
        };
    }
    if path.len() > 4096 {
        return bad("too long");
    }
    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() > MAX_DEPTH {
        return bad("too deep");
    }
    for p in &parts {
        if p.is_empty() || *p == "." || *p == ".." {
            return bad("empty, `.` or `..` component");
        }
        if p.starts_with('.') {
            return bad("hidden component");
        }
        if p.len() > 255 {
            return bad("component too long");
        }
        if p.chars()
            .any(|c| c.is_control() || matches!(c, '\\' | ':' | '\0'))
        {
            return bad("control character, `\\` or `:`");
        }
        // Windows device names would open devices, not files.
        let stem = p.split('.').next().unwrap_or("").to_ascii_uppercase();
        if matches!(
            stem.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "COM1" | "COM2" | "COM3" | "COM4" | "LPT1" | "LPT2"
        ) {
            return bad("reserved name");
        }
    }
    Ok(parts)
}

fn is_link(md: &fs::Metadata) -> bool {
    if md.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

fn atomic_write(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let tmp = dir.join(format!(
        ".tmp-{}-{}",
        std::process::id(),
        path.file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
    ));
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(contents)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

fn dir_size(dir: &Path) -> u64 {
    let mut total = 0;
    let Ok(rd) = fs::read_dir(dir) else { return 0 };
    for e in rd.flatten() {
        let Ok(md) = fs::symlink_metadata(e.path()) else {
            continue;
        };
        if md.is_dir() && !is_link(&md) {
            total += dir_size(&e.path());
        } else {
            total += md.len();
        }
    }
    total
}

impl Storage {
    /// Storage rooted at `root` (created on first write).
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            quota: QUOTA,
            used: None,
        }
    }

    /// With another quota (tests).
    pub fn with_quota(mut self, quota: u64) -> Self {
        self.quota = quota;
        self
    }

    /// Bytes in use.
    pub fn used(&mut self) -> u64 {
        *self.used.get_or_insert_with(|| dir_size(&self.root))
    }

    /// Resolves `parts` under the root, refusing links on the way. With
    /// `create`, missing directories (all but the last component) are
    /// made.
    fn resolve(&self, parts: &[&str], create: bool) -> Result<PathBuf, StorageError> {
        if create {
            fs::create_dir_all(&self.root)?;
        }
        let md = fs::symlink_metadata(&self.root)?;
        if is_link(&md) || !md.is_dir() {
            return Err(StorageError::Invalid(
                "storage directory is not a directory".into(),
            ));
        }
        let mut p = self.root.clone();
        for (i, part) in parts.iter().enumerate() {
            p.push(part);
            match fs::symlink_metadata(&p) {
                Ok(md) if is_link(&md) => {
                    return Err(StorageError::Invalid(
                        "symbolic links are not followed".into(),
                    ));
                }
                Ok(md) if i + 1 < parts.len() && !md.is_dir() => {
                    return Err(StorageError::Invalid("not a directory".into()));
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if create && i + 1 < parts.len() {
                        fs::create_dir(&p)?;
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
        Ok(p)
    }

    fn charge(&mut self, old: u64, new: u64) -> Result<(), StorageError> {
        let used = self.used();
        let after = used.saturating_sub(old) + new;
        if new > old && after > self.quota {
            return Err(StorageError::Quota);
        }
        self.used = Some(after);
        Ok(())
    }

    fn key_path(&self, key: &str, create: bool) -> Result<PathBuf, StorageError> {
        if key.is_empty() || key.len() > MAX_KEY {
            return Err(StorageError::Invalid("keys are 1 to 256 bytes".into()));
        }
        let dir = self.resolve(&[KV_DIR], create)?;
        if create {
            match fs::symlink_metadata(&dir) {
                Ok(md) if md.is_dir() && !is_link(&md) => {}
                Ok(_) => return Err(StorageError::Invalid("bad key-value directory".into())),
                Err(_) => fs::create_dir(&dir)?,
            }
        }
        Ok(dir.join(crabitty_plugin_package::hex(key.as_bytes())))
    }

    fn len_of(p: &Path) -> u64 {
        fs::symlink_metadata(p).map(|m| m.len()).unwrap_or(0)
    }

    /// `storage.get`.
    pub fn get(&mut self, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
        let p = match self.key_path(key, false) {
            Ok(p) => p,
            Err(StorageError::Gone) => return Ok(None),
            Err(e) => return Err(e),
        };
        match fs::read(p) {
            Ok(v) => Ok(Some(v)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// `storage.set`.
    pub fn set(&mut self, key: &str, value: &[u8]) -> Result<(), StorageError> {
        if value.len() > MAX_VALUE {
            return Err(StorageError::Invalid("values are at most 64 KiB".into()));
        }
        let p = self.key_path(key, true)?;
        let old = Self::len_of(&p);
        self.charge(old, value.len() as u64)?;
        atomic_write(&p, value).map_err(Into::into)
    }

    /// `storage.delete`.
    pub fn delete(&mut self, key: &str) -> Result<(), StorageError> {
        let p = match self.key_path(key, false) {
            Ok(p) => p,
            Err(StorageError::Gone) => return Ok(()),
            Err(e) => return Err(e),
        };
        let old = Self::len_of(&p);
        match fs::remove_file(&p) {
            Ok(()) => self.charge(old, 0),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// `storage.keys`.
    pub fn keys(&mut self, prefix: &str) -> Result<Vec<String>, StorageError> {
        let dir = match self.resolve(&[KV_DIR], false) {
            Ok(d) => d,
            Err(StorageError::Gone) => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut out = Vec::new();
        let Ok(rd) = fs::read_dir(dir) else {
            return Ok(out);
        };
        for e in rd.flatten() {
            let name = e.file_name();
            let Some(bytes) = name.to_str().and_then(unhex) else {
                continue;
            };
            if let Ok(k) = String::from_utf8(bytes)
                && k.starts_with(prefix)
            {
                out.push(k);
            }
        }
        out.sort();
        out.truncate(MAX_KEYS_LISTED);
        Ok(out)
    }

    /// `storage.read-file`.
    pub fn read_file(&mut self, path: &str) -> Result<Vec<u8>, StorageError> {
        let parts = check_path(path, false)?;
        let p = self.resolve(&parts, false)?;
        let md = fs::symlink_metadata(&p)?;
        if !md.is_file() {
            return Err(StorageError::Invalid("not a file".into()));
        }
        if md.len() > MAX_READ {
            return Err(StorageError::Invalid("file over 8 MiB".into()));
        }
        Ok(fs::read(p)?)
    }

    /// `storage.write-file`.
    pub fn write_file(&mut self, path: &str, contents: &[u8]) -> Result<(), StorageError> {
        let parts = check_path(path, false)?;
        let p = self.resolve(&parts, true)?;
        if p.is_dir() {
            return Err(StorageError::Invalid("is a directory".into()));
        }
        let old = Self::len_of(&p);
        self.charge(old, contents.len() as u64)?;
        atomic_write(&p, contents).map_err(Into::into)
    }

    /// `storage.append-file`.
    pub fn append_file(&mut self, path: &str, contents: &[u8]) -> Result<(), StorageError> {
        let parts = check_path(path, false)?;
        let p = self.resolve(&parts, true)?;
        if p.is_dir() {
            return Err(StorageError::Invalid("is a directory".into()));
        }
        self.charge(0, contents.len() as u64)?;
        let mut f = fs::OpenOptions::new().create(true).append(true).open(&p)?;
        f.write_all(contents)?;
        Ok(())
    }

    /// `storage.remove`.
    pub fn remove(&mut self, path: &str) -> Result<(), StorageError> {
        let parts = check_path(path, false)?;
        let p = self.resolve(&parts, false)?;
        let md = fs::symlink_metadata(&p)?;
        if md.is_dir() {
            fs::remove_dir(&p)?;
        } else {
            let old = md.len();
            fs::remove_file(&p)?;
            self.charge(old, 0)?;
        }
        Ok(())
    }

    /// `storage.list-dir`.
    pub fn list_dir(&mut self, path: &str) -> Result<Vec<String>, StorageError> {
        let parts = check_path(path, true)?;
        let p = match self.resolve(&parts, false) {
            Ok(p) => p,
            Err(StorageError::Gone) if parts.is_empty() => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut out: Vec<String> = fs::read_dir(p)?
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| !n.starts_with('.'))
            .collect();
        out.sort();
        out.truncate(MAX_KEYS_LISTED);
        Ok(out)
    }
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("plugin-storage-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn traversal_is_refused() {
        for p in [
            "..",
            "../x",
            "a/../../x",
            "/etc/passwd",
            "a//b",
            ".hidden",
            "a/.kv/x",
            "a\\b",
            "c:x",
            "a\0b",
            "./a",
            "NUL",
            "con.txt",
        ] {
            assert!(check_path(p, false).is_err(), "{p:?}");
        }
        assert!(check_path("a/b.txt", false).is_ok());
        assert!(check_path("", true).unwrap().is_empty());
    }

    #[test]
    fn kv_and_files_with_quota() {
        let root = tmp("kv");
        let mut s = Storage::new(&root).with_quota(1000);
        assert_eq!(s.get("k").unwrap(), None);
        s.set("k", b"v1").unwrap();
        s.set("k2", b"v2").unwrap();
        assert_eq!(s.get("k").unwrap().as_deref(), Some(&b"v1"[..]));
        assert_eq!(s.keys("k").unwrap(), ["k", "k2"]);
        s.delete("k").unwrap();
        assert_eq!(s.keys("").unwrap(), ["k2"]);
        assert!(s.set("", b"x").is_err());
        s.write_file("dir/a.txt", b"hello").unwrap();
        s.append_file("dir/a.txt", b" world").unwrap();
        assert_eq!(s.read_file("dir/a.txt").unwrap(), b"hello world");
        assert_eq!(s.list_dir("").unwrap(), ["dir"]);
        assert_eq!(s.list_dir("dir").unwrap(), ["a.txt"]);
        assert_eq!(s.write_file("big", &[0; 2000]), Err(StorageError::Quota));
        s.remove("dir/a.txt").unwrap();
        s.remove("dir").unwrap();
        assert!(matches!(s.read_file("dir/a.txt"), Err(StorageError::Gone)));
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_not_followed() {
        let root = tmp("link");
        let outside = tmp("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret"), b"s").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("escape")).unwrap();
        std::os::unix::fs::symlink(outside.join("secret"), root.join("file")).unwrap();
        let mut s = Storage::new(&root);
        assert!(matches!(
            s.read_file("escape/secret"),
            Err(StorageError::Invalid(_))
        ));
        assert!(matches!(s.read_file("file"), Err(StorageError::Invalid(_))));
        assert!(matches!(
            s.write_file("escape/new", b"x"),
            Err(StorageError::Invalid(_))
        ));
        assert!(!outside.join("new").exists());
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }
}
