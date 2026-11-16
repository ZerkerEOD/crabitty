//! Registry client (`docs/specs/plugins.md` section 10).
//!
//! **Network rule.** No registry is configured by default
//! (`plugins.registry_url` is empty) and nothing in this crate runs unless
//! the user asks: `+plugin search|install|update|sync` or the
//! plugin page's "Check for updates" / "Install". There is no background
//! check, no telemetry, and the request carries no identifier beyond what
//! HTTPS itself sends. Requests go to exactly one host, the configured
//! registry base URL (and the artefact URLs its signed index names, which
//! must be on the same host or a host listed in the index's signed
//! `artifact_hosts`).
//!
//! **Protocol** (read-only; served by the services repository's registry, or any
//! static file server):
//! - `GET <base>/v1/index.json` and `GET <base>/v1/index.json.minisig`:
//!   the [`RegistryIndex`], signed by the registry key, which the user pins
//!   when adding the registry (first use shows its key fingerprint; the
//!   project's own registry key is compiled in once it exists).
//! - `GET <base>/v1/publishers.toml` and `.minisig`: the publisher list,
//!   signed by the project root key (plugin-package `signature`).
//! - `GET <artifact url>` and its `.minisig`: a package archive and its
//!   plugin signature.
//!
//! The client verifies the index signature, refuses a serial lower than the
//! last one seen (rollback), warns when `generated` is older than 30 days
//! (freeze), checks every archive against the index's SHA-256 and size
//! before verifying its own signature, and caches the last good index for
//! offline use (search and info work offline; install of a cached archive
//! works offline).

#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};

/// Largest index accepted.
pub const MAX_INDEX_BYTES: usize = 32 << 20;
/// Index format version.
pub const INDEX_FORMAT: u32 = 1;
/// Age after which the client warns that the index may be frozen.
pub const STALE_AFTER_SECS: u64 = 30 * 24 * 3600;

/// One published version of a plugin.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Release {
    /// Version.
    pub version: String,
    /// API range from its manifest.
    pub api: String,
    /// Tier from its manifest.
    pub kind: hermitty_plugin_api::PluginKind,
    /// Capabilities from its manifest, shown before download.
    pub capabilities: Vec<String>,
    /// Archive URL.
    pub url: String,
    /// Archive size in bytes.
    pub size: u64,
    /// Archive SHA-256, hex.
    pub sha256: String,
    /// The signing key (minisign base64) the publisher declared.
    pub key: Option<String>,
    /// Yanked: not offered for new installs; installed copies are flagged.
    #[serde(default)]
    pub yanked: bool,
}

/// One plugin in the index.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexedPlugin {
    /// Id.
    pub id: String,
    /// Name.
    pub name: String,
    /// Description.
    pub description: String,
    /// Publisher.
    pub publisher: String,
    /// Releases, newest first.
    pub releases: Vec<Release>,
}

/// The signed registry index (`v1/index.json`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegistryIndex {
    /// [`INDEX_FORMAT`].
    pub format: u32,
    /// Monotonic; never accepted lower than the last seen.
    pub serial: u64,
    /// Seconds since the Unix epoch when generated.
    pub generated: u64,
    /// Extra hosts artefact URLs may point at.
    #[serde(default)]
    pub artifact_hosts: Vec<String>,
    /// Plugins.
    pub plugins: Vec<IndexedPlugin>,
}

/// Fetches bytes. The tool supplies an HTTPS implementation (rustls with
/// the platform's roots, chosen by the registry work package under the
/// licence policy); tests supply a local server or a map.
pub trait Transport {
    /// `GET url`, at most `limit` bytes, or an error message.
    fn get(&self, url: &str, limit: usize) -> Result<Vec<u8>, String>;
}

/// Why a registry operation failed.
#[derive(Debug)]
pub enum RegistryError {
    /// No registry is configured.
    NotConfigured,
    /// Transport failure.
    Fetch(String),
    /// Signature or rollback check failed.
    Verify(hermitty_plugin_package::signature::VerifyError),
    /// The index is older than the last one seen.
    Rollback {
        /// Seen.
        seen: u64,
        /// Offered.
        offered: u64,
    },
    /// Malformed index.
    Format(String),
    /// Archive hash or size differs from the index.
    HashMismatch,
    /// Not implemented in the Phase 4 skeleton.
    NotImplemented,
}

