//! The outer `wss` connection (spec 8.7): rustls with aws-lc-rs, TLS 1.3
//! only, WebPKI verification against the system's roots
//! (`rustls-native-certs`) or a test root, or on a phone the platform's
//! own trust through a whole verifier (`TrustRoots::Verifier`, mobile spec
//! 7.6), ALPN `http/1.1`, no session resumption. It protects only metadata on the path to the broker; the
//! inner TLS of section 5 protects content.
//!
//! rustls has no split halves, so [`OuterTls`] keeps one connection behind
//! a mutex and can be split for full duplex ([`split`]): the reader reads
//! the socket **outside** the lock and feeds the bytes in; a writer
//! encrypts under the lock into an outbox, and one flusher at a time hands
//! the outbox to the socket outside the lock. The lock is never held
//! across a blocking socket call (the shape of the session-tls crate's
//! transport, spec 5.2).

use std::io::{self, ErrorKind, Read, Write};
use std::mem;
use std::net::TcpStream;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use crabitty_ws::sock::{TcpStop, tcp_halves};
use crabitty_ws::{ReadWrite, SplitIo, WsShutdown};
use rustls::client::WantsClientCert;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, ConfigBuilder, RootCertStore, WantsVerifier};

use crate::policy::TrustRoots;

/// Socket bytes read at once.
const READ_CHUNK: usize = 32 << 10;
/// Queued wire bytes above which a writer waits for the flusher.
const OUTBOX_CAP: usize = 256 << 10;
/// The outer connection's ALPN (8.7).
const ALPN: &[u8] = b"http/1.1";

/// The client configuration for `roots`: TLS 1.3 only, aws-lc-rs, ALPN
/// `http/1.1`, no resumption. The system's roots are loaded once.
pub(crate) fn client_config(roots: &TrustRoots) -> Result<Arc<ClientConfig>, String> {
    static SYSTEM: OnceLock<Result<Arc<ClientConfig>, String>> = OnceLock::new();
    match roots {
        TrustRoots::System => SYSTEM
            .get_or_init(|| {
                let found = rustls_native_certs::load_native_certs();
                let mut store = RootCertStore::empty();
                let (added, _) = store.add_parsable_certificates(found.certs);
                if added == 0 {
                    return Err("no usable system root certificates".into());
                }
                build(store)
            })
            .clone(),
        TrustRoots::Only(certs) => {
            let mut store = RootCertStore::empty();
            for c in certs.iter() {
                store
                    .add(c.clone())
                    .map_err(|e| format!("test root refused: {e}"))?;
            }
            build(store)
        }
        // Phase 7 (mobile spec 7.6, 18.6): the phone's platform-trust
        // verifier decides the chain; the rest of the profile is the same.
        TrustRoots::Verifier(v) => Ok(finish(
            versions()?
                .dangerous()
                .with_custom_certificate_verifier(Arc::clone(v)),
        )),
    }
}

/// aws-lc-rs, TLS 1.3 only.
fn versions() -> Result<ConfigBuilder<ClientConfig, WantsVerifier>, String> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| e.to_string())
}

/// No client certificate, ALPN `http/1.1`, no resumption, no early data.
fn finish(b: ConfigBuilder<ClientConfig, WantsClientCert>) -> Arc<ClientConfig> {
    let mut cfg = b.with_no_client_auth();
    cfg.alpn_protocols = vec![ALPN.to_vec()];
    cfg.resumption = rustls::client::Resumption::disabled();
    cfg.enable_early_data = false;
    Arc::new(cfg)
}

fn build(store: RootCertStore) -> Result<Arc<ClientConfig>, String> {
    Ok(finish(versions()?.with_root_certificates(store)))
}

struct State {
    conn: ClientConnection,
    /// Wire bytes read but not yet taken by rustls.
    inbox: Vec<u8>,
    /// The socket said end of file; rustls has not been told yet.
    eof_pending: bool,
    /// Wire bytes made but not yet handed to the socket.
    outbox: Vec<u8>,
    /// A writer is handing the outbox to the socket (outside the lock).
    flushing: bool,
    /// `close` ran.
    shut: bool,
    /// A fatal error's text (rustls's or the socket's).
    broken: Option<String>,
}

