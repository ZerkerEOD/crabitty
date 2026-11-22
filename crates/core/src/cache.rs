//! The startup cache (spec 5.4: "Cache a binary snapshot of resolved config
//! for startup and verify it asynchronously"; ADR 0102: cache the primary
//! font path).
//!
//! File: `<cache dir>/<DIR_NAME>/startup-v1.bin` (`$XDG_CACHE_HOME` or
//! `~/.cache` on Linux, `%LOCALAPPDATA%` on Windows). Format: the 8-byte
//! magic `CRBTSC01`, then a postcard-encoded [`StartupCache`]. Any decode
//! error, trailing byte, version mismatch, fingerprint mismatch or invalid
//! content means "no cache". The file is written atomically (temp file plus
//! rename) after the first frame.
//!
//! The cache directory is user-writable, so the file is untrusted input
//! (renderer spec section 2, principle 4): it is read with a size cap, the
//! decoded config must pass [`crabitty_config::validate`], face records are
//! bounded and must name absolute paths, and nothing here panics on any
//! input (fuzz-style test below).
//!
//! Verification: after the first frame the core re-reads the TOML sources
//! on a background thread; if the result differs from the cached config it
//! is applied like a hot reload and the cache is rewritten.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Bumped whenever [`StartupCache`]'s encoding changes.
/// 3: config snapshot version 6 (Phase 5 tables). 4: config snapshot
/// version 10 (`window.style`). 5: config snapshot version 11
/// (`window.toasts`). 6: config snapshot version 12
/// (`colors.minimum_contrast`). 7: config snapshot version 13 (the
/// default of that key).
pub const CACHE_VERSION: u32 = 7;

/// First 8 bytes of the cache file.
pub const CACHE_MAGIC: [u8; 8] = *b"CRBTSC01";

/// Cache files larger than this are ignored without being read further.
pub const MAX_CACHE_BYTES: u64 = 4 << 20;

/// Longest path accepted in a face record, in bytes.
const MAX_PATH_BYTES: usize = 4096;

/// Longest family name accepted in a face record, in bytes.
const MAX_FAMILY_BYTES: usize = 1024;

/// The cache file's name inside the cache directory.
pub const FILE_NAME: &str = "startup-v1.bin";

/// A cached face (mirrors `crabitty_text::FaceRecord`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedFace {
    /// Path.
    pub path: PathBuf,
    /// Face index.
    pub index: u32,
    /// Size in bytes.
    pub len: u64,
    /// Modification time in ns since the Unix epoch.
    pub mtime_ns: i128,
    /// Family.
    pub family: String,
}

impl CachedFace {
    /// From the text crate's record.
    pub fn from_record(r: &crabitty_text::FaceRecord) -> Self {
        Self {
            path: r.path.clone(),
            index: r.index,
            len: r.len,
            mtime_ns: r.mtime_ns,
            family: r.family.clone(),
        }
    }

    /// To the text crate's record.
    pub fn to_record(&self) -> crabitty_text::FaceRecord {
        crabitty_text::FaceRecord {
            path: self.path.clone(),
            index: self.index,
            len: self.len,
            mtime_ns: self.mtime_ns,
            family: self.family.clone(),
        }
    }

    fn is_sane(&self) -> bool {
        self.path.is_absolute()
            && self.path.as_os_str().len() <= MAX_PATH_BYTES
            && self.family.len() <= MAX_FAMILY_BYTES
            && self.index < 0x1_0000
    }
}

/// What the next start reads before anything else.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StartupCache {
    /// [`CACHE_VERSION`].
    pub version: u32,
    /// Application version that wrote it.
    pub app_version: String,
    /// Fingerprint of the config sources (path, size, mtime of each file
    /// and the command-line overrides).
    pub sources_fingerprint: u64,
    /// The resolved configuration.
    pub config: crabitty_config::Config,
    /// Primary family faces: regular, bold, italic, bold italic.
    pub faces: [Option<CachedFace>; 4],
    /// The system appearance last known (daily-driver spec 9.5), used for
    /// the first frame of the next start before the shell reads it again.
    /// Version 2.
    pub prefers_dark: Option<bool>,
}

impl StartupCache {
    /// A cache for this build.
    pub fn new(
        sources_fingerprint: u64,
        config: crabitty_config::Config,
        faces: [Option<CachedFace>; 4],
    ) -> Self {
        Self {
            version: CACHE_VERSION,
            app_version: env!("CARGO_PKG_VERSION").to_owned(),
            sources_fingerprint,
            config,
            faces,
            prefers_dark: None,
        }
    }

