//! [`WsStream`]: `Read + Write` over binary messages of at most 64 KiB
//! (spec 8.2); [`WsText`]: the broker control socket's text messages.

use std::io::{self, ErrorKind, Read, Write};

use crate::conn::{CLOSE_INVALID_DATA, CLOSE_PROTOCOL, CLOSE_TOO_BIG, Conn, Event};
use crate::frame::Opcode;
use crate::{MAX_CONTROL_MESSAGE, MAX_MESSAGE, ReadWrite, WsError};

/// A WebSocket carrying a byte stream as binary messages (each at most
/// [`crate::MAX_MESSAGE`]); message boundaries carry no meaning.
///
/// - **Read** returns the payload bytes of binary messages in order.
///   Fragments are delivered as they arrive; a message (all its fragments)
///   over [`crate::MAX_MESSAGE`], a text message, a reserved bit or opcode,
///   a masked frame or any other protocol error fails the read with an
///   [`io::Error`] whose inner error is the [`WsError`], after a close
///   frame with code 1009 (too large) or 1002 (anything else) was sent.
///   Pings are answered with pongs. A close from the peer with code 1000,
///   1001 or none reads as the end of the stream (`Ok(0)`); any other code
///   fails with [`WsError::Closed`]. The end of the underlying stream at a
///   frame boundary reads as `Ok(0)`, inside a frame as `UnexpectedEof`.
/// - **Write** sends one binary message per call of at most
///   [`crate::MAX_MESSAGE`] bytes (a longer buffer is cut; the count says
///   how much was sent), masked with a fresh random key, then flushes.
/// - A read timeout set on the underlying stream comes back as the
///   stream's `WouldBlock` or `TimedOut` error with the state kept, so the
///   read can be repeated. A write error of any kind ends the connection.
pub struct WsStream {
    pub(crate) conn: Conn,
    /// Inside a fragmented binary message: its length so far.
    msg_len: Option<usize>,
    /// Payload not handed out yet: `pending[pos..]`.
    pending: Vec<u8>,
    pos: usize,
}

/// The [`io::Error`] carrying `e` (its kind chosen for the caller's
/// benefit; the [`WsError`] is the inner error).
fn to_io(e: WsError) -> io::Error {
    match e {
        WsError::Io(e) => e,
        WsError::Closed(_) => io::Error::new(ErrorKind::ConnectionAborted, e),
        e => io::Error::new(ErrorKind::InvalidData, e),
    }
}

impl WsStream {
    pub(crate) fn new(io: Box<dyn ReadWrite>, leftover: Vec<u8>) -> Self {
        Self {
            conn: Conn::new(io, leftover),
            msg_len: None,
            pending: Vec::new(),
            pos: 0,
        }
    }

    /// The control-socket view of this WebSocket (text messages). Fails if
    /// binary payload was already received and not read, or a binary
    /// message is half received.
    pub fn into_text(self) -> Result<WsText, WsError> {
        if self.pos < self.pending.len() || self.msg_len.is_some() {
            return Err(WsError::Protocol("binary data before the text view"));
        }
        Ok(WsText {
            conn: self.conn,
            msg: None,
        })
    }

    /// Sends a close frame with `code` and flushes (once; later calls do
    /// nothing). `code` must be one a client may send (1000 to 1003, 1007
    /// to 1014, 3000 to 4999). The peer's answering close is read by a
    /// later read; the caller may simply drop the stream.
    pub fn close(&mut self, code: u16) -> Result<(), WsError> {
        self.conn.close(code)
    }

    /// Receives the next binary payload into `pending`; `false` at the end
    /// of the stream.
    fn next_payload(&mut self) -> Result<bool, WsError> {
        loop {
            let f = match self.conn.next_event(MAX_MESSAGE)? {
                Event::Data(f) => f,
                Event::Closed(1000 | 1001 | 1005) | Event::Eof if self.msg_len.is_none() => {
                    return Ok(false);
                }
                Event::Closed(code) => return Err(WsError::Closed(code)),
                Event::Eof => {
                    return Err(WsError::Io(io::Error::new(
                        ErrorKind::UnexpectedEof,
                        "stream ended inside a WebSocket message",
                    )));
                }
            };
            let so_far = match (f.opcode, self.msg_len) {
                (Opcode::Binary, None) => 0,
                (Opcode::Continuation, Some(n)) => n,
                (Opcode::Text, _) => {
                    return Err(self.conn.fail(
                        CLOSE_PROTOCOL,
                        WsError::Protocol("text message on a data socket"),
                    ));
                }
                (Opcode::Continuation, None) => {
                    return Err(self.conn.fail(
                        CLOSE_PROTOCOL,
                        WsError::Protocol("continuation without a message"),
                    ));
                }
                _ => {
                    return Err(self.conn.fail(
                        CLOSE_PROTOCOL,
                        WsError::Protocol("new message inside a fragmented one"),
                    ));
                }
            };
            let total = so_far + f.payload.len();
            if total > MAX_MESSAGE {
                return Err(self.conn.fail(CLOSE_TOO_BIG, WsError::TooLarge));
            }
            self.msg_len = (!f.fin).then_some(total);
            if !f.payload.is_empty() {
                self.pending = f.payload;
                self.pos = 0;
                return Ok(true);
            }
            // An empty message or fragment carries nothing: keep reading
            // (an `Ok(0)` would read as the end of the stream).
        }
    }
}

