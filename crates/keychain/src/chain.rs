//! The session daemon's secret store (`docs/specs/remote-sessions.md`
//! 18.3; ADR 0113's headless decision; ADR 0127's Phase 5 amendment).
//!
//! **Order.** (1) the Secret Service through the plugin tool's `secret`
//! helper, when a tool is given; (2) `systemd-creds --user` (Linux,
//! systemd 256 or later); (3) 0600 files in `<state>/secrets/`. On
//! Windows the chain is Credential Manager alone. On macOS it is the
//! Keychain through the same helper alone, with no file store: without a
//! helper, or when the Keychain cannot be used, every call is refused
//! with a sentence.
//!
//! **What moves on and what does not.** Only
//! [`KeychainError::Unavailable`] passes a call to the next backend: no
//! session bus, no Secret Service or no default collection (the helper's
//! status 2), a helper that cannot be started or does not answer, no
//! usable `systemd-creds`. Every other error ends the call and is
//! returned: a locked keyring or one whose unlock prompt was dismissed
//! ([`KeychainError::Locked`], the helper's status 4), a keyring that failed, a
//! credential that does not decrypt (including one stored with
//! `systemd-creds` while it is unusable), a malformed helper answer, a
//! secrets directory or file that is not ours, is a symbolic link, is
//! not a regular file or has group or other permissions. So a secret is
//! never written to a weaker backend because a stronger one went wrong,
//! and nothing is repaired or replaced silently.
//!
//! - `get` asks each backend in order and answers the first value found.
//! - `set` stores in the first backend that is available, then removes
//!   the entry from the others (best effort), so no stale or plaintext
//!   copy stays behind to shadow it.
//! - `delete` and `purge` go to every backend.
//!
//! **Locked keyring.** A daemon that starts before the keyring is
//! unlocked gets [`KeychainError::Locked`] for every call until it is
//! unlocked; it never creates a secret (an identity key) in a weaker
//! backend that a later unlock would then shadow. [`HeadlessChain::active`]
//! names the Secret Service while it is locked.

use std::path::Path;

use crate::{Keychain, KeychainError};

/// One backend of the chain, in chain order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Backend {
    /// The Secret Service through the plugin tool's `secret` helper.
    SecretService,
    /// The macOS Keychain through the plugin tool's `secret` helper.
    Keychain,
    /// `systemd-creds --user`, files in `<state>/secrets/*.cred`.
    SystemdCreds,
    /// Unencrypted 0600 files in `<state>/secrets/`.
    File,
    /// Windows Credential Manager.
    CredentialManager,
}

impl Backend {
    /// A short name for logs and `doctor`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::SecretService => "secret-service",
            Self::Keychain => "keychain",
            Self::SystemdCreds => "systemd-creds",
            Self::File => "file",
            Self::CredentialManager => "credential-manager",
        }
    }

    /// What `doctor` and the daemon's start-up log must say about it
    /// (spec 18.3), if anything.
    #[must_use]
    pub fn warning(self) -> Option<&'static str> {
        match self {
            Self::File => Some("secrets stored unencrypted on disk"),
            _ => None,
        }
    }
}

/// A chain member: a keychain that can say whether it is usable.
trait Member: Keychain {
    fn probe(&self) -> Result<(), KeychainError>;
}

#[cfg(unix)]
impl Member for crate::tool::ToolStore {
    fn probe(&self) -> Result<(), KeychainError> {
        crate::tool::ToolStore::probe(self)
    }
}

/// The member that stands where the Keychain would on macOS when the
/// helper is missing: every call is refused with its reason.
#[cfg(target_os = "macos")]
impl Member for crate::Unavailable {
    fn probe(&self) -> Result<(), KeychainError> {
        Err(KeychainError::Unavailable(self.0.clone()))
    }
}

#[cfg(target_os = "linux")]
impl Member for crate::systemd_creds::SystemdCreds {
    fn probe(&self) -> Result<(), KeychainError> {
        crate::systemd_creds::SystemdCreds::probe(self)
    }
}

