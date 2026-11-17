//! A minimal RFC 6455 WebSocket client (`docs/specs/supporter-services.md`
//! 3.2, 8.2, 8.7): the client handshake (`Sec-WebSocket-Key` random,
//! `Sec-WebSocket-Accept` checked with SHA-1), every client frame masked
//! with a fresh random key, ping, pong and close handled, no extensions,
//! no redirects, the response head capped at 8 KiB.
//!
//! # Ownership (spec 27)
//! WP-0 wrote the [`frame`] types and [`frame::encode_client`]; the
//! handshake, [`frame::decode`], [`WsStream`] and [`WsText`] are stubs
//! answering [`WsError::Protocol`] with [`NOT_BUILT`] until WP-WS
//! implements them.

#![forbid(unsafe_code)]

use std::io::{self, Read, Write};
use std::time::Instant;

pub mod frame;
mod handshake;
mod stream;

pub use stream::{WsStream, WsText};

/// The text of every WP-0 stub's error.
pub const NOT_BUILT: &str = "not built yet (WP-0 skeleton; WP-WS)";

/// The largest message on a data socket (spec 8.2).
pub const MAX_MESSAGE: usize = 64 << 10;
/// The largest text message on the broker's control socket (spec 8.2).
pub const MAX_CONTROL_MESSAGE: usize = 4 << 10;
/// The largest HTTP response head of the handshake (spec 8.7).
pub const MAX_RESPONSE_HEAD: usize = 8 << 10;

/// A byte stream the WebSocket runs over (a TCP socket, or the outer
/// `wss` TLS stream). Complete.
pub trait ReadWrite: Read + Write + Send {}

impl<T: Read + Write + Send> ReadWrite for T {}

/// Why a WebSocket operation failed.
#[derive(Debug)]
pub enum WsError {
    /// The stream failed.
    Io(io::Error),
    /// The peer broke RFC 6455 or our profile (or, in the WP-0 skeleton,
    /// [`NOT_BUILT`]).
    Protocol(&'static str),
    /// The handshake answered this HTTP status instead of 101.
    Status(u16),
    /// A frame or message over its cap.
    TooLarge,
    /// The peer closed with this code.
    Closed(u16),
}

impl std::fmt::Display for WsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => e.fmt(f),
            Self::Protocol(w) => write!(f, "WebSocket protocol error: {w}"),
            Self::Status(s) => write!(f, "WebSocket handshake answered HTTP {s}"),
            Self::TooLarge => f.write_str("WebSocket message over its cap"),
            Self::Closed(c) => write!(f, "WebSocket closed ({c})"),
        }
    }
}

impl std::error::Error for WsError {}

impl From<io::Error> for WsError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// The client handshake (RFC 6455 4.1) to `host` and `path` with extra
/// `headers` (the broker's `Authorization`) before `deadline`. Stub.
pub fn client_handshake(
    io: Box<dyn ReadWrite>,
    host: &str,
    path: &str,
    headers: &[(String, String)],
    deadline: Instant,
) -> Result<WsStream, WsError> {
    handshake::client(io, host, path, headers, deadline)
}
