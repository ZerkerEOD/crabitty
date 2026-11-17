//! Grants and service URLs (`docs/specs/supporter-services.md` 9; ADR
//! 0123; ADR 0113 9).
//!
//! A grant is an Ed25519-signed statement by a service's grant key that a
//! subject key may use that service until an expiry (9.2). Clients parse
//! only `svc`, `sub` and `exp` (to schedule renewal); `lim`, `acct` and any
//! reason are never interpreted here and never reach a phone UI
//! (principle 8). The credential in a service URL is opaque: never parsed,
//! never shown except redacted, sent only as a bearer to the URL's own
//! origin (9.1, 9.5).
//!
//! # Ownership (spec 27)
//! WP-0 wrote [`Service`], [`ServiceUrl`], [`Subject`] and the types;
//! [`Grant::parse`], [`request_grants`], [`deny`], [`install_id`] and
//! [`testing::FakeGrantService`] are stubs answering
//! [`GrantError::NotBuilt`] until WP-GRANTC implements them.

#![forbid(unsafe_code)]

use std::io;
use std::path::Path;

use hermitty_crypto::{KeyId, PublicKey};
use hermitty_relay_client::Exchange;

mod client;
mod format;
pub mod testing;
mod url;

pub use url::ServiceUrl;

/// A hosted service (9.3). Complete.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Service {
    /// The relay (`relay`).
    Relay,
    /// Settings sync (`sync`).
    Sync,
    /// The broker (`tunnel`).
    Tunnel,
}

impl Service {
    /// Every service.
    pub const ALL: [Self; 3] = [Self::Relay, Self::Sync, Self::Tunnel];

    /// The grant's `svc` value.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Relay => "relay",
            Self::Sync => "sync",
            Self::Tunnel => "tunnel",
        }
    }

    /// The service of a `svc` value.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|v| v.as_str() == s)
    }
}

/// A grant as a client sees it (9.2): the fields it may read and the
/// token itself, which it stores and presents but never interprets
/// further.
#[derive(Clone, PartialEq, Eq)]
pub struct Grant {
    /// The service.
    pub svc: Service,
    /// The subject key's id.
    pub sub: KeyId,
    /// Expiry, Unix seconds.
    pub exp_s: u64,
    raw: String,
}

impl Grant {
    /// Parses a grant token (at most 2 048 bytes; strict JSON payload,
    /// unknown fields refused). The signature is not checked: clients never
    /// use a grant as an authorisation input (9.2). Stub.
    pub fn parse(s: &str) -> Result<Self, GrantError> {
        format::parse(s)
    }

    /// The token as received.
    #[must_use]
    pub fn raw(&self) -> &str {
        &self.raw
    }
}

/// A grant is kept out of logs (4.1): `Debug` shows its service, subject
/// and expiry only.
impl std::fmt::Debug for Grant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Grant")
            .field("svc", &self.svc)
            .field("sub", &self.sub.hex())
            .field("exp_s", &self.exp_s)
            .finish_non_exhaustive()
    }
}

/// Whether a subject is a device or a daemon (9.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SubjectClass {
    /// A device identity.
    Device,
    /// A daemon identity.
    Daemon,
}

impl SubjectClass {
    /// The request's `class` value.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Device => "device",
            Self::Daemon => "daemon",
        }
    }
}

/// A subject's platform (9.3, 14.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Platform {
    /// Linux.
    Linux,
    /// Windows.
    Windows,
    /// macOS.
    Macos,
    /// iOS.
    Ios,
    /// Android.
    Android,
    /// Anything else.
    Other,
}

impl Platform {
    /// The request's `platform` value.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Linux => "linux",
            Self::Windows => "windows",
            Self::Macos => "macos",
            Self::Ios => "ios",
            Self::Android => "android",
            Self::Other => "other",
        }
    }

    /// This build's platform.
    #[must_use]
    pub fn current() -> Self {
        if cfg!(target_os = "linux") {
            Self::Linux
        } else if cfg!(windows) {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::Macos
        } else if cfg!(target_os = "ios") {
            Self::Ios
        } else if cfg!(target_os = "android") {
            Self::Android
        } else {
            Self::Other
        }
    }
}

/// One subject of a grant request (9.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Subject {
    /// The subject key.
    pub key: PublicKey,
    /// Device or daemon.
    pub class: SubjectClass,
    /// Platform.
    pub platform: Platform,
    /// The holder's install id (4.1; never derived from a key).
    pub install_id: [u8; 16],
    /// A name the user typed on the services page, if any (26.2 item 18;
    /// at most 64 bytes).
    pub name: Option<String>,
}

/// One subject's answer from `POST /v1/grant`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GrantOutcome {
    /// Granted.
    Granted(Grant),
    /// Refused for this subject: the service's error code (9.3) and its
    /// reason (sanitised, at most 256 bytes; shown on the desktop services
    /// page only).
    Refused {
        /// The subject.
        sub: KeyId,
        /// `not_entitled`, `limited`, `unavailable`, ….
        code: String,
        /// The reason.
        reason: String,
    },
}

/// Why a grant operation failed. No variant carries the credential.
#[derive(Debug)]
pub enum GrantError {
    /// A malformed grant, URL or answer.
    Invalid(&'static str),
    /// The exchange failed (network, policy).
    Exchange(String),
    /// The service answered an error status with this code (9.3).
    Service {
        /// HTTP status.
        status: u16,
        /// Error code.
        code: String,
    },
    /// Not built yet (the WP-0 skeleton; WP-GRANTC).
    NotBuilt,
}

impl std::fmt::Display for GrantError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(w) => write!(f, "invalid {w}"),
            Self::Exchange(m) => write!(f, "the service could not be reached: {m}"),
            Self::Service { status, code } => write!(f, "the service answered {status} {code}"),
            Self::NotBuilt => f.write_str("grants are not built yet"),
        }
    }
}

impl std::error::Error for GrantError {}

/// `POST /v1/grant` for 1 to 16 subjects with the URL's credential as the
/// bearer (9.3). Stub.
pub fn request_grants(
    ex: &dyn Exchange,
    url: &ServiceUrl,
    subjects: &[Subject],
) -> Result<Vec<GrantOutcome>, GrantError> {
    client::request_grants(ex, url, subjects)
}

/// `POST /v1/deny` for at most 64 subjects (4.4; best effort). Stub.
pub fn deny(ex: &dyn Exchange, url: &ServiceUrl, subs: &[KeyId]) -> Result<(), GrantError> {
    client::deny(ex, url, subs)
}

/// The install id stored at `path` (16 random bytes, created at first need,
/// 0600; never derived from a key or hardware, 4.1). Stub.
pub fn install_id(path: &Path) -> io::Result<[u8; 16]> {
    let _ = path;
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "install ids are not built yet",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_names() {
        for s in Service::ALL {
            assert_eq!(Service::parse(s.as_str()), Some(s));
        }
        assert_eq!(Service::Tunnel.as_str(), "tunnel");
        assert_eq!(Service::parse("Relay"), None);
    }
}
