//! The outer connection's address policy (spec 8.7): the Phase 5 relay's
//! rule (Phase 5 spec 15.4) reused: our own resolution, the addresses
//! checked, no redirects, no proxy. Stub (WP-BROKERC): refuses everything.

use std::net::SocketAddr;

use crate::NOT_BUILT;

/// Which broker addresses may be dialled.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AddressPolicy {
    /// Plain `ws://` to private and link-local addresses (8.7).
    pub allow_plain_private: bool,
}

impl AddressPolicy {
    /// Resolves `host:port` and returns the addresses the policy allows.
    /// Stub.
    pub fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, String> {
        let _ = (host, port);
        Err(NOT_BUILT.into())
    }
}
