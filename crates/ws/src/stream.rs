//! [`WsStream`]: `Read + Write` over binary messages of at most 64 KiB
//! (spec 8.2), and its independent halves [`WsReader`] and [`WsWriter`];
//! [`WsText`]: the broker control socket's text messages.

use std::any::Any;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::conn::{
    self, CLOSE_INVALID_DATA, CLOSE_PROTOCOL, CLOSE_TOO_BIG, Event, HalfLink, Link, Rx, Shared,
    TxLink, Whole,
};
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
/// - One owner reads and writes; [`WsStream::into_halves`] splits it into
///   halves that read and write on different threads at once.
pub struct WsStream {
    rx: Rx,
    link: Whole,
    bin: Binary,
}

/// The binary-message state of a data socket's reader.
#[derive(Default)]
struct Binary {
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

impl Binary {
    /// Receives the next binary payload into `pending`; `false` at the end
    /// of the stream.
    fn next_payload<L: Link>(&mut self, rx: &mut Rx, link: &mut L) -> Result<bool, WsError> {
        loop {
            let f = match rx.next_event(link, MAX_MESSAGE)? {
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
                    return Err(conn::fail(
                        link,
                        CLOSE_PROTOCOL,
                        WsError::Protocol("text message on a data socket"),
                    ));
                }
                (Opcode::Continuation, None) => {
                    return Err(conn::fail(
                        link,
                        CLOSE_PROTOCOL,
                        WsError::Protocol("continuation without a message"),
                    ));
                }
                _ => {
                    return Err(conn::fail(
                        link,
                        CLOSE_PROTOCOL,
                        WsError::Protocol("new message inside a fragmented one"),
                    ));
                }
            };
            let total = so_far + f.payload.len();
            if total > MAX_MESSAGE {
                return Err(conn::fail(link, CLOSE_TOO_BIG, WsError::TooLarge));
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

    fn read<L: Link>(&mut self, rx: &mut Rx, link: &mut L, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.pos >= self.pending.len() && !self.next_payload(rx, link).map_err(to_io)? {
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

/// One binary message of at most [`MAX_MESSAGE`] bytes from `buf`.
fn write_binary<L: TxLink>(link: &mut L, buf: &[u8]) -> io::Result<usize> {
    if buf.is_empty() {
        return Ok(0);
    }
    let n = buf.len().min(MAX_MESSAGE);
    conn::send(link, Opcode::Binary, &buf[..n]).map_err(to_io)?;
    Ok(n)
}

/// The two halves a split stream reads and writes through, and what ends
/// them both (the answer of the `split` function given to
/// [`WsStream::into_halves_with`]).
pub struct SplitIo {
    /// The read half of the underlying stream.
    pub reader: Box<dyn Read + Send>,
    /// The write half of the underlying stream.
    pub writer: Box<dyn Write + Send>,
    /// Ends both halves of the underlying stream (idempotent): a read
    /// blocked in `reader` returns, a write blocked in `writer` fails.
    pub shutdown: WsShutdown,
}

/// Ends a split stream from any thread: a read blocked in [`WsReader`]
/// returns (the end of the stream, or an error inside a frame) and a write
/// blocked in [`WsWriter`] fails. Idempotent; sends no close frame (the
/// caller that wants one calls [`WsWriter::close`] first). Cheap to clone.
#[derive(Clone)]
pub struct WsShutdown(Arc<dyn Fn() + Send + Sync>);

impl WsShutdown {
    /// A handle that runs `f`, which must be idempotent.
    pub fn new(f: impl Fn() + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }

    /// Shuts the underlying stream down.
    pub fn shutdown(&self) {
        (self.0)();
    }
}

impl std::fmt::Debug for WsShutdown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WsShutdown")
    }
}

/// The split of a plain TCP stream: two clones of the socket and a third
/// that shuts both directions down.
fn split_tcp(io: Box<dyn ReadWrite>) -> io::Result<SplitIo> {
    let any: Box<dyn Any + Send> = io;
    let sock = any.downcast::<TcpStream>().map_err(|_| {
        io::Error::new(
            ErrorKind::Unsupported,
            "into_halves needs a TcpStream underneath; use into_halves_with",
        )
    })?;
    split_tcp_stream(*sock)
}

/// The split of a TCP socket for [`WsStream::into_halves_with`]: a read
/// half, a write half and a shutdown that ends both from any thread.
///
/// On Unix `shutdown(Both)` ends a read blocked on another thread; on
/// Windows it does not (Winsock's `shutdown` with `SD_RECEIVE` affects only
/// later calls), so there the read half has a short socket read timeout and
/// a timed-out read looks at the shutdown flag before it reads again. The
/// read half owns the socket's read timeout.
pub fn split_tcp_stream(sock: TcpStream) -> io::Result<SplitIo> {
    let reader = TcpReader::new(sock.try_clone()?)?;
    let stopped = Arc::clone(&reader.stopped);
    let writer = sock.try_clone()?;
    Ok(SplitIo {
        reader: Box::new(reader),
        writer: Box::new(writer),
        shutdown: WsShutdown::new(move || {
            stopped.store(true, Ordering::Release);
            let _ = sock.shutdown(Shutdown::Both);
        }),
    })
}

/// How often a TCP read blocked on Windows looks whether the split stream
/// was shut down ([`split_tcp_stream`]).
#[cfg(windows)]
const STOP_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// The read half of [`split_tcp_stream`]: the end of the stream once the
/// shutdown ran.
struct TcpReader {
    sock: TcpStream,
    stopped: Arc<AtomicBool>,
}

impl TcpReader {
    fn new(sock: TcpStream) -> io::Result<Self> {
        #[cfg(windows)]
        sock.set_read_timeout(Some(STOP_POLL))?;
        Ok(Self {
            sock,
            stopped: Arc::new(AtomicBool::new(false)),
        })
    }
}

impl Read for TcpReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.stopped.load(Ordering::Acquire) {
                return Ok(0);
            }
            match self.sock.read(buf) {
                Err(e)
                    if cfg!(windows)
                        && matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(_) if self.stopped.load(Ordering::Acquire) => return Ok(0),
                r => return r,
            }
        }
    }
}

impl WsStream {
    pub(crate) fn new(io: Box<dyn ReadWrite>, leftover: Vec<u8>) -> Self {
        Self {
            rx: Rx::new(leftover),
            link: Whole::new(io),
            bin: Binary::default(),
        }
    }

