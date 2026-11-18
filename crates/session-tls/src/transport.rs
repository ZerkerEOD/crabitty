//! `TlsTransport`'s connection (spec 5.2): one rustls connection behind a
//! mutex; the reader reads socket bytes **outside** the lock and feeds them
//! in, writers encrypt under the lock and write outside it, and the lock is
//! never held across a blocking socket call. Encrypted bytes wait in an
//! outbox that one writer at a time (the "flusher") hands to the socket, so
//! records leave in the order they were made. Rekey and lifetime policy
//! (5.1) are applied on every read and write.

use std::io::{self, Read, Write};
use std::mem;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use hermitty_crypto::{PublicKey, context};
use hermitty_session_transport::{DeviceRef, PeerInfo, PeerKind, Role, ShutdownHandle};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, Connection, ServerConfig, ServerConnection};

use crate::config::{key_mismatch, peer_key_of};
use crate::policy::{ConnPolicy, Meter, Verdict};
use crate::{Negotiated, ReadWrite, Stats, TlsError, TlsProfile, watchdog};

/// The largest plaintext one `write` call takes (it returns a short count
/// for more).
const MAX_WRITE: usize = 64 << 10;
/// Writers wait while this much ciphertext is queued for the socket.
const OUTBOX_CAP: usize = 128 << 10;
/// The reader's socket buffer: one full TLS record and its header.
const READ_BUF: usize = 16 * 1024 + 256;

/// A byte stream with independent halves, so reading and writing can block
/// on different threads (full duplex), and a handle that ends both (spec
/// 5.2; `Transport::shutdown`).
pub struct Duplex {
    /// The read half.
    pub reader: Box<dyn Read + Send>,
    /// The write half.
    pub writer: Box<dyn Write + Send>,
    /// Ends both halves from any thread: a read blocked in `reader` returns
    /// end of file, a write blocked in `writer` fails. Idempotent. The
    /// handshake deadline uses it too.
    pub shutdown: ShutdownHandle,
}

impl Duplex {
    /// A TCP connection (both halves are clones of the socket).
    pub fn tcp(s: TcpStream) -> io::Result<Self> {
        let reader = TcpReader::new(s.try_clone()?)?;
        let stopped = Arc::clone(&reader.stopped);
        let writer = s.try_clone()?;
        Ok(Self {
            reader: Box::new(reader),
            writer: Box::new(writer),
            shutdown: ShutdownHandle::new(move || {
                stopped.store(true, Ordering::Release);
                let _ = s.shutdown(std::net::Shutdown::Both);
            }),
        })
    }

    /// A stream that cannot be split: **half duplex**. Both halves share
    /// the stream behind a lock, so a write waits while a read is blocked
    /// in it, and nothing can interrupt a blocked read or write (the
    /// handshake deadline is checked only between reads). For tests,
    /// benches and strict request-answer use; a connection that reads on
    /// one thread while writing on another needs [`Duplex`] halves.
    pub fn half(io: Box<dyn ReadWrite>) -> Self {
        let io = Arc::new(Mutex::new(io));
        Self {
            reader: Box::new(Half(io.clone())),
            writer: Box::new(Half(io)),
            shutdown: ShutdownHandle::new(|| {}),
        }
    }
}

impl std::fmt::Debug for Duplex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Duplex")
    }
}

/// How often a TCP read blocked on Windows looks whether the connection
/// was shut down (see [`TcpReader`]).
#[cfg(windows)]
const STOP_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// The read half of [`Duplex::tcp`]: after the shutdown it reads the end of
/// the stream. On Unix `shutdown(Both)` ends a `recv` blocked on another
/// thread; on Windows it does not (Winsock's `shutdown` with `SD_RECEIVE`
/// affects only later calls), so there the socket gets a short read
/// timeout and a timed-out read looks at the shutdown flag and reads again.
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
                        && matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                        ) => {}
                Err(_) if self.stopped.load(Ordering::Acquire) => return Ok(0),
                r => return r,
            }
        }
    }
}

struct Half(Arc<Mutex<Box<dyn ReadWrite>>>);

impl Read for Half {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .read(buf)
    }
}

impl Write for Half {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .flush()
    }
}