#[cfg(unix)]
impl Member for crate::file::FileStore {
    fn probe(&self) -> Result<(), KeychainError> {
        self.check()
    }
}

#[cfg(windows)]
impl Member for crate::credman::CredentialManager {
    fn probe(&self) -> Result<(), KeychainError> {
        Ok(())
    }
}

/// The headless chain ([`headless_chain`]).
pub struct HeadlessChain {
    members: Vec<(Backend, Box<dyn Member>)>,
}

impl std::fmt::Debug for HeadlessChain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeadlessChain")
            .field("backends", &self.backends())
            .finish()
    }
}

impl HeadlessChain {
    /// The chain of this platform for `state_dir` (absolute), with the
    /// plugin tool at `tool` when given.
    #[must_use]
    pub fn new(state_dir: &Path, tool: Option<&Path>) -> Self {
        let chain = Self {
            members: Vec::new(),
        };
        #[cfg(all(unix, not(target_os = "macos")))]
        let chain = match tool {
            Some(t) => chain.with_tool(crate::tool::ToolStore::new(t)),
            None => chain,
        };
        // The Keychain or a refusal; never a file (no file store here).
        #[cfg(target_os = "macos")]
        let chain = {
            let _ = state_dir;
            match tool {
                Some(t) => chain.with_tool(crate::tool::ToolStore::new(t)),
                None => chain.with_member(
                    Backend::Keychain,
                    Box::new(crate::Unavailable(
                        "the secret helper is not installed beside this program, and on this \
                         system secrets are kept only in the Keychain, never in files"
                            .into(),
                    )),
                ),
            }
        };
        #[cfg(target_os = "linux")]
        let chain = chain.with_systemd_creds(crate::systemd_creds::SystemdCreds::new(state_dir));
        #[cfg(all(unix, not(target_os = "macos")))]
        let chain = chain.with_file(crate::file::FileStore::new(state_dir));
        #[cfg(windows)]
        let chain = {
            let _ = (state_dir, tool);
            chain.with_member(
                Backend::CredentialManager,
                Box::new(crate::credman::CredentialManager),
            )
        };
        #[cfg(not(any(unix, windows)))]
        let _ = (state_dir, tool);
        chain
    }

    /// An empty chain (every call is unavailable); add backends with the
    /// `with_*` methods, which keep the chain order whatever order they
    /// are called in (tests use fakes this way).
    #[must_use]
    pub fn empty() -> Self {
        Self {
            members: Vec::new(),
        }
    }

    fn with_member(mut self, kind: Backend, m: Box<dyn Member>) -> Self {
        self.members.retain(|(k, _)| *k != kind);
        self.members.push((kind, m));
        self.members.sort_by_key(|(k, _)| *k);
        self
    }

    /// With the plugin tool's `secret` helper: the Secret Service, or on
    /// macOS the Keychain.
    #[cfg(unix)]
    #[must_use]
    pub fn with_tool(self, tool: crate::tool::ToolStore) -> Self {
        #[cfg(target_os = "macos")]
        let kind = Backend::Keychain;
        #[cfg(not(target_os = "macos"))]
        let kind = Backend::SecretService;
        self.with_member(kind, Box::new(tool))
    }

    /// With `systemd-creds`.
    #[cfg(target_os = "linux")]
    #[must_use]
    pub fn with_systemd_creds(self, creds: crate::systemd_creds::SystemdCreds) -> Self {
        self.with_member(Backend::SystemdCreds, Box::new(creds))
    }

    /// With the file store.
    #[cfg(unix)]
    #[must_use]
    pub fn with_file(self, file: crate::file::FileStore) -> Self {
        self.with_member(Backend::File, Box::new(file))
    }

    /// The backends, in chain order.
    #[must_use]
    pub fn backends(&self) -> Vec<Backend> {
        self.members.iter().map(|(k, _)| *k).collect()
    }

