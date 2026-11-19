//! The signed registry index (`v1/index.json`, plugins spec 10.4).
//!
//! JSON, so the Go service and any static file server produce it with
//! their standard library. Every byte is attacker-controlled until the
//! signature verifies, and the registry itself is in the threat model
//! (spec 2.2 item 2), so after the signature the content is still checked
//! strictly: unknown fields, bad ids, versions, API ranges, capabilities,
//! URLs, sizes, hashes and keys, duplicates and every bound are errors,
//! and display strings must be plain text.

use std::collections::BTreeSet;

use crabitty_plugin_api::{ApiRange, Capability, PluginId, PluginKind};
use semver::{Version, VersionReq};
use serde::{Deserialize, Serialize};

use crate::RegistryError;
use crate::url::{Scheme, Url};

/// Index format version.
pub const INDEX_FORMAT: u32 = 1;
/// Age after which the client warns that the index may be frozen.
pub const STALE_AFTER_SECS: u64 = 30 * 24 * 3600;

/// Bounds on an index.
pub mod limits {
    /// Largest index file.
    pub const MAX_INDEX_BYTES: usize = 32 << 20;
    /// Most plugins.
    pub const MAX_PLUGINS: usize = 10_000;
    /// Most releases per plugin.
    pub const MAX_RELEASES: usize = 256;
    /// Most capabilities per release.
    pub const MAX_CAPABILITIES: usize = 64;
    /// Most entries in `artifact_hosts`.
    pub const MAX_ARTIFACT_HOSTS: usize = 16;
    /// Longest plugin name and publisher (characters).
    pub const MAX_NAME: usize = 128;
    /// Longest description (characters).
    pub const MAX_DESCRIPTION: usize = 1024;
    /// Largest archive a release may name (the installer's own limit).
    pub const MAX_ARCHIVE: u64 = crabitty_plugin_package::store::limits::MAX_ARCHIVE;
}

/// The trusted comment the index signature must carry:
/// `<dir>-registry-index-v1 serial=<serial>`. Binds the signature to its
/// purpose (a signature by the same key over anything else never passes)
/// and to the serial inside the file.
pub fn trusted_comment(serial: u64) -> String {
    format!(
        "{}-registry-index-v1 serial={serial}",
        crabitty_brand::DIR_NAME
    )
}

/// One published version of a plugin.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Release {
    /// Version (semver).
    pub version: String,
    /// API range from its manifest.
    pub api: String,
    /// Tier from its manifest.
    pub kind: PluginKind,
    /// Capabilities from its manifest, shown before download.
    pub capabilities: Vec<String>,
    /// Archive URL: relative to the registry base URL, or an absolute
    /// `https` URL on the registry's host or a host in `artifact_hosts`.
    pub url: String,
    /// Archive size in bytes.
    pub size: u64,
    /// Archive SHA-256, lower-case hex.
    pub sha256: String,
    /// The signing key (minisign base64) the publisher declared; when
    /// present, the archive's `.minisig` must exist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Yanked: not offered for new installs; installed copies are flagged.
    // Always written (as the Go service writes it), read as optional.
    #[serde(default)]
    pub yanked: bool,
}

impl Release {
    /// The version, parsed (checked when the index was parsed).
    pub fn semver(&self) -> Version {
        Version::parse(&self.version).unwrap_or(Version::new(0, 0, 0))
    }

    /// The API range, parsed (checked when the index was parsed).
    pub fn api_range(&self) -> Option<ApiRange> {
        ApiRange::parse(&self.api).ok()
    }

    /// The archive's SHA-256 as bytes (checked when the index was parsed).
    pub fn sha256_bytes(&self) -> [u8; 32] {
        let mut out = [0u8; 32];
        for (i, o) in out.iter_mut().enumerate() {
            *o = self
                .sha256
                .get(2 * i..2 * i + 2)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
                .unwrap_or(0);
        }
        out
    }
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
    #[serde(default)]
    pub description: String,
    /// Publisher.
    #[serde(default)]
    pub publisher: String,
    /// Releases, in any order.
    pub releases: Vec<Release>,
}