    /// The control-socket view of this WebSocket (text messages). Fails if
    /// binary payload was already received and not read, or a binary
    /// message is half received.
    pub fn into_text(self) -> Result<WsText, WsError> {
        if self.bin.pos < self.bin.pending.len() || self.bin.msg_len.is_some() {
            return Err(WsError::Protocol("binary data before the text view"));
        }
        Ok(WsText {
            rx: self.rx,
            link: self.link,
            msg: None,
        })
    }

    /// Sends a close frame with `code` and flushes (once; later calls do
    /// nothing). `code` must be one a client may send (1000 to 1003, 1007
    /// to 1014, 3000 to 4999). The peer's answering close is read by a
    /// later read; the caller may simply drop the stream.
    pub fn close(&mut self, code: u16) -> Result<(), WsError> {
        conn::close(&mut self.link, code)
    }

    /// Splits a stream whose underlying stream is a [`TcpStream`] (a plain
    /// `ws://` connection) into independent halves over clones of the
    /// socket, and a handle that shuts the socket down. A stream over
    /// anything else (the outer `wss` TLS) fails with `Unsupported` and is
    /// closed: such a caller splits its stream itself with
    /// [`WsStream::into_halves_with`].
    pub fn into_halves(self) -> io::Result<(WsReader, WsWriter, WsShutdown)> {
        self.into_halves_with(split_tcp)
    }