struct Shared {
    st: Mutex<State>,
    cv: Condvar,
    /// The socket's write half; only the flusher takes it. After [`split`]
    /// a write half that the shutdown ends on every platform.
    wio: Mutex<Box<dyn Write + Send>>,
    /// Shuts the socket down.
    sock: TcpStream,
    /// The stop of the split halves ([`split`]), which `close` runs.
    halves: OnceLock<TcpStop>,
}

fn closed() -> io::Error {
    io::Error::new(ErrorKind::BrokenPipe, "the broker connection is closed")
}

fn broken(why: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, format!("broker TLS: {why}"))
}

fn drain(conn: &mut ClientConnection, out: &mut Vec<u8>) {
    while conn.wants_write() {
        if conn.write_tls(out).is_err() {
            break;
        }
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn close(&self) {
        self.lock().shut = true;
        self.cv.notify_all();
        match self.halves.get() {
            Some(h) => h.stop(),
            None => {
                let _ = self.sock.shutdown(std::net::Shutdown::Both);
            }
        }
    }

    /// Hands the outbox to the socket (as the session-tls crate's pump):
    /// with `wait_empty` false it returns at once when another thread is
    /// flushing and the outbox is below its cap.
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
                g.broken = Some(format!("socket write failed: {}", e.kind()));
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
        let st = &mut *g;
        let n = st.conn.writer().write(buf)?;
        drain(&mut st.conn, &mut st.outbox);
        drop(self.pump(g, false)?);
        Ok(n)
    }

    fn flush(&self) -> io::Result<()> {
        let g = self.lock();
        self.pump(g, true).map(drop)
    }
}

/// The read side: the socket's read half and the shared connection.
struct Reader {
    /// The socket's read half; after [`split`] one that the shutdown ends
    /// on every platform.
    rio: Box<dyn Read + Send>,
    buf: Vec<u8>,
    shared: Arc<Shared>,
}

impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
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
            let st = &mut *g;
            // Feed what the socket gave us, as far as rustls takes it.
            let mut fed: Result<(), String> = Ok(());
            while !st.inbox.is_empty() {
                let mut s = st.inbox.as_slice();
                match st.conn.read_tls(&mut s) {
                    Ok(0) => st.inbox.clear(),
                    Ok(n) => {
                        st.inbox.drain(..n);
                    }
                    // The plaintext buffer is full until we read some.
                    Err(_) => break,
                }
                if let Err(e) = st.conn.process_new_packets() {
                    fed = Err(e.to_string());
                    break;
                }
            }
            if fed.is_ok() && st.eof_pending && st.conn.read_tls(&mut io::empty()).is_ok() {
                st.eof_pending = false;
                if let Err(e) = st.conn.process_new_packets() {
                    fed = Err(e.to_string());
                }
            }
            if let Err(why) = fed {
                drain(&mut st.conn, &mut st.outbox);
                drop(shared.pump(g, true));
                shared.lock().broken = Some(why.clone());
                return Err(broken(&why));
            }
            match st.conn.reader().read(buf) {
                Ok(n) => {
                    drain(&mut st.conn, &mut st.outbox);
                    drop(shared.pump(g, false));
                    return Ok(n);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    // Answers (alerts, key updates) go out before we block.
                    drain(&mut st.conn, &mut st.outbox);
                    drop(shared.pump(g, false));
                }
                // The broker closed without close_notify: the end of the
                // outer stream (the WebSocket layer sees its own framing).
                Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(0),
                Err(e) => return Err(e),
            }
            // Outside the lock. A read timeout comes back to the caller
            // with the state kept, so the read can be repeated.
            let n = match self.rio.read(&mut self.buf) {
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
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
}

struct Writer(Arc<Shared>);

