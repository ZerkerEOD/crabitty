//! Pairing (`docs/specs/supporter-services.md` 7, 11.3; ADR 0113 4).
//!
//! # Ownership (spec 27)
//! WP-0 wrote the types, the signed-message and proof builders of 7.3,
//! 7.4 and 7.7 (byte layouts fixed by the spec), the join wrap of 11.3, the
//! pairing URI's encoder and the in-memory registry operations; the
//! parsers ([`PairUri::parse`], [`JoinUri::parse`],
//! [`short_code_decode`]), [`short_code_encode`] and the files
//! ([`Registry::load`], [`Registry::save`], [`KnownDaemons`]) are stubs
//! answering [`PairError::NotBuilt`] (or nothing) until WP-PAIRF
//! implements them, with `WIRE.md` and the fixtures.

#![forbid(unsafe_code)]

use hermitty_crypto::zeroize::Zeroizing;

mod code;
mod join;
mod proof;
mod registry;
mod uri;

pub use code::{short_code_decode, short_code_encode};
pub use join::{join_unwrap, join_wrap};
pub use proof::{enroll_ssh_message, pair_proof, rotate_daemon_message, rotate_device_message};
pub use registry::{
    DaemonRotation, DeviceEntry, KnownDaemon, KnownDaemons, MAX_DEVICES, MAX_KNOWN_DAEMONS,
    PushEntry, Registry,
};
pub use uri::{JoinUri, MAX_URI, PairUri};

pub use hermitty_session_proto::msg::{DeviceRole as Role, Platform};

/// A pairing or join secret (32 bytes; 16 in the short-code form). Wiped
/// on drop; `Debug` never shows it.
#[derive(Clone, PartialEq, Eq)]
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
            let r: [u8; 32] =
                hermitty_crypto::random().map_err(|_| PairError::Invalid("random source"))?;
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

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Secret(<{} bytes>)", self.0.len())
    }
}

/// Why a pairing operation failed. No variant carries a secret.
#[derive(Debug)]
pub enum PairError {
    /// Malformed input (a URI, code, wrap or file).
    Invalid(&'static str),
    /// A state file was damaged, planted, linked or foreign: refused and
    /// never repaired (4.2).
    Refused(String),
    /// A file operation failed.
    Io(std::io::Error),
    /// Not built yet (the WP-0 skeleton; WP-PAIRF).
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
}
