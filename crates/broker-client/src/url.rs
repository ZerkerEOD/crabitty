//! Broker URLs (spec 8.7): `wss://` (written `https://` in the service
//! URL), plain `ws://` only to loopback or, with `allow_plain_private`, to
//! private and link-local addresses. Stub (WP-BROKERC).

use crate::NOT_BUILT;

/// A parsed broker URL (without credential).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrokerUrl {
    _private: (),
}

impl BrokerUrl {
    /// Parses `s`. Stub.
    pub fn parse(s: &str, allow_plain_private: bool) -> Result<Self, String> {
        let _ = (s, allow_plain_private);
        Err(NOT_BUILT.into())
    }
}
