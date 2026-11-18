//! One exchange of [`crate::HttpsExchange`] (spec 7.6): the origin pin
//! and the address policy first (nothing is dialled before both pass),
//! then a direct TCP connection to a checked address (no proxy), rustls
//! with aws-lc-rs and TLS 1.3 only for `https` (the platform verifier for
//! the chain, ALPN `http/1.1`, no resumption, no early data), one
//! HTTP/1.1 request with `Connection: close`, and the answer read under
//! the exchange's single deadline: every connect, write and read gets
//! only the time that is left, so a server that trickles bytes cannot hold
//! the exchange past it. Redirects are refused, never followed; nothing is
//! kept between exchanges (no cookies, no sessions).

use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use hermitty_relay_client::{ExchangeError, HttpResponse, RelayUrl};
use rustls::client::danger::ServerCertVerifier;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, StreamOwned};

use crate::ExchangePolicy;
use crate::http::{self, MAX_HEAD, Parsed, Refused};
use crate::policy::{self, Resolve};

/// The ALPN of every exchange.
pub(crate) const ALPN: &[u8] = b"http/1.1";
/// The longest single TCP connect attempt (later addresses keep a share).
const CONNECT_STEP: Duration = Duration::from_secs(10);
/// Bytes read at once.
const READ_CHUNK: usize = 16 << 10;

/// The client configuration over `verifier`: aws-lc-rs, TLS 1.3 only,
/// ALPN `http/1.1`, no resumption, no early data.
pub(crate) fn client_config(
    verifier: Arc<dyn ServerCertVerifier>,
) -> Result<Arc<ClientConfig>, String> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut cfg = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| e.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![ALPN.to_vec()];
    cfg.resumption = rustls::client::Resumption::disabled();
    cfg.enable_early_data = false;
    Ok(Arc::new(cfg))
}

/// The time left before `end`, or [`ExchangeError::Timeout`].
fn left(end: Instant) -> Result<Duration, ExchangeError> {
    let l = end.saturating_duration_since(Instant::now());
    if l.is_zero() {
        Err(ExchangeError::Timeout)
    } else {
        Ok(l)
    }
}

/// An I/O error as an exchange error: socket timeouts are the deadline,
/// rustls's own errors (a refused certificate) keep their text, which
/// carries no secret.
fn io_error(e: &io::Error, end: Instant) -> ExchangeError {
    if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) || left(end).is_err() {
        return ExchangeError::Timeout;
    }
    match e.get_ref().and_then(|i| i.downcast_ref::<rustls::Error>()) {
        Some(rustls::Error::InvalidCertificate(c)) => {
            ExchangeError::Transport(format!("the service's certificate was refused: {c}"))
        }
        Some(t) => ExchangeError::Transport(format!("TLS: {t}")),
        None => ExchangeError::Transport(e.kind().to_string()),
    }
}

/// Connects to the first checked address that answers.
fn connect(addrs: &[SocketAddr], end: Instant) -> Result<TcpStream, ExchangeError> {
    let mut last = ExchangeError::Transport("no address".into());
    for a in addrs {
        match TcpStream::connect_timeout(a, left(end)?.min(CONNECT_STEP)) {
            Ok(s) => {
                let _ = s.set_nodelay(true);
                return Ok(s);
            }
            Err(e) => last = io_error(&e, end),
        }
    }
    Err(last)
}

/// The stream of one exchange and its socket (for the timeouts).
/// An end of stream (`Ok(0)`) is a clean one on both: rustls reports a
/// TLS stream that ends without `close_notify` as `UnexpectedEof`.
trait Conn: Read + Write {
    fn tcp(&self) -> &TcpStream;
}

impl Conn for TcpStream {
    fn tcp(&self) -> &TcpStream {
        self
    }
}

impl Conn for StreamOwned<ClientConnection, TcpStream> {
    fn tcp(&self) -> &TcpStream {
        &self.sock
    }
}

fn set_timeouts(s: &TcpStream, end: Instant) -> Result<(), ExchangeError> {
    let l = Some(left(end)?.max(Duration::from_millis(1)));
    s.set_read_timeout(l)
        .and_then(|()| s.set_write_timeout(l))
        .map_err(|e| ExchangeError::Transport(e.kind().to_string()))
}