impl Write for Writer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// The outer TLS stream over a TCP socket: one owner reads and writes it
/// (the WebSocket handshake, the control socket), or [`split`] turns it
/// into independent halves (data sockets).
pub(crate) struct OuterTls {
    reader: Reader,
}

impl OuterTls {
    /// Connects TLS over `sock` to `host` (a name or an address literal)
    /// before `deadline`. The socket's timeouts are the caller's; a read
    /// or write that times out is retried until the deadline.
    pub(crate) fn connect(
        mut sock: TcpStream,
        cfg: Arc<ClientConfig>,
        host: &str,
        deadline: Instant,
    ) -> Result<Self, String> {
        let name = ServerName::try_from(host.to_owned()).map_err(|_| "server name".to_owned())?;
        let mut conn = ClientConnection::new(cfg, name).map_err(|e| e.to_string())?;
        while conn.is_handshaking() {
            if Instant::now() >= deadline {
                return Err("handshake timed out".into());
            }
            match conn.complete_io(&mut sock) {
                Ok(_) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                    ) => {}
                Err(e) => {
                    // rustls puts its own error (a certificate refusal)
                    // inside the I/O error; its text carries no secret.
                    return Err(e.to_string());
                }
            }
        }
        if conn.protocol_version() != Some(rustls::ProtocolVersion::TLSv1_3) {
            return Err("not TLS 1.3".into());
        }
        if conn.alpn_protocol().is_some_and(|p| p != ALPN) {
            return Err("unexpected ALPN".into());
        }
        let wio: Box<dyn Write + Send> =
            Box::new(sock.try_clone().map_err(|e| e.kind().to_string())?);
        let rio: Box<dyn Read + Send> =
            Box::new(sock.try_clone().map_err(|e| e.kind().to_string())?);
        let shared = Arc::new(Shared {
            st: Mutex::new(State {
                conn,
                inbox: Vec::new(),
                eof_pending: false,
                outbox: Vec::new(),
                flushing: false,
                shut: false,
                broken: None,
            }),
            cv: Condvar::new(),
            wio: Mutex::new(wio),
            sock,
            halves: OnceLock::new(),
        });
        // Anything rustls still wants to say (none in TLS 1.3 after the
        // client's Finished, but cheap to be sure).
        {
            let mut g = shared.lock();
            let st = &mut *g;
            drain(&mut st.conn, &mut st.outbox);
            drop(shared.pump(g, true).map_err(|e| e.kind().to_string())?);
        }
        Ok(Self {
            reader: Reader {
                rio,
                buf: vec![0; READ_CHUNK],
                shared,
            },
        })
    }
}

impl Read for OuterTls {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.reader.read(buf)
    }
}

impl Write for OuterTls {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.reader.shared.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.reader.shared.flush()
    }
}

/// Splits the stream under a WebSocket: an [`OuterTls`] into its halves,
/// a plain [`TcpStream`] into clones (`WsStream::into_halves_with`).
pub(crate) fn split(io: Box<dyn ReadWrite>) -> io::Result<SplitIo> {
    let any: Box<dyn std::any::Any + Send> = io;
    let any = match any.downcast::<OuterTls>() {
        Ok(t) => {
            // The socket's halves become ones that `close` ends on every
            // platform, a blocked read and a blocked write alike: on
            // Windows Winsock's `shutdown` wakes neither, so there they
            // wait with `WSAPoll` and own the socket's blocking mode
            // (`crabitty_ws::sock`). A short write continues where it
            // stopped: wire bytes of a record are never sent twice.
            let mut reader = t.reader;
            let h = tcp_halves(reader.shared.sock.try_clone()?)?;
            reader.rio = Box::new(h.reader);
            *reader
                .shared
                .wio
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Box::new(h.writer);
            let _ = reader.shared.halves.set(h.stop);
            let shared = reader.shared.clone();
            let stop = shared.clone();
            return Ok(SplitIo {
                reader: Box::new(reader),
                writer: Box::new(Writer(shared)),
                shutdown: WsShutdown::new(move || stop.close()),
            });
        }
        Err(a) => a,
    };
    let sock = any.downcast::<TcpStream>().map_err(|_| {
        io::Error::new(
            ErrorKind::Unsupported,
            "not a stream this crate opened (TCP or the outer TLS)",
        )
    })?;
    crabitty_ws::split_tcp_stream(*sock)
}

