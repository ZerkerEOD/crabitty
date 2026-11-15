//! External conformance suites (esctest2, vttest): the pinned manifest
//! (`externals.toml`), the user cache, the explicit download, and the vttest
//! build (ADR 0118).
//!
//! The suites are external test tools. They are fetched into the user cache,
//! pinned by commit and archive SHA-256, and run as separate processes. None of
//! their files enter this repository and none of their code is linked.
//!
//! Only [`fetch`] touches the network; only the `fetch-externals` command calls
//! it. Everything else reads the cache and reports "absent" with a message.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;

use crate::BoxError;
use crate::store::{cache_dir, sha256_hex};

/// The committed manifest, embedded so the binary and tests agree on the pin.
pub const MANIFEST_TOML: &str = include_str!("../externals.toml");

/// Only archives from this origin are downloaded (GitHub redirects the archive
/// to `codeload.github.com`; the final bytes are hash-checked either way).
const ALLOWED_ORIGIN: &str = "https://github.com/";

/// Guard against a misbehaving server.
const MAX_DOWNLOAD: u64 = 8 * 1024 * 1024;

/// How an external is prepared after unpacking.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Build {
    /// Nothing to build (a Python program run by `python3`).
    None,
    /// `sh ./configure` then `make`, with the system C compiler.
    ConfigureMake,
}

/// One pinned external suite.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct External {
    /// Short name: `esctest2` or `vttest`.
    pub name: String,
    /// Upstream repository.
    pub repo: String,
    /// Full commit SHA.
    pub commit: String,
    /// Archive URL for `commit`.
    pub archive: String,
    /// SHA-256 of the archive, lower-case hex.
    pub sha256: String,
    /// Archive size in bytes.
    pub size: u64,
    /// SPDX-style licence of the suite (never redistributed by us).
    pub licence: String,
    /// Build step.
    pub build: Build,
    /// Path of the program to run, relative to the unpacked tree.
    pub entry: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    external: Vec<External>,
}

/// Every pinned external.
pub fn all() -> Result<Vec<External>, BoxError> {
    let m: Manifest = toml::from_str(MANIFEST_TOML)?;
    Ok(m.external)
}

/// The pinned external called `name`.
pub fn pinned(name: &str) -> Result<External, BoxError> {
    all()?
        .into_iter()
        .find(|e| e.name == name)
        .ok_or_else(|| format!("external {name:?} is not pinned in externals.toml").into())
}

impl External {
    /// Directory the archive is unpacked into.
    pub fn dir(&self) -> Result<PathBuf, BoxError> {
        Ok(cache_dir()?
            .join("externals")
            .join(format!("{}-{}", self.name, &self.commit[..12])))
    }

    /// The program inside the unpacked tree.
    pub fn entry_path(&self) -> Result<PathBuf, BoxError> {
        Ok(self.dir()?.join(&self.entry))
    }

    fn marker(&self) -> Result<PathBuf, BoxError> {
        Ok(self.dir()?.join(".hermitty-verified"))
    }
}

/// Searches `PATH` for an executable called `name`.
pub fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// Result of looking for an external without touching the network.
#[derive(Debug)]
pub enum Located {
    /// Unpacked, verified (and built, if it needs building): the program path.
    Ready(PathBuf),
    /// Not usable here; the message says why and how to fix it.
    Absent(String),
}

/// Finds a fetched, verified (and built) external in the cache.
pub fn locate(ext: &External) -> Result<Located, BoxError> {
    let marker = ext.marker()?;
    match fs::read_to_string(&marker) {
        Ok(s) if s.trim() == ext.sha256 => {}
        Ok(_) => {
            return Err(format!(
                "{}: cached copy at {} was verified against a different pin; \
                 run fetch-externals again",
                ext.name,
                ext.dir()?.display()
            )
            .into());
        }
        Err(_) => {
            return Ok(Located::Absent(format!(
                "{} is not fetched. Run `cargo run -p {} -- fetch-externals` (needs network once).",
                ext.name,
                env!("CARGO_PKG_NAME")
            )));
        }
    }
    let entry = ext.entry_path()?;
    if !entry.is_file() {
        return Ok(Located::Absent(match ext.build {
            Build::ConfigureMake => format!(
                "{} is fetched but not built (no C compiler at fetch time?). \
                 Install a C compiler and run fetch-externals again.",
                ext.name
            ),
            Build::None => format!(
                "{}: {} is missing from the cache",
                ext.name,
                entry.display()
            ),
        }));
    }
    Ok(Located::Ready(entry))
}

/// Locates esctest2 and checks that `python3` exists. Returns the script path.
pub fn esctest() -> Result<Located, BoxError> {
    if which("python3").is_none() {
        return Ok(Located::Absent(
            "python3 is not on PATH; esctest2 needs it".into(),
        ));
    }
    locate(&pinned("esctest2")?)
}

/// Locates the built vttest binary.
pub fn vttest() -> Result<Located, BoxError> {
    locate(&pinned("vttest")?)
}

fn download(url: &str) -> Result<Vec<u8>, BoxError> {
    if !url.starts_with(ALLOWED_ORIGIN) {
        return Err(
            format!("refusing to download from {url}: only {ALLOWED_ORIGIN} is allowed").into(),
        );
    }
    let mut resp = ureq::get(url).call()?;
    Ok(resp
        .body_mut()
        .with_config()
        .limit(MAX_DOWNLOAD)
        .read_to_vec()?)
}