impl IndexedPlugin {
    /// The id, parsed (checked when the index was parsed).
    pub fn plugin_id(&self) -> Option<PluginId> {
        PluginId::parse(&self.id).ok()
    }

    /// The release with exactly this version, yanked or not.
    pub fn release(&self, version: &Version) -> Option<&Release> {
        self.releases.iter().find(|r| &r.semver() == version)
    }

    /// The highest release a host implementing `host_api` runs that is
    /// not yanked, matches `req` (when given) and is not a pre-release
    /// unless `req` asks for one.
    pub fn resolve(&self, req: Option<&VersionReq>, host_api: &Version) -> Option<&Release> {
        self.releases
            .iter()
            .filter(|r| !r.yanked)
            .filter(|r| r.api_range().is_some_and(|a| a.accepts(host_api)))
            .filter(|r| {
                let v = r.semver();
                match req {
                    Some(q) => q.matches(&v),
                    None => v.pre.is_empty(),
                }
            })
            .max_by_key(|r| r.semver())
    }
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
    /// Extra hosts (`host` or `host:port`) artefact URLs may point at.
    // Always written (as the Go service writes it), read as optional.
    #[serde(default)]
    pub artifact_hosts: Vec<String>,
    /// Plugins.
    pub plugins: Vec<IndexedPlugin>,
}

fn format_err<T>(m: impl Into<String>) -> Result<T, RegistryError> {
    Err(RegistryError::Format(m.into()))
}

