//! The pinned oracle manifest (`oracles.toml`), the user cache location, and
//! the explicit, verified download (ADR 0101).
//!
//! Nothing in this module touches the network except [`fetch`], which only the
//! `fetch-oracle` command calls. Tests only read the cache and skip when the
//! oracle is absent.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use sha2::{Digest as _, Sha256};

use crate::BoxError;

/// The committed manifest, embedded so the binary and tests agree on the pin.
pub const MANIFEST_TOML: &str = include_str!("../oracles.toml");

/// Only this origin is accepted for oracle downloads.
const ALLOWED_ORIGIN: &str = "https://release.files.ghostty.org/";

/// Upper bound on any single download, as a guard against a misbehaving server.
const MAX_DOWNLOAD: u64 = 16 * 1024 * 1024;

/// One pinned oracle.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OracleEntry {
    /// Short name, for example `ghostty-vt`.
    pub name: String,
    /// Upstream version.
    pub version: String,
    /// Licence of the oracle binary (it is never redistributed).
    pub licence: String,
    /// Release directory URL, ending in `/`.
    pub base_url: String,
    /// File name of the module inside the release directory.
    pub file: String,
    /// Expected size in bytes.
    pub size: u64,
    /// Expected SHA-256, lower-case hex.
    pub sha256: String,
    /// Name of the signed checksum list in the release directory.
    pub sums_file: String,
    /// The publisher's minisign public key (base64).
    pub minisign_key: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    oracle: Vec<OracleEntry>,
}

/// Parses the embedded manifest and returns the entry called `name`.
pub fn pinned(name: &str) -> Result<OracleEntry, BoxError> {
    let manifest: Manifest = toml::from_str(MANIFEST_TOML)?;
    manifest
        .oracle
        .into_iter()
        .find(|o| o.name == name)
        .ok_or_else(|| format!("oracle {name:?} is not pinned in oracles.toml").into())
}

/// The libghostty-vt WebAssembly oracle pin.
pub fn ghostty_vt() -> Result<OracleEntry, BoxError> {
    pinned("ghostty-vt")
}

/// Environment variable that points at an oracle file outside the cache
/// (still SHA-256 checked). Derived from the brand so the name is not
/// hard-coded here.
pub fn override_env_var() -> String {
    format!(
        "{}_VT_ORACLE",
        hermitty_brand::BINARY_NAME.to_ascii_uppercase()
    )
}

/// The per-user cache directory for conformance artefacts:
/// `<platform cache dir>/<brand dir>/conformance`.
///
/// Linux and other Unix: `$XDG_CACHE_HOME` if absolute, else `$HOME/.cache`.
/// macOS: `$HOME/Library/Caches`. Windows: `%LOCALAPPDATA%`.
pub fn cache_dir() -> Result<PathBuf, BoxError> {
    let base = platform_cache_base().ok_or("cannot determine the user cache directory")?;
    Ok(base.join(hermitty_brand::DIR_NAME).join("conformance"))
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

/// Where the pinned file lives in the cache. The hash prefix in the name keeps
/// two pins of the same file name apart.
pub fn cached_path(entry: &OracleEntry) -> Result<PathBuf, BoxError> {
    Ok(cache_dir()?
        .join("oracles")
        .join(format!("{}-{}", &entry.sha256[..12], entry.file)))
}

/// Lower-case hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Checks size and SHA-256 of `bytes` against the pin.
pub fn verify_pinned(entry: &OracleEntry, bytes: &[u8]) -> Result<(), BoxError> {
    if bytes.len() as u64 != entry.size {
        return Err(format!(
            "{}: size {} does not match the pinned size {}",
            entry.file,
            bytes.len(),
            entry.size
        )
        .into());
    }
    let got = sha256_hex(bytes);
    if got != entry.sha256 {
        return Err(format!(
            "{}: SHA-256 {got} does not match the pinned {}",
            entry.file, entry.sha256
        )
        .into());
    }
    Ok(())
}

/// Result of looking for the oracle without touching the network.
#[derive(Debug)]
pub enum Located {
    /// Found and verified. The bytes are exactly what passed verification.
    Ready {
        /// Where the file was read from.
        path: PathBuf,
        /// The verified module bytes.
        bytes: Vec<u8>,
    },
    /// Not present: tests should skip, the CLI should tell the user to fetch.
    Absent(String),
}

/// Finds the oracle via the override variable or the cache and verifies it.
///
/// A file that is present but fails verification is an error, not a skip:
/// silently ignoring a tampered or corrupted oracle would hide a real problem.
pub fn locate(entry: &OracleEntry) -> Result<Located, BoxError> {
    let var = override_env_var();
    let path = match env_path(&var) {
        Some(p) => p,
        None => cached_path(entry)?,
    };
    let bytes = match fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Located::Absent(format!(
                "oracle {} {} not found at {}. Run `cargo run -p {} -- fetch-oracle` \
                 (needs network once), or set {var} to a local copy of {}.",
                entry.name,
                entry.version,
                path.display(),
                env!("CARGO_PKG_NAME"),
                entry.file
            )));
        }
        Err(e) => return Err(format!("reading {}: {e}", path.display()).into()),
    };
    verify_pinned(entry, &bytes).map_err(|e| format!("{} (file: {})", e, path.display()))?;
    Ok(Located::Ready { path, bytes })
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

