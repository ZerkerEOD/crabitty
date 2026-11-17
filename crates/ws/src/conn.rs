//! The connection core under [`crate::WsStream`] and [`crate::WsText`]:
//! the receive buffer, control frames (RFC 6455 5.5: ping answered with
//! pong, pong ignored, close answered and remembered), the closing state
//! and the masked sending of every frame.

use std::io::{self, ErrorKind};

use crate::frame::{self, Frame, Opcode};
use crate::{ReadWrite, WsError};

/// The most bytes one read from the underlying stream asks for.
const READ_CHUNK: usize = 16 << 10;
/// The largest frame header (2 + 8 bytes of length; no mask from a server).
const MAX_HEADER: usize = 10;

/// Close codes we send (RFC 6455 7.4.1).
pub(crate) const CLOSE_NORMAL: u16 = 1000;
pub(crate) const CLOSE_PROTOCOL: u16 = 1002;
pub(crate) const CLOSE_INVALID_DATA: u16 = 1007;
pub(crate) const CLOSE_TOO_BIG: u16 = 1009;
/// The code a received close frame without a payload stands for (7.1.5).
pub(crate) const CLOSE_NO_STATUS: u16 = 1005;

/// What the next frame turned out to be, control frames handled.
#[derive(Debug)]
pub(crate) enum Event {
    /// A data frame (text, binary or continuation).
    Data(Frame),
    /// The peer closed with this code (1005 when its close frame had none).
    Closed(u16),
    /// The stream ended at a frame boundary without a close frame.
    Eof,
}

/// Why the connection is unusable, kept so later calls answer the same.
#[derive(Clone, Copy, Debug)]
enum Dead {
    Protocol(&'static str),
    TooLarge,
    Io(ErrorKind),
}

impl Dead {
    fn of(e: &WsError) -> Self {
        match e {
            WsError::TooLarge => Self::TooLarge,
            WsError::Protocol(w) => Self::Protocol(w),
            WsError::Io(e) => Self::Io(e.kind()),
            // Not produced on an open connection; kept as protocol errors.
            WsError::Status(_) | WsError::Closed(_) => Self::Protocol("connection failed"),
        }
    }

    fn error(self) -> WsError {
        match self {
            Self::Protocol(w) => WsError::Protocol(w),
            Self::TooLarge => WsError::TooLarge,
            Self::Io(k) => WsError::Io(io::Error::new(k, "WebSocket connection failed earlier")),
        }
    }
}

pub(crate) struct Conn {
    io: Box<dyn ReadWrite>,
    /// Received bytes in `rbuf[..end]`; `rbuf[start..end]` is not decoded
    /// yet. `rbuf` only grows (to at most one frame and one read), so a
    /// peer sending a byte at a time costs no reallocation or zeroing.
    rbuf: Vec<u8>,
    start: usize,
    end: usize,
    /// The encoding buffer, reused.
    wbuf: Vec<u8>,
    sent_close: bool,
    recv_close: Option<u16>,
    eof: bool,
    dead: Option<Dead>,
}

/// True for a close code a peer may send (RFC 6455 7.4.1, 7.4.2 and the
/// IANA registry's 1012 to 1014): 1000 to 1003, 1007 to 1014, 3000 to
/// 4999. 1004 to 1006 and 1015 are never sent on the wire.
pub(crate) fn close_code_valid(code: u16) -> bool {
    matches!(code, 1000..=1003 | 1007..=1014 | 3000..=4999)
}

impl Conn {
    pub(crate) fn new(io: Box<dyn ReadWrite>, leftover: Vec<u8>) -> Self {
        Self {
            io,
            end: leftover.len(),
            rbuf: leftover,
            start: 0,
            wbuf: Vec::new(),
            sent_close: false,
            recv_close: None,
            eof: false,
            dead: None,
        }
    }

    /// Marks the connection failed with `e`, sends a close frame with
    /// `code` if none was sent yet (best effort: the failure is reported
    /// whatever the send does), and returns `e`.
    pub(crate) fn fail(&mut self, code: u16, e: WsError) -> WsError {
        if self.dead.is_none() {
            if !self.sent_close {
                let _ = self.send_frame(Opcode::Close, &code.to_be_bytes());
                self.sent_close = true;
            }
            self.dead = Some(Dead::of(&e));
        }
        e
    }

    /// The close code for a decoding error.
    fn code_for(e: &WsError) -> u16 {
        match e {
            WsError::TooLarge => CLOSE_TOO_BIG,
            _ => CLOSE_PROTOCOL,
        }
    }

    /// The next data frame of at most `cap` payload bytes, answering pings
    /// and a close on the way. An I/O error of the underlying stream
    /// (including a read timeout the caller set on it) is returned as is
    /// and leaves the state intact, so the call may be repeated.
    pub(crate) fn next_event(&mut self, cap: usize) -> Result<Event, WsError> {
        loop {
            if let Some(d) = self.dead {
                return Err(d.error());
            }
            if let Some(code) = self.recv_close {
                return Ok(Event::Closed(code));
            }
            match frame::decode(&self.rbuf[self.start..self.end], cap) {
                Err(e) => {
                    let code = Self::code_for(&e);
                    return Err(self.fail(code, e));
                }
                Ok(Some((f, used))) => {
                    self.start += used;
                    match f.opcode {
                        Opcode::Ping => {
                            // 5.5.2: answered with the same payload, unless
                            // we have already sent a close.
                            if !self.sent_close {
                                self.send_or_die(Opcode::Pong, &f.payload)?;
                            }
                        }
                        Opcode::Pong => {}
                        Opcode::Close => return self.on_close(&f.payload),
                        _ => return Ok(Event::Data(f)),
                    }
                }
                Ok(None) => {
                    if self.eof {
                        return self.at_eof();
                    }
                    self.fill(cap)?;
                }
            }
        }
    }

