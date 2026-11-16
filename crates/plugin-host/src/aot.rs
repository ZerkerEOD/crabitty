//! The ahead-of-time compilation cache (spec 4.3).
//!
//! Key: SHA-256 of the component (recorded at install in the manifest
//! index) and the runtime's fingerprint (wasmtime version, configuration
//! and target, from [`crate::runtime::fingerprint`]; wasmtime still checks its own header on load). File:
//! `<cache>/plugins/aot/<component-sha256>-<fingerprint>.cwasm`, written by
//! the plugin tool's `compile` subprocess, with a sidecar
//! `<same>.sha256` holding the SHA-256 of the `.cwasm` itself.
//!
//! **Integrity rule.** Deserialising a `.cwasm` runs its machine code, so a
//! planted or corrupted file is code execution. The cache directory is
//! user-writable, and so is everything else of the user's; the threat this
//! rule addresses is a *plugin* (or a broken disk) altering it, not another
//! process running as the user (spec 2.4: out of scope). Therefore:
//! 1. no capability can name a path under the application's cache, data,
//!    state or config directories (`Layout::is_protected`), and service
//!    sandboxes do not grant them;
//! 2. before loading, the host hashes the `.cwasm` and compares it with the
//!    sidecar, which the host wrote after the compiler subprocess exited
//!    successfully; any mismatch deletes both and recompiles;
//! 3. the component hash must equal the index's `entry_sha256`, which the
//!    installer recorded from the verified package.
//!
//! A keyed MAC (key in the OS keychain) was considered and rejected: it
//! would cost a keychain round trip on every activation and protects only
//! against an attacker who already runs code as the user.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// A cache key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AotKey {
    /// SHA-256 of the component.
    pub component: [u8; 32],
    /// [`Runtime::fingerprint`](crate::runtime::Runtime::fingerprint).
    pub fingerprint: u64,
}

impl AotKey {
    /// The file stem.
    pub fn stem(&self) -> String {
        format!(
            "{}-{:016x}",
            hermitty_plugin_package::hex(&self.component),
            self.fingerprint
        )
    }
}

/// Why a cached artefact was not used.
#[derive(Debug)]
pub enum AotError {
    /// Not in the cache: compile it.
    Missing,
    /// The `.cwasm` does not match its sidecar: deleted; compile again.
    Corrupt,
    /// I/O.
    Io(std::io::Error),
    /// wasmtime refused the artefact (another version or configuration).
    Incompatible(String),
}

/// The cache directory.
#[derive(Clone, Debug)]
pub struct AotCache {
    dir: PathBuf,
}

/// SHA-256 of bytes.
pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

impl AotCache {
    /// A cache in `dir` (`Layout::aot_dir`).
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// Path of the `.cwasm` for `key`.
    pub fn artefact(&self, key: &AotKey) -> PathBuf {
        self.dir.join(format!("{}.cwasm", key.stem()))
    }

    fn sidecar(&self, key: &AotKey) -> PathBuf {
        self.dir.join(format!("{}.sha256", key.stem()))
    }

    /// Records the sidecar after the compiler subprocess wrote the
    /// artefact (the host hashes what is on disk now).
    pub fn seal(&self, key: &AotKey) -> Result<(), AotError> {
        let bytes = std::fs::read(self.artefact(key)).map_err(AotError::Io)?;
        std::fs::write(
            self.sidecar(key),
            hermitty_plugin_package::hex(&sha256(&bytes)),
        )
        .map_err(AotError::Io)
    }

