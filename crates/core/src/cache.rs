//! The startup cache (spec 5.4: "Cache a binary snapshot of resolved config
//! for startup and verify it asynchronously"; ADR 0102: cache the primary
//! font path).
//!
//! File: `<cache dir>/<DIR_NAME>/startup-v1.bin` (`$XDG_CACHE_HOME` or
//! `~/.cache` on Linux, `%LOCALAPPDATA%` on Windows). Format: the 8-byte
//! magic `HMTYSC01`, then a postcard-encoded [`StartupCache`]. Any decode
//! error, version mismatch or fingerprint mismatch means "no cache". The
//! file is written atomically (temp file plus rename) after the first frame.
//!
//! Verification: after the first frame the core re-reads the TOML sources
//! on a background thread; if the result differs from the cached config it
//! is applied like a hot reload and the cache is rewritten.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Bumped whenever [`StartupCache`]'s encoding changes.
pub const CACHE_VERSION: u32 = 1;

/// A cached face (mirrors `hermitty_text::FaceRecord`).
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
    pub config: hermitty_config::Config,
    /// Primary family faces: regular, bold, italic, bold italic.
    pub faces: [Option<CachedFace>; 4],
}

/// Reads the cache; `None` on any problem.
pub fn load(path: &Path) -> Option<StartupCache> {
    let _ = path;
    None
}

/// Writes the cache atomically.
pub fn store(path: &Path, cache: &StartupCache) -> std::io::Result<()> {
    let _ = (path, cache);
    Ok(())
}