    fn at_eof(&mut self) -> Result<Event, WsError> {
        if self.start < self.end {
            let e = WsError::Io(io::Error::new(
                ErrorKind::UnexpectedEof,
                "stream ended inside a WebSocket frame",
            ));
            self.dead = Some(Dead::of(&e));
            return Err(e);
        }
        Ok(Event::Eof)
    }

    /// Reads more bytes. The buffer never holds more than one frame's
    /// header and capped payload plus one read chunk.
    fn fill(&mut self, cap: usize) -> Result<(), WsError> {
        if self.start > 0 {
            self.rbuf.copy_within(self.start..self.end, 0);
            self.end -= self.start;
            self.start = 0;
        }
        let have = self.end;
        // `decode` answered `None`, so what is buffered is a prefix of one
        // frame of at most MAX_HEADER + cap bytes.
        let want = MAX_HEADER
            .saturating_add(cap)
            .saturating_sub(have)
            .clamp(1, READ_CHUNK);
        if self.rbuf.len() < have + want {
            self.rbuf.resize(have + want, 0);
        }
        let r = loop {
            match self.io.read(&mut self.rbuf[have..have + want]) {
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                r => break r,
            }
        };
        match r {
            Ok(n) => {
                // A misbehaving reader's count is not trusted past its slice.
                self.end = have + n.min(want);
                if n == 0 {
                    self.eof = true;
                }
                Ok(())
            }
            Err(e) => Err(WsError::Io(e)),
        }
    }

    fn on_close(&mut self, payload: &[u8]) -> Result<Event, WsError> {
        let code = match payload {
            [] => CLOSE_NO_STATUS,
            [_] => {
                return Err(self.fail(CLOSE_PROTOCOL, WsError::Protocol("one-byte close payload")));
            }
            [a, b, reason @ ..] => {
                let code = u16::from_be_bytes([*a, *b]);
                if !close_code_valid(code) {
                    return Err(self.fail(CLOSE_PROTOCOL, WsError::Protocol("invalid close code")));
                }
                if std::str::from_utf8(reason).is_err() {
                    return Err(self.fail(
                        CLOSE_INVALID_DATA,
                        WsError::Protocol("close reason is not UTF-8"),
                    ));
                }
                code
            }
        };
        self.recv_close = Some(code);
        if !self.sent_close {
            // 5.5.1: answer with a close, echoing the status code.
            self.sent_close = true;
            let echo: &[u8] = if code == CLOSE_NO_STATUS {
                &[]
            } else {
                &payload[..2]
            };
            // The peer is closing; a failure to answer changes nothing.
            let _ = self.send_frame(Opcode::Close, echo);
        }
        Ok(Event::Closed(code))
    }

    /// Sends one complete frame, masked with a fresh random key, and
    /// flushes. A frame that fails half-written leaves the stream
    /// unframed, so any write error ends the connection.
    pub(crate) fn send(&mut self, opcode: Opcode, payload: &[u8]) -> Result<(), WsError> {
        if let Some(d) = self.dead {
            return Err(d.error());
        }
        if self.sent_close {
            return Err(WsError::Io(io::Error::new(
                ErrorKind::BrokenPipe,
                "WebSocket close already sent",
            )));
        }
        self.send_or_die(opcode, payload)
    }

    fn send_or_die(&mut self, opcode: Opcode, payload: &[u8]) -> Result<(), WsError> {
        self.send_frame(opcode, payload)
            .inspect_err(|e| self.dead = Some(Dead::of(e)))
    }

    fn send_frame(&mut self, opcode: Opcode, payload: &[u8]) -> Result<(), WsError> {
        let mask = hermitty_crypto::random::<4>()
            .map_err(|_| WsError::Io(io::Error::other("no random source for the frame mask")))?;
        self.wbuf.clear();
        frame::encode_client_parts(true, opcode, payload, mask, &mut self.wbuf);
        self.io.write_all(&self.wbuf)?;
        self.io.flush()?;
        Ok(())
    }

    /// Sends a close frame with `code` (once).
    pub(crate) fn close(&mut self, code: u16) -> Result<(), WsError> {
        if !close_code_valid(code) {
            return Err(WsError::Protocol("not a close code a client may send"));
        }
        if self.sent_close {
            return Ok(());
        }
        if let Some(d) = self.dead {
            return Err(d.error());
        }
        self.sent_close = true;
        self.send_or_die(Opcode::Close, &code.to_be_bytes())
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        // Best effort (RFC 6455 7.1.1): a connection dropped without an
        // explicit close says goodbye normally. Nothing is sent after a
        // close or a failure.
        let _ = self.close(CLOSE_NORMAL);
    }
}
