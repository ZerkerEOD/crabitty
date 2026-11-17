//! The daemon's broker link (spec 8.3 to 8.5): the standing control socket
//! with registration, pings and backoff, and a data socket per rendezvous
//! handed to a [`RendezvousSink`]. Stub (WP-BROKERC): the link never
//! starts, and its state stays [`BrokerState::Off`].

use std::sync::Arc;

use hermitty_crypto::KeySigner;
use hermitty_ws::WsStream;

use crate::{AddressPolicy, BrokerState, BrokerUrl};

/// Where the daemon's data sockets go: the daemon serves each as a TLS
/// server connection (5.2, 8.4).
pub trait RendezvousSink: Send + Sync {
    /// A data socket for one client.
    fn data_socket(&self, ws: WsStream);
}

/// How the link runs.
#[derive(Clone)]
pub struct LinkOptions {
    /// The broker (without credential).
    pub url: BrokerUrl,
    /// The daemon identity (registration and tickets).
    pub daemon: Arc<dyn KeySigner>,
    /// The routing id (`devices.json`, 8.3).
    pub routing_id: [u8; 16],
    /// The deposited tunnel grant (`Authorization: Grant`), if the broker
    /// needs one.
    pub grant: Option<String>,
    /// The outer connection's address policy (8.7).
    pub policy: AddressPolicy,
}

impl std::fmt::Debug for LinkOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinkOptions")
            .field("url", &self.url)
            .field("grant", &self.grant.as_ref().map(|_| "<grant>"))
            .finish_non_exhaustive()
    }
}

/// The running link.
#[derive(Debug)]
pub struct DaemonLink {
    _private: (),
}

impl DaemonLink {
    /// Starts the link on its own thread. Stub: nothing starts.
    #[must_use]
    pub fn start(o: LinkOptions, sink: Arc<dyn RendezvousSink>) -> Self {
        let _ = (o, sink);
        Self { _private: () }
    }

    /// Sends a deny list (at most 64 ids per message, 8.5). Stub.
    pub fn deny(&self, tids: Vec<[u8; 16]>) {
        let _ = tids;
    }

    /// Stops the link and closes its sockets. Stub.
    pub fn stop(&self) {}

    /// Its state. Stub: always off.
    #[must_use]
    pub fn state(&self) -> BrokerState {
        BrokerState::Off
    }
}