/// What turns plaintext into bytes on the wire and back.
enum Engine {
    Tls(Box<Connection>),
    /// Exit test 2's positive control (spec 23.5): no encryption at all.
    #[cfg(feature = "insecure-test-plaintext")]
    Plain {
        received: std::collections::VecDeque<u8>,
        eof: bool,
    },
}

impl Engine {
    /// Feeds queued wire bytes in, as far as the plaintext buffer allows,
    /// and applies a pending end of file once everything is in. A TLS
    /// error is fatal (its alert is left to [`Engine::drain`]).
    fn feed(&mut self, inbox: &mut Vec<u8>, eof_pending: &mut bool) -> Result<(), String> {
        match self {
            Self::Tls(conn) => {
                while !inbox.is_empty() {
                    let mut s = inbox.as_slice();
                    match conn.read_tls(&mut s) {
                        // A close_notify arrived: nothing after it counts.
                        Ok(0) => inbox.clear(),
                        Ok(n) => {
                            inbox.drain(..n);
                        }
                        // Reading a slice cannot fail: the plaintext buffer
                        // is full until the reader takes some.
                        Err(_) => return Ok(()),
                    }
                    conn.process_new_packets().map_err(|e| e.to_string())?;
                }
                if *eof_pending && conn.read_tls(&mut io::empty()).is_ok() {
                    *eof_pending = false;
                    conn.process_new_packets().map_err(|e| e.to_string())?;
                }
                Ok(())
            }
            #[cfg(feature = "insecure-test-plaintext")]
            Self::Plain { received, eof } => {
                received.extend(inbox.drain(..));
                if mem::take(eof_pending) {
                    *eof = true;
                }
                Ok(())
            }
        }
    }

    /// Plaintext for `buf`: `Some(n)` (0 at the end of the stream), or
    /// `None` when more wire bytes are needed.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        match self {
            Self::Tls(conn) => match conn.reader().read(buf) {
                Ok(n) => Ok(Some(n)),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
                // The peer closed without close_notify: truncation at a
                // record boundary is indistinguishable from the peer going
                // away, and the attach protocol's framing detects a cut
                // inside a frame (lib.rs, "Closing").
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(Some(0)),
                Err(e) => Err(e),
            },
            #[cfg(feature = "insecure-test-plaintext")]
            Self::Plain { received, eof } => {
                if received.is_empty() {
                    return Ok(eof.then_some(0));
                }
                let n = received.read(buf)?;
                Ok(Some(n))
            }
        }
    }

    fn write(&mut self, buf: &[u8], out: &mut Vec<u8>) -> io::Result<usize> {
        match self {
            Self::Tls(conn) => {
                let n = conn.writer().write(buf)?;
                drain(conn, out);
                Ok(n)
            }
            #[cfg(feature = "insecure-test-plaintext")]
            Self::Plain { .. } => {
                out.extend_from_slice(buf);
                Ok(buf.len())
            }
        }
    }

    fn drain(&mut self, out: &mut Vec<u8>) {
        match self {
            Self::Tls(conn) => drain(conn, out),
            #[cfg(feature = "insecure-test-plaintext")]
            Self::Plain { .. } => {}
        }
    }

    fn rekey(&mut self) -> Result<(), String> {
        match self {
            Self::Tls(conn) => conn.refresh_traffic_keys().map_err(|e| e.to_string()),
            #[cfg(feature = "insecure-test-plaintext")]
            Self::Plain { .. } => Ok(()),
        }
    }

    fn exporter(&self, label: &[u8], context: Option<&[u8]>) -> Result<[u8; 32], TlsError> {
        match self {
            Self::Tls(conn) => conn
                .export_keying_material([0u8; TlsProfile::EXPORTER_LEN], label, context)
                .map_err(|e| TlsError::Handshake(e.to_string())),
            // Insecure on purpose: both ends derive the same public value,
            // so pairing works in the positive-control run.
            #[cfg(feature = "insecure-test-plaintext")]
            Self::Plain { .. } => {
                let mut m = label.to_vec();
                m.push(0);
                m.extend_from_slice(context.unwrap_or_default());
                Ok(hermitty_crypto::sha256(&m))
            }
        }
    }
}

