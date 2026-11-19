//! The connection core under [`crate::WsStream`], [`crate::WsText`] and the
//! split halves ([`crate::WsReader`], [`crate::WsWriter`]): the receive
//! buffer, control frames (RFC 6455 5.5: ping answered with pong, pong
//! ignored, close answered and remembered), the closing state and the
//! masked sending of every frame.
//!
//! The receive side ([`Rx`]) belongs to whoever reads. Everything that
//! sends goes through a [`TxLink`]: [`Whole`] for a single owner of the
//! stream, [`ReadLink`] and [`WriteLink`] for the halves, which share the
//! sending side behind a mutex (held for one whole frame, never across a
//! read) so the reader can answer pings and closes while the writer writes.

use std::io::{self, ErrorKind, Read, Write};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};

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
pub(crate) enum Dead {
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

/// True for a close code a peer may send (RFC 6455 7.4.1, 7.4.2 and the
/// IANA registry's 1012 to 1014): 1000 to 1003, 1007 to 1014, 3000 to
/// 4999. 1004 to 1006 and 1015 are never sent on the wire.
pub(crate) fn close_code_valid(code: u16) -> bool {
    matches!(code, 1000..=1003 | 1007..=1014 | 3000..=4999)
}

/// The sending side's state.
#[derive(Default)]
pub(crate) struct Tx {
    /// The encoding buffer, reused.
    wbuf: Vec<u8>,
    sent_close: bool,
}

impl Tx {
    /// Writes one complete frame, masked with a fresh random key, and
    /// flushes.
    fn send_frame(
        &mut self,
        w: &mut dyn Write,
        opcode: Opcode,
        payload: &[u8],
    ) -> Result<(), WsError> {
        let mask = crabitty_crypto::random::<4>()
            .map_err(|_| WsError::Io(io::Error::other("no random source for the frame mask")))?;
        self.wbuf.clear();
        frame::encode_client_parts(true, opcode, payload, mask, &mut self.wbuf);
        w.write_all(&self.wbuf)?;
        w.flush()?;
        Ok(())
    }
}

/// What sending and failing need from a connection.
pub(crate) trait TxLink {
    /// The failure recorded so far, if any.
    fn dead(&mut self) -> Option<Dead>;
    /// Records a failure (the first one is kept).
    fn set_dead(&mut self, d: Dead);
    /// Runs `f` on the sending state and the write half.
    fn with_tx<R>(&mut self, f: impl FnOnce(&mut Tx, &mut dyn Write) -> R) -> R;

