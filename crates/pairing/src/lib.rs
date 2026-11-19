//! Pairing (`docs/specs/supporter-services.md` 7, 11.3; ADR 0113 4).
//!
//! The byte formats are normative in this crate's `WIRE.md`, with golden
//! fixtures in `tests/fixtures/` that later packages share.
//!
//! - [`PairUri`] and [`JoinUri`]: the pairing URI of 7.2 and the re-join
//!   URI of 11.3, with strict parsers (fuzzed as `pair_uri`).
//! - [`short_code_encode`] and [`short_code_decode`]: the typed short code
//!   of 7.6; [`recovery_code_encode`] and [`recovery_code_decode`]: the
//!   sync recovery code of 11.3 (Crockford Base32 with a mod-37 check
//!   symbol; fuzzed as `short_code`).
//! - [`pair_proof`] and the signed statements of 7.3, 7.4 and 7.7, with
//!   their checks ([`pair_proof_verify`] compares in constant time).
//! - [`join_wrap`] and [`join_unwrap`]: the join wrap of 11.3 (fuzzed as
//!   `join_wrap`).
//! - [`Registry`] (`devices.json`, 4.2) and [`KnownDaemons`]
//!   (`daemons.json`, 7.3): the models, their strict JSON and their files
//!   (read without following links and only when ours and private, written
//!   atomically with mode 0600, at most 256 KiB; a planted, linked,
//!   foreign, oversized or damaged file is refused and never repaired;
//!   fuzzed as `registry_file`).
//!
//! Secrets ([`Secret`], the short and recovery codes, join secrets) never
//! appear in `Debug` output or in error text; the URIs' `Display` is the
//! URI itself, which carries its secret by design (7.2: shown, pasted or
//! scanned, never logged).

#![forbid(unsafe_code)]

use crabitty_crypto::zeroize::Zeroizing;

mod base32;
mod code;
mod file;
#[cfg(test)]
mod fixtures_gen;
pub mod fuzz;
mod join;
mod proof;
mod registry;
mod uri;

pub use code::{
    RECOVERY_SYMBOLS, SHORT_CODE_SYMBOLS, SyncKeyParts, recovery_code_decode, recovery_code_encode,
    short_code_decode, short_code_encode,
};
pub use file::FILE_MAX;
pub use join::{JOIN_WRAP_LEN, join_unwrap, join_wrap};
pub use proof::{
    daemon_rotation_verify, enroll_ssh_message, enroll_ssh_verify, is_short_inv_id, pair_proof,
    pair_proof_short, pair_proof_short_verify, pair_proof_verify, rotate_daemon_message,
    rotate_device_message, rotate_device_verify, short_form, short_inv_id,
};
pub use registry::{
    BURNED_KEEP_MS, BURNED_MAX, BurnedInvitation, DENIED_MAX, DaemonRotation, DeviceEntry,
    KeyChanged, KnownDaemon, KnownDaemons, MAX_DEVICES, MAX_KNOWN_DAEMONS, PushEntry, Registry,
};
pub use uri::{JoinUri, MAX_ENDPOINTS, MAX_URI, PairUri};

pub use crabitty_session_proto::msg::{DeviceRole as Role, Platform};

/// A pairing or join secret (32 bytes; 16 in the short-code form). Wiped
/// on drop; `Debug` never shows it; equality is constant-time in the
/// contents.
#[derive(Clone)]
pub struct Secret(Zeroizing<Vec<u8>>);

impl Secret {
    /// A secret holding `b`.
    #[must_use]
    pub fn new(b: &[u8]) -> Self {
        Self(Zeroizing::new(b.to_vec()))
    }

    /// `n` random bytes.
    pub fn random(n: usize) -> Result<Self, PairError> {
        let mut v = Zeroizing::new(vec![0u8; n]);
        for chunk in v.chunks_mut(32) {
            let r: Zeroizing<[u8; 32]> = Zeroizing::new(
                crabitty_crypto::random().map_err(|_| PairError::Invalid("random source"))?,
            );
            chunk.copy_from_slice(&r[..chunk.len()]);
        }
        Ok(Self(v))
    }

    /// The bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl PartialEq for Secret {
    fn eq(&self, other: &Self) -> bool {
        crabitty_crypto::ct_eq(&self.0, &other.0)
    }
}

impl Eq for Secret {}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Secret(<{} bytes>)", self.0.len())
    }
}

/// Why a pairing operation failed. No variant carries a secret or the
/// text of the input that failed.
#[derive(Debug)]
pub enum PairError {
    /// Malformed input (a URI, code, wrap, model entry or file body).
    Invalid(&'static str),
    /// A state file was damaged, planted, linked, foreign or oversized:
    /// refused and never repaired (4.2). The text names the path and the
    /// reason, never the file's contents.
    Refused(String),
    /// A file operation failed.
    Io(std::io::Error),
    /// Not built (kept for interface stability; nothing answers it now).
    NotBuilt,
}

impl std::fmt::Display for PairError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(w) => write!(f, "invalid {w}"),
            Self::Refused(m) => write!(f, "refused: {m}"),
            Self::Io(e) => e.fmt(f),
            Self::NotBuilt => f.write_str("pairing is not built yet"),
        }
    }
}

impl std::error::Error for PairError {}

impl From<std::io::Error> for PairError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_never_show() {
        let s = Secret::new(&[0x41; 32]);
        assert_eq!(format!("{s:?}"), "Secret(<32 bytes>)");
        let r = Secret::random(48).unwrap();
        assert_eq!(r.as_bytes().len(), 48);
        assert_ne!(r, Secret::random(48).unwrap());
    }

    #[test]
    fn secret_equality_is_by_contents_and_length() {
        assert_eq!(Secret::new(&[1; 32]), Secret::new(&[1; 32]));
        assert_ne!(Secret::new(&[1; 32]), Secret::new(&[1; 31]));
        let mut b = [1u8; 32];
        b[31] = 2;
        assert_ne!(Secret::new(&[1; 32]), Secret::new(&b));
    }
}