/// Moves rustls's queued records into `out` (a `Vec` never blocks).
fn drain(conn: &mut Connection, out: &mut Vec<u8>) {
    while conn.wants_write() {
        if conn.write_tls(out).is_err() {
            break;
        }
    }
}

struct State {
    engine: Engine,
    /// Wire bytes read but not yet taken by the engine.
    inbox: Vec<u8>,
    /// The socket said end of file; the engine has not been told yet.
    eof_pending: bool,
    /// Wire bytes made but not yet handed to the socket.
    outbox: Vec<u8>,
    /// A writer is handing the outbox to the socket (outside the lock).
    flushing: bool,
    /// `shutdown` ran (or the lifetime ended).
    shut: bool,
    /// A fatal error's text (rustls's or the socket's; never key material).
    broken: Option<String>,
    meter: Meter,
}

pub(crate) struct Shared {
    st: Mutex<State>,
    cv: Condvar,
    /// The socket's write half; only the flusher takes it.
    wio: Mutex<Box<dyn Write + Send>>,
    stop: ShutdownHandle,
    policy: ConnPolicy,
}

fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "the connection is closed")
}

fn broken(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.to_owned())
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Ends the connection: later reads see end of file, writes fail, and a
    /// read or write blocked in the socket returns.
    pub(crate) fn close(&self) {
        self.lock().shut = true;
        self.cv.notify_all();
        self.stop.shutdown();
    }

    /// Hands the outbox to the socket. With `wait_empty` false it returns at
    /// once when another thread is flushing and the outbox is below the
    /// cap (that thread takes the new bytes too); with `wait_empty` true
    /// (`flush`) it returns once everything queued has been written.
    fn pump<'a>(
        &'a self,
        mut g: MutexGuard<'a, State>,
        wait_empty: bool,
    ) -> io::Result<MutexGuard<'a, State>> {
        loop {
            if g.shut {
                return Err(closed());
            }
            if let Some(why) = &g.broken {
                return Err(broken(why));
            }
            if g.flushing {
                if !wait_empty && g.outbox.len() < OUTBOX_CAP {
                    return Ok(g);
                }
                g = self.cv.wait(g).unwrap_or_else(PoisonError::into_inner);
                continue;
            }
            if g.outbox.is_empty() {
                return Ok(g);
            }
            let bytes = mem::take(&mut g.outbox);
            g.flushing = true;
            drop(g);
            let r = {
                let mut w = self.wio.lock().unwrap_or_else(PoisonError::into_inner);
                w.write_all(&bytes).and_then(|()| w.flush())
            };
            g = self.lock();
            g.flushing = false;
            self.cv.notify_all();
            if let Err(e) = r {
                if g.shut {
                    return Err(closed());
                }
                g.broken = Some(format!("socket write failed: {e}"));
                return Err(e);
            }
        }
    }

    fn write(&self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut g = self.lock();
        if g.shut {
            return Err(closed());
        }
        if let Some(why) = &g.broken {
            return Err(broken(why));
        }
        let chunk = &buf[..buf.len().min(MAX_WRITE)];
        let st = &mut *g;
        match st.meter.before(&self.policy, chunk.len(), true) {
            Verdict::Go => {}
            Verdict::Rekey => {
                if let Err(why) = st.engine.rekey() {
                    st.broken = Some(why.clone());
                    return Err(broken(&why));
                }
            }
            Verdict::Expired => {
                drop(g);
                self.close();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the connection reached its maximum lifetime",
                ));
            }
        }
        let n = st.engine.write(chunk, &mut st.outbox)?;
        drop(self.pump(g, false)?);
        Ok(n)
    }

    fn flush(&self) -> io::Result<()> {
        let g = self.lock();
        self.pump(g, true).map(drop)
    }

    pub(crate) fn exporter(
        &self,
        label_suffix: &str,
        context: Option<&[u8]>,
    ) -> Result<[u8; 32], TlsError> {
        use context::exporter::{JOIN, NOTIFY, PAIR, ROTATE};
        // Only the labels of 5.1: never an exporter oracle for any label.
        if ![PAIR, NOTIFY, JOIN, ROTATE].contains(&label_suffix) {
            return Err(TlsError::Policy("unknown exporter label"));
        }
        let label = context::ctx(label_suffix);
        self.lock().engine.exporter(&label, context)
    }

    fn stats(&self) -> Stats {
        let g = self.lock();
        Stats {
            key_updates: g.meter.key_updates,
            bytes_sent: g.meter.total_sent,
            bytes_received: g.meter.total_received,
        }
    }
}

