//! Network endpoints (`docs/specs/supporter-services.md` 6.1, 27.2.1):
//! the daemon's listener takes a list of endpoints, the local socket
//! always and the TLS endpoint when enabled; the TLS crate implements
//! [`NetEndpoint`]. [`check_bind`] is the bind policy of 6.1. Stubs
//! (WP-LISTEN).

use std::net::SocketAddr;

use crate::{ListenerStopper, Transport, TransportError};

/// A network endpoint of the daemon's listener: each `accept` returns a
/// connection whose handshake is done and whose `PeerInfo` is set (or an
/// unpaired connection, spec 5.1).
pub trait NetEndpoint: Send {
    /// The next connection. Blocks.
    fn accept(&mut self) -> Result<Box<dyn Transport>, TransportError>;
    /// A handle that stops `accept`.
    fn stopper(&self) -> ListenerStopper;
}

/// Whether the daemon may bind `addr` (6.1): an explicit address;
/// wildcard and public addresses only with `allow_public` (the
/// `allow_public_bind = "i-understand"` opt-in); loopback, RFC 1918, RFC
/// 6598, IPv6 unique local and link-local addresses always. Stub: refuses
/// everything until WP-LISTEN builds it.
pub fn check_bind(addr: SocketAddr, allow_public: bool) -> Result<(), TransportError> {
    let _ = (addr, allow_public);
    Err(TransportError::Unsupported(
        "the TLS listener is not built yet (WP-LISTEN)",
    ))
}
