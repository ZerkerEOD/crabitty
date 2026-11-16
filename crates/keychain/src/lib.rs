//! The OS keychain (`docs/specs/plugins.md` 6.8; AGENTS.md: secrets live
//! only in the OS keychain).
//!
//! Entries are addressed by `(service, name)`. The plugin host builds the
//! service as `<app id>.plugin.<plugin id>`, so a plugin never names
//! another plugin's or the application's entries; this crate stores and
//! finds exactly the pair it is given and never writes anything to a file.
//!
//! - **Linux**: the Secret Service (freedesktop.org Secret Service API
//!   0.2) through GIO's D-Bus client ([`secret_service`]). The session bus
//!   is connected at the first call, which in the GUI is a plugin's
//!   `secrets` call, so never before the first frame. Items carry the
//!   attributes `xdg:schema` = [`SCHEMA`], `service` and `account`; the
//!   secret travels in a `plain` session (the bus is the user's own).
//!   A locked collection or item is unlocked through the service's own
//!   prompt (the keyring's dialog).
//! - **Windows**: Credential Manager generic credentials named
//!   `<service>/<name>` ([`credman`]). A service never contains `/`, so
//!   the first `/` separates the two and no name can reach another
//!   service's entries.
//! - Elsewhere, or with no keychain running: every call fails with
//!   [`KeychainError::Unavailable`] and a clear message. Nothing falls
//!   back to a file.

#[cfg(windows)]
pub mod credman;
#[cfg(all(target_os = "linux", feature = "fake-service"))]
pub mod fake;
#[cfg(target_os = "linux")]
pub mod secret_service;
pub mod tool_wire;

/// The session daemon's secret store (`docs/specs/remote-sessions.md`
/// 18.3): the Secret Service through the plugin tool's `secret` helper
/// (`tool`, when given and a session bus is reachable and unlocked), then
/// `systemd-creds --user`, then 0600 files in `<state_dir>/secrets/`.
///
/// WP-0 skeleton: no backend yet; every call fails with
/// [`KeychainError::Unavailable`]. WP-CRYPTO implements the chain (and
/// makes `gio` a default feature this crate builds without).
pub fn headless_chain(
    state_dir: &std::path::Path,
    tool: Option<&std::path::Path>,
) -> Box<dyn Keychain> {
    let _ = (state_dir, tool);
    Box::new(Unavailable(
        "the headless secret store is not implemented yet".into(),
    ))
}

/// The `xdg:schema` attribute of every item this crate creates.
pub fn schema() -> String {
    format!("{}.Secret", hermitty_brand::APP_ID)
}

/// See [`schema`]; the constant part, for documentation.
pub const SCHEMA: &str = "<app id>.Secret";

/// Why a keychain call failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeychainError {
    /// No keychain on this system or session (why, for the user).
    Unavailable(String),
    /// The user dismissed the keychain's unlock prompt.
    Cancelled,
    /// The service or name is malformed.
    Invalid(String),
    /// Anything else (the keychain's message).
    Failed(String),
}

impl std::fmt::Display for KeychainError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(m) => write!(f, "no keychain is available: {m}"),
            Self::Cancelled => f.write_str("the keychain stayed locked (the prompt was dismissed)"),
            Self::Invalid(m) => write!(f, "invalid keychain entry: {m}"),
            Self::Failed(m) => write!(f, "the keychain failed: {m}"),
        }
    }
}

impl std::error::Error for KeychainError {}

/// A keychain.
pub trait Keychain: Send + Sync {
    /// The value stored under `(service, name)`.
    fn get(&self, service: &str, name: &str) -> Result<Option<String>, KeychainError>;
    /// Stores a value (replacing the old one).
    fn set(&self, service: &str, name: &str, value: &str) -> Result<(), KeychainError>;
    /// Removes a value (no error when absent).
    fn delete(&self, service: &str, name: &str) -> Result<(), KeychainError>;
    /// Removes every value of `service`; returns how many were removed.
    fn purge(&self, service: &str) -> Result<usize, KeychainError>;
}

/// Checks a service and a name before they reach the keychain.
pub fn check(service: &str, name: Option<&str>) -> Result<(), KeychainError> {
    let bad = |s: &str| s.is_empty() || s.len() > 256 || s.chars().any(char::is_control);
    if bad(service) || service.contains('/') || service.contains('*') {
        return Err(KeychainError::Invalid("service".into()));
    }
    if let Some(n) = name
        && bad(n)
    {
        return Err(KeychainError::Invalid("name".into()));
    }
    Ok(())
}

/// No keychain on this platform.
#[derive(Debug, Default)]
pub struct Unavailable(pub String);

impl Keychain for Unavailable {
    fn get(&self, _: &str, _: &str) -> Result<Option<String>, KeychainError> {
        Err(KeychainError::Unavailable(self.0.clone()))
    }
    fn set(&self, _: &str, _: &str, _: &str) -> Result<(), KeychainError> {
        Err(KeychainError::Unavailable(self.0.clone()))
    }
    fn delete(&self, _: &str, _: &str) -> Result<(), KeychainError> {
        Err(KeychainError::Unavailable(self.0.clone()))
    }
    fn purge(&self, _: &str) -> Result<usize, KeychainError> {
        Err(KeychainError::Unavailable(self.0.clone()))
    }
}

/// This platform's keychain (connected lazily, at the first call).
pub fn platform() -> Box<dyn Keychain> {
    #[cfg(target_os = "linux")]
    {
        Box::new(secret_service::SecretService::session())
    }
    #[cfg(windows)]
    {
        Box::new(credman::CredentialManager)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        Box::new(Unavailable(
            "this platform has no supported keychain yet".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn services_and_names_are_checked() {
        assert!(check("io.example.App.plugin.dev.a.b", Some("token")).is_ok());
        assert!(check("a/b", Some("x")).is_err());
        assert!(check("a*", Some("x")).is_err());
        assert!(check("", Some("x")).is_err());
        assert!(check("a", Some("")).is_err());
        assert!(check("a", Some("x\u{0}")).is_err());
        assert!(check("a", None).is_ok());
        assert!(
            Unavailable("why".into())
                .get("a", "b")
                .unwrap_err()
                .to_string()
                .contains("no keychain is available: why")
        );
    }
}