/// A writer for another thread (`Transport::split_writer`).
pub(crate) struct SplitWriter(Arc<Shared>);

impl Write for SplitWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

pub(crate) struct Inner {
    shared: Arc<Shared>,
    rio: Box<dyn Read + Send>,
    buf: Box<[u8]>,
    peer: PeerInfo,
    peer_key: PublicKey,
    info: Option<Negotiated>,
}

/// The `PeerInfo` before the daemon's registry lookup (5.1): no rights at
/// all. The server side names the client's key; the client side's peer is
/// the daemon.
fn unauthorised(kind: PeerKind, device: Option<&PublicKey>) -> PeerInfo {
    PeerInfo {
        kind,
        admin: false,
        pid: None,
        uid: None,
        bridge_addr: None,
        device: device.map(|k| DeviceRef {
            key_id: k.key_id().hex(),
        }),
        role_ceiling: Role::ReadOnly,
    }
}

/// Maps an I/O failure during the handshake: past the deadline it was the
/// watchdog (or the deadline check).
fn hs_io(e: io::Error, deadline: Instant) -> TlsError {
    if Instant::now() >= deadline {
        TlsError::Timeout
    } else {
        TlsError::Io(e)
    }
}

fn hs_tls(e: &rustls::Error) -> TlsError {
    match key_mismatch(e) {
        Some((pinned, Some(presented))) => TlsError::KeyChanged { pinned, presented },
        Some((_, None)) => TlsError::Handshake("daemon key changed (not a P-256 key)".into()),
        None => TlsError::Handshake(e.to_string()),
    }
}

/// Drives a handshake to completion before `deadline`. Returns wire bytes
/// that arrived after it and did not fit (application data).
fn handshake(
    conn: &mut Connection,
    io: &mut Duplex,
    deadline: Instant,
    server: bool,
) -> Result<Vec<u8>, TlsError> {
    if Instant::now() >= deadline {
        return Err(TlsError::Timeout);
    }
    let _armed = watchdog::arm(deadline, io.shutdown.clone());
    let mut buf = vec![0u8; READ_BUF];
    let mut leftover = Vec::new();
    let mut read_before_reply = 0usize;
    let mut replied = false;
    loop {
        if conn.wants_write() {
            replied = true;
            while conn.wants_write() {
                conn.write_tls(&mut io.writer)
                    .map_err(|e| hs_io(e, deadline))?;
            }
            io.writer.flush().map_err(|e| hs_io(e, deadline))?;
        }
        if !conn.is_handshaking() {
            return Ok(leftover);
        }
        if Instant::now() >= deadline {
            return Err(TlsError::Timeout);
        }
        let n = match io.reader.read(&mut buf) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(hs_io(e, deadline)),
        };
        if n == 0 {
            return Err(if Instant::now() >= deadline {
                TlsError::Timeout
            } else {
                TlsError::Handshake("the peer closed the connection during the handshake".into())
            });
        }
        // 6.3: a ClientHello over 8 KiB closes (the server has not
        // answered before the whole ClientHello arrived).
        if server && !replied {
            read_before_reply += n;
            if read_before_reply > TlsProfile::CLIENT_HELLO_MAX {
                return Err(TlsError::Policy("ClientHello over 8 KiB"));
            }
        }
        let mut s = &buf[..n];
        while !s.is_empty() {
            match conn.read_tls(&mut s) {
                Ok(0) => break,
                Ok(_) => {}
                Err(_) => break,
            }
            if let Err(e) = conn.process_new_packets() {
                // Send the alert, best effort.
                while conn.wants_write() {
                    if conn.write_tls(&mut io.writer).is_err() {
                        break;
                    }
                }
                let _ = io.writer.flush();
                return Err(hs_tls(&e));
            }
        }
        leftover.extend_from_slice(s);
    }
}

