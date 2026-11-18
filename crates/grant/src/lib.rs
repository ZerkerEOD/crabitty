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
//! Byte formats are normative in `WIRE.md` (this crate's directory), with
//! fixtures in `tests/fixtures/` that the Go services read too (27.2.4).
//!
//! # Transport
//! Requests go through [`hermitty_relay_client::Exchange`] (27.2.1), the
//! seam the daemon implements with the Phase 5 `net-fetch` helper under
//! the address policy with the URL's origin pinned (9.6). This crate links
//! no TLS and opens no socket.

#![forbid(unsafe_code)]

use std::io;
use std::path::Path;

use hermitty_crypto::{KeyId, PublicKey};
use hermitty_relay_client::Exchange;

mod client;
mod format;
pub mod fuzz;
mod install;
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
    /// Parses a grant token (at most 2 048 bytes; strict base64url, a
    /// 64-byte signature, a strict JSON payload with exactly the fields of
    /// 9.2, unknown or repeated fields refused, `iat ≤ exp ≤ iat + 7
    /// days`; `WIRE.md`). Never panics. The signature is not checked:
    /// clients never use a grant as an authorisation input (9.2).
    pub fn parse(s: &str) -> Result<Self, GrantError> {
        format::parse(s)
    }

    /// The token as received.
    #[must_use]
    pub fn raw(&self) -> &str {
        &self.raw
    }

    /// Whether the signature verifies under the service's grant key
    /// (`GET /v1/grant-key`): `Ed25519(GRANT_CONTEXT ‖ 0x00 ‖ first
    /// part)`. For fixtures and self-tests only, never an authorisation
    /// input on a client (9.2).
    #[must_use]
    pub fn verify(&self, grant_key: &[u8; 32]) -> bool {
        format::verify(&self.raw, grant_key)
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
    /// The service answered an error status with this code (9.3; `unknown`
    /// when its body was not a well-formed `{"error": code}`: nothing else
    /// of an error body is kept).
    Service {
        /// HTTP status.
        status: u16,
        /// Error code (1 to 32 bytes of `a-z`, `0-9`, `_`).
        code: String,
    },
}

impl std::fmt::Display for GrantError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(w) => write!(f, "invalid {w}"),
            Self::Exchange(m) => write!(f, "the service could not be reached: {m}"),
            Self::Service { status, code } => write!(f, "the service answered {status} {code}"),
        }
    }
}

impl std::error::Error for GrantError {}

/// `POST /v1/grant` for 1 to 16 subjects (distinct keys, a platform of
/// 14.2, names of at most 64 bytes without control characters) with the
/// URL's credential as the bearer, if it has one (9.3). One outcome per
/// subject, in request order; a grant answered for another subject or
/// service, or any malformed answer, fails the whole request.
pub fn request_grants(
    ex: &dyn Exchange,
    url: &ServiceUrl,
    subjects: &[Subject],
) -> Result<Vec<GrantOutcome>, GrantError> {
    client::request_grants(ex, url, subjects)
}

/// `POST /v1/deny` for at most 64 subjects (4.4; best effort). Nothing is
/// sent for an empty list.
pub fn deny(ex: &dyn Exchange, url: &ServiceUrl, subs: &[KeyId]) -> Result<(), GrantError> {
    client::deny(ex, url, subs)
}

/// The install id stored at `path` (16 random bytes, created at first need,
/// 0600; never derived from a key or hardware, 4.1). A planted, linked,
/// loose or damaged file is refused (`InvalidData`), never replaced (17).
pub fn install_id(path: &Path) -> io::Result<[u8; 16]> {
    install::install_id(path)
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