    /// Splits the stream into a [`WsReader`] and a [`WsWriter`] that may
    /// be used on two threads at once (full duplex), with `split` turning
    /// the underlying stream into independent halves.
    ///
    /// The halves keep every duty of the single owner: the reader answers
    /// pings and the peer's close through the writer's side, and a failure
    /// either half meets ends both (the other answers the same error). The
    /// sending side is shared behind a lock held for one whole frame (at
    /// most 64 KiB and 14 bytes of header), so frames never interleave and a
    /// pong waits at most for the frame being written; a reader never
    /// waits for a writer otherwise. Bytes and a half-received message
    /// already buffered go to the reader. Dropping both halves sends a
    /// close with 1000 if none was sent or received (best effort).
    ///
    /// If `split` fails, its error is returned and the stream is gone
    /// (dropped without a close frame).
    pub fn into_halves_with(
        mut self,
        split: impl FnOnce(Box<dyn ReadWrite>) -> io::Result<SplitIo>,
    ) -> io::Result<(WsReader, WsWriter, WsShutdown)> {
        let (io, tx, dead) = self.link.take_parts();
        let SplitIo {
            reader,
            writer,
            shutdown,
        } = split(io)?;
        let shared = Shared::new(writer, tx, dead);
        let r = WsReader {
            rx: std::mem::replace(&mut self.rx, Rx::new(Vec::new())),
            link: HalfLink {
                rd: Some(reader),
                shared: shared.clone(),
            },
            bin: std::mem::take(&mut self.bin),
        };
        let w = WsWriter {
            link: HalfLink { rd: None, shared },
        };
        Ok((r, w, shutdown))
    }
}

impl Read for WsStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.bin.read(&mut self.rx, &mut self.link, buf)
    }
}

impl Write for WsStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        write_binary(&mut self.link, buf)
    }

    /// Every frame is flushed when sent; nothing is left to flush.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The read half of a split [`WsStream`]: reads as [`WsStream`] does, and
/// answers pings and the peer's close through the shared sending side.
pub struct WsReader {
    rx: Rx,
    link: HalfLink,
    bin: Binary,
}

impl Read for WsReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.bin.read(&mut self.rx, &mut self.link, buf)
    }
}

/// The write half of a split [`WsStream`]: writes as [`WsStream`] does.
pub struct WsWriter {
    link: HalfLink,
}

impl WsWriter {
    /// Sends a close frame with `code` (once), as [`WsStream::close`]. The
    /// peer's answering close ends the [`WsReader`]'s stream.
    pub fn close(&mut self, code: u16) -> Result<(), WsError> {
        conn::close(&mut self.link, code)
    }
}

impl Write for WsWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        write_binary(&mut self.link, buf)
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
    rx: Rx,
    link: Whole,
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
        conn::send(&mut self.link, Opcode::Text, text.as_bytes())
    }

    /// The next text message (pings answered on the way). A close from the
    /// peer answers [`WsError::Closed`] with its code (1005 for none); the
    /// end of the stream answers an `UnexpectedEof` I/O error.
    pub fn recv(&mut self) -> Result<String, WsError> {
        loop {
            let f = match self.rx.next_event(&mut self.link, MAX_CONTROL_MESSAGE)? {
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
                        return Err(conn::fail(&mut self.link, CLOSE_TOO_BIG, WsError::TooLarge));
                    }
                    m.extend_from_slice(&f.payload);
                    m
                }
                (Opcode::Binary, _) => {
                    return Err(conn::fail(
                        &mut self.link,
                        CLOSE_PROTOCOL,
                        WsError::Protocol("binary message on the control socket"),
                    ));
                }
                (Opcode::Continuation, None) => {
                    return Err(conn::fail(
                        &mut self.link,
                        CLOSE_PROTOCOL,
                        WsError::Protocol("continuation without a message"),
                    ));
                }
                _ => {
                    return Err(conn::fail(
                        &mut self.link,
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
                conn::fail(
                    &mut self.link,
                    CLOSE_INVALID_DATA,
                    WsError::Protocol("text message is not UTF-8"),
                )
            });
        }
    }

    /// Sends a ping (the daemon's 30 s keepalive, spec 8.2) with an empty
    /// payload. The pong is consumed by a later [`WsText::recv`].
    pub fn ping(&mut self) -> Result<(), WsError> {
        conn::send(&mut self.link, Opcode::Ping, &[])
    }

    /// Sends a close frame with `code` and flushes (once), as
    /// [`WsStream::close`].
    pub fn close(&mut self, code: u16) -> Result<(), WsError> {
        conn::close(&mut self.link, code)
    }
}