    /// Reads the artefact for `key` and checks it against its sidecar.
    /// Returns the bytes to deserialise.
    pub fn read_checked(&self, key: &AotKey) -> Result<Vec<u8>, AotError> {
        let art = self.artefact(key);
        let bytes = match std::fs::read(&art) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(AotError::Missing),
            Err(e) => return Err(AotError::Io(e)),
        };
        let expected = std::fs::read_to_string(self.sidecar(key)).unwrap_or_default();
        if expected.trim() != hermitty_plugin_package::hex(&sha256(&bytes)) {
            let _ = std::fs::remove_file(&art);
            let _ = std::fs::remove_file(self.sidecar(key));
            return Err(AotError::Corrupt);
        }
        Ok(bytes)
    }

    /// Loads a checked artefact into `engine`.
    #[allow(unsafe_code)]
    pub fn load(
        &self,
        engine: &wasmtime::Engine,
        key: &AotKey,
    ) -> Result<wasmtime::component::Component, AotError> {
        let bytes = self.read_checked(key)?;
        // SAFETY: `Component::deserialize` trusts its input to be a
        // wasmtime-produced artefact for this engine. `read_checked` just
        // verified the bytes against the sidecar the host wrote after its
        // own compiler subprocess produced them from a component whose hash
        // the installer recorded (integrity rule above); wasmtime itself
        // checks the version and configuration header and refuses a
        // mismatch with an error.
        unsafe { wasmtime::component::Component::deserialize(engine, &bytes) }
            .map_err(|e| AotError::Incompatible(e.to_string()))
    }

    /// The directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Removes artefacts that cannot be used any more: other
    /// fingerprints, components not in `live`, and leftovers that do not
    /// follow the naming scheme of this cache (spec 4.3, the tool's `gc`).
    /// Files of other kinds are left alone. Returns the removed names.
    pub fn gc(&self, live: &[[u8; 32]], fingerprint: u64) -> std::io::Result<Vec<String>> {
        let keep: Vec<String> = live
            .iter()
            .map(|c| {
                AotKey {
                    component: *c,
                    fingerprint,
                }
                .stem()
            })
            .collect();
        let mut removed = Vec::new();
        let rd = match std::fs::read_dir(&self.dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(removed),
            Err(e) => return Err(e),
        };
        for e in rd.flatten() {
            let Some(name) = e.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let Some(stem) = name
                .strip_suffix(".cwasm")
                .or_else(|| name.strip_suffix(".sha256"))
                .or_else(|| name.strip_suffix(".tmp"))
            else {
                continue;
            };
            let ours = stem.len() == 64 + 1 + 16
                && stem.as_bytes()[64] == b'-'
                && stem
                    .bytes()
                    .enumerate()
                    .all(|(i, b)| i == 64 || b.is_ascii_hexdigit());
            if !ours && !name.ends_with(".tmp") {
                continue;
            }
            if name.ends_with(".tmp") || !keep.iter().any(|k| k == stem) {
                std::fs::remove_file(e.path())?;
                removed.push(name);
            }
        }
        removed.sort();
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tampered_artefact_is_refused_and_removed() {
        let dir = std::env::temp_dir().join(format!("aot-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cache = AotCache::new(&dir);
        let key = AotKey {
            component: [1; 32],
            fingerprint: 7,
        };
        assert!(matches!(cache.read_checked(&key), Err(AotError::Missing)));
        std::fs::write(cache.artefact(&key), b"compiled").unwrap();
        cache.seal(&key).unwrap();
        assert_eq!(cache.read_checked(&key).unwrap(), b"compiled");
        std::fs::write(cache.artefact(&key), b"planted").unwrap();
        assert!(matches!(cache.read_checked(&key), Err(AotError::Corrupt)));
        assert!(!cache.artefact(&key).exists());
        // A planted artefact without a sidecar is refused too.
        std::fs::write(cache.artefact(&key), b"planted").unwrap();
        assert!(matches!(cache.read_checked(&key), Err(AotError::Corrupt)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gc_keeps_live_artefacts_only() {
        let dir = std::env::temp_dir().join(format!("aot-gc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cache = AotCache::new(&dir);
        let live = AotKey {
            component: [1; 32],
            fingerprint: 7,
        };
        let old_fp = AotKey {
            component: [1; 32],
            fingerprint: 8,
        };
        let gone = AotKey {
            component: [2; 32],
            fingerprint: 7,
        };
        for k in [&live, &old_fp, &gone] {
            std::fs::write(cache.artefact(k), b"x").unwrap();
            cache.seal(k).unwrap();
        }
        std::fs::write(dir.join("unrelated.txt"), b"keep").unwrap();
        std::fs::write(dir.join("half.tmp"), b"x").unwrap();
        let removed = cache.gc(&[[1; 32]], 7).unwrap();
        assert_eq!(removed.len(), 5, "{removed:?}");
        assert!(cache.read_checked(&live).is_ok());
        assert!(dir.join("unrelated.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
