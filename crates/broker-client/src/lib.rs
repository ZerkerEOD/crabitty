//! The hosted channel's broker protocol, client side
//! (`docs/specs/supporter-services.md` 8; ADR 0113 6).
//!
//! The daemon keeps one control WebSocket (`/v1/daemon`) and opens one
//! data WebSocket per client (`/v1/d/<conn>`); a device connects to
//! `/v1/r/<routing id>` with a daemon-signed ticket. The broker splices the
//! two data sockets and sees only the inner TLS records (section 5).
//!
//! # Ownership (spec 27)
//! WP-0 wrote [`Ticket`] and [`ControlMsg`] (the layouts of 8.2 to 8.5) in
//! full; [`BrokerUrl`], [`DaemonLink`], [`connect_client`] and
//! [`AddressPolicy`] are stubs answering [`NOT_BUILT`] until WP-BROKERC
//! implements them.

#![forbid(unsafe_code)]

use std::time::Instant;

pub use hermitty_session_proto::msg::BrokerState;
use hermitty_ws::WsStream;

mod client;
mod control;
mod link;
mod policy;
mod ticket;
mod url;

pub use control::{ControlMsg, MAX_CONTROL};
pub use link::{DaemonLink, LinkOptions, RendezvousSink};
pub use policy::AddressPolicy;
pub use ticket::{FLAG_SINGLE_USE, TICKET_LEN, TICKET_VERSION, Ticket};
pub use url::BrokerUrl;

/// The text of every WP-0 stub's error.
pub const NOT_BUILT: &str = "not built yet (WP-0 skeleton; WP-BROKERC)";

/// Why a broker operation failed.
#[derive(Debug)]
pub enum BrokerError {
    /// The WebSocket failed.
    Ws(hermitty_ws::WsError),
    /// The outer TLS connection failed.
    Tls(String),
    /// The address policy refused the broker's address (8.7).
    Policy(String),
    /// The broker refused (401 for an unknown route, absent daemon or bad
    /// ticket alike, 8.4; 4429 at a limit).
    Refused(u16),
    /// A malformed message.
    Malformed(&'static str),
    /// Not built yet ([`NOT_BUILT`]).
    NotBuilt,
}

impl std::fmt::Display for BrokerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ws(e) => e.fmt(f),
            Self::Tls(m) => write!(f, "broker TLS: {m}"),
            Self::Policy(m) => write!(f, "broker address refused: {m}"),
            Self::Refused(c) => write!(f, "the broker refused ({c})"),
            Self::Malformed(w) => write!(f, "malformed broker message: {w}"),
            Self::NotBuilt => f.write_str(NOT_BUILT),
        }
    }
}

impl std::error::Error for BrokerError {}

/// A device's connection to a daemon's route: `GET /v1/r/<routing id>`
/// with `Authorization: Ticket <t>` over the outer connection (8.4, 8.7).
/// Stub.
pub fn connect_client(
    url: &BrokerUrl,
    routing_id: [u8; 16],
    ticket: &Ticket,
    policy: &AddressPolicy,
    deadline: Instant,
) -> Result<WsStream, BrokerError> {
    client::connect(url, routing_id, ticket, policy, deadline)
}