/// The TLS handshake, under the deadline.
fn handshake(
    mut sock: TcpStream,
    cfg: Arc<ClientConfig>,
    origin: &RelayUrl,
    end: Instant,
) -> Result<StreamOwned<ClientConnection, TcpStream>, ExchangeError> {
    let host = origin.host();
    let literal = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    let name = ServerName::try_from(literal.to_owned())
        .map_err(|_| ExchangeError::Policy("the service's host is not a TLS server name".into()))?;
    let mut conn = ClientConnection::new(cfg, name)
        .map_err(|e| ExchangeError::Transport(format!("TLS: {e}")))?;
    while conn.is_handshaking() {
        set_timeouts(&sock, end)?;
        match conn.complete_io(&mut sock) {
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(io_error(&e, end)),
        }
    }
    if conn.protocol_version() != Some(rustls::ProtocolVersion::TLSv1_3) {
        return Err(ExchangeError::Transport("not TLS 1.3".into()));
    }
    if conn.alpn_protocol().is_some_and(|p| p != ALPN) {
        return Err(ExchangeError::Transport("unexpected ALPN".into()));
    }
    Ok(StreamOwned::new(conn, sock))
}

/// Sends `request` and reads the whole answer.
fn send(
    s: &mut dyn Conn,
    request: &[u8],
    head_only: bool,
    max_body: usize,
    end: Instant,
) -> Result<HttpResponse, ExchangeError> {
    let mut written = 0;
    while written < request.len() {
        set_timeouts(s.tcp(), end)?;
        match s.write(&request[written..]) {
            Ok(0) => {
                return Err(ExchangeError::Transport(
                    "connection closed while sending".into(),
                ));
            }
            Ok(n) => written += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(io_error(&e, end)),
        }
    }
    set_timeouts(s.tcp(), end)?;
    if let Err(e) = s.flush() {
        return Err(io_error(&e, end));
    }
    // The head, the body and room for chunk framing; saturating, since
    // `max_body` is the caller's.
    let cap = MAX_HEAD
        .saturating_add(max_body)
        .saturating_add(64 << 10);
    let mut raw = Vec::new();
    let mut buf = vec![0u8; READ_CHUNK];
    let refused = |r: Refused| match r {
        Refused::TooLarge => ExchangeError::Transport("answer too large".into()),
        Refused::Failed(m) => ExchangeError::Transport(format!("bad answer: {m}")),
    };
    loop {
        set_timeouts(s.tcp(), end)?;
        let want = buf.len().min(cap - raw.len());
        if want == 0 {
            return Err(ExchangeError::Transport("answer too large".into()));
        }
        let eof = match s.read(&mut buf[..want]) {
            Ok(0) => true,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                false
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            // TLS without `close_notify`: a cut, not an end. An answer
            // that is complete by its own framing was returned already.
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => {
                return match http::parse(&raw, max_body, head_only, false).map_err(refused)? {
                    Parsed::Done(r) => Ok(r),
                    Parsed::Need => Err(ExchangeError::Transport(
                        "the connection was cut before the answer was complete".into(),
                    )),
                };
            }
            Err(e) => return Err(io_error(&e, end)),
        };
        match http::parse(&raw, max_body, head_only, eof).map_err(refused)? {
            Parsed::Done(r) => return Ok(r),
            Parsed::Need if eof => {
                return Err(ExchangeError::Transport(
                    "the connection closed before the answer was complete".into(),
                ));
            }
            Parsed::Need => {}
        }
    }
}

/// One whole exchange.
pub(crate) struct Run<'a> {
    pub origin: &'a RelayUrl,
    pub tls: &'a Result<Arc<ClientConfig>, String>,
    pub policy: ExchangePolicy,
    pub resolver: &'a dyn Resolve,
}

impl Run<'_> {
    pub(crate) fn run(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Result<HttpResponse, ExchangeError> {
        let end = Instant::now() + self.policy.deadline;
        let target = policy::check_url(self.origin, url)?;
        let addrs = policy::addresses(self.origin, self.resolver, self.policy.allow_http_private)?;
        let request = http::request(method, self.origin, target, headers, body)
            .map_err(ExchangeError::Transport)?;
        let head_only = method == "HEAD";
        let max_body = self.policy.max_body;
        let sock = connect(&addrs, end)?;
        let answer = if self.origin.is_https() {
            let cfg = self
                .tls
                .as_ref()
                .map_err(|e| ExchangeError::Transport(format!("TLS: {e}")))?;
            let mut tls = handshake(sock, Arc::clone(cfg), self.origin, end)?;
            let r = send(&mut tls, &request, head_only, max_body, end);
            let _ = tls.sock.shutdown(std::net::Shutdown::Both);
            r
        } else {
            let mut sock = sock;
            let r = send(&mut sock, &request, head_only, max_body, end);
            let _ = sock.shutdown(std::net::Shutdown::Both);
            r
        }?;
        if (300..400).contains(&answer.status) {
            return Err(ExchangeError::Policy(format!(
                "the service answered a redirect ({}); redirects are refused",
                answer.status
            )));
        }
        Ok(answer)
    }
}
