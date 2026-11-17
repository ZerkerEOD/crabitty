//! [`WsStream`]: `Read + Write` over binary messages of at most 64 KiB
//! (spec 8.2); [`WsText`]: the broker control socket's text messages.
//! Stubs (WP-WS): no value is built in the skeleton, so their I/O answers
//! errors.

use std::io::{self, Read, Write};

use crate::{NOT_BUILT, ReadWrite, WsError};

/// A WebSocket carrying a byte stream as binary messages (each at most
/// [`crate::MAX_MESSAGE`]); message boundaries carry no meaning.
pub struct WsStream {
    io: Box<dyn ReadWrite>,
}

impl WsStream {
    /// The control-socket view of this WebSocket (text messages). Stub.
    pub fn into_text(self) -> Result<WsText, WsError> {
        drop(self.io);
        Err(WsError::Protocol(NOT_BUILT))
    }

    /// Sends a close frame with `code` and flushes. Stub.
    pub fn close(&mut self, code: u16) -> Result<(), WsError> {
        let _ = code;
        Err(WsError::Protocol(NOT_BUILT))
    }
}

fn not_built() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, NOT_BUILT)
}

impl Read for WsStream {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        Err(not_built())
    }
}

impl Write for WsStream {
    fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
        Err(not_built())
    }

    fn flush(&mut self) -> io::Result<()> {
        Err(not_built())
    }
}

/// The broker's control socket: strict text messages of at most
/// [`crate::MAX_CONTROL_MESSAGE`] (spec 8.2), pings answered.
pub struct WsText {
    _inner: WsStream,
}

impl WsText {
    /// Sends one text message. Stub.
    pub fn send(&mut self, text: &str) -> Result<(), WsError> {
        let _ = text;
        Err(WsError::Protocol(NOT_BUILT))
    }

    /// The next text message (pings answered on the way). Stub.
    pub fn recv(&mut self) -> Result<String, WsError> {
        Err(WsError::Protocol(NOT_BUILT))
    }

    /// Sends a ping (the daemon's 30 s keepalive, spec 8.2). Stub.
    pub fn ping(&mut self) -> Result<(), WsError> {
        Err(WsError::Protocol(NOT_BUILT))
    }
}