impl std::fmt::Display for RegistryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotConfigured => {
                f.write_str("no plugin registry is configured (plugins.registry_url)")
            }
            Self::Fetch(m) => write!(f, "registry: {m}"),
            Self::Verify(e) => write!(f, "registry: {e}"),
            Self::Rollback { seen, offered } => {
                write!(f, "registry index {offered} is older than {seen} (refused)")
            }
            Self::Format(m) => write!(f, "registry index: {m}"),
            Self::HashMismatch => f.write_str("downloaded package does not match the index"),
            Self::NotImplemented => f.write_str("not implemented yet"),
        }
    }
}

impl std::error::Error for RegistryError {}

impl RegistryIndex {
    /// Parses and checks an index that has already passed its signature
    /// check, against the highest serial seen.
    pub fn parse(bytes: &[u8], seen_serial: u64) -> Result<Self, RegistryError> {
        if bytes.len() > MAX_INDEX_BYTES {
            return Err(RegistryError::Format("too large".into()));
        }
        let idx: Self =
            serde_json::from_slice(bytes).map_err(|e| RegistryError::Format(e.to_string()))?;
        if idx.format != INDEX_FORMAT {
            return Err(RegistryError::Format(format!("format {}", idx.format)));
        }
        if idx.serial < seen_serial {
            return Err(RegistryError::Rollback {
                seen: seen_serial,
                offered: idx.serial,
            });
        }
        Ok(idx)
    }

    /// Whether the index looks frozen at time `now`.
    pub fn is_stale(&self, now: u64) -> bool {
        now.saturating_sub(self.generated) > STALE_AFTER_SECS
    }
}

/// The client: one configured registry, a transport, the offline cache.
pub struct Client<T: Transport> {
    /// Base URL (`https://…`), from `plugins.registry_url`.
    pub base: Option<String>,
    /// Transport.
    pub transport: T,
    /// Pinned registry key (minisign base64).
    pub registry_key: Option<String>,
    /// Highest index serial seen (persisted in the state directory).
    pub seen_serial: u64,
}

impl<T: Transport> Client<T> {
    /// Fetches, verifies and caches the index. Skeleton: refuses.
    pub fn refresh(&mut self) -> Result<RegistryIndex, RegistryError> {
        if self.base.is_none() {
            return Err(RegistryError::NotConfigured);
        }
        Err(RegistryError::NotImplemented)
    }

    /// Downloads a release's archive and signature and checks size and
    /// hash against the index. Skeleton: refuses.
    pub fn download(&self, _release: &Release) -> Result<(Vec<u8>, Option<String>), RegistryError> {
        if self.base.is_none() {
            return Err(RegistryError::NotConfigured);
        }
        Err(RegistryError::NotImplemented)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Never;
    impl Transport for Never {
        fn get(&self, _url: &str, _limit: usize) -> Result<Vec<u8>, String> {
            panic!("no request may be made without a configured registry")
        }
    }

    #[test]
    fn unconfigured_makes_no_request() {
        let mut c = Client {
            base: None,
            transport: Never,
            registry_key: None,
            seen_serial: 0,
        };
        assert!(matches!(c.refresh(), Err(RegistryError::NotConfigured)));
    }

    #[test]
    fn index_rollback_and_freeze() {
        let json = br#"{"format":1,"serial":7,"generated":100,"plugins":[]}"#;
        assert_eq!(RegistryIndex::parse(json, 7).unwrap().serial, 7);
        assert!(matches!(
            RegistryIndex::parse(json, 8),
            Err(RegistryError::Rollback {
                seen: 8,
                offered: 7
            })
        ));
        assert!(
            RegistryIndex::parse(json, 0)
                .unwrap()
                .is_stale(100 + STALE_AFTER_SECS + 1)
        );
        assert!(
            RegistryIndex::parse(
                br#"{"format":1,"serial":1,"generated":1,"plugins":[],"x":1}"#,
                0
            )
            .is_err()
        );
    }
}
