//! The hosted channel's broker protocol, client side
//! (`docs/specs/supporter-services.md` 8; ADR 0113 6; the normative bytes
//! are the Go broker's `internal/broker/WIRE.md`).
//!
//! The daemon keeps one control WebSocket (`/v1/daemon`, [`DaemonLink`])
//! and opens one data WebSocket per client (`/v1/d/<conn>`, handed to a
//! [`RendezvousSink`]); a device connects to `/v1/r/<routing id>` with a
//! daemon-signed [`Ticket`] ([`connect_client`]). The broker splices the
//! two data sockets and sees only the inner TLS records (section 5), which
//! run over [`duplex`]: the data socket split into independent halves as a
//! session-tls `Duplex`.
//!
//! The outer connection is `wss` (rustls with aws-lc-rs, the system's
//! roots), or plain `ws` to loopback or opted-in private addresses
//! ([`AddressPolicy`], 8.7).
//!
//! Secrets (grants, tickets, accept tokens) never appear in `Debug`
//! output, errors or logs (this crate logs nothing). Every length read from
//! the broker is capped before anything is allocated for it (the WebSocket
//! crate's caps, [`MAX_CONTROL`]).

#![forbid(unsafe_code)]

use std::io;
use std::time::Instant;

pub use hermitty_session_proto::msg::BrokerState;
use hermitty_session_tls::Duplex;
use hermitty_session_transport::ShutdownHandle;
use hermitty_ws::{WsError, WsStream};

mod client;
mod control;
mod dial;
#[doc(hidden)]
pub mod fuzz;
mod link;
mod outer;
mod policy;
mod ticket;
mod url;

pub use control::{ControlMsg, MAX_CONTROL, MAX_DENY};
pub use link::{
    Backoff, DaemonLink, LinkClock, LinkOptions, LinkTiming, LinkWake, RendezvousSink,
    SystemLinkClock,
};
pub use policy::{AddressPolicy, TrustRoots};
pub use ticket::{
    FLAG_SINGLE_USE, RENEW_BELOW_MS, TICKET_LEN, TICKET_MAX_AHEAD_MS, TICKET_VERSION, Ticket,
    renewal_due_within, renewed_ticket_ok,
};
pub use url::BrokerUrl;

/// A WebSocket close code from the broker, by meaning (the Go broker's
/// `WIRE.md` tables; spec 8.3, 8.4, 8.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CloseReason {
    /// 1000: a normal close (also the other side of a pair closing with a
    /// code the broker does not forward).
    Normal,
    /// 1001: going away, or 90 s of silence on the control socket.
    Silent,
    /// 1002: a protocol error (a malformed or unexpected message).
    Protocol,
    /// 1008: a bad key or signature, a key other than the grant's subject,
    /// a routing-id conflict, or a denied ticket's live connection.
    PolicyViolation,
    /// 1009: a message over its cap.
    TooLarge,
    /// 1013: try again later: registrations full, too many clients on the
    /// route, or no data socket in time.
    TryAgain,
    /// 4401: the tunnel grant expired or its subject was deny-listed: a
    /// fresh grant is needed.
    GrantExpired,
    /// 4409: a newer registration of the same key replaced this one.
    Replaced,
    /// 4429: a named limit was reached (9.4).
    Limit,
    /// Any other code.
    Other(u16),
}

impl CloseReason {
    /// The meaning of `code`.
    #[must_use]
    pub fn from_code(code: u16) -> Self {
        match code {
            1000 => Self::Normal,
            1001 => Self::Silent,
            1002 => Self::Protocol,
            1008 => Self::PolicyViolation,
            1009 => Self::TooLarge,
            1013 => Self::TryAgain,
            4401 => Self::GrantExpired,
            4409 => Self::Replaced,
            4429 => Self::Limit,
            c => Self::Other(c),
        }
    }

    /// The close code.
    #[must_use]
    pub fn code(self) -> u16 {
        match self {
            Self::Normal => 1000,
            Self::Silent => 1001,
            Self::Protocol => 1002,
            Self::PolicyViolation => 1008,
            Self::TooLarge => 1009,
            Self::TryAgain => 1013,
            Self::GrantExpired => 4401,
            Self::Replaced => 4409,
            Self::Limit => 4429,
            Self::Other(c) => c,
        }
    }

    /// The broker's close reason carried by an I/O error from a data
    /// socket's read (a peer close other than 1000, 1001 or none: the
    /// WebSocket crate reads those as the end of the stream).
    #[must_use]
    pub fn of_io(e: &io::Error) -> Option<Self> {
        match e.get_ref()?.downcast_ref::<WsError>()? {
            WsError::Closed(c) => Some(Self::from_code(*c)),
            _ => None,
        }
    }
}

/// Why a broker operation failed. No variant carries a token or a URL's
/// credential.
#[derive(Debug)]
pub enum BrokerError {
    /// The WebSocket or the socket failed.
    Ws(WsError),
    /// The outer TLS connection failed (a certificate refusal included).
    Tls(String),
    /// The address policy refused the broker's address (8.7).
    Policy(String),
    /// The upgrade answered this HTTP status (401 for an unknown route,
    /// an absent daemon, a bad ticket or grant alike, 8.3, 8.4; 404, 405,
    /// 429 or 503).
    Refused(u16),
    /// The broker closed the WebSocket.
    Closed(CloseReason),
    /// The deadline passed.
    Timeout,
    /// A malformed message or argument.
    Malformed(&'static str),
}

impl std::fmt::Display for BrokerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ws(e) => e.fmt(f),
            Self::Tls(m) => write!(f, "broker TLS: {m}"),
            Self::Policy(m) => write!(f, "broker address refused: {m}"),
            Self::Refused(c) => write!(f, "the broker refused (HTTP {c})"),
            Self::Closed(r) => write!(f, "the broker closed the connection ({})", r.code()),
            Self::Timeout => f.write_str("the broker did not answer in time"),
            Self::Malformed(w) => write!(f, "malformed broker message: {w}"),
        }
    }
}

impl std::error::Error for BrokerError {}

/// A device's connection to a daemon's route: `GET /v1/r/<routing id>`
/// with `Authorization: Ticket <t>` over the outer connection (8.4, 8.7).
///
/// The answer is the data socket, ready for the inner TLS client
/// ([`duplex`]); its reads block, its writes give up after 30 s. A refusal
/// before the upgrade is [`BrokerError::Refused`] (`401` for every ticket
/// problem); a close right after it (4429 at a named limit, 1013 when the
/// daemon does not answer) shows on the first read
/// ([`CloseReason::of_io`]).
pub fn connect_client(
    url: &BrokerUrl,
    routing_id: [u8; 16],
    ticket: &Ticket,
    policy: &AddressPolicy,
    deadline: Instant,
) -> Result<WsStream, BrokerError> {
    client::connect(url, routing_id, ticket, policy, deadline)
}

/// A data socket from [`connect_client`] or a [`RendezvousSink`] as the
/// session-tls crate's `Duplex`: its halves read and write on two threads
/// at once, and the shutdown handle ends both (J1). Works over plain `ws`
/// (a TCP socket underneath) and `wss` (this crate's outer TLS); a stream
/// opened elsewhere fails with `Unsupported` and is closed.
pub fn duplex(ws: WsStream) -> io::Result<Duplex> {
    let (reader, writer, stop) = ws.into_halves_with(outer::split)?;
    Ok(Duplex {
        reader: Box::new(reader),
        writer: Box::new(writer),
        shutdown: ShutdownHandle::new(move || stop.shutdown()),
    })
}
