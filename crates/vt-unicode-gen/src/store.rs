//! The pinned UCD manifest (`ucd.toml`), the user cache location, and the
//! explicit, verified download.
//!
//! Only [`fetch`] touches the network, and only the `fetch` subcommand calls
//! it. Everything else reads the cache and re-checks every file's size and
//! SHA-256 before use.

use std::fs;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;
use sha2::{Digest as _, Sha256};

use crate::BoxError;

/// The committed manifest, embedded so the binary and tests agree on the pins.
pub const MANIFEST_TOML: &str = include_str!("../ucd.toml");

/// The Unicode License v3 text, reproduced next to every generated file.
pub const UNICODE_LICENSE: &str = include_str!("../UNICODE-LICENSE.txt");

/// Only this origin is accepted for downloads.
const ALLOWED_ORIGIN: &str = "https://www.unicode.org/Public/";

/// Upper bound on any single download, as a guard against a misbehaving server.
const MAX_DOWNLOAD: u64 = 8 * 1024 * 1024;

/// One pinned data file.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileEntry {
    /// Path below `base_url`, for example `ucd/EastAsianWidth.txt`.
    pub path: String,
    /// Expected size in bytes.
    pub size: u64,
    /// Expected SHA-256, lower-case hex.
    pub sha256: String,
}

/// The whole manifest.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// Unicode version, for example `18.0.0`.
    pub version: String,
    /// Release directory URL, ending in `/`.
    pub base_url: String,
    /// The pinned files.
    pub file: Vec<FileEntry>,
}

impl Manifest {
    /// Parses and validates the embedded manifest.
    pub fn pinned() -> Result<Self, BoxError> {
        let m: Manifest = toml::from_str(MANIFEST_TOML)?;
        if !m.base_url.starts_with(ALLOWED_ORIGIN) || !m.base_url.ends_with('/') {
            return Err(format!("base_url {:?} is not under {ALLOWED_ORIGIN}", m.base_url).into());
        }
        for f in &m.file {
            let p = Path::new(&f.path);
            if !p.components().all(|c| matches!(c, Component::Normal(_))) {
                return Err(
                    format!("manifest path {:?} is not a plain relative path", f.path).into(),
                );
            }
            if f.sha256.len() != 64 || !f.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(format!("manifest sha256 for {:?} is malformed", f.path).into());
            }
        }
        Ok(m)
    }

    /// The entry whose path ends with `name` (for example `EastAsianWidth.txt`).
    pub fn entry(&self, name: &str) -> Result<&FileEntry, BoxError> {
        self.file
            .iter()
            .find(|f| f.path.rsplit('/').next() == Some(name))
            .ok_or_else(|| format!("{name} is not pinned in ucd.toml").into())
    }
}

fn env_path(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

fn platform_cache_base() -> Option<PathBuf> {
    if cfg!(windows) {
        env_path("LOCALAPPDATA")
    } else if cfg!(target_os = "macos") {
        env_path("HOME").map(|h| h.join("Library").join("Caches"))
    } else {
        env_path("XDG_CACHE_HOME").or_else(|| env_path("HOME").map(|h| h.join(".cache")))
    }
}

/// The default cache directory for one Unicode version:
/// `<platform cache dir>/<brand dir>/unicode/<version>`.
///
/// Linux and other Unix: `$XDG_CACHE_HOME` if absolute, else `$HOME/.cache`.
/// macOS: `$HOME/Library/Caches`. Windows: `%LOCALAPPDATA%`.
pub fn default_cache_dir(version: &str) -> Result<PathBuf, BoxError> {
    let base = platform_cache_base().ok_or("cannot determine the user cache directory")?;
    Ok(base
        .join(crabitty_brand::DIR_NAME)
        .join("unicode")
        .join(version))
}

/// Lower-case hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(64);
    for b in Sha256::digest(bytes) {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Checks size and SHA-256 of `bytes` against the pin.
pub fn verify(entry: &FileEntry, bytes: &[u8]) -> Result<(), BoxError> {
    if bytes.len() as u64 != entry.size {
        return Err(format!(
            "{}: size {} does not match the pinned size {}",
            entry.path,
            bytes.len(),
            entry.size
        )
        .into());
    }
    let got = sha256_hex(bytes);
    if got != entry.sha256 {
        return Err(format!(
            "{}: SHA-256 {got} does not match the pinned {}",
            entry.path, entry.sha256
        )
        .into());
    }
    Ok(())
}

/// Reads a pinned file from `dir` and verifies it. A missing file is an error
/// that tells the user to run `fetch`; a present file that fails the check is
/// an error too (a tampered cache must never be used silently).
pub fn read_verified(dir: &Path, entry: &FileEntry) -> Result<String, BoxError> {
    let path = dir.join(&entry.path);
    let bytes = match fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!(
                "{} not found. Run `cargo run -p {} -- fetch` first (needs network once).",
                path.display(),
                env!("CARGO_PKG_NAME")
            )
            .into());
        }
        Err(e) => return Err(format!("reading {}: {e}", path.display()).into()),
    };
    verify(entry, &bytes).map_err(|e| format!("{e} (file: {})", path.display()))?;
    Ok(String::from_utf8(bytes).map_err(|e| format!("{}: {e}", path.display()))?)
}

/// Whether every pinned file is present in `dir` (no verification).
pub fn all_present(dir: &Path, manifest: &Manifest) -> bool {
    manifest.file.iter().all(|f| dir.join(&f.path).is_file())
}

fn download(url: &str) -> Result<Vec<u8>, BoxError> {
    if !url.starts_with(ALLOWED_ORIGIN) {
        return Err(
            format!("refusing to download from {url}: only {ALLOWED_ORIGIN} is allowed").into(),
        );
    }
    let mut resp = ureq::get(url).call()?;
    let bytes = resp
        .body_mut()
        .with_config()
        .limit(MAX_DOWNLOAD)
        .read_to_vec()?;
    Ok(bytes)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), BoxError> {
    let dir = path.parent().ok_or("cache path has no parent")?;
    fs::create_dir_all(dir)?;
    let tmp = path.with_extension("partial");
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

/// Puts every pinned file into `dest`, verified. Files already present and
/// verified are kept. With `from`, files are copied from that local directory
/// (same layout as the release directory) instead of downloaded.
pub fn fetch(
    manifest: &Manifest,
    dest: &Path,
    from: Option<&Path>,
) -> Result<Vec<String>, BoxError> {
    let mut log = Vec::new();
    for entry in &manifest.file {
        let target = dest.join(&entry.path);
        if let Ok(existing) = fs::read(&target)
            && verify(entry, &existing).is_ok()
        {
            log.push(format!("already cached and verified: {}", target.display()));
            continue;
        }
        let bytes = match from {
            Some(src) => {
                let p = src.join(&entry.path);
                fs::read(&p).map_err(|e| format!("reading {}: {e}", p.display()))?
            }
            None => download(&format!("{}{}", manifest.base_url, entry.path))?,
        };
        verify(entry, &bytes)?;
        write_atomic(&target, &bytes)?;
        log.push(format!("fetched and verified: {}", target.display()));
    }
    Ok(log)
}
