//! A minimal RFC 6455 WebSocket client (`docs/specs/supporter-services.md`
//! 3.2, 8.2, 8.7): the client handshake (`Sec-WebSocket-Key` random,
//! `Sec-WebSocket-Accept` checked with SHA-1), every client frame masked
//! with a fresh random key, ping, pong and close handled, no extensions,
//! no redirects, the response head capped at 8 KiB. Written from RFC 6455
//! alone; the profile it speaks is in this crate's `WIRE.md`.
//!
//! The peer is untrusted: every length is checked against its cap before
//! anything is buffered or allocated for it (a frame header over the cap
//! fails at once), and no input makes the code panic (fuzz targets
//! `ws_frames` and `ws_handshake`, spec 23.4).
//!
//! # Use
//! The caller opens the byte stream (TCP, or the outer `wss` TLS stream),
//! sets read and write timeouts on it if it wants calls to return
//! periodically, and calls [`client_handshake`]. The answer is a
//! [`WsStream`] (binary messages as a byte stream, for the data sockets
//! and the inner TLS) that [`WsStream::into_text`] turns into a [`WsText`]
//! (the control socket). One owner reads and writes a [`WsStream`];
//! [`WsStream::into_halves`] (over a TCP socket) or
//! [`WsStream::into_halves_with`] (over any stream the caller can split)
//! turns it into a [`WsReader`] and a [`WsWriter`] for two threads, with a
//! [`WsShutdown`] that ends both: the full-duplex byte stream the inner TLS
//! of the broker path runs over (`crabitty_session_tls::Duplex`).

#![forbid(unsafe_code)]

use std::io::{self, Read, Write};
use std::time::Instant;

mod conn;
pub mod frame;
#[doc(hidden)]
pub mod fuzz;
mod handshake;
pub mod sock;
mod stream;

pub use stream::{SplitIo, WsReader, WsShutdown, WsStream, WsText, WsWriter, split_tcp_stream};

/// The largest message on a data socket (spec 8.2).
pub const MAX_MESSAGE: usize = 64 << 10;
/// The largest text message on the broker's control socket (spec 8.2).
pub const MAX_CONTROL_MESSAGE: usize = 4 << 10;
/// The largest HTTP response head of the handshake (spec 8.7).
pub const MAX_RESPONSE_HEAD: usize = 8 << 10;

/// A byte stream the WebSocket runs over (a TCP socket, or the outer
/// `wss` TLS stream). `Any` so [`WsStream::into_halves`] can find a
/// [`std::net::TcpStream`] underneath (amended at J1).
pub trait ReadWrite: Read + Write + Send + std::any::Any {}

impl<T: Read + Write + Send + std::any::Any> ReadWrite for T {}

/// Why a WebSocket operation failed.
#[derive(Debug)]
pub enum WsError {
    /// The stream failed.
    Io(io::Error),
    /// The peer broke RFC 6455 or our profile, or a handshake argument
    /// was invalid.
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
/// `headers` (the broker's `Authorization`) before `deadline`.
///
/// `host` is the `Host` header's value (`host[:port]`, an IPv6 literal in
/// brackets); `path` starts with `/` and is visible ASCII (the query, if
/// any, included); header names are tokens, values visible ASCII, space
/// and tab, and none may be one the handshake writes itself (`Host`,
/// `Upgrade`, `Connection`, `Sec-WebSocket-Key`, `-Version`,
/// `-Extensions`). The key is 16 fresh random bytes.
///
/// `deadline` is checked before each read of the response head: a read
/// that blocks is not interrupted, so the caller sets a read timeout on
/// the stream (a `WouldBlock` or `TimedOut` read is retried until the
/// deadline, which then answers a `TimedOut` I/O error). The stream must
/// be blocking (with or without timeouts): a non-blocking one would spin.
///
/// Errors: [`WsError::Status`] for any status but 101 (redirects are not
/// followed), [`WsError::TooLarge`] for a head over
/// [`MAX_RESPONSE_HEAD`], [`WsError::Protocol`] for a bad request argument
/// or a response that breaks RFC 6455 4.1 (see `WIRE.md`),
/// [`WsError::Io`] otherwise. Bytes the server sent after the head are
/// kept as the first frames.
pub fn client_handshake(
    io: Box<dyn ReadWrite>,
    host: &str,
    path: &str,
    headers: &[(String, String)],
    deadline: Instant,
) -> Result<WsStream, WsError> {
    handshake::client(io, host, path, headers, deadline)
}
