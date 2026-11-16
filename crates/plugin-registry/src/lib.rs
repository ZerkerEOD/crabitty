//! Registry client (`docs/specs/plugins.md` section 10).
//!
//! **Network rule.** No registry is configured by default
//! (`plugins.registry_url` is empty) and nothing in this crate runs unless
//! the user asks: `+plugin search|install|update|outdated|sync` or the
//! plugin page's "Check for updates" / "Install". A [`Client`] without a
//! configured URL refuses every operation with
//! [`RegistryError::NotConfigured`] before touching its transport. There is
//! no background check, no telemetry, and the request carries no
//! identifier: no cookies, no `User-Agent`, no query parameters. Requests
//! go to the configured registry base URL and to the artefact URLs its
//! signed index names (relative to the base, or on a host listed in the
//! index's signed `artifact_hosts`).
//!
//! **Protocol** (read-only; served by the services repository's registry,
//! any static file server, or a local directory as a `file://` URL):
//! - `GET <base>/v1/index.json` (conditional: `If-None-Match`,
//!   `If-Modified-Since`) and `GET <base>/v1/index.json.minisig`: the
//!   [`RegistryIndex`], signed by the registry key the user pinned
//!   ([`Client::pin_key`], shown by its fingerprint), with the trusted
//!   comment [`index::trusted_comment`].
//! - `GET <base>/v1/publishers.toml` and `.minisig`: the publisher list,
//!   signed by the project root key (plugin-package `signature`); not
//!   requested while no root key exists.
//! - `GET <artifact url>` and `<artifact url>.minisig`: a package archive
//!   and its plugin signature.
//!
//! The client verifies the index signature before reading it, refuses a
//! serial lower than the last one seen (rollback), warns when `generated`
//! is older than 30 days (freeze), checks every archive against the
//! index's size and SHA-256 before handing it to the installer, checks the
//! manifest inside against the index entry, and caches the last good index
//! and downloaded archives for offline use. Format: plugins spec 10.4;
//! golden fixtures in `tests/fixtures/`.
//!
//! The HTTPS transport ([`http::HttpsTransport`]) is the platform's TLS and
//! trust store with no cookies, no ambient credentials, caller-controlled
//! redirects, size caps and timeouts; the plugin host's network broker
//! (spec 6.9) reuses it.

#![forbid(unsafe_code)]

pub mod client;
pub mod file;
pub mod http;
pub mod index;
pub mod store;
pub mod transport;
pub mod url;

#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;

pub use client::{Client, ClientLimits, Downloaded, Refreshed, key_fingerprint};
pub use file::FileTransport;
pub use http::{HttpOptions, HttpRequest, HttpResponse, HttpsTransport};
pub use index::{
    INDEX_FORMAT, IndexedPlugin, RegistryIndex, Release, STALE_AFTER_SECS, UpdateStatus,
};
pub use store::Store;
pub use transport::{ErrorKind, Fetched, NoTransport, Transport, TransportError, Validators};

/// Largest index accepted.
pub const MAX_INDEX_BYTES: usize = index::limits::MAX_INDEX_BYTES;

/// The transport for a configured registry URL: the local-directory
/// transport for `file://`, otherwise HTTPS with the platform's TLS and
/// trust store, the system proxy setting (the standard proxy environment
/// variables), a 60 s deadline per request and bodies up to the archive
/// limit (each request lowers it: the index, signatures and archives have
/// their own caps). Creating it makes no request.
pub fn registry_transport(registry_url: &str) -> Box<dyn Transport + Send + Sync> {
    if registry_url
        .trim_start()
        .to_ascii_lowercase()
        .starts_with("file://")
    {
        return Box::new(FileTransport);
    }
    Box::new(HttpsTransport::new(HttpOptions {
        proxy: http::ProxyMode::FromEnvironment,
        max_body: index::limits::MAX_ARCHIVE.max(MAX_INDEX_BYTES as u64),
        ..HttpOptions::default()
    }))
}

/// Why a registry operation failed.
#[derive(Debug)]
pub enum RegistryError {
    /// No registry is configured (`plugins.registry_url` is empty).
    NotConfigured,
    /// The registry's key has not been pinned yet.
    KeyNotPinned,
    /// The configured URL or key is not usable.
    Config(String),
    /// Transport failure.
    Fetch(TransportError),
    /// Signature check failed.
    Verify(hermitty_plugin_package::signature::VerifyError),
    /// A signature file the index requires is missing.
    MissingSignature(String),
    /// The index is older than the last one seen.
    Rollback {
        /// Seen.
        seen: u64,
        /// Offered.
        offered: u64,
    },
    /// Malformed index.
    Format(String),
    /// Archive size differs from the index (truncated or padded).
    SizeMismatch {
        /// From the index.
        expected: u64,
        /// Received.
        got: u64,
    },
    /// Archive hash differs from the index.
    HashMismatch,
    /// An artefact URL names a host the index does not allow.
    HostNotAllowed(String),
    /// The manifest inside the archive is not what the index described.
    ManifestMismatch(String),
    /// The index does not list the plugin.
    UnknownPlugin(String),
    /// No release of the plugin runs on this host.
    NoCompatibleRelease {
        /// Plugin.
        id: String,
        /// The host's API version.
        host_api: String,
    },
    /// The installer refused the package.
    Install(String),
    /// Local state or cache I/O.
    Cache(String),
}

impl std::fmt::Display for RegistryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotConfigured => {
                f.write_str("no plugin registry is configured (plugins.registry_url)")
            }
            Self::KeyNotPinned => f.write_str(
                "the registry's signing key is not pinned yet (+plugin registry key KEY)",
            ),
            Self::Config(m) => write!(f, "registry configuration: {m}"),
            Self::Fetch(e) => write!(f, "registry: {e}"),
            Self::Verify(e) => write!(f, "registry: {e}"),
            Self::MissingSignature(u) => write!(f, "registry: missing signature {u}"),
            Self::Rollback { seen, offered } => {
                write!(f, "registry index {offered} is older than {seen} (refused)")
            }
            Self::Format(m) => write!(f, "registry index: {m}"),
            Self::SizeMismatch { expected, got } => write!(
                f,
                "downloaded package has {got} bytes, the index says {expected}"
            ),
            Self::HashMismatch => f.write_str("downloaded package does not match the index"),
            Self::HostNotAllowed(h) => {
                write!(
                    f,
                    "registry index names a package on {h}, which it does not allow"
                )
            }
            Self::ManifestMismatch(m) => write!(f, "{m}"),
            Self::UnknownPlugin(id) => write!(f, "the registry does not list {id}"),
            Self::NoCompatibleRelease { id, host_api } => {
                write!(f, "no release of {id} runs on plugin API {host_api}")
            }
            Self::Install(m) => write!(f, "install: {m}"),
            Self::Cache(m) => write!(f, "registry cache: {m}"),
        }
    }
}

impl std::error::Error for RegistryError {}
