//! Network targets through the local daemon (`docs/specs/supporter-
//! services.md` 6.5, 13.2): connect the local socket, complete a hello,
//! send `Dial{target}`, wait for `Dialed`, then start a fresh attach
//! connection inside the splice. Stub (WP-CLIENT6).

use hermitty_session_proto::msg::DialTarget;
use hermitty_session_transport::{Endpoint, Transport, TransportError};

use crate::Dialer;

/// A [`Dialer`] for a paired daemon reached through the local daemon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DialDialer {
    /// The local daemon's endpoint.
    pub local: Endpoint,
    /// The network target.
    pub target: DialTarget,
}

impl Dialer for DialDialer {
    fn dial(&self) -> Result<Box<dyn Transport>, TransportError> {
        Err(TransportError::Unsupported(
            "dialling through the local daemon is not built yet (WP-CLIENT6)",
        ))
    }
}