/// Plain display text: bounded, no control (except a newline where
/// allowed) or bidirectional-formatting characters.
fn text(
    what: &str,
    s: &str,
    max: usize,
    empty_ok: bool,
    newlines: bool,
) -> Result<(), RegistryError> {
    if (!empty_ok && s.trim().is_empty()) || s.chars().count() > max {
        return format_err(format!("{what}: 1 to {max} characters"));
    }
    if s.chars().any(|c| {
        (c.is_control() && !(newlines && c == '\n'))
            || matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    }) {
        return format_err(format!("{what}: control or bidirectional characters"));
    }
    Ok(())
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Checks an artefact URL's form (not yet its host: that needs the base).
fn check_artifact_url(u: &str) -> Result<(), RegistryError> {
    if u.contains("://") {
        let url = Url::parse(u).map_err(|e| RegistryError::Format(format!("url: {e}")))?;
        if url.scheme() != Scheme::Https {
            return format_err(format!("url {:?}: only https", crate::url::clip(u)));
        }
    } else {
        // Relative: must join below any base.
        let base = Url::parse("https://base.invalid/").map_err(|e| RegistryError::Format(e.0))?;
        base.join(u)
            .map_err(|e| RegistryError::Format(format!("url: {e}")))?;
    }
    Ok(())
}

fn check_host_entry(h: &str) -> Result<(), RegistryError> {
    let url = Url::parse(&format!("https://{h}/"))
        .map_err(|e| RegistryError::Format(format!("artifact_hosts: {e}")))?;
    if url.authority() != h {
        return format_err(format!(
            "artifact_hosts: {:?} is not a lower-case host[:port]",
            crate::url::clip(h)
        ));
    }
    Ok(())
}

fn check_release(r: &Release) -> Result<(), RegistryError> {
    let ctx =
        |m: String| RegistryError::Format(format!("release {}: {m}", crate::url::clip(&r.version)));
    let v = Version::parse(&r.version).map_err(|e| ctx(e.to_string()))?;
    if r.version.len() > 64 || !v.build.is_empty() {
        return Err(ctx("version: at most 64 bytes, no build metadata".into()));
    }
    ApiRange::parse(&r.api).map_err(ctx)?;
    if r.capabilities.len() > limits::MAX_CAPABILITIES {
        return Err(ctx(format!(
            "more than {} capabilities",
            limits::MAX_CAPABILITIES
        )));
    }
    let mut caps = BTreeSet::new();
    for c in &r.capabilities {
        Capability::parse(c).map_err(|e| ctx(e.to_string()))?;
        if !caps.insert(c.as_str()) {
            return Err(ctx("duplicate capability".into()));
        }
    }
    check_artifact_url(&r.url).map_err(|e| ctx(e.to_string()))?;
    if r.size == 0 || r.size > limits::MAX_ARCHIVE {
        return Err(ctx(format!("size: 1 to {} bytes", limits::MAX_ARCHIVE)));
    }
    if !is_hex64(&r.sha256) {
        return Err(ctx("sha256: 64 lower-case hex digits".into()));
    }
    if let Some(k) = &r.key
        && (k.len() > 128 || minisign_verify::PublicKey::from_base64(k).is_err())
    {
        return Err(ctx("key: not a minisign public key".into()));
    }
    Ok(())
}

fn check_plugin(p: &IndexedPlugin) -> Result<(), RegistryError> {
    PluginId::parse(&p.id).map_err(|e| RegistryError::Format(format!("plugin id: {e}")))?;
    let ctx = |e: RegistryError| RegistryError::Format(format!("plugin {}: {e}", p.id));
    text("name", &p.name, limits::MAX_NAME, false, false).map_err(ctx)?;
    text(
        "description",
        &p.description,
        limits::MAX_DESCRIPTION,
        true,
        true,
    )
    .map_err(ctx)?;
    text("publisher", &p.publisher, limits::MAX_NAME, true, false).map_err(ctx)?;
    if p.releases.is_empty() || p.releases.len() > limits::MAX_RELEASES {
        return Err(ctx(RegistryError::Format(format!(
            "1 to {} releases",
            limits::MAX_RELEASES
        ))));
    }
    let mut versions = BTreeSet::new();
    for r in &p.releases {
        check_release(r).map_err(ctx)?;
        if !versions.insert(r.semver()) {
            return Err(ctx(RegistryError::Format(format!(
                "duplicate version {}",
                r.version
            ))));
        }
    }
    Ok(())
}

impl RegistryIndex {
    /// Parses and checks an index whose signature has already been
    /// verified, against the highest serial seen.
    pub fn parse(bytes: &[u8], seen_serial: u64) -> Result<Self, RegistryError> {
        if bytes.len() > limits::MAX_INDEX_BYTES {
            return format_err("too large");
        }
        let idx: Self =
            serde_json::from_slice(bytes).map_err(|e| RegistryError::Format(e.to_string()))?;
        if idx.format != INDEX_FORMAT {
            return format_err(format!(
                "format {} (this client reads {INDEX_FORMAT}; a newer version may be needed)",
                idx.format
            ));
        }
        if idx.serial < seen_serial {
            return Err(RegistryError::Rollback {
                seen: seen_serial,
                offered: idx.serial,
            });
        }
        if idx.artifact_hosts.len() > limits::MAX_ARTIFACT_HOSTS {
            return format_err("too many artifact_hosts");
        }
        for h in &idx.artifact_hosts {
            check_host_entry(h)?;
        }
        if idx.plugins.len() > limits::MAX_PLUGINS {
            return format_err("too many plugins");
        }
        let mut ids = BTreeSet::new();
        for p in &idx.plugins {
            check_plugin(p)?;
            if !ids.insert(p.id.as_str()) {
                return format_err(format!("duplicate plugin {}", p.id));
            }
        }
        Ok(idx)
    }

    /// Verifies the detached minisign `signature` with the pinned registry
    /// `key` (base64), checks the trusted comment, then parses (and checks
    /// the serial). No byte of the index is interpreted before the
    /// signature verifies.
    pub fn verify(
        bytes: &[u8],
        signature: &str,
        key: &str,
        seen_serial: u64,
    ) -> Result<Self, RegistryError> {
        if bytes.len() > limits::MAX_INDEX_BYTES {
            return format_err("too large");
        }
        let (_, comment) =
            crabitty_plugin_package::signature::verify_detached(bytes, signature, &[key])
                .map_err(RegistryError::Verify)?;
        let idx = Self::parse(bytes, seen_serial)?;
        if comment != trusted_comment(idx.serial) {
            return Err(RegistryError::Verify(
                crabitty_plugin_package::signature::VerifyError::NoStatement,
            ));
        }
        Ok(idx)
    }

    /// Whether the index looks frozen at time `now`.
    pub fn is_stale(&self, now: u64) -> bool {
        now.saturating_sub(self.generated) > STALE_AFTER_SECS
    }

    /// A plugin by id.
    pub fn plugin(&self, id: &str) -> Option<&IndexedPlugin> {
        self.plugins.iter().find(|p| p.id == id)
    }

    /// Offline search: every whitespace-separated term must occur (case
    /// insensitive) in the id, name, description or publisher. An empty
    /// query lists everything. Sorted by id.
    pub fn search(&self, query: &str) -> Vec<&IndexedPlugin> {
        let terms: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        let mut out: Vec<&IndexedPlugin> = self
            .plugins
            .iter()
            .filter(|p| {
                let hay = format!("{}\n{}\n{}\n{}", p.id, p.name, p.description, p.publisher)
                    .to_lowercase();
                terms.iter().all(|t| hay.contains(t.as_str()))
            })
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    /// Resolves `id` (and an optional version requirement) for a host
    /// implementing `host_api`.
    pub fn resolve(
        &self,
        id: &str,
        req: Option<&VersionReq>,
        host_api: &Version,
    ) -> Result<(&IndexedPlugin, &Release), RegistryError> {
        let p = self
            .plugin(id)
            .ok_or_else(|| RegistryError::UnknownPlugin(crate::url::clip(id)))?;
        p.resolve(req, host_api)
            .map(|r| (p, r))
            .ok_or_else(|| RegistryError::NoCompatibleRelease {
                id: p.id.clone(),
                host_api: host_api.to_string(),
            })
    }

    /// Which installed plugins have an update, or are installed at a
    /// yanked version. Plugins the index does not list are skipped.
    pub fn updates<'a>(
        &self,
        installed: impl IntoIterator<Item = (&'a PluginId, &'a Version)>,
        host_api: &Version,
    ) -> Vec<UpdateStatus> {
        let mut out = Vec::new();
        for (id, version) in installed {
            let Some(p) = self.plugin(id.as_str()) else {
                continue;
            };
            let current = p.release(version);
            let yanked = current.is_some_and(|r| r.yanked);
            let latest = p.resolve(None, host_api).filter(|r| r.semver() > *version);
            if latest.is_none() && !yanked {
                continue;
            }
            let new_capabilities = match (current, latest) {
                (Some(c), Some(l)) => l
                    .capabilities
                    .iter()
                    .filter(|x| !c.capabilities.contains(x))
                    .cloned()
                    .collect(),
                (None, Some(l)) => l.capabilities.clone(),
                _ => Vec::new(),
            };
            out.push(UpdateStatus {
                id: id.clone(),
                installed: version.clone(),
                available: latest.map(Release::semver),
                installed_yanked: yanked,
                new_capabilities,
            });
        }
        out.sort_by(|a, b| a.id.as_str().cmp(b.id.as_str()));
        out
    }
}

/// One line of `outdated`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateStatus {
    /// Plugin.
    pub id: PluginId,
    /// Installed version.
    pub installed: Version,
    /// A newer compatible version, if any.
    pub available: Option<Version>,
    /// The installed version is yanked.
    pub installed_yanked: bool,
    /// Capabilities the newer version adds (it re-prompts for them).
    pub new_capabilities: Vec<String>,
}