    /// The backend a new secret would be stored in now: the first whose
    /// probe passes (the helper's `probe`, the `systemd-creds` round
    /// trip, the secrets directory check), or that is locked (calls fail
    /// until it is unlocked; the chain does not move on). Any other error
    /// than `Unavailable` and `Locked` is returned as it is (for the file
    /// store: the directory is unsafe, and the daemon refuses to start).
    pub fn active(&self) -> Result<Backend, KeychainError> {
        let mut why = Vec::new();
        for (kind, m) in &self.members {
            match m.probe() {
                Ok(()) | Err(KeychainError::Locked(_)) => return Ok(*kind),
                Err(KeychainError::Unavailable(w)) => why.push(format!("{}: {w}", kind.name())),
                Err(e) => return Err(e),
            }
        }
        Err(unavailable(why))
    }
}

fn unavailable(why: Vec<String>) -> KeychainError {
    if why.is_empty() {
        KeychainError::Unavailable("no secret store is configured on this platform".into())
    } else {
        KeychainError::Unavailable(why.join("; "))
    }
}

impl Keychain for HeadlessChain {
    fn get(&self, service: &str, name: &str) -> Result<Option<String>, KeychainError> {
        crate::check(service, Some(name))?;
        let mut why = Vec::new();
        let mut answered = false;
        for (kind, m) in &self.members {
            match m.get(service, name) {
                Ok(Some(v)) => return Ok(Some(v)),
                Ok(None) => answered = true,
                Err(KeychainError::Unavailable(w)) => why.push(format!("{}: {w}", kind.name())),
                Err(e) => return Err(e),
            }
        }
        if answered {
            Ok(None)
        } else {
            Err(unavailable(why))
        }
    }

    fn set(&self, service: &str, name: &str, value: &str) -> Result<(), KeychainError> {
        crate::check(service, Some(name))?;
        let mut why = Vec::new();
        for (i, (kind, m)) in self.members.iter().enumerate() {
            match m.set(service, name, value) {
                Ok(()) => {
                    for (j, (_, other)) in self.members.iter().enumerate() {
                        if j != i {
                            let _ = other.delete(service, name);
                        }
                    }
                    return Ok(());
                }
                Err(KeychainError::Unavailable(w)) => why.push(format!("{}: {w}", kind.name())),
                Err(e) => return Err(e),
            }
        }
        Err(unavailable(why))
    }

    fn delete(&self, service: &str, name: &str) -> Result<(), KeychainError> {
        crate::check(service, Some(name))?;
        let mut why = Vec::new();
        let mut first_err = None;
        let mut reached = false;
        for (kind, m) in &self.members {
            match m.delete(service, name) {
                Ok(()) => reached = true,
                Err(KeychainError::Unavailable(w)) => why.push(format!("{}: {w}", kind.name())),
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        match first_err {
            Some(e) => Err(e),
            None if reached => Ok(()),
            None => Err(unavailable(why)),
        }
    }

    fn purge(&self, service: &str) -> Result<usize, KeychainError> {
        crate::check(service, None)?;
        let mut why = Vec::new();
        let mut first_err = None;
        let mut reached = false;
        let mut n = 0;
        for (kind, m) in &self.members {
            match m.purge(service) {
                Ok(k) => {
                    reached = true;
                    n += k;
                }
                Err(KeychainError::Unavailable(w)) => why.push(format!("{}: {w}", kind.name())),
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        match first_err {
            Some(e) => Err(e),
            None if reached => Ok(n),
            None => Err(unavailable(why)),
        }
    }
}

/// The session daemon's secret store (spec 18.3): a [`HeadlessChain`]
/// for `state_dir` (absolute) with the plugin tool at `tool` when given.
/// Nothing is started or created until the first call.
#[must_use]
pub fn headless_chain(state_dir: &Path, tool: Option<&Path>) -> Box<dyn Keychain> {
    Box::new(HeadlessChain::new(state_dir, tool))
}
