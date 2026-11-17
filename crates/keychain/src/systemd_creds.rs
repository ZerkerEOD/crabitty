//! The `systemd-creds` backend (`docs/specs/remote-sessions.md` 18.3,
//! item 2): user-scoped credentials encrypted by `systemd-creds --user`
//! (systemd 256 or later), kept as `<state>/secrets/<entry>.cred`.
//!
//! From the `systemd-creds(1)` manual page (systemd 262, read
//! 2026-11-16): `encrypt input|- output|-` and `decrypt input|- [output|-]`
//! read standard input and write standard output for `-`; `--name=` sets
//! the credential name embedded at encryption and checked at decryption
//! (needed when the paths are `-`); `--user` (added in 256) makes a
//! user-scoped credential bound to the calling user's UID and the
//! machine id; the output is Base64 text; exit status 0 is success.
//! Unverified: the behaviour of `--user` on every systemd from 256 on
//! (the live test runs only with `<P>_TEST_SYSTEMD_CREDS=1`).
//!
//! - The value travels on standard input and output only: argv is
//!   `--user encrypt --name=<entry> - -` and `--user decrypt
//!   --name=<entry> - -`, where `<entry>` is the file name without `.cred`
//!   (so a renamed file does not decrypt as another entry). The file is
//!   read and written by this crate with [`crate::secret_dir`]'s checks,
//!   never by `systemd-creds`.
//! - Availability is decided once: the binary is found, `--version` says
//!   256 or later, and an encrypt-decrypt round trip of a probe value
//!   succeeds. Otherwise every call is [`KeychainError::Unavailable`] with
//!   the reason, except a read of an entry whose `.cred` file exists, which
//!   is [`KeychainError::Failed`]: a credential that cannot be decrypted
//!   now must not look absent (the chain would then create a new key in a
//!   lower backend).
//! - After a successful probe, a failing encrypt or decrypt is
//!   [`KeychainError::Failed`], so the chain never falls through to
//!   plaintext files because a credential went wrong.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use zeroize::Zeroizing;

use crate::helper::{RunError, run};
use crate::secret_dir::{SecretDir, file_name, service_prefix};
use crate::{Keychain, KeychainError, check};

/// File extension of a credential.
pub const EXT: &str = ".cred";
/// The first systemd with `--user` credentials.
pub const MIN_VERSION: u32 = 256;
/// Longest wait for one `systemd-creds` run (a TPM can be slow).
pub const TIMEOUT: Duration = Duration::from_secs(30);
/// Largest value stored (as in the other backends).
pub const VALUE_MAX: usize = crate::tool_wire::VALUE_MAX;
/// Largest credential file read back (Base64 of the value plus headers).
const CRED_MAX: usize = VALUE_MAX * 2 + (16 << 10);
/// Where the binary is looked for, before `PATH`.
const CANDIDATES: &[&str] = &["/usr/bin/systemd-creds", "/bin/systemd-creds"];
/// The credential name of the availability probe.
const PROBE_NAME: &str = "probe";

/// `systemd-creds --user`.
#[derive(Debug)]
pub struct SystemdCreds {
    binary: Option<PathBuf>,
    dir: SecretDir,
    timeout: Duration,
    ready: OnceLock<Result<(), String>>,
}

/// The binary on this system, if any.
pub fn find_binary() -> Option<PathBuf> {
    if let Some(p) = CANDIDATES.iter().map(Path::new).find(|p| p.is_file()) {
        return Some(p.to_path_buf());
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|d| d.is_absolute())
        .map(|d| d.join("systemd-creds"))
        .find(|p| p.is_file())
}

/// The version number in `systemd-creds --version`'s first line
/// (`systemd 262 (262.2-1-arch)`).
pub fn parse_version(out: &str) -> Option<u32> {
    let mut words = out.lines().next()?.split_whitespace();
    (words.next()? == "systemd").then_some(())?;
    words.next()?.parse().ok()
}

impl SystemdCreds {
    /// With the system's binary ([`find_binary`]), storing in
    /// `<state_dir>/secrets/`.
    pub fn new(state_dir: &Path) -> Self {
        Self::with_binary(find_binary(), state_dir)
    }

    /// With a given binary (tests: a fake), or none (always unavailable).
    pub fn with_binary(binary: Option<PathBuf>, state_dir: &Path) -> Self {
        Self {
            binary,
            dir: SecretDir::new(state_dir),
            timeout: TIMEOUT,
            ready: OnceLock::new(),
        }
    }