/// Finds the checksum that a `SHA256SUMS` listing gives for `file`.
pub fn sums_entry<'a>(sums: &'a str, file: &str) -> Option<&'a str> {
    sums.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let hash = parts.next()?;
        let name = parts.next()?.trim_start_matches('*');
        (name == file && parts.next().is_none()).then_some(hash)
    })
}

/// Verifies a minisign signature over `data` with the pinned public key.
pub fn verify_signature(
    entry: &OracleEntry,
    data: &[u8],
    sig_text: &str,
) -> Result<String, BoxError> {
    let pk = minisign_verify::PublicKey::from_base64(&entry.minisign_key)
        .map_err(|e| format!("bad pinned minisign key: {e}"))?;
    let sig = minisign_verify::Signature::decode(sig_text)
        .map_err(|e| format!("cannot decode minisign signature: {e}"))?;
    pk.verify(data, &sig, false)
        .map_err(|e| format!("minisign signature verification FAILED: {e}"))?;
    Ok(sig.trusted_comment().to_string())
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

/// Downloads, verifies and caches the oracle. Returns a human-readable log.
///
/// Steps: fetch `SHA256SUMS` and `SHA256SUMS.minisig`; verify the signature
/// with the pinned key; require that the signed list names the pinned hash for
/// the file; fetch the file; check size and hash; write it atomically to the
/// cache. If a verified copy is already cached, nothing is downloaded.
pub fn fetch(entry: &OracleEntry) -> Result<Vec<String>, BoxError> {
    let mut log = Vec::new();
    let dest = cached_path(entry)?;
    if let Ok(existing) = fs::read(&dest)
        && verify_pinned(entry, &existing).is_ok()
    {
        log.push(format!("already cached and verified: {}", dest.display()));
        return Ok(log);
    }

    let sums_url = format!("{}{}", entry.base_url, entry.sums_file);
    let sums = download(&sums_url)?;
    let sig = download(&format!("{sums_url}.minisig"))?;
    let sig_text = String::from_utf8(sig).map_err(|_| "signature file is not UTF-8")?;
    let trusted = verify_signature(entry, &sums, &sig_text)?;
    log.push(format!(
        "minisign signature on {} verified with pinned key (trusted comment: {trusted})",
        entry.sums_file
    ));

    let sums_text = String::from_utf8(sums).map_err(|_| "checksum list is not UTF-8")?;
    let listed = sums_entry(&sums_text, &entry.file)
        .ok_or_else(|| format!("{} does not list {}", entry.sums_file, entry.file))?;
    if listed != entry.sha256 {
        return Err(format!(
            "signed {} lists {listed} for {}, but oracles.toml pins {}",
            entry.sums_file, entry.file, entry.sha256
        )
        .into());
    }
    log.push(format!(
        "signed checksum list agrees with the pin: {listed}"
    ));

    let bytes = download(&format!("{}{}", entry.base_url, entry.file))?;
    verify_pinned(entry, &bytes)?;
    write_atomic(&dest, &bytes)?;
    log.push(format!(
        "downloaded {} ({} bytes), SHA-256 verified, cached at {}",
        entry.file,
        bytes.len(),
        dest.display()
    ));
    Ok(log)
}

/// Installs a local copy (for example from a CI cache or an air-gapped
/// transfer) into the cache after verifying it against the pin.
pub fn install_from(entry: &OracleEntry, src: &Path) -> Result<PathBuf, BoxError> {
    let bytes = fs::read(src).map_err(|e| format!("reading {}: {e}", src.display()))?;
    verify_pinned(entry, &bytes)?;
    let dest = cached_path(entry)?;
    write_atomic(&dest, &bytes)?;
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_parses_and_pins_https_origin() {
        let e = ghostty_vt().unwrap();
        assert_eq!(e.version, "1.0.1");
        assert!(e.base_url.starts_with(ALLOWED_ORIGIN));
        assert!(e.base_url.ends_with('/'));
        assert_eq!(e.sha256.len(), 64);
        assert!(
            e.sha256
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
    }

    #[test]
    fn sums_parsing() {
        let sums = "aa  other.wasm\nbb  ghostty-vt-1.0.1.wasm\ncc *x.zip\n";
        assert_eq!(sums_entry(sums, "ghostty-vt-1.0.1.wasm"), Some("bb"));
        assert_eq!(sums_entry(sums, "x.zip"), Some("cc"));
        assert_eq!(sums_entry(sums, "missing"), None);
    }

    #[test]
    fn hash_mismatch_is_rejected() {
        let e = ghostty_vt().unwrap();
        let err = verify_pinned(&e, b"not the oracle").unwrap_err();
        assert!(err.to_string().contains("size"));
    }

    #[test]
    fn signature_check_rejects_garbage() {
        let e = ghostty_vt().unwrap();
        assert!(verify_signature(&e, b"data", "not a signature").is_err());
    }

    #[test]
    fn refuses_other_origins() {
        assert!(download("http://example.com/x").is_err());
    }
}