/// Checks size and SHA-256 of `bytes` against the pin.
pub fn verify(ext: &External, bytes: &[u8]) -> Result<(), BoxError> {
    if bytes.len() as u64 != ext.size {
        return Err(format!(
            "{}: archive size {} does not match the pinned size {}",
            ext.name,
            bytes.len(),
            ext.size
        )
        .into());
    }
    let got = sha256_hex(bytes);
    if got != ext.sha256 {
        return Err(format!(
            "{}: archive SHA-256 {got} does not match the pinned {}",
            ext.name, ext.sha256
        )
        .into());
    }
    Ok(())
}

fn c_compiler() -> Option<PathBuf> {
    ["cc", "gcc", "clang"].iter().find_map(|c| which(c))
}

/// Downloads (or reuses) each pinned archive, verifies it, unpacks it into
/// the cache and builds vttest. Missing tools (`tar`, a C compiler, `make`,
/// `python3`) are reported as skips, never installed. `from` points at a
/// directory of already-downloaded archives named `<name>.tar.gz` (offline
/// install); they are hash-checked like downloads.
pub fn fetch(from: Option<&Path>) -> Result<Vec<String>, BoxError> {
    let mut log = Vec::new();
    if which("tar").is_none() {
        log.push("SKIP all: `tar` is not on PATH; cannot unpack archives".into());
        return Ok(log);
    }
    for ext in all()? {
        fetch_one(&ext, from, &mut log)?;
    }
    if which("python3").is_none() {
        log.push("NOTE: python3 is not on PATH; esctest2 is fetched but cannot run".into());
    }
    Ok(log)
}

fn fetch_one(ext: &External, from: Option<&Path>, log: &mut Vec<String>) -> Result<(), BoxError> {
    let dir = ext.dir()?;
    let marker = ext.marker()?;
    let fresh = fs::read_to_string(&marker).is_ok_and(|s| s.trim() == ext.sha256);
    if fresh {
        log.push(format!(
            "{}: already unpacked and verified at {}",
            ext.name,
            dir.display()
        ));
    } else {
        let bytes = match from {
            Some(d) => {
                let p = d.join(format!("{}.tar.gz", ext.name));
                fs::read(&p).map_err(|e| format!("reading {}: {e}", p.display()))?
            }
            None => download(&ext.archive)?,
        };
        verify(ext, &bytes)?;
        log.push(format!(
            "{}: archive for {} verified (SHA-256 {}, {} bytes)",
            ext.name,
            &ext.commit[..12],
            ext.sha256,
            bytes.len()
        ));
        if dir.exists() {
            fs::remove_dir_all(&dir)?;
        }
        fs::create_dir_all(&dir)?;
        let archive = dir.with_extension("tar.gz");
        {
            let mut f = fs::File::create(&archive)?;
            f.write_all(&bytes)?;
            f.sync_all()?;
        }
        // GNU and BSD tar refuse absolute names and `..` members by default.
        let st = Command::new("tar")
            .arg("-xzf")
            .arg(&archive)
            .arg("--strip-components=1")
            .arg("-C")
            .arg(&dir)
            .status()?;
        fs::remove_file(&archive).ok();
        if !st.success() {
            return Err(format!("{}: tar failed ({st})", ext.name).into());
        }
        fs::write(&marker, format!("{}\n", ext.sha256))?;
        log.push(format!("{}: unpacked into {}", ext.name, dir.display()));
    }
    if ext.build == Build::ConfigureMake {
        build(ext, &dir, log)?;
    }
    Ok(())
}

fn build(ext: &External, dir: &Path, log: &mut Vec<String>) -> Result<(), BoxError> {
    let entry = dir.join(&ext.entry);
    if entry.is_file() {
        log.push(format!("{}: already built: {}", ext.name, entry.display()));
        return Ok(());
    }
    let Some(cc) = c_compiler() else {
        log.push(format!(
            "SKIP {} build: no C compiler (cc, gcc or clang) on PATH",
            ext.name
        ));
        return Ok(());
    };
    if which("make").is_none() {
        log.push(format!("SKIP {} build: `make` is not on PATH", ext.name));
        return Ok(());
    }
    let out = Command::new("sh")
        .arg("./configure")
        .current_dir(dir)
        .env("CC", &cc)
        .output()?;
    if !out.status.success() {
        return Err(format!(
            "{}: configure failed: {}",
            ext.name,
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    let out = Command::new("make").current_dir(dir).output()?;
    if !out.status.success() || !entry.is_file() {
        return Err(format!(
            "{}: make failed: {}",
            ext.name,
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    log.push(format!(
        "{}: built with {} at {}",
        ext.name,
        cc.display(),
        entry.display()
    ));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_pins_both_suites() {
        let all = all().unwrap();
        let names: Vec<&str> = all.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["esctest2", "vttest"]);
        for e in &all {
            assert_eq!(e.commit.len(), 40, "{}", e.name);
            assert_eq!(e.sha256.len(), 64, "{}", e.name);
            assert!(e.archive.starts_with(ALLOWED_ORIGIN), "{}", e.name);
            assert!(e.archive.contains(&e.commit), "{}", e.name);
            assert!(e.archive.starts_with(&e.repo), "{}", e.name);
        }
        // ADR 0118 pins.
        assert!(all[0].commit.starts_with("2798f121"));
        assert!(all[1].commit.starts_with("0229d717"));
    }

    #[test]
    fn mismatched_archive_is_rejected() {
        let e = pinned("esctest2").unwrap();
        assert!(verify(&e, b"nope").is_err());
        assert!(download("https://example.com/x.tar.gz").is_err());
    }
}
