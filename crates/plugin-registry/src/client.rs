//! The registry client (plugins spec 10.2).

use hermitty_plugin_api::{Capability, PluginId};
use hermitty_plugin_package::signature::{MAX_SIGNATURE_BYTES, PublisherList};
use hermitty_plugin_package::store::{Installer, Staged};
use sha2::{Digest, Sha256};

use crate::RegistryError;
use crate::index::{IndexedPlugin, RegistryIndex, Release, limits};
use crate::store::{RegistryRecord, Store, read_capped, write_atomic};
use crate::transport::{ErrorKind, Fetched, Transport, TransportError, Validators};
use crate::url::{Scheme, Url};

/// Largest publisher list fetched.
const MAX_PUBLISHERS: usize = hermitty_plugin_package::signature::MAX_PUBLISHER_LIST_BYTES;

/// The fingerprint shown for a minisign public key: its 8-byte key id in
/// upper-case hex, as `minisign` prints it. `None` if `key` is not a
/// minisign Ed25519 public key.
pub fn key_fingerprint(key: &str) -> Option<String> {
    minisign_verify::PublicKey::from_base64(key).ok()?;
    let bytes = decode_base64(key.trim())?;
    if bytes.len() != 42 || &bytes[..2] != b"Ed" {
        return None;
    }
    let mut id = bytes[2..10].to_vec();
    id.reverse();
    Some(hermitty_plugin_package::hex(&id).to_uppercase())
}

fn decode_base64(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let s = s.trim_end_matches('=');
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc = 0u32;
    let mut bits = 0;
    for c in s.bytes() {
        acc = (acc << 6) | val(c)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// The result of [`Client::refresh`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refreshed {
    /// The verified index.
    pub index: RegistryIndex,
    /// Older than 30 days: the registry may be frozen (warn).
    pub stale: bool,
    /// The server answered `304 Not Modified`; the cached copy was used.
    pub not_modified: bool,
}

/// A downloaded archive, checked against the signed index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Downloaded {
    /// The archive bytes (size and SHA-256 match the index).
    pub archive: Vec<u8>,
    /// The archive's detached minisign signature, if the release has one.
    pub signature: Option<String>,
    /// Where it came from.
    pub url: String,
    /// The key the index names for it (a candidate for verification).
    pub key: Option<String>,
    /// Served from the local archive cache (no request made).
    pub from_cache: bool,
}

/// Size limits (tests lower them).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClientLimits {
    /// Largest index.
    pub max_index: usize,
}

impl Default for ClientLimits {
    fn default() -> Self {
        Self {
            max_index: limits::MAX_INDEX_BYTES,
        }
    }
}

/// The client: one configured registry, a transport, the store.
pub struct Client<T: Transport> {
    base: Option<Url>,
    transport: T,
    record: RegistryRecord,
    store: Option<Store>,
    limits: ClientLimits,
}

impl<T: Transport> std::fmt::Debug for Client<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("base", &self.base)
            .field("record", &self.record)
            .field("store", &self.store)
            .finish_non_exhaustive()
    }
}

fn fetch_err(e: TransportError) -> RegistryError {
    RegistryError::Fetch(e)
}

impl<T: Transport> Client<T> {
    /// A client for `registry_url` (`plugins.registry_url`). An empty URL
    /// is a client that refuses every operation with
    /// [`RegistryError::NotConfigured`] and never touches the transport.
    /// `store` holds the pinned key, serials and caches; `None` keeps them
    /// in memory only.
    pub fn new(
        registry_url: &str,
        transport: T,
        store: Option<Store>,
    ) -> Result<Self, RegistryError> {
        let url = registry_url.trim();
        let base = if url.is_empty() {
            None
        } else {
            let u = Url::parse(url)
                .map_err(|e| RegistryError::Config(format!("plugins.registry_url: {e}")))?;
            match u.scheme() {
                Scheme::Https | Scheme::File => {}
                Scheme::Http if u.is_loopback_host() => {}
                Scheme::Http => {
                    return Err(RegistryError::Config(
                        "plugins.registry_url: https is required".into(),
                    ));
                }
            }
            Some(u.as_dir())
        };
        let record = match (&base, &store) {
            (Some(b), Some(s)) => s.record(&b.to_string())?,
            (Some(b), None) => RegistryRecord {
                url: b.to_string(),
                ..RegistryRecord::default()
            },
            (None, _) => RegistryRecord::default(),
        };
        Ok(Self {
            base,
            transport,
            record,
            store,
            limits: ClientLimits::default(),
        })
    }

    /// Replaces the size limits.
    pub fn with_limits(mut self, limits: ClientLimits) -> Self {
        self.limits = limits;
        self
    }

    /// The registry base URL, if configured.
    pub fn base(&self) -> Option<&Url> {
        self.base.as_ref()
    }

