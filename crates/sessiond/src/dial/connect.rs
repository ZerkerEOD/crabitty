//! The outgoing TLS connection of a dial or a pairing (supporter-services
//! 5.1, 6.5, 7.9): TCP to an endpoint, or the broker's client socket
//! (8.4), then the TLS client handshake with the device identity and the
//! pinned daemon key(s).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_broker_client::{AddressPolicy, BrokerError, BrokerUrl, Ticket};
use crabitty_crypto::{KeyId, KeySigner};
use crabitty_session_tls::{ConnPolicy, Duplex, PinnedKeys, TlsError, TlsProfile, TlsTransport};
use crabitty_session_transport::{PeerKind, ShutdownHandle};

/// Where a dial goes.
#[derive(Clone, Debug)]
pub(crate) enum Route {
    /// A direct endpoint.
    Tls(SocketAddr),
    /// The broker's client socket.
    Broker {
        url: BrokerUrl,
        routing_id: [u8; 16],
        ticket: Ticket,
    },
}

impl Route {
    /// The peer kind of the connection.
    pub fn kind(&self) -> PeerKind {
        match self {
            Self::Tls(_) => PeerKind::Tls,
            Self::Broker { .. } => PeerKind::Broker,
        }
    }
}

/// Why a connection was not made. Texts carry no key material, no ticket
/// and no URL credential.
#[derive(Debug)]
pub(crate) enum ConnectError {
    /// The daemon presented a key other than the pinned one(s) ("daemon key
    /// changed", 5.1; never auto-accepted).
    KeyChanged { pinned: KeyId, presented: KeyId },
    /// Not reachable: the socket, the broker or the handshake failed.
    Unreachable(String),
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::KeyChanged { pinned, presented } => write!(
                f,
                "daemon key changed (pinned {}, presented {})",
                pinned.hex(),
                presented.hex()
            ),
            Self::Unreachable(m) => f.write_str(m),
        }
    }
}

fn broker_text(e: &BrokerError) -> String {
    match e {
        BrokerError::Refused(code) => format!("the broker refused the connection ({code})"),
        BrokerError::Closed(r) => format!("the broker closed the connection ({})", r.code()),
        BrokerError::Policy(_) => "the broker's address is not allowed".into(),
        BrokerError::Timeout => "the broker did not answer in time".into(),
        _ => "the broker could not be reached".into(),
    }
}

/// Connects along `route` and runs the TLS client handshake with `device`
/// pinning `pins`, each step within `step` (the TCP or broker connect,
/// then the 10 s handshake of 5.1). `on_io` gets the outgoing stream's
/// shutdown before the handshake starts: running it ends the handshake
/// at once (the dialler's stop). The TCP or broker connect step before it
/// cannot be interrupted; it ends at `step`.
pub(crate) fn connect(
    route: &Route,
    device: Arc<dyn KeySigner>,
    pins: PinnedKeys,
    policy: &AddressPolicy,
    step: Duration,
    on_io: &dyn Fn(ShutdownHandle),
) -> Result<TlsTransport, ConnectError> {
    let cfg = crabitty_session_tls::client_config(device, pins)
        .map_err(|e| ConnectError::Unreachable(format!("TLS configuration: {e}")))?;
    let io = match route {
        Route::Tls(addr) => {
            let s = crabitty_session_transport::connect_tcp(*addr, Instant::now() + step)
                .map_err(|e| ConnectError::Unreachable(format!("connect: {}", e.kind())))?;
            Duplex::tcp(s).map_err(|e| ConnectError::Unreachable(format!("socket: {e}")))?
        }
        Route::Broker {
            url,
            routing_id,
            ticket,
        } => {
            let ws = crabitty_broker_client::connect_client(
                url,
                *routing_id,
                ticket,
                policy,
                Instant::now() + step,
            )
            .map_err(|e| ConnectError::Unreachable(broker_text(&e)))?;
            crabitty_broker_client::duplex(ws)
                .map_err(|e| ConnectError::Unreachable(format!("broker socket: {e}")))?
        }
    };
    on_io(io.shutdown.clone());
    let deadline =
        Instant::now() + TlsProfile::HANDSHAKE_TIMEOUT.min(step.max(Duration::from_millis(1)));
    TlsTransport::connect_with(io, cfg, route.kind(), deadline, ConnPolicy::default()).map_err(
        |e| match e {
            TlsError::KeyChanged { pinned, presented } => {
                ConnectError::KeyChanged { pinned, presented }
            }
            TlsError::Timeout => ConnectError::Unreachable("the TLS handshake timed out".into()),
            e => ConnectError::Unreachable(e.to_string()),
        },
    )
}

/// Tries each route in order; the first that connects wins. A key change
/// on any route ends the attempt (it is not an unreachable endpoint).
pub(crate) fn connect_any(
    routes: &[Route],
    device: &Arc<dyn KeySigner>,
    pins: &PinnedKeys,
    policy: &AddressPolicy,
    step: Duration,
) -> Result<(TlsTransport, Route), ConnectError> {
    let mut last = ConnectError::Unreachable("no endpoint to dial".into());
    for r in routes {
        match connect(r, Arc::clone(device), pins.clone(), policy, step, &|_| {}) {
            Ok(t) => return Ok((t, r.clone())),
            Err(e @ ConnectError::KeyChanged { .. }) => return Err(e),
            Err(e) => last = e,
        }
    }
    Err(last)
}