/// The checks of 5.1 on the finished handshake, whatever rustls was built
/// with: TLS 1.3, one of the two suites, X25519MLKEM768, the ALPN, a P-256
/// raw public key and (server side) the constant SNI.
fn negotiated(conn: &Connection, server: bool) -> Result<Negotiated, TlsError> {
    if conn.protocol_version() != Some(rustls::ProtocolVersion::TLSv1_3) {
        return Err(TlsError::Policy("protocol version"));
    }
    let suite = conn
        .negotiated_cipher_suite()
        .map(|s| s.suite())
        .filter(|s| TlsProfile::CIPHER_SUITES.contains(s))
        .ok_or(TlsError::Policy("cipher suite"))?;
    let group = conn
        .negotiated_key_exchange_group()
        .map(|g| g.name())
        .filter(|g| *g == TlsProfile::GROUP)
        .ok_or(TlsError::Policy("key exchange group"))?;
    if conn.alpn_protocol() != Some(TlsProfile::ALPN.as_bytes()) {
        return Err(TlsError::Policy("ALPN"));
    }
    let sni = match conn {
        Connection::Server(s) => {
            let sni = s.server_name().map(str::to_owned);
            if sni.as_deref() != Some(TlsProfile::SNI) {
                return Err(TlsError::Policy("SNI"));
            }
            sni
        }
        Connection::Client(_) => None,
    };
    debug_assert_eq!(server, matches!(conn, Connection::Server(_)));
    let peer_key = peer_key_of(conn).ok_or(TlsError::Policy("peer key"))?;
    let handshake = conn
        .handshake_kind()
        .ok_or(TlsError::Policy("handshake kind"))?;
    Ok(Negotiated {
        version: rustls::ProtocolVersion::TLSv1_3,
        suite,
        group,
        alpn: TlsProfile::ALPN.as_bytes().to_vec(),
        sni,
        handshake,
        peer_key,
    })
}

impl Inner {
    fn build(
        engine: Engine,
        io: Duplex,
        inbox: Vec<u8>,
        policy: ConnPolicy,
        peer: PeerInfo,
        peer_key: PublicKey,
        info: Option<Negotiated>,
    ) -> Self {
        let now = policy.clock.now();
        let shared = Arc::new(Shared {
            st: Mutex::new(State {
                engine,
                inbox,
                eof_pending: false,
                outbox: Vec::new(),
                flushing: false,
                shut: false,
                broken: None,
                meter: Meter::new(now),
            }),
            cv: Condvar::new(),
            wio: Mutex::new(io.writer),
            stop: io.shutdown,
            policy,
        });
        Self {
            shared,
            rio: io.reader,
            buf: vec![0u8; READ_BUF].into_boxed_slice(),
            peer,
            peer_key,
            info,
        }
    }

    fn established(
        mut conn: Connection,
        mut io: Duplex,
        kind: PeerKind,
        deadline: Instant,
        policy: ConnPolicy,
        server: bool,
    ) -> Result<Self, TlsError> {
        let leftover = handshake(&mut conn, &mut io, deadline, server)?;
        let info = negotiated(&conn, server)?;
        // Our own outbox bounds what waits for the socket.
        conn.set_buffer_limit(None);
        let peer_key = info.peer_key.clone();
        let peer = unauthorised(kind, server.then_some(&peer_key));
        Ok(Self::build(
            Engine::Tls(Box::new(conn)),
            io,
            leftover,
            policy,
            peer,
            peer_key,
            Some(info),
        ))
    }

    pub(crate) fn connect(
        io: Duplex,
        cfg: Arc<ClientConfig>,
        kind: PeerKind,
        deadline: Instant,
        policy: ConnPolicy,
    ) -> Result<Self, TlsError> {
        let name = ServerName::try_from(TlsProfile::SNI)
            .map_err(|_| TlsError::Policy("SNI"))?
            .to_owned();
        let conn = ClientConnection::new(cfg, name).map_err(|e| hs_tls(&e))?;
        Self::established(Connection::Client(conn), io, kind, deadline, policy, false)
    }