    /// Answers a ping with `payload` (5.5.2), unless a close was sent. A
    /// single owner sends it at once.
    fn pong(&mut self, payload: &[u8]) -> Result<(), WsError> {
        let r = self.with_tx(|tx, w| {
            if tx.sent_close {
                Ok(())
            } else {
                tx.send_frame(w, Opcode::Pong, payload)
            }
        });
        if let Err(e) = &r {
            self.set_dead(Dead::of(e));
        }
        r
    }
}

/// A [`TxLink`] that can also read.
pub(crate) trait Link: TxLink {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize>;
}

/// Marks the connection failed with `e`, sends a close frame with `code`
/// if none was sent yet (best effort: the failure is reported whatever the
/// send does), and returns `e`.
pub(crate) fn fail<L: TxLink>(link: &mut L, code: u16, e: WsError) -> WsError {
    if link.dead().is_none() {
        link.with_tx(|tx, w| {
            if !tx.sent_close {
                let _ = tx.send_frame(w, Opcode::Close, &code.to_be_bytes());
                tx.sent_close = true;
            }
        });
        link.set_dead(Dead::of(&e));
    }
    e
}

/// Sends one data or ping frame (refused after a close was sent).
pub(crate) fn send<L: TxLink>(link: &mut L, opcode: Opcode, payload: &[u8]) -> Result<(), WsError> {
    if let Some(d) = link.dead() {
        return Err(d.error());
    }
    // Checked and sent under one hold of the sending side, so a close the
    // reader answers cannot slip in between.
    let r = link.with_tx(|tx, w| {
        if tx.sent_close {
            Err(None)
        } else {
            tx.send_frame(w, opcode, payload).map_err(Some)
        }
    });
    match r {
        Ok(()) => Ok(()),
        Err(None) => Err(WsError::Io(io::Error::new(
            ErrorKind::BrokenPipe,
            "WebSocket close already sent",
        ))),
        Err(Some(e)) => {
            link.set_dead(Dead::of(&e));
            Err(e)
        }
    }
}

/// Sends a close frame with `code` (once; later calls do nothing).
pub(crate) fn close<L: TxLink>(link: &mut L, code: u16) -> Result<(), WsError> {
    if !close_code_valid(code) {
        return Err(WsError::Protocol("not a close code a client may send"));
    }
    if link.with_tx(|tx, _| tx.sent_close) {
        return Ok(());
    }
    if let Some(d) = link.dead() {
        return Err(d.error());
    }
    let r = link.with_tx(|tx, w| {
        if tx.sent_close {
            return Ok(());
        }
        tx.sent_close = true;
        tx.send_frame(w, Opcode::Close, &code.to_be_bytes())
    });
    if let Err(e) = &r {
        link.set_dead(Dead::of(e));
    }
    r
}

/// The receive side's state.
pub(crate) struct Rx {
    /// Received bytes in `rbuf[..end]`; `rbuf[start..end]` is not decoded
    /// yet. `rbuf` only grows (to at most one frame and one read), so a
    /// peer sending a byte at a time costs no reallocation or zeroing.
    rbuf: Vec<u8>,
    start: usize,
    end: usize,
    recv_close: Option<u16>,
    eof: bool,
}

/// The close code for a decoding error.
fn code_for(e: &WsError) -> u16 {
    match e {
        WsError::TooLarge => CLOSE_TOO_BIG,
        _ => CLOSE_PROTOCOL,
    }
}

impl Rx {
    pub(crate) fn new(leftover: Vec<u8>) -> Self {
        Self {
            end: leftover.len(),
            rbuf: leftover,
            start: 0,
            recv_close: None,
            eof: false,
        }
    }

    /// The next data frame of at most `cap` payload bytes, answering pings
    /// and a close on the way. An I/O error of the underlying stream
    /// (including a read timeout the caller set on it) is returned as is
    /// and leaves the state intact, so the call may be repeated.
    pub(crate) fn next_event<L: Link>(
        &mut self,
        link: &mut L,
        cap: usize,
    ) -> Result<Event, WsError> {
        loop {
            if let Some(d) = link.dead() {
                return Err(d.error());
            }
            if let Some(code) = self.recv_close {
                return Ok(Event::Closed(code));
            }
            match frame::decode(&self.rbuf[self.start..self.end], cap) {
                Err(e) => {
                    let code = code_for(&e);
                    return Err(fail(link, code, e));
                }
                Ok(Some((f, used))) => {
                    self.start += used;
                    match f.opcode {
                        Opcode::Ping => {
                            // 5.5.2: answered with the same payload, unless
                            // we have already sent a close.
                            link.pong(&f.payload)?;
                        }
                        Opcode::Pong => {}
                        Opcode::Close => return self.on_close(link, &f.payload),
                        _ => return Ok(Event::Data(f)),
                    }
                }
                Ok(None) => {
                    if self.eof {
                        return self.at_eof(link);
                    }
                    self.fill(link, cap)?;
                }
            }
        }
    }

    fn at_eof<L: Link>(&mut self, link: &mut L) -> Result<Event, WsError> {
        if self.start < self.end {
            let e = WsError::Io(io::Error::new(
                ErrorKind::UnexpectedEof,
                "stream ended inside a WebSocket frame",
            ));
            link.set_dead(Dead::of(&e));
            return Err(e);
        }
        Ok(Event::Eof)
    }