    /// The remembered state of this registry.
    pub fn record(&self) -> &RegistryRecord {
        &self.record
    }

    /// The transport.
    pub fn transport(&self) -> &T {
        &self.transport
    }

    fn configured(&self) -> Result<&Url, RegistryError> {
        self.base.as_ref().ok_or(RegistryError::NotConfigured)
    }

    fn key(&self) -> Result<&str, RegistryError> {
        self.record
            .key
            .as_deref()
            .ok_or(RegistryError::KeyNotPinned)
    }

    fn save(&self) -> Result<(), RegistryError> {
        match &self.store {
            Some(s) if self.base.is_some() => s.save_record(&self.record),
            _ => Ok(()),
        }
    }

    /// Pins the registry key (minisign public key, base64) and returns its
    /// fingerprint for display. Pinning another key than the one pinned
    /// before is the user's explicit decision; the serials are kept, so a
    /// new key cannot roll the index back either.
    pub fn pin_key(&mut self, key: &str) -> Result<String, RegistryError> {
        self.configured()?;
        let key = key.trim();
        let fp = key_fingerprint(key)
            .ok_or_else(|| RegistryError::Config("not a minisign public key".into()))?;
        self.record.key = Some(key.to_owned());
        self.save()?;
        Ok(fp)
    }

    fn url(&self, rel: &str) -> Result<Url, RegistryError> {
        self.configured()?
            .join(rel)
            .map_err(|e| RegistryError::Config(e.0))
    }

    /// The last good index from the cache, verified again; `None` if there
    /// is none (or it no longer verifies). Makes no request.
    pub fn cached(&self) -> Result<Option<RegistryIndex>, RegistryError> {
        self.configured()?;
        let key = self.key()?;
        Ok(self.load_cached(key)?.map(|(idx, _)| idx))
    }

    fn load_cached(&self, key: &str) -> Result<Option<(RegistryIndex, Validators)>, RegistryError> {
        let (Some(store), Some(base)) = (&self.store, &self.base) else {
            return Ok(None);
        };
        let dir = store.index_dir(&base.to_string());
        let Some(bytes) = read_capped(&dir.join("index.json"), self.limits.max_index as u64)?
        else {
            return Ok(None);
        };
        let Some(sig) = read_capped(&dir.join("index.json.minisig"), MAX_SIGNATURE_BYTES as u64)?
        else {
            return Ok(None);
        };
        let Ok(sig) = String::from_utf8(sig) else {
            return Ok(None);
        };
        // A cached index that does not verify (key changed, tampered) is
        // ignored, never trusted.
        let Ok(idx) = RegistryIndex::verify(&bytes, &sig, key, self.record.serial) else {
            return Ok(None);
        };
        let validators = read_capped(&dir.join("validators.toml"), 4096)?
            .and_then(|b| String::from_utf8(b).ok())
            .and_then(|t| toml::from_str::<Validators>(&t).ok())
            .unwrap_or_default()
            .sanitised();
        Ok(Some((idx, validators)))
    }

    fn save_cached(
        &self,
        bytes: &[u8],
        sig: &str,
        validators: &Validators,
    ) -> Result<(), RegistryError> {
        let (Some(store), Some(base)) = (&self.store, &self.base) else {
            return Ok(());
        };
        let dir = store.index_dir(&base.to_string());
        write_atomic(&dir.join("index.json"), bytes)?;
        write_atomic(&dir.join("index.json.minisig"), sig.as_bytes())?;
        let v = toml::to_string(validators).map_err(|e| RegistryError::Cache(e.to_string()))?;
        write_atomic(&dir.join("validators.toml"), v.as_bytes())
    }

