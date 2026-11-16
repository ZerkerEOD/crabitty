//! Signatures (spec 7.4).
//!
//! **Scheme.** Minisign's pre-hashed format: Ed25519 over the BLAKE2b-512
//! hash of the package archive, plus a global Ed25519 signature over the
//! signature and the trusted comment. Verified with `minisign-verify`
//! (pure Rust, no dependencies). Publishers can sign with the `minisign`
//! tool or with `+plugin sign`; legacy (non-pre-hashed) signatures
//! are refused.
//!
//! **What is signed.** The archive bytes, and in the trusted comment a
//! [`Statement`]: the context string from the brand crate, the plugin id
//! and the version. The installer checks the statement against the
//! manifest inside the archive, so a valid signature for one plugin or
//! version cannot be replayed onto another.
//!
//! **Keys.** [`ROOT_KEYS`] are compiled in. The root key signs the
//! [`PublisherList`] (each publisher's key, the id prefixes it may sign,
//! revocations, a monotonically increasing serial). A plugin signed by a
//! listed, unrevoked key for its id is [`TrustLevel::Trusted`]; a valid
//! signature by any other key is [`TrustLevel::Signed`] and the key is
//! pinned for updates; no signature is [`TrustLevel::Unsigned`]. Bundled
//! plugins are not verified here: their trust is the install prefix
//! (spec 7.3).
//!
//! **Owner decisions pending** (owner spec 13 items 6 and 7): who holds
//! the root key and on what hardware, and how publishers are endorsed.
//! Safe default until then: [`ROOT_KEYS`] is empty, so no plugin can be
//! `Trusted`; every third-party plugin installs as untrusted with the
//! warnings that implies.

use std::collections::BTreeSet;

use hermitty_plugin_api::{PluginId, TrustLevel};
use minisign_verify::{PublicKey, Signature};
use serde::Deserialize;

/// Project root public keys (minisign base64, `RW…`). Empty until the
/// owner creates the key (owner spec 13 item 6).
pub const ROOT_KEYS: &[&str] = &[];

/// Largest signature file accepted.
pub const MAX_SIGNATURE_BYTES: usize = 4096;
/// Largest publisher list accepted.
pub const MAX_PUBLISHER_LIST_BYTES: usize = 256 * 1024;

/// What the trusted comment of a plugin signature says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Statement {
    /// Plugin id.
    pub id: PluginId,
    /// Plugin version.
    pub version: semver::Version,
}

impl Statement {
    /// The trusted comment text:
    /// `<context> id=<id> version=<version>`.
    pub fn to_comment(&self) -> String {
        format!(
            "{} id={} version={}",
            hermitty_brand::PLUGIN_SIGNATURE_CONTEXT,
            self.id,
            self.version
        )
    }

    /// Parses a trusted comment; exactly the format of
    /// [`to_comment`](Self::to_comment).
    pub fn parse(comment: &str) -> Option<Self> {
        let mut parts = comment.split(' ');
        if parts.next()? != hermitty_brand::PLUGIN_SIGNATURE_CONTEXT {
            return None;
        }
        let id = PluginId::parse(parts.next()?.strip_prefix("id=")?).ok()?;
        let version = semver::Version::parse(parts.next()?.strip_prefix("version=")?).ok()?;
        if parts.next().is_some() {
            return None;
        }
        Some(Self { id, version })
    }
}

/// One endorsed publisher.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Publisher {
    /// Display name.
    pub name: String,
    /// Minisign public key, base64.
    pub key: String,
    /// Id prefixes it may sign (`dev.example.` or an exact id).
    pub ids: Vec<String>,
    /// Revoked: signatures by this key are no longer trusted (installed
    /// plugins signed by it drop to `Signed` and are flagged).
    #[serde(default)]
    pub revoked: bool,
}

/// The endorsed publisher list, signed by a root key.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublisherList {
    /// Increases with every published list; a client never accepts a
    /// lower serial than it has seen (rollback protection).
    pub serial: u64,
    /// Publishers.
    #[serde(default)]
    pub publisher: Vec<Publisher>,
}

/// Why verification failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VerifyError {
    /// The signature file does not parse or is a legacy signature.
    Malformed,
    /// No key verifies it, or the bytes were changed.
    BadSignature,
    /// The trusted comment is not a plugin statement.
    NoStatement,
    /// The statement names another plugin or version than the package.
    Mismatch,
    /// The publisher list is older than one already seen.
    StaleList {
        /// Seen.
        seen: u64,
        /// Offered.
        offered: u64,
    },
    /// The publisher list does not parse.
    BadList(String),
}

