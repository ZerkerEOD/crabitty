//! Opening one WebSocket to the broker (spec 8.3, 8.4, 8.7): the address
//! policy, the TCP connection to a checked address, the outer TLS for
//! `wss`, and the upgrade with its `Authorization` header (exactly
//! `<scheme> <token>`, one space; the token never appears in an error).

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use hermitty_crypto::zeroize::Zeroizing;
use hermitty_ws::{ReadWrite, WsError, WsStream, client_handshake};

use crate::outer::{self, OuterTls};
use crate::{AddressPolicy, BrokerError, BrokerUrl, CloseReason};

/// The longest an `Authorization` token may be (8.4).
pub(crate) const MAX_TOKEN: usize = 2048;

/// A socket read timeout during the upgrade: the WebSocket handshake
/// retries a timed-out read until its deadline, so this is its precision.
const HANDSHAKE_POLL: Duration = Duration::from_millis(200);

/// Records when bytes last arrived (the control socket's 90 s silence
/// rule, 8.2: pongs count, and the WebSocket crate does not show them).
pub(crate) struct Activity<T> {
    inner: T,
    mark: Arc<Mutex<Option<Instant>>>,
    now: Arc<dyn Fn() -> Instant + Send + Sync>,
}

impl<T: Read> Read for Activity<T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            *self.mark.lock().unwrap_or_else(PoisonError::into_inner) = Some((self.now)());
        }
        Ok(n)
    }
}

impl<T: Write> Write for Activity<T> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// An activity probe for [`open`]: the shared mark and the clock it reads.
pub(crate) type Probe = (
    Arc<Mutex<Option<Instant>>>,
    Arc<dyn Fn() -> Instant + Send + Sync>,
);

/// An opened WebSocket and a clone of its TCP socket (for timeouts and a
/// shutdown from another thread).
pub(crate) struct Opened {
    pub(crate) ws: WsStream,
    pub(crate) sock: TcpStream,
}

fn ws_err(e: WsError) -> BrokerError {
    match e {
        WsError::Status(s) => BrokerError::Refused(s),
        WsError::Closed(c) => BrokerError::Closed(CloseReason::from_code(c)),
        WsError::Io(e) if e.kind() == io::ErrorKind::TimedOut => BrokerError::Timeout,
        e => BrokerError::Ws(e),
    }
}

/// Whether `t` is a token the broker reads (8.4): 1 to 2 048 characters
/// of `A-Z a-z 0-9 - _ .`.
pub(crate) fn token_ok(t: &str) -> bool {
    !t.is_empty()
        && t.len() <= MAX_TOKEN
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Opens `path` below `url` with `Authorization: <scheme> <token>` (none
/// when `auth` is `None`) before `deadline`. With `probe`, reads are
/// recorded (the control socket only: a data socket must stay splittable).
pub(crate) fn open(
    url: &BrokerUrl,
    policy: &AddressPolicy,
    path: &str,
    auth: Option<(&str, &str)>,
    deadline: Instant,
    probe: Option<Probe>,
) -> Result<Opened, BrokerError> {
    let mut headers = Vec::new();
    // The header value holds a grant, ticket or accept token: wiped when
    // this function returns.
    let mut value = Zeroizing::new(String::new());
    if let Some((scheme, token)) = auth {
        if !token_ok(token) {
            return Err(BrokerError::Malformed("authorization token"));
        }
        value.push_str(scheme);
        value.push(' ');
        value.push_str(token);
    }
    let addrs = policy.addresses(url).map_err(BrokerError::Policy)?;
    let mut last = BrokerError::Timeout;
    let mut sock = None;
    for a in addrs {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match TcpStream::connect_timeout(&a, left) {
            Ok(s) => {
                sock = Some(s);
                break;
            }
            Err(e) => {
                last = if e.kind() == io::ErrorKind::TimedOut {
                    BrokerError::Timeout
                } else {
                    BrokerError::Ws(WsError::Io(io::Error::new(e.kind(), "connect failed")))
                };
            }
        }
    }
    let sock = sock.ok_or(last)?;
    let io_err = |e: io::Error| BrokerError::Ws(WsError::Io(e));
    sock.set_nodelay(true).map_err(io_err)?;
    let left = deadline.saturating_duration_since(Instant::now());
    sock.set_read_timeout(outer::timeout(left.min(HANDSHAKE_POLL)))
        .map_err(io_err)?;
    sock.set_write_timeout(outer::timeout(left))
        .map_err(io_err)?;
    let keep = sock.try_clone().map_err(io_err)?;
    let io: Box<dyn ReadWrite> = if url.is_tls() {
        let cfg = outer::client_config(&policy.roots).map_err(BrokerError::Tls)?;
        let t = OuterTls::connect(sock, cfg, url.host(), deadline).map_err(BrokerError::Tls)?;
        match probe {
            Some((mark, now)) => Box::new(Activity {
                inner: t,
                mark,
                now,
            }),
            None => Box::new(t),
        }
    } else {
        match probe {
            Some((mark, now)) => Box::new(Activity {
                inner: sock,
                mark,
                now,
            }),
            None => Box::new(sock),
        }
    };
    if auth.is_some() {
        headers.push(("Authorization".to_owned(), value.as_str().to_owned()));
    }
    let r = client_handshake(
        io,
        &url.host_header(),
        &url.endpoint(path),
        &headers,
        deadline,
    );
    // The copy in `headers` holds the token too.
    for (_, v) in &mut headers {
        hermitty_crypto::zeroize::Zeroize::zeroize(v);
    }
    let ws = r.map_err(ws_err)?;
    Ok(Opened { ws, sock: keep })
}

/// Sets a data socket's timeouts: reads block (the inner protocol's
/// keepalive keeps them moving, 8.2), writes give up after `write`, so a
/// peer that stops reading cannot hold a writer (or the pongs it carries)
/// for ever.
pub(crate) fn data_timeouts(sock: &TcpStream, write: Duration) -> Result<(), BrokerError> {
    let io_err = |e: io::Error| BrokerError::Ws(WsError::Io(e));
    sock.set_read_timeout(None).map_err(io_err)?;
    sock.set_write_timeout(outer::timeout(write))
        .map_err(io_err)
}