    /// With another deadline (tests).
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn exec(&self, args: &[&str], input: &[u8], cap: usize) -> Result<Zeroizing<Vec<u8>>, String> {
        let bin = self
            .binary
            .as_ref()
            .ok_or_else(|| "systemd-creds is not installed".to_owned())?;
        let out = match run(Command::new(bin).args(args), input, cap, self.timeout) {
            Ok(o) => o,
            Err(RunError::Spawn(e)) => return Err(format!("cannot run {}: {e}", bin.display())),
            Err(RunError::TimedOut) => return Err("systemd-creds did not finish in time".into()),
            Err(RunError::TooLarge) => return Err("systemd-creds wrote too much".into()),
        };
        if !out.status.success() {
            return Err(if out.stderr.is_empty() {
                format!("systemd-creds failed ({})", out.status)
            } else {
                format!("systemd-creds failed: {}", out.stderr)
            });
        }
        Ok(out.stdout)
    }

    fn encrypt(&self, name: &str, plain: &[u8]) -> Result<Zeroizing<Vec<u8>>, String> {
        let n = format!("--name={name}");
        self.exec(&["--user", "encrypt", &n, "-", "-"], plain, CRED_MAX)
    }

    fn decrypt(&self, name: &str, cred: &[u8]) -> Result<Zeroizing<Vec<u8>>, String> {
        let n = format!("--name={name}");
        self.exec(&["--user", "decrypt", &n, "-", "-"], cred, VALUE_MAX)
    }

    fn probe_once(&self) -> Result<(), String> {
        let v = self.exec(&["--version"], &[], 64 << 10)?;
        let text = String::from_utf8_lossy(&v);
        match parse_version(&text) {
            Some(n) if n >= MIN_VERSION => {}
            Some(n) => {
                return Err(format!(
                    "systemd {n} is older than {MIN_VERSION} (no user credentials)"
                ));
            }
            None => return Err("systemd-creds --version is not understood".into()),
        }
        let sample = b"availability probe";
        let cred = self.encrypt(PROBE_NAME, sample)?;
        let back = self.decrypt(PROBE_NAME, &cred)?;
        if back.as_slice() != sample {
            return Err("systemd-creds did not round-trip a probe value".into());
        }
        Ok(())
    }

    /// Whether `systemd-creds --user` works here (decided once).
    pub fn probe(&self) -> Result<(), KeychainError> {
        self.ready
            .get_or_init(|| self.probe_once())
            .clone()
            .map_err(KeychainError::Unavailable)
    }

    fn entry(service: &str, name: &str) -> Result<(String, String), KeychainError> {
        let file = file_name(service, name, EXT)?;
        let stem = file[..file.len() - EXT.len()].to_owned();
        Ok((file, stem))
    }
}

impl Keychain for SystemdCreds {
    fn get(&self, service: &str, name: &str) -> Result<Option<String>, KeychainError> {
        check(service, Some(name))?;
        let (file, stem) = Self::entry(service, name)?;
        if let Err(e) = self.probe() {
            if self.dir.exists(&file) {
                return Err(KeychainError::Failed(format!(
                    "{} was stored with systemd-creds, which is not usable now ({e})",
                    self.dir.path().join(&file).display()
                )));
            }
            return Err(e);
        }
        let Some(cred) = self.dir.read(&file, CRED_MAX)? else {
            return Ok(None);
        };
        let plain = self.decrypt(&stem, &cred).map_err(KeychainError::Failed)?;
        std::str::from_utf8(&plain)
            .map(|s| Some(s.to_owned()))
            .map_err(|_| KeychainError::Failed("the stored value is not text".into()))
    }

    fn set(&self, service: &str, name: &str, value: &str) -> Result<(), KeychainError> {
        check(service, Some(name))?;
        if value.len() > VALUE_MAX {
            return Err(KeychainError::Invalid(format!(
                "values are at most {VALUE_MAX} bytes"
            )));
        }
        let (file, stem) = Self::entry(service, name)?;
        self.probe()?;
        let cred = self
            .encrypt(&stem, value.as_bytes())
            .map_err(KeychainError::Failed)?;
        self.dir.write(&file, &cred)
    }

    /// Removes the credential file; needs no `systemd-creds`.
    fn delete(&self, service: &str, name: &str) -> Result<(), KeychainError> {
        check(service, Some(name))?;
        let (file, _) = Self::entry(service, name)?;
        self.dir.remove(&file).map(|_| ())
    }

    /// Removes the service's credential files; needs no `systemd-creds`.
    fn purge(&self, service: &str) -> Result<usize, KeychainError> {
        check(service, None)?;
        let prefix = service_prefix(service);
        let mut n = 0;
        for f in self.dir.list()? {
            if f.starts_with(&prefix) && f.ends_with(EXT) && self.dir.remove(&f)? {
                n += 1;
            }
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(
            parse_version("systemd 262 (262.2-1-arch)\n+PAM +AUDIT"),
            Some(262)
        );
        assert_eq!(parse_version("systemd 255 (255.4-1ubuntu8)"), Some(255));
        assert_eq!(parse_version("elogind 252"), None);
        assert_eq!(parse_version(""), None);
    }
}