    /// The regular face as a text-crate record.
    pub fn regular_face(&self) -> Option<crabitty_text::FaceRecord> {
        self.faces[0].as_ref().map(CachedFace::to_record)
    }
}

/// The platform cache file path: `$XDG_CACHE_HOME/<dir>/startup-v1.bin`
/// (else `$HOME/.cache/...`) on Unix, `%LOCALAPPDATA%\<dir>\startup-v1.bin`
/// on Windows. Relative values are ignored (XDG Base Directory spec).
pub fn default_path() -> Option<PathBuf> {
    path_from_env(cfg!(windows), &|k| std::env::var_os(k))
}

pub(crate) fn path_from_env(
    windows: bool,
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    let abs = |k: &str| {
        env(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| {
                if windows {
                    let s = p.to_string_lossy();
                    let b = s.as_bytes();
                    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':')
                        || s.starts_with("\\\\")
                } else {
                    p.to_string_lossy().starts_with('/')
                }
            })
    };
    let base = if windows {
        abs("LOCALAPPDATA")?
    } else {
        abs("XDG_CACHE_HOME").or_else(|| abs("HOME").map(|h| h.join(".cache")))?
    };
    Some(base.join(crabitty_brand::DIR_NAME).join(FILE_NAME))
}

/// Encodes a cache file's bytes.
pub fn encode(cache: &StartupCache) -> Vec<u8> {
    postcard::to_extend(cache, CACHE_MAGIC.to_vec()).unwrap_or_default()
}

/// Decodes and checks a cache file's bytes; `None` on any problem. The
/// fingerprint is checked by the caller ([`load_for`]).
pub fn decode(bytes: &[u8]) -> Option<StartupCache> {
    if bytes.len() as u64 > MAX_CACHE_BYTES {
        return None;
    }
    let rest = bytes.strip_prefix(&CACHE_MAGIC)?;
    let (cache, rest) = postcard::take_from_bytes::<StartupCache>(rest).ok()?;
    if !rest.is_empty()
        || cache.version != CACHE_VERSION
        || cache.app_version != env!("CARGO_PKG_VERSION")
        || cache.config.version != crabitty_config::SCHEMA_VERSION
        || crabitty_config::validate(&cache.config).is_err()
        || !cache.faces.iter().flatten().all(CachedFace::is_sane)
    {
        return None;
    }
    Some(cache)
}