/// A socket timeout no shorter than 1 ms (zero means "none" to the OS
/// call and is refused by std).
pub(crate) fn timeout(d: Duration) -> Option<Duration> {
    Some(d.max(Duration::from_millis(1)))
}

#[cfg(test)]
mod tests {
    //! `TrustRoots::Verifier` (mobile spec 7.6, 18.6): the outer TLS asks
    //! the given verifier, a refusal fails the connection, and the profile
    //! (TLS 1.3, ALPN) is the one the other roots get.

    use std::net::TcpListener;
    use std::sync::Mutex;

    use aws_lc_rs::rand::SystemRandom;
    use aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair as _};
    use rustls::client::WebPkiServerVerifier;
    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, UnixTime};
    use rustls::{
        DigitallySignedStruct, ServerConfig, ServerConnection, SignatureScheme, StreamOwned,
    };

    use super::*;

    struct AwsKey {
        kp: EcdsaKeyPair,
        pkcs8: Vec<u8>,
    }

    impl AwsKey {
        fn generate() -> Self {
            let rng = SystemRandom::new();
            let doc = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
            let pkcs8 = doc.as_ref().to_vec();
            let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &pkcs8).unwrap();
            Self { kp, pkcs8 }
        }
    }

    impl rcgen::PublicKeyData for AwsKey {
        fn der_bytes(&self) -> &[u8] {
            self.kp.public_key().as_ref()
        }

        fn algorithm(&self) -> &'static rcgen::SignatureAlgorithm {
            &rcgen::PKCS_ECDSA_P256_SHA256
        }
    }

    impl rcgen::SigningKey for AwsKey {
        fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
            self.kp
                .sign(&SystemRandom::new(), msg)
                .map(|s| s.as_ref().to_vec())
                .map_err(|_| rcgen::Error::RemoteKeyError)
        }
    }

    /// A random positive serial number.
    fn serial() -> rcgen::SerialNumber {
        let mut b: [u8; 8] = crabitty_crypto::random().unwrap();
        b[0] &= 0x7f;
        b[0] |= 0x01;
        rcgen::SerialNumber::from(b.to_vec())
    }

    /// A throw-away root and a server certificate for `localhost`.
    fn test_ca() -> (CertificateDer<'static>, CertificateDer<'static>, Vec<u8>) {
        let ca_key = AwsKey::generate();
        let mut ca = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        ca.distinguished_name
            .push(rcgen::DnType::CommonName, "throwaway outer test CA");
        ca.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::DigitalSignature,
        ];
        ca.not_before = rcgen::date_time_ymd(2020, 1, 1);
        ca.not_after = rcgen::date_time_ymd(2099, 1, 1);
        ca.serial_number = Some(serial());
        let root = ca.self_signed(&ca_key).unwrap().der().clone();
        let issuer = rcgen::Issuer::new(ca, &ca_key);
        let leaf_key = AwsKey::generate();
        let mut leaf = rcgen::CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
        leaf.is_ca = rcgen::IsCa::NoCa;
        leaf.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
        leaf.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        leaf.not_before = rcgen::date_time_ymd(2020, 1, 1);
        leaf.not_after = rcgen::date_time_ymd(2099, 1, 1);
        leaf.serial_number = Some(serial());
        let cert = leaf.signed_by(&leaf_key, &issuer).unwrap().der().clone();
        (root, cert, leaf_key.pkcs8)
    }

    /// A stand-in for the phone's platform verifier: WebPKI against the
    /// test root, or a refusal; records the names it was asked about.
    #[derive(Debug)]
    struct Recording {
        inner: Arc<WebPkiServerVerifier>,
        refuse: bool,
        asked: Mutex<Vec<String>>,
    }

    impl ServerCertVerifier for Recording {
        fn verify_server_cert(
            &self,
            end_entity: &CertificateDer<'_>,
            intermediates: &[CertificateDer<'_>],
            server_name: &ServerName<'_>,
            ocsp: &[u8],
            now: UnixTime,
        ) -> Result<ServerCertVerified, rustls::Error> {
            self.asked
                .lock()
                .unwrap()
                .push(server_name.to_str().into_owned());
            if self.refuse {
                return Err(rustls::Error::General(
                    "refused by the test platform".into(),
                ));
            }
            self.inner
                .verify_server_cert(end_entity, intermediates, server_name, ocsp, now)
        }

        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            self.inner.verify_tls12_signature(message, cert, dss)
        }

        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            self.inner.verify_tls13_signature(message, cert, dss)
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.inner.supported_verify_schemes()
        }
    }

    fn recording(root: &CertificateDer<'static>, refuse: bool) -> Arc<Recording> {
        let mut store = RootCertStore::empty();
        store.add(root.clone()).unwrap();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let inner = WebPkiServerVerifier::builder_with_provider(Arc::new(store), provider)
            .build()
            .unwrap();
        Arc::new(Recording {
            inner,
            refuse,
            asked: Mutex::new(Vec::new()),
        })
    }

    /// A TLS 1.3 server answering one `ping` with `pong`.
    fn server(leaf: CertificateDer<'static>, key: Vec<u8>) -> (u16, std::thread::JoinHandle<()>) {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let mut cfg = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![leaf],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key)),
            )
            .unwrap();
        cfg.alpn_protocols = vec![ALPN.to_vec()];
        let cfg = Arc::new(cfg);
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let join = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut t = StreamOwned::new(ServerConnection::new(cfg).unwrap(), s);
            let mut ping = [0u8; 4];
            if t.read_exact(&mut ping).is_ok() && &ping == b"ping" {
                let _ = t.write_all(b"pong");
                t.conn.send_close_notify();
                let _ = t.flush();
            }
        });
        (port, join)
    }

    fn dial(port: u16, cfg: Arc<ClientConfig>) -> Result<OuterTls, String> {
        let sock = TcpStream::connect(("127.0.0.1", port)).unwrap();
        sock.set_read_timeout(timeout(Duration::from_secs(5)))
            .unwrap();
        OuterTls::connect(
            sock,
            cfg,
            "localhost",
            Instant::now() + Duration::from_secs(5),
        )
    }

    #[test]
    fn the_outer_tls_asks_the_given_verifier() {
        let (root, leaf, key) = test_ca();
        let v = recording(&root, false);
        let cfg = client_config(&TrustRoots::Verifier(v.clone())).unwrap();
        assert_eq!(cfg.alpn_protocols, vec![ALPN.to_vec()]);
        let (port, join) = server(leaf, key);
        let mut t = dial(port, cfg).unwrap();
        t.write_all(b"ping").unwrap();
        t.flush().unwrap();
        let mut pong = [0u8; 4];
        t.read_exact(&mut pong).unwrap();
        assert_eq!(&pong, b"pong");
        join.join().unwrap();
        assert_eq!(*v.asked.lock().unwrap(), vec!["localhost".to_owned()]);
    }

    #[test]
    fn a_verifier_refusal_fails_the_outer_tls() {
        let (root, leaf, key) = test_ca();
        let v = recording(&root, true);
        let (port, join) = server(leaf, key);
        let e = dial(
            port,
            client_config(&TrustRoots::Verifier(v.clone())).unwrap(),
        )
        .err()
        .unwrap();
        assert!(e.contains("refused by the test platform"), "{e}");
        join.join().unwrap();
        assert_eq!(v.asked.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_chain_the_verifier_does_not_trust_fails_the_outer_tls() {
        let (root, _, _) = test_ca();
        let (_, leaf, key) = test_ca();
        let v = recording(&root, false);
        let (port, join) = server(leaf, key);
        assert!(dial(port, client_config(&TrustRoots::Verifier(v)).unwrap()).is_err());
        join.join().unwrap();
    }
}