    pub(crate) fn accept(
        io: Duplex,
        cfg: Arc<ServerConfig>,
        kind: PeerKind,
        deadline: Instant,
        policy: ConnPolicy,
    ) -> Result<(Self, PublicKey), TlsError> {
        let conn = ServerConnection::new(cfg).map_err(|e| hs_tls(&e))?;
        let inner = Self::established(Connection::Server(conn), io, kind, deadline, policy, true)?;
        let key = inner.peer_key.clone();
        Ok((inner, key))
    }

    #[cfg(feature = "insecure-test-plaintext")]
    pub(crate) fn plaintext(
        io: Duplex,
        peer: PeerInfo,
        peer_key: PublicKey,
        policy: ConnPolicy,
    ) -> Self {
        Self::build(
            Engine::Plain {
                received: std::collections::VecDeque::new(),
                eof: false,
            },
            io,
            Vec::new(),
            policy,
            peer,
            peer_key,
            None,
        )
    }

    pub(crate) fn exporter(
        &self,
        label_suffix: &str,
        context: Option<&[u8]>,
    ) -> Result<[u8; 32], TlsError> {
        self.shared.exporter(label_suffix, context)
    }

    pub(crate) fn shared(&self) -> Arc<Shared> {
        self.shared.clone()
    }

    pub(crate) fn peer_key(&self) -> PublicKey {
        self.peer_key.clone()
    }

    pub(crate) fn info(&self) -> Option<&Negotiated> {
        self.info.as_ref()
    }

    pub(crate) fn stats(&self) -> Stats {
        self.shared.stats()
    }

    pub(crate) fn lifetime_left(&self) -> std::time::Duration {
        self.shared.lock().meter.lifetime_left(&self.shared.policy)
    }

    pub(crate) fn set_peer(&mut self, p: PeerInfo) {
        self.peer = p;
    }

    pub(crate) fn peer(&self) -> &PeerInfo {
        &self.peer
    }

    pub(crate) fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let shared = &*self.shared;
        loop {
            let mut g = shared.lock();
            if g.shut {
                return Ok(0);
            }
            if let Some(why) = &g.broken {
                return Err(broken(why));
            }
            if g.meter.expired(&shared.policy) {
                drop(g);
                shared.close();
                return Ok(0);
            }
            let st = &mut *g;
            if let Err(why) = st.engine.feed(&mut st.inbox, &mut st.eof_pending) {
                // Fatal: queue the alert, send it best effort, and fail.
                st.engine.drain(&mut st.outbox);
                drop(shared.pump(g, true));
                shared.lock().broken = Some(why.clone());
                return Err(broken(&why));
            }
            match st.engine.read(buf)? {
                Some(n) => {
                    // Counted only: reads never refresh keys (policy.rs).
                    st.meter.before(&shared.policy, n, false);
                    st.engine.drain(&mut st.outbox);
                    // The data is ours either way; a write failure shows on
                    // the next write.
                    drop(shared.pump(g, false));
                    return Ok(n);
                }
                None => {
                    // Answers such as a key update go out before we block.
                    st.engine.drain(&mut st.outbox);
                    drop(shared.pump(g, false));
                }
            }
            let n = match self.rio.read(&mut self.buf) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    if shared.lock().shut {
                        return Ok(0);
                    }
                    return Err(e);
                }
            };
            let mut g = shared.lock();
            if g.shut {
                return Ok(0);
            }
            if n == 0 {
                g.eof_pending = true;
            } else {
                g.inbox.extend_from_slice(&self.buf[..n]);
            }
        }
    }

    pub(crate) fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.shared.write(buf)
    }

    pub(crate) fn flush(&mut self) -> io::Result<()> {
        self.shared.flush()
    }

    pub(crate) fn split_writer(&self) -> io::Result<Box<dyn Write + Send>> {
        Ok(Box::new(SplitWriter(self.shared.clone())))
    }

    pub(crate) fn shutdown(&self) {
        self.shared.close();
    }

    pub(crate) fn shutdown_handle(&self) -> ShutdownHandle {
        let s = Arc::downgrade(&self.shared);
        ShutdownHandle::new(move || {
            if let Some(s) = s.upgrade() {
                s.close();
            }
        })
    }
}