impl Read for WsStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.pos >= self.pending.len() && !self.next_payload().map_err(to_io)? {
            return Ok(0);
        }
        let n = buf.len().min(self.pending.len() - self.pos);
        buf[..n].copy_from_slice(&self.pending[self.pos..self.pos + n]);
        self.pos += n;
        if self.pos == self.pending.len() {
            self.pending.clear();
            self.pos = 0;
        }
        Ok(n)
    }
}

impl Write for WsStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let n = buf.len().min(MAX_MESSAGE);
        self.conn.send(Opcode::Binary, &buf[..n]).map_err(to_io)?;
        Ok(n)
    }

    /// Every frame is flushed when sent; nothing is left to flush.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The broker's control socket: strict text messages of at most
/// [`crate::MAX_CONTROL_MESSAGE`] (spec 8.2), pings answered.
///
/// A binary message, a message over the cap (all fragments together) or
/// text that is not UTF-8 fails [`WsText::recv`] after a close frame (1002,
/// 1009 or 1007). A read timeout set on the underlying stream comes back as
/// [`WsError::Io`] with a partly received message kept, so `recv` may be
/// called again.
pub struct WsText {
    conn: Conn,
    /// Inside a fragmented text message: its bytes so far.
    msg: Option<Vec<u8>>,
}

impl WsText {
    /// Sends one text message (at most [`crate::MAX_CONTROL_MESSAGE`]
    /// bytes, else [`WsError::TooLarge`] and nothing is sent).
    pub fn send(&mut self, text: &str) -> Result<(), WsError> {
        if text.len() > MAX_CONTROL_MESSAGE {
            return Err(WsError::TooLarge);
        }
        self.conn.send(Opcode::Text, text.as_bytes())
    }

    /// The next text message (pings answered on the way). A close from the
    /// peer answers [`WsError::Closed`] with its code (1005 for none); the
    /// end of the stream answers an `UnexpectedEof` I/O error.
    pub fn recv(&mut self) -> Result<String, WsError> {
        loop {
            let f = match self.conn.next_event(MAX_CONTROL_MESSAGE)? {
                Event::Data(f) => f,
                Event::Closed(code) => return Err(WsError::Closed(code)),
                Event::Eof => {
                    return Err(WsError::Io(io::Error::new(
                        ErrorKind::UnexpectedEof,
                        "WebSocket control socket ended without a close",
                    )));
                }
            };
            let mut msg = match (f.opcode, self.msg.take()) {
                (Opcode::Text, None) => f.payload,
                (Opcode::Continuation, Some(mut m)) => {
                    if m.len() + f.payload.len() > MAX_CONTROL_MESSAGE {
                        return Err(self.conn.fail(CLOSE_TOO_BIG, WsError::TooLarge));
                    }
                    m.extend_from_slice(&f.payload);
                    m
                }
                (Opcode::Binary, _) => {
                    return Err(self.conn.fail(
                        CLOSE_PROTOCOL,
                        WsError::Protocol("binary message on the control socket"),
                    ));
                }
                (Opcode::Continuation, None) => {
                    return Err(self.conn.fail(
                        CLOSE_PROTOCOL,
                        WsError::Protocol("continuation without a message"),
                    ));
                }
                _ => {
                    return Err(self.conn.fail(
                        CLOSE_PROTOCOL,
                        WsError::Protocol("new message inside a fragmented one"),
                    ));
                }
            };
            if !f.fin {
                self.msg = Some(std::mem::take(&mut msg));
                continue;
            }
            return String::from_utf8(msg).map_err(|_| {
                self.conn.fail(
                    CLOSE_INVALID_DATA,
                    WsError::Protocol("text message is not UTF-8"),
                )
            });
        }
    }

    /// Sends a ping (the daemon's 30 s keepalive, spec 8.2) with an empty
    /// payload. The pong is consumed by a later [`WsText::recv`].
    pub fn ping(&mut self) -> Result<(), WsError> {
        self.conn.send(Opcode::Ping, &[])
    }

    /// Sends a close frame with `code` and flushes (once), as
    /// [`WsStream::close`].
    pub fn close(&mut self, code: u16) -> Result<(), WsError> {
        self.conn.close(code)
    }
}
