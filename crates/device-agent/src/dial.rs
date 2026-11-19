//! One outgoing connection (mobile spec 7.1, 7.3; Phase 6 spec 5.1, 8.4,
//! 8.7): TCP to a direct endpoint, or the broker's client socket with the
//! stored ticket, then the TLS client handshake with the device signer and
//! the pinned daemon key(s). The port of `sessiond::dial::connect` without
//! the local daemon.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_broker_client::{AddressPolicy, BrokerError, BrokerUrl, Ticket};
use crabitty_crypto::{KeyId, KeySigner};
use crabitty_session_tls::{ConnPolicy, Duplex, PinnedKeys, TlsError, TlsProfile, TlsTransport};
use crabitty_session_transport::PeerKind;

/// Where one attempt goes.
#[derive(Clone, Debug)]
pub(crate) enum Hop {
    /// A direct endpoint (resolved).
    Tcp(SocketAddr),
    /// The broker's client socket.
    Broker {
        url: BrokerUrl,
        routing_id: [u8; 16],
        ticket: Ticket,
    },
}

impl Hop {
    fn kind(&self) -> PeerKind {
        match self {
            Self::Tcp(_) => PeerKind::Tls,
            Self::Broker { .. } => PeerKind::Broker,
        }
    }
}

/// Why one attempt failed. Texts carry no key material, ticket or URL
/// credential.
#[derive(Debug)]
pub(crate) enum DialError {
    /// The daemon presented a key other than the pinned one(s) (5.1; never
    /// auto-accepted).
    KeyChanged { presented: KeyId },
    /// The socket, the broker or the handshake failed.
    Unreachable(String),
    /// The broker refused the ticket (401: unknown route, absent daemon or
    /// a bad ticket alike, 8.4).
    TicketRefused,
}

fn broker_text(e: &BrokerError) -> String {
    match e {
        BrokerError::Refused(code) => format!("the broker refused the connection ({code})"),
        BrokerError::Closed(r) => format!("the broker closed the connection ({})", r.code()),
        BrokerError::Policy(_) => "the broker's address is not allowed".into(),
        BrokerError::Timeout => "the broker did not answer in time".into(),
        BrokerError::Tls(_) => "the broker's certificate was refused".into(),
        _ => "the broker could not be reached".into(),
    }
}

/// Connects along `hop` and runs the TLS client handshake with `device`
/// pinning `pins`. The TCP or broker connect step ends at `step_end`; the
/// handshake at `deadline` or after the 10 s of 5.1, whichever is first.
pub(crate) fn connect(
    hop: &Hop,
    device: Arc<dyn KeySigner>,
    pins: PinnedKeys,
    policy: &AddressPolicy,
    step_end: Instant,
    deadline: Instant,
) -> Result<TlsTransport, DialError> {
    let cfg = crabitty_session_tls::client_config(device, pins)
        .map_err(|e| DialError::Unreachable(format!("TLS configuration: {e}")))?;
    let io = match hop {
        Hop::Tcp(addr) => {
            let s = crabitty_session_transport::connect_tcp(*addr, step_end.min(deadline))
                .map_err(|e| DialError::Unreachable(format!("connect: {}", e.kind())))?;
            Duplex::tcp(s).map_err(|e| DialError::Unreachable(format!("socket: {e}")))?
        }
        Hop::Broker {
            url,
            routing_id,
            ticket,
        } => {
            let ws = crabitty_broker_client::connect_client(
                url,
                *routing_id,
                ticket,
                policy,
                step_end.min(deadline),
            )
            .map_err(|e| match e {
                BrokerError::Refused(401) => DialError::TicketRefused,
                e => DialError::Unreachable(broker_text(&e)),
            })?;
            crabitty_broker_client::duplex(ws)
                .map_err(|e| DialError::Unreachable(format!("broker socket: {e}")))?
        }
    };
    let hs_end = (Instant::now() + TlsProfile::HANDSHAKE_TIMEOUT)
        .min(deadline.max(Instant::now() + Duration::from_millis(1)));
    TlsTransport::connect_with(io, cfg, hop.kind(), hs_end, ConnPolicy::default()).map_err(|e| {
        match e {
            TlsError::KeyChanged { presented, .. } => DialError::KeyChanged { presented },
            TlsError::Timeout => DialError::Unreachable("the TLS handshake timed out".into()),
            e => DialError::Unreachable(e.to_string()),
        }
    })
}