    /// Reads more bytes. The buffer never holds more than one frame's
    /// header and capped payload plus one read chunk.
    fn fill<L: Link>(&mut self, link: &mut L, cap: usize) -> Result<(), WsError> {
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
            match link.read(&mut self.rbuf[have..have + want]) {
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

    fn on_close<L: Link>(&mut self, link: &mut L, payload: &[u8]) -> Result<Event, WsError> {
        let code = match payload {
            [] => CLOSE_NO_STATUS,
            [_] => {
                return Err(fail(
                    link,
                    CLOSE_PROTOCOL,
                    WsError::Protocol("one-byte close payload"),
                ));
            }
            [a, b, reason @ ..] => {
                let code = u16::from_be_bytes([*a, *b]);
                if !close_code_valid(code) {
                    return Err(fail(
                        link,
                        CLOSE_PROTOCOL,
                        WsError::Protocol("invalid close code"),
                    ));
                }
                if std::str::from_utf8(reason).is_err() {
                    return Err(fail(
                        link,
                        CLOSE_INVALID_DATA,
                        WsError::Protocol("close reason is not UTF-8"),
                    ));
                }
                code
            }
        };
        self.recv_close = Some(code);
        // 5.5.1: answer with a close, echoing the status code, unless one
        // was sent already. The peer is closing; a failure to answer
        // changes nothing.
        let echo: &[u8] = if code == CLOSE_NO_STATUS {
            &[]
        } else {
            &payload[..2]
        };
        link.with_tx(|tx, w| {
            if !tx.sent_close {
                tx.sent_close = true;
                let _ = tx.send_frame(w, Opcode::Close, echo);
            }
        });
        Ok(Event::Closed(code))
    }
}

/// A single owner of the whole stream.
pub(crate) struct Whole {
    io: Box<dyn ReadWrite>,
    tx: Tx,
    dead: Option<Dead>,
}

impl Whole {
    pub(crate) fn new(io: Box<dyn ReadWrite>) -> Self {
        Self {
            io,
            tx: Tx::default(),
            dead: None,
        }
    }

    /// Takes the stream and the sending state out for the split, leaving
    /// a stand-in that sends nothing when dropped.
    pub(crate) fn take_parts(&mut self) -> (Box<dyn ReadWrite>, Tx, Option<Dead>) {
        let io = std::mem::replace(&mut self.io, Box::new(io::empty()));
        let tx = std::mem::replace(
            &mut self.tx,
            Tx {
                wbuf: Vec::new(),
                sent_close: true,
            },
        );
        (io, tx, self.dead)
    }
}

impl TxLink for Whole {
    fn dead(&mut self) -> Option<Dead> {
        self.dead
    }

    fn set_dead(&mut self, d: Dead) {
        self.dead.get_or_insert(d);
    }

    fn with_tx<R>(&mut self, f: impl FnOnce(&mut Tx, &mut dyn Write) -> R) -> R {
        f(&mut self.tx, &mut *self.io)
    }
}

impl Link for Whole {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.io.read(buf)
    }
}

impl Drop for Whole {
    fn drop(&mut self) {
        // Best effort (RFC 6455 7.1.1): a connection dropped without an
        // explicit close says goodbye normally. Nothing is sent after a
        // close or a failure.
        let _ = close(self, CLOSE_NORMAL);
    }
}

/// What the halves share: the sending side (the write half and its state)
/// behind one lock, held for one whole frame and never across a read; the
/// failure, and the pong the reader owes, each behind a lock of its own
/// that is never held across I/O (so the reader never waits for a writer
/// blocked in the socket or busy sending).
///
/// Pongs: the reader leaves the answer in `pong` (a newer ping replaces an
/// older answer, as RFC 6455 5.5.3 allows) and sends it itself only if the
/// sending side is free at that moment. Whoever holds the sending side
/// sends a waiting pong before letting go, and looks again after letting
/// go, so an answer left while the side was busy is sent by the busy
/// writer: a writer that never pauses cannot starve it (a plain lock would:
/// it is not fair).
pub(crate) struct Shared {
    tx: Mutex<(Box<dyn Write + Send>, Tx)>,
    dead: Mutex<Option<Dead>>,
    pong: Mutex<Option<Vec<u8>>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic while holding the lock leaves plain data behind; a frame cut
    // by it is reported by the next write error.
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

type TxSide = (Box<dyn Write + Send>, Tx);

impl Shared {
    pub(crate) fn new(w: Box<dyn Write + Send>, tx: Tx, dead: Option<Dead>) -> Arc<Self> {
        Arc::new(Self {
            tx: Mutex::new((w, tx)),
            dead: Mutex::new(dead),
            pong: Mutex::new(None),
        })
    }