impl std::fmt::Display for VerifyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Malformed => f.write_str("the signature is malformed or uses the legacy format"),
            Self::BadSignature => f.write_str("the signature does not verify"),
            Self::NoStatement => f.write_str("the signature is not a plugin signature"),
            Self::Mismatch => f.write_str("the signature is for another plugin or version"),
            Self::StaleList { seen, offered } => {
                write!(f, "publisher list {offered} is older than {seen}")
            }
            Self::BadList(m) => write!(f, "publisher list: {m}"),
        }
    }
}

impl std::error::Error for VerifyError {}

/// Verifies `data` against a detached minisign `signature` with any of
/// `keys` (base64). Returns the index of the key and the trusted comment.
pub fn verify_detached(
    data: &[u8],
    signature: &str,
    keys: &[&str],
) -> Result<(usize, String), VerifyError> {
    if signature.len() > MAX_SIGNATURE_BYTES {
        return Err(VerifyError::Malformed);
    }
    let sig = Signature::decode(signature).map_err(|_| VerifyError::Malformed)?;
    for (i, k) in keys.iter().enumerate() {
        let Ok(pk) = PublicKey::from_base64(k) else {
            continue;
        };
        if pk.verify(data, &sig, false).is_ok() {
            return Ok((i, sig.trusted_comment().to_owned()));
        }
    }
    Err(VerifyError::BadSignature)
}

impl PublisherList {
    /// Verifies a publisher list file against the root keys and the
    /// highest serial seen so far, then parses it.
    pub fn verify(
        text: &[u8],
        signature: &str,
        root_keys: &[&str],
        seen_serial: u64,
    ) -> Result<Self, VerifyError> {
        if text.len() > MAX_PUBLISHER_LIST_BYTES {
            return Err(VerifyError::BadList("too large".into()));
        }
        verify_detached(text, signature, root_keys)?;
        let s = std::str::from_utf8(text).map_err(|_| VerifyError::BadList("not UTF-8".into()))?;
        let list: Self = toml::from_str(s).map_err(|e| VerifyError::BadList(e.to_string()))?;
        if list.serial < seen_serial {
            return Err(VerifyError::StaleList {
                seen: seen_serial,
                offered: list.serial,
            });
        }
        Ok(list)
    }

    /// Whether an unrevoked publisher with `key` may sign `id`.
    pub fn endorses(&self, key: &str, id: &PluginId) -> bool {
        self.publisher.iter().any(|p| {
            !p.revoked
                && p.key == key
                && p.ids.iter().any(|pre| {
                    id.as_str() == pre
                        || (pre.ends_with('.') && id.as_str().starts_with(pre.as_str()))
                })
        })
    }
}

/// The outcome of verifying a package.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verified {
    /// Trusted or Signed.
    pub trust: TrustLevel,
    /// The signing key (base64), to pin for updates.
    pub key: String,
    /// The statement.
    pub statement: Statement,
}

/// Verifies a package archive's signature for the plugin `id` at
/// `version` (read from the manifest inside the archive). `candidates` are
/// the keys to try: the publishers' keys, the key pinned for this plugin,
/// and the key named by the package's registry entry.
pub fn verify_package(
    archive: &[u8],
    signature: &str,
    id: &PluginId,
    version: &semver::Version,
    publishers: &PublisherList,
    candidates: &[&str],
) -> Result<Verified, VerifyError> {
    let mut keys: BTreeSet<&str> = candidates.iter().copied().collect();
    keys.extend(publishers.publisher.iter().map(|p| p.key.as_str()));
    let keys: Vec<&str> = keys.into_iter().collect();
    let (i, comment) = verify_detached(archive, signature, &keys)?;
    let statement = Statement::parse(&comment).ok_or(VerifyError::NoStatement)?;
    if &statement.id != id || &statement.version != version {
        return Err(VerifyError::Mismatch);
    }
    let key = keys[i].to_owned();
    let trust = if publishers.endorses(&key, id) {
        TrustLevel::Trusted
    } else {
        TrustLevel::Signed
    };
    Ok(Verified {
        trust,
        key,
        statement,
    })
}