/// Reads the cache; `None` on any problem.
pub fn load(path: &Path) -> Option<StartupCache> {
    let file = std::fs::File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    // One byte more than the cap, so an oversized file is detected without
    // reading it all.
    file.take(MAX_CACHE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    decode(&bytes)
}

/// Reads the cache and checks it belongs to sources with `fingerprint`.
pub fn load_for(path: &Path, fingerprint: u64) -> Option<StartupCache> {
    load(path).filter(|c| c.sources_fingerprint == fingerprint)
}

/// Writes the cache atomically: a new temp file in the same directory
/// (created exclusively, so an existing file or symlink of that name is
/// never followed), then a rename over the target.
pub fn store(path: &Path, cache: &StartupCache) -> std::io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::other("cache path has no directory"))?;
    std::fs::create_dir_all(dir)?;
    let name = path
        .file_name()
        .ok_or_else(|| std::io::Error::other("cache path has no file name"))?;
    let mut tmp_name = name.to_os_string();
    tmp_name.push(format!(".tmp{}", std::process::id()));
    let tmp = dir.join(tmp_name);
    let _ = std::fs::remove_file(&tmp);
    let result = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(&encode(cache))?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn face() -> CachedFace {
        CachedFace {
            path: std::env::temp_dir().join("x.ttf"),
            index: 0,
            len: 10,
            mtime_ns: -5,
            family: "Mono".into(),
        }
    }

    fn sample() -> StartupCache {
        let mut config = crabitty_config::Config::default();
        config.font.size = 13.5;
        config.font.family = vec!["Mono".into()];
        StartupCache::new(77, config, [Some(face()), None, None, None])
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("core-cache-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn round_trip_through_a_file() {
        let dir = scratch("rt");
        let path = dir.join("sub").join(FILE_NAME);
        let c = sample();
        store(&path, &c).unwrap();
        assert_eq!(load(&path), Some(c.clone()));
        assert_eq!(load_for(&path, 77), Some(c.clone()));
        assert_eq!(load_for(&path, 78), None);
        // Overwrite in place.
        let mut c2 = c;
        c2.sources_fingerprint = 9;
        store(&path, &c2).unwrap();
        assert_eq!(load_for(&path, 9), Some(c2));
        // No temp file left behind.
        let left: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, [OsString::from(FILE_NAME)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_directory_and_file_are_no_cache() {
        let dir = scratch("missing");
        assert_eq!(load(&dir.join("nope.bin")), None);
        // A directory where the file should be.
        assert_eq!(load(&dir), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_files_are_rejected() {
        let good = encode(&sample());
        assert!(decode(&good).is_some());
        // Truncations.
        for n in 0..good.len() {
            assert_eq!(decode(&good[..n]), None, "truncated to {n}");
        }
        // Trailing garbage.
        let mut b = good.clone();
        b.push(0);
        assert_eq!(decode(&b), None);
        // Wrong magic.
        let mut b = good.clone();
        b[0] = b'X';
        assert_eq!(decode(&b), None);
        // Oversized.
        let mut b = good.clone();
        b.resize(MAX_CACHE_BYTES as usize + 1, 0);
        assert_eq!(decode(&b), None);
    }

    #[test]
    fn hostile_contents_are_rejected() {
        // An out-of-range config value that postcard decodes fine.
        let mut c = sample();
        c.config.font.size = 10_000.0;
        assert_eq!(decode(&encode(&c)), None);
        let mut c = sample();
        c.config.font.size = f32::NAN;
        assert_eq!(decode(&encode(&c)), None);
        let mut c = sample();
        c.config.window.columns = 0;
        assert_eq!(decode(&encode(&c)), None);
        // Another version or build.
        let mut c = sample();
        c.version += 1;
        assert_eq!(decode(&encode(&c)), None);
        let mut c = sample();
        c.app_version = "0.0.0-other".into();
        assert_eq!(decode(&encode(&c)), None);
        // Relative or huge face paths, absurd family names.
        let mut c = sample();
        c.faces[0] = Some(CachedFace {
            path: "relative.ttf".into(),
            ..face()
        });
        assert_eq!(decode(&encode(&c)), None);
        let mut c = sample();
        c.faces[1] = Some(CachedFace {
            family: "x".repeat(MAX_FAMILY_BYTES + 1),
            ..face()
        });
        assert_eq!(decode(&encode(&c)), None);
        // A length prefix claiming gigabytes.
        let mut b = CACHE_MAGIC.to_vec();
        b.extend([1, 0xff, 0xff, 0xff, 0xff, 0x0f]);
        assert_eq!(decode(&b), None);
    }

    #[test]
    fn random_and_mutated_bytes_never_panic() {
        let good = encode(&sample());
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for i in 0..20_000 {
            let mut b = if i % 2 == 0 {
                good.clone()
            } else {
                let mut v = CACHE_MAGIC.to_vec();
                v.extend((0..(next() % 200)).map(|_| next() as u8));
                v
            };
            for _ in 0..1 + next() % 4 {
                let at = (next() as usize) % b.len();
                b[at] = next() as u8;
            }
            if let Some(c) = decode(&b) {
                assert!(crabitty_config::validate(&c.config).is_ok());
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn store_does_not_follow_a_planted_symlink() {
        let dir = scratch("symlink");
        let target = dir.join("victim");
        std::fs::write(&target, b"keep").unwrap();
        let path = dir.join(FILE_NAME);
        let mut tmp_name = OsString::from(FILE_NAME);
        tmp_name.push(format!(".tmp{}", std::process::id()));
        std::os::unix::fs::symlink(&target, dir.join(&tmp_name)).unwrap();
        // The cache file itself is a symlink too.
        std::os::unix::fs::symlink(&target, &path).unwrap();
        store(&path, &sample()).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"keep");
        assert!(load(&path).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn platform_paths() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| OsString::from(v))
            }
        };
        let dir = crabitty_brand::DIR_NAME;
        assert_eq!(
            path_from_env(false, &env(&[("XDG_CACHE_HOME", "/c"), ("HOME", "/h")])),
            Some(PathBuf::from(format!("/c/{dir}/{FILE_NAME}")))
        );
        assert_eq!(
            path_from_env(false, &env(&[("XDG_CACHE_HOME", "rel"), ("HOME", "/h")])),
            Some(PathBuf::from(format!("/h/.cache/{dir}/{FILE_NAME}")))
        );
        assert_eq!(path_from_env(false, &env(&[])), None);
        assert_eq!(
            path_from_env(true, &env(&[("LOCALAPPDATA", r"C:\L")])),
            Some(PathBuf::from(r"C:\L").join(dir).join(FILE_NAME))
        );
        assert_eq!(path_from_env(true, &env(&[("LOCALAPPDATA", "rel")])), None);
    }
}