    /// Fetches the index (conditionally, when a verified copy is cached),
    /// verifies its signature with the pinned key and its serial against
    /// the highest seen, and caches it. `now` is Unix seconds.
    pub fn refresh(&mut self, now: u64) -> Result<Refreshed, RegistryError> {
        self.configured()?;
        let key = self.key()?.to_owned();
        let cached = self.load_cached(&key)?;
        let validators = cached.as_ref().map(|(_, v)| v.clone()).unwrap_or_default();
        let index_url = self.url("v1/index.json")?;
        let fetched = self
            .transport
            .fetch(&index_url.to_string(), self.limits.max_index, &validators)
            .map_err(fetch_err)?;
        let (index, not_modified) = match fetched {
            Fetched::NotModified => match cached {
                Some((idx, _)) => (idx, true),
                None => {
                    return Err(RegistryError::Fetch(TransportError::new(
                        ErrorKind::Protocol,
                        "304 Not Modified without a cached index",
                    )));
                }
            },
            Fetched::Body { bytes, validators } => {
                let sig_url = self.url("v1/index.json.minisig")?;
                let sig = self
                    .transport
                    .fetch(
                        &sig_url.to_string(),
                        MAX_SIGNATURE_BYTES,
                        &Validators::default(),
                    )
                    .map_err(|e| match e.kind {
                        ErrorKind::NotFound => RegistryError::MissingSignature(sig_url.to_string()),
                        _ => fetch_err(e),
                    })?;
                let Fetched::Body { bytes: sig, .. } = sig else {
                    return Err(RegistryError::MissingSignature(sig_url.to_string()));
                };
                let sig = String::from_utf8(sig).map_err(|_| {
                    RegistryError::Verify(
                        hermitty_plugin_package::signature::VerifyError::Malformed,
                    )
                })?;
                let idx = RegistryIndex::verify(&bytes, &sig, &key, self.record.serial)?;
                self.save_cached(&bytes, &sig, &validators)?;
                (idx, false)
            }
        };
        self.record.serial = self.record.serial.max(index.serial);
        self.record.generated = Some(index.generated);
        self.record.checked = Some(now);
        self.save()?;
        Ok(Refreshed {
            stale: index.is_stale(now),
            index,
            not_modified,
        })
    }

    /// Fetches and verifies the publisher list against `root_keys` and the
    /// highest serial seen, and keeps it. With no root keys (none exists
    /// until the owner creates one, spec 7.7) nothing is requested and the
    /// list is empty.
    pub fn refresh_publishers(
        &mut self,
        root_keys: &[&str],
    ) -> Result<PublisherList, RegistryError> {
        self.configured()?;
        if root_keys.is_empty() {
            return Ok(PublisherList::default());
        }
        let url = self.url("v1/publishers.toml")?;
        let get = |u: &Url, limit: usize| -> Result<Vec<u8>, RegistryError> {
            match self
                .transport
                .fetch(&u.to_string(), limit, &Validators::default())
                .map_err(fetch_err)?
            {
                Fetched::Body { bytes, .. } => Ok(bytes),
                Fetched::NotModified => Err(RegistryError::Fetch(TransportError::new(
                    ErrorKind::Protocol,
                    "unexpected 304",
                ))),
            }
        };
        let text = get(&url, MAX_PUBLISHERS)?;
        let sig_url = self.url("v1/publishers.toml.minisig")?;
        let sig = String::from_utf8(get(&sig_url, MAX_SIGNATURE_BYTES)?).map_err(|_| {
            RegistryError::Verify(hermitty_plugin_package::signature::VerifyError::Malformed)
        })?;
        let list = PublisherList::verify(&text, &sig, root_keys, self.record.publishers_serial)
            .map_err(RegistryError::Verify)?;
        if let Some(store) = &self.store {
            let f = store.publishers_file();
            write_atomic(&f, &text)?;
            write_atomic(&f.with_extension("toml.minisig"), sig.as_bytes())?;
        }
        self.record.publishers_serial = self.record.publishers_serial.max(list.serial);
        self.save()?;
        Ok(list)
    }

    /// The URL a release's archive is fetched from: relative URLs below the
    /// registry base; absolute ones only `https` on the registry's own
    /// origin or a host the signed index lists in `artifact_hosts` (never
    /// for a `file://` registry).
    pub fn artifact_url(
        &self,
        index: &RegistryIndex,
        release: &Release,
    ) -> Result<Url, RegistryError> {
        let base = self.configured()?;
        if !release.url.contains("://") {
            return base
                .join(&release.url)
                .map_err(|e| RegistryError::Format(format!("url: {e}")));
        }
        let u = Url::parse(&release.url).map_err(|e| RegistryError::Format(format!("url: {e}")))?;
        let allowed = base.scheme() != Scheme::File
            && u.scheme() == Scheme::Https
            && ((base.scheme() == Scheme::Https && u.same_origin(base))
                || index.artifact_hosts.iter().any(|h| *h == u.authority()));
        if !allowed {
            return Err(RegistryError::HostNotAllowed(u.authority()));
        }
        Ok(u)
    }