    fn set_dead(&self, d: Dead) {
        lock(&self.dead).get_or_insert(d);
    }

    /// Sends the waiting pong, if any (the caller holds the sending side).
    fn flush_pong(&self, side: &mut TxSide) -> Result<(), WsError> {
        let Some(p) = lock(&self.pong).take() else {
            return Ok(());
        };
        let (w, tx) = side;
        if tx.sent_close || lock(&self.dead).is_some() {
            return Ok(());
        }
        let r = tx.send_frame(&mut **w, Opcode::Pong, &p);
        if let Err(e) = &r {
            self.set_dead(Dead::of(e));
        }
        r
    }

    /// Runs `f` holding the sending side, then sends a waiting pong before
    /// and after letting go (see the type's documentation).
    fn with_tx<R>(&self, f: impl FnOnce(&mut Tx, &mut dyn Write) -> R) -> R {
        let r = {
            let mut g = lock(&self.tx);
            let (w, tx) = &mut *g;
            let r = f(tx, &mut **w);
            let _ = self.flush_pong(&mut g);
            r
        };
        if lock(&self.pong).is_some() {
            let _ = self.flush_pong(&mut lock(&self.tx));
        }
        r
    }

    /// The reader's answer to a ping: left for whoever sends next, and
    /// sent now if the sending side is free.
    fn pong(&self, payload: &[u8]) -> Result<(), WsError> {
        *lock(&self.pong) = Some(payload.to_vec());
        match self.tx.try_lock() {
            Ok(mut g) => self.flush_pong(&mut g),
            Err(TryLockError::Poisoned(p)) => self.flush_pong(&mut p.into_inner()),
            // Busy: the holder sends it before or right after letting go.
            Err(TryLockError::WouldBlock) => Ok(()),
        }
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        // Both halves are gone: the same best-effort goodbye as a single
        // owner's drop.
        let dead = *self.dead.get_mut().unwrap_or_else(PoisonError::into_inner);
        let (w, tx) = self.tx.get_mut().unwrap_or_else(PoisonError::into_inner);
        if dead.is_none() && !tx.sent_close {
            tx.sent_close = true;
            let _ = tx.send_frame(&mut **w, Opcode::Close, &CLOSE_NORMAL.to_be_bytes());
        }
    }
}

/// The read half's link (its own read stream) and the write half's: both
/// send through the shared side.
pub(crate) struct HalfLink {
    pub(crate) rd: Option<Box<dyn Read + Send>>,
    pub(crate) shared: Arc<Shared>,
}

impl TxLink for HalfLink {
    fn dead(&mut self) -> Option<Dead> {
        *lock(&self.shared.dead)
    }

    fn set_dead(&mut self, d: Dead) {
        self.shared.set_dead(d);
    }

    fn with_tx<R>(&mut self, f: impl FnOnce(&mut Tx, &mut dyn Write) -> R) -> R {
        self.shared.with_tx(f)
    }

    fn pong(&mut self, payload: &[u8]) -> Result<(), WsError> {
        self.shared.pong(payload)
    }
}

impl Link for HalfLink {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match &mut self.rd {
            Some(r) => r.read(buf),
            // The write half never reads.
            None => Err(io::Error::new(
                ErrorKind::Unsupported,
                "the write half does not read",
            )),
        }
    }
}
