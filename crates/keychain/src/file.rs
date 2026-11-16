//! The `file` backend (`docs/specs/remote-sessions.md` 18.3, item 3; ADR
//! 0113's headless decision): one 0600 file per entry in
//! `<state>/secrets/` (0700), with the checks of [`crate::secret_dir`].
//! The values are stored **unencrypted**; [`FileStore::WARNING`] is what
//! `doctor` and the daemon's start-up log say about it.

use std::path::Path;

use zeroize::Zeroizing;

use crate::secret_dir::{SecretDir, file_name, service_prefix};
use crate::{Keychain, KeychainError, check};

/// File extension of a file-backend entry.
pub const EXT: &str = ".secret";
/// Largest value stored (the `secret` helper's cap, so every backend
/// takes the same values).
pub const VALUE_MAX: usize = crate::tool_wire::VALUE_MAX;

/// Plain files in `<state>/secrets/`.
#[derive(Clone, Debug)]
pub struct FileStore {
    dir: SecretDir,
}

impl FileStore {
    /// What is reported when this backend is in use.
    pub const WARNING: &str = "secrets stored unencrypted on disk";

    /// The store of `state_dir` (its `secrets/` is created at the first
    /// write).
    pub fn new(state_dir: &Path) -> Self {
        Self {
            dir: SecretDir::new(state_dir),
        }
    }

    /// The secrets directory.
    pub fn dir(&self) -> &Path {
        self.dir.path()
    }

    /// Checks (and creates) the directory: ownership, no symbolic link,
    /// no group or other permission.
    pub fn check(&self) -> Result<(), KeychainError> {
        self.dir.check()
    }
}

impl Keychain for FileStore {
    fn get(&self, service: &str, name: &str) -> Result<Option<String>, KeychainError> {
        check(service, Some(name))?;
        let Some(bytes) = self.dir.read(&file_name(service, name, EXT)?, VALUE_MAX)? else {
            return Ok(None);
        };
        std::str::from_utf8(&bytes)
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
        let data = Zeroizing::new(value.as_bytes().to_vec());
        self.dir.write(&file_name(service, name, EXT)?, &data)
    }

    fn delete(&self, service: &str, name: &str) -> Result<(), KeychainError> {
        check(service, Some(name))?;
        self.dir.remove(&file_name(service, name, EXT)?).map(|_| ())
    }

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