    /// Downloads a release's archive and signature and checks the archive's
    /// size and SHA-256 against the signed index before returning it. An
    /// archive already in the local cache is used without a request (and
    /// checked the same way).
    pub fn download(
        &self,
        index: &RegistryIndex,
        release: &Release,
    ) -> Result<Downloaded, RegistryError> {
        self.configured()?;
        if release.size > limits::MAX_ARCHIVE {
            return Err(RegistryError::Format("archive larger than allowed".into()));
        }
        let url = self.artifact_url(index, release)?;
        let expected = release.sha256_bytes();
        let check = |bytes: &[u8]| -> Result<(), RegistryError> {
            if bytes.len() as u64 != release.size {
                return Err(RegistryError::SizeMismatch {
                    expected: release.size,
                    got: bytes.len() as u64,
                });
            }
            if Sha256::digest(bytes).as_slice() != expected {
                return Err(RegistryError::HashMismatch);
            }
            Ok(())
        };
        // The cache, offline.
        if let Some(store) = &self.store {
            let f = store.archive_file(&release.sha256);
            if let Ok(Some(bytes)) = read_capped(&f, release.size)
                && check(&bytes).is_ok()
            {
                let sig = read_capped(&f.with_extension("minisig"), MAX_SIGNATURE_BYTES as u64)
                    .ok()
                    .flatten()
                    .and_then(|s| String::from_utf8(s).ok());
                if sig.is_some() || release.key.is_none() {
                    return Ok(Downloaded {
                        archive: bytes,
                        signature: sig,
                        url: url.to_string(),
                        key: release.key.clone(),
                        from_cache: true,
                    });
                }
            }
        }
        let archive = match self
            .transport
            .fetch(
                &url.to_string(),
                release.size as usize,
                &Validators::default(),
            )
            .map_err(fetch_err)?
        {
            Fetched::Body { bytes, .. } => bytes,
            Fetched::NotModified => {
                return Err(RegistryError::Fetch(TransportError::new(
                    ErrorKind::Protocol,
                    "unexpected 304",
                )));
            }
        };
        check(&archive)?;
        let sig_url = format!("{url}.minisig");
        let signature =
            match self
                .transport
                .fetch(&sig_url, MAX_SIGNATURE_BYTES, &Validators::default())
            {
                Ok(Fetched::Body { bytes, .. }) => {
                    Some(String::from_utf8(bytes).map_err(|_| {
                        RegistryError::Verify(
                            hermitty_plugin_package::signature::VerifyError::Malformed,
                        )
                    })?)
                }
                Err(e) if e.kind == ErrorKind::NotFound && release.key.is_none() => None,
                Err(e) if e.kind == ErrorKind::NotFound => {
                    return Err(RegistryError::MissingSignature(sig_url));
                }
                Err(e) => return Err(fetch_err(e)),
                Ok(Fetched::NotModified) => None,
            };
        if let Some(store) = &self.store {
            let f = store.archive_file(&release.sha256);
            write_atomic(&f, &archive)?;
            if let Some(s) = &signature {
                write_atomic(&f.with_extension("minisig"), s.as_bytes())?;
            }
        }
        Ok(Downloaded {
            archive,
            signature,
            url: url.to_string(),
            key: release.key.clone(),
            from_cache: false,
        })
    }

    /// Downloads a release and hands it to the installer's `stage` (which
    /// checks the archive and its signature), then checks that the
    /// manifest inside is the plugin and version the index named, with the
    /// same tier, API range and capabilities shown before the download.
    pub fn stage(
        &self,
        installer: &dyn Installer,
        index: &RegistryIndex,
        plugin: &IndexedPlugin,
        release: &Release,
    ) -> Result<(Staged, Downloaded), RegistryError> {
        let d = self.download(index, release)?;
        let staged = installer
            .stage(&d.archive, d.signature.as_deref())
            .map_err(|e| RegistryError::Install(e.to_string()))?;
        check_manifest(&staged, plugin, release)?;
        Ok((staged, d))
    }
}

/// Compares an archive's manifest with what the index said about it.
pub fn check_manifest(
    staged: &Staged,
    plugin: &IndexedPlugin,
    release: &Release,
) -> Result<(), RegistryError> {
    let m = &staged.manifest;
    let mismatch = |what: &str| {
        RegistryError::ManifestMismatch(format!(
            "the package's {what} differs from the registry index ({} {})",
            plugin.id, release.version
        ))
    };
    let id: Option<PluginId> = plugin.plugin_id();
    if id.as_ref() != Some(&m.id) {
        return Err(mismatch("id"));
    }
    if m.version != release.semver() {
        return Err(mismatch("version"));
    }
    if m.kind != release.kind {
        return Err(mismatch("kind"));
    }
    if release.api_range().as_ref() != Some(&m.api) {
        return Err(mismatch("api"));
    }
    let listed: Result<Vec<Capability>, _> = release
        .capabilities
        .iter()
        .map(|c| Capability::parse(c))
        .collect();
    let mut listed: Vec<String> = listed
        .map_err(|_| mismatch("capabilities"))?
        .iter()
        .map(ToString::to_string)
        .collect();
    let mut actual: Vec<String> = m.capabilities.iter().map(ToString::to_string).collect();
    listed.sort();
    actual.sort();
    if listed != actual {
        return Err(mismatch("capabilities"));
    }
    if staged.archive_sha256 != release.sha256_bytes() {
        return Err(RegistryError::HashMismatch);
    }
    Ok(())
}
