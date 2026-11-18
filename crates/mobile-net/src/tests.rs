//! Spec 20.1 (`mobile-net`): HTTPS against a loopback server with an
//! `rcgen` test CA through test `ChainVerifier`s (a fake platform that
//! validates with WebPKI against the test CA, as a phone's trust store
//! would, and fakes that always accept or always refuse); refusal of a bad
//! chain, a wrong host, an expired certificate, a redirect, an oversized
//! body and plain `http` to a public address; the origin pin; the
//! deadline. Everything listens on 127.0.0.1 only; every key and
//! certificate is generated per run.

use std::io::Write as _;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use aws_lc_rs::rand::{SecureRandom as _, SystemRandom};
use aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair as _};
use hermitty_relay_client::{Exchange as _, ExchangeError, HttpRequest, RelayUrl};
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::ServerCertVerifier as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls::{RootCertStore, ServerConfig, ServerConnection, StreamOwned};

use crate::policy::Resolve;
use crate::{ChainVerifier, ExchangePolicy, HttpsExchange, PlatformVerifier};

// ------------------------------------------------------------------ test CA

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

fn serial() -> rcgen::SerialNumber {
    let mut b = [0u8; 8];
    SystemRandom::new().fill(&mut b).unwrap();
    b[0] &= 0x7f;
    b[0] |= 0x01;
    rcgen::SerialNumber::from(b.to_vec())
}

/// A throw-away CA (a root, or an intermediate under one).
struct Ca {
    params: rcgen::CertificateParams,
    key: AwsKey,
    cert: CertificateDer<'static>,
}

/// A server certificate and its key.
struct Leaf {
    cert: CertificateDer<'static>,
    key: Vec<u8>,
}

fn ca_params(name: &str) -> rcgen::CertificateParams {
    let mut ca = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    ca.distinguished_name.push(rcgen::DnType::CommonName, name);
    ca.key_usages = vec![
        rcgen::KeyUsagePurpose::KeyCertSign,
        rcgen::KeyUsagePurpose::DigitalSignature,
    ];
    ca.not_before = rcgen::date_time_ymd(2020, 1, 1);
    ca.not_after = rcgen::date_time_ymd(2099, 1, 1);
    ca.serial_number = Some(serial());
    ca
}

impl Ca {
    fn root(name: &str) -> Self {
        let key = AwsKey::generate();
        let params = ca_params(name);
        let cert = params.self_signed(&key).unwrap().der().clone();
        Self { params, key, cert }
    }

    fn issuer(&self) -> rcgen::Issuer<'static, &AwsKey> {
        rcgen::Issuer::new(self.params.clone(), &self.key)
    }

    fn intermediate(&self, name: &str) -> Self {
        let key = AwsKey::generate();
        let params = ca_params(name);
        let cert = params
            .signed_by(&key, &self.issuer())
            .unwrap()
            .der()
            .clone();
        Self { params, key, cert }
    }

    /// A server certificate for `names` (DNS names or IP literals),
    /// valid until `until` (year).
    fn leaf(&self, names: &[&str], until: i32) -> Leaf {
        let key = AwsKey::generate();
        let mut p = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        for n in names {
            p.subject_alt_names.push(match n.parse::<IpAddr>() {
                Ok(ip) => rcgen::SanType::IpAddress(ip),
                Err(_) => rcgen::SanType::DnsName((*n).try_into().unwrap()),
            });
        }
        p.distinguished_name
            .push(rcgen::DnType::CommonName, "throwaway service test server");
        p.is_ca = rcgen::IsCa::NoCa;
        p.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
        p.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        p.not_before = rcgen::date_time_ymd(2020, 1, 1);
        p.not_after = rcgen::date_time_ymd(until, 1, 1);
        p.serial_number = Some(serial());
        let cert = p.signed_by(&key, &self.issuer()).unwrap().der().clone();
        Leaf {
            cert,
            key: key.pkcs8,
        }
    }
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

/// A TLS 1.3 server sending `chain` with the key `key` (which need not
/// belong to the leaf: see `the_handshake_signature_is_still_checked`).
fn server_config(chain: Vec<CertificateDer<'static>>, key: &[u8]) -> Arc<ServerConfig> {
    #[derive(Debug)]
    struct Fixed(Arc<CertifiedKey>);
    impl ResolvesServerCert for Fixed {
        fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
            Some(Arc::clone(&self.0))
        }
    }
    let p = provider();
    let signing = p
        .key_provider
        .load_private_key(PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.to_vec())))
        .unwrap();
    let mut cfg = ServerConfig::builder_with_provider(p)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(Fixed(Arc::new(CertifiedKey::new(chain, signing)))));
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Arc::new(cfg)
}

fn leaf_server(leaf: &Leaf) -> Arc<ServerConfig> {
    server_config(vec![leaf.cert.clone()], &leaf.key)
}

// ------------------------------------------------------- fake platform trust

type Calls = Mutex<Vec<(String, Vec<CertificateDer<'static>>)>>;

/// A platform trust store holding exactly `roots`, validating with WebPKI
/// as a phone's TLS server policy does (anchors, dates, name, usage).
struct WebPkiTrust {
    v: Arc<WebPkiServerVerifier>,
    calls: Calls,
}

impl WebPkiTrust {
    fn new(roots: &[&CertificateDer<'static>]) -> Arc<Self> {
        let mut store = RootCertStore::empty();
        for r in roots {
            store.add((*r).clone()).unwrap();
        }
        let v = WebPkiServerVerifier::builder_with_provider(Arc::new(store), provider())
            .build()
            .unwrap();
        Arc::new(Self {
            v,
            calls: Mutex::new(Vec::new()),
        })
    }
}

impl ChainVerifier for WebPkiTrust {
    fn verify(&self, host: &str, chain: &[CertificateDer<'_>]) -> Result<(), String> {
        self.calls.lock().unwrap().push((
            host.to_owned(),
            chain.iter().map(|c| c.clone().into_owned()).collect(),
        ));
        let name = ServerName::try_from(host.to_owned()).map_err(|e| e.to_string())?;
        self.v
            .verify_server_cert(&chain[0], &chain[1..], &name, &[], UnixTime::now())
            .map(drop)
            .map_err(|e| e.to_string())
    }
}

/// A platform that always gives the same answer.
struct FixedTrust {
    answer: Result<(), String>,
    calls: Calls,
}

impl FixedTrust {
    fn new(answer: Result<(), String>) -> Arc<Self> {
        Arc::new(Self {
            answer,
            calls: Mutex::new(Vec::new()),
        })
    }
}

impl ChainVerifier for FixedTrust {
    fn verify(&self, host: &str, chain: &[CertificateDer<'_>]) -> Result<(), String> {
        self.calls.lock().unwrap().push((
            host.to_owned(),
            chain.iter().map(|c| c.clone().into_owned()).collect(),
        ));
        self.answer.clone()
    }
}

/// Test names: `public.*` resolves to a public address, `mixed.*` to
/// loopback and a public address, everything else to loopback.
struct TestResolver;

impl Resolve for TestResolver {
    fn resolve(&self, host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
        let lo = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
        let public = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)), port);
        Ok(if host.starts_with("public.") {
            vec![public]
        } else if host.starts_with("mixed.") {
            vec![lo, public]
        } else {
            vec![lo]
        })
    }
}

// --------------------------------------------------------------- the server

/// What the server does with one connection.
#[derive(Clone)]
enum Reply {
    /// Sends the bytes and ends cleanly (TLS: `close_notify`).
    Bytes(Vec<u8>),
    /// Sends the bytes and drops the TCP connection without `close_notify`.
    Cut(Vec<u8>),
    /// Reads the request and says nothing for a while.
    Silent,
}

struct Server {
    addr: SocketAddr,
    conns: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<Vec<u8>>>>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

/// Reads one request head and its `Content-Length` body.
fn read_request(s: &mut dyn std::io::Read) -> Option<Vec<u8>> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&raw[..end]).to_ascii_lowercase();
            let len = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length: "))
                .and_then(|n| n.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if raw.len() >= end + 4 + len {
                return Some(raw);
            }
        }
        match s.read(&mut buf) {
            Ok(0) | Err(_) => return None,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
        }
    }
}

fn serve(
    sock: TcpStream,
    tls: Option<Arc<ServerConfig>>,
    reply: &Reply,
    rec: &Mutex<Vec<Vec<u8>>>,
) {
    let _ = sock.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = sock.set_write_timeout(Some(Duration::from_secs(5)));
    match tls {
        Some(cfg) => {
            let Ok(conn) = ServerConnection::new(cfg) else {
                return;
            };
            let mut s = StreamOwned::new(conn, sock);
            let Some(req) = read_request(&mut s) else {
                return;
            };
            rec.lock().unwrap().push(req);
            match reply {
                Reply::Bytes(b) => {
                    let _ = s.write_all(b);
                    s.conn.send_close_notify();
                    let _ = s.flush();
                }
                Reply::Cut(b) => {
                    let _ = s.write_all(b);
                    let _ = s.flush();
                }
                Reply::Silent => std::thread::sleep(Duration::from_secs(3)),
            }
            let _ = s.sock.shutdown(std::net::Shutdown::Both);
        }
        None => {
            let mut s = sock;
            let Some(req) = read_request(&mut s) else {
                return;
            };
            rec.lock().unwrap().push(req);
            match reply {
                Reply::Bytes(b) | Reply::Cut(b) => {
                    let _ = s.write_all(b);
                }
                Reply::Silent => std::thread::sleep(Duration::from_secs(3)),
            }
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }
}

impl Server {
    fn start(tls: Option<Arc<ServerConfig>>, reply: Reply) -> Self {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let conns = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let join = {
            let (conns, requests, stop) = (conns.clone(), requests.clone(), stop.clone());
            std::thread::spawn(move || {
                for s in l.incoming() {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(s) = s else { continue };
                    conns.fetch_add(1, Ordering::AcqRel);
                    let (tls, reply, requests) = (tls.clone(), reply.clone(), requests.clone());
                    std::thread::spawn(move || serve(s, tls, &reply, &requests));
                }
            })
        };
        Self {
            addr,
            conns,
            requests,
            stop,
            join: Some(join),
        }
    }

    fn port(&self) -> u16 {
        self.addr.port()
    }

    fn requests(&self) -> Vec<String> {
        // A handler records its request just before answering; the client
        // has its answer by now, so the record is there.
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|r| String::from_utf8_lossy(r).into_owned())
            .collect()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

// ------------------------------------------------------------------ helpers

fn policy() -> ExchangePolicy {
    ExchangePolicy {
        allow_http_private: false,
        max_body: 1024,
        deadline: Duration::from_secs(10),
    }
}

fn exchange(origin: &str, trust: Arc<dyn ChainVerifier>, p: ExchangePolicy) -> HttpsExchange {
    HttpsExchange::pinned(
        &RelayUrl::parse(origin).unwrap(),
        PlatformVerifier::new(trust),
        p,
    )
    .with_resolver(Arc::new(TestResolver))
}

fn get(url: &str) -> HttpRequest {
    HttpRequest {
        method: "GET".into(),
        url: url.into(),
        headers: Vec::new(),
        body: Vec::new(),
    }
}

fn ok(body: &[u8]) -> Reply {
    let mut b = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
    b.extend_from_slice(body);
    Reply::Bytes(b)
}

fn transport(r: Result<hermitty_relay_client::HttpResponse, ExchangeError>) -> String {
    match r {
        Err(ExchangeError::Transport(m)) => m,
        other => panic!("expected a transport error, got {other:?}"),
    }
}

// -------------------------------------------------------------------- tests

#[test]
fn https_exchange_through_the_platform_trust() {
    let ca = Ca::root("throwaway root");
    let leaf = ca.leaf(&["relay.test"], 2099);
    let srv = Server::start(
        Some(leaf_server(&leaf)),
        Reply::Bytes(
            b"HTTP/1.1 201 Created\r\nTransfer-Encoding: chunked\r\nX-A: b\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n"
                .to_vec(),
        ),
    );
    let trust = WebPkiTrust::new(&[&ca.cert]);
    let origin = format!("https://relay.test:{}", srv.port());
    let ex = exchange(&origin, trust.clone(), policy());
    let r = ex
        .exchange(HttpRequest {
            method: "POST".into(),
            url: format!("{origin}/v1/push?x=1"),
            headers: vec![
                ("Authorization".into(), "Bearer TESTKEY-token".into()),
                ("Cookie".into(), "kept=no".into()),
            ],
            body: b"{\"a\":1}".to_vec(),
        })
        .unwrap();
    assert_eq!(r.status, 201);
    assert_eq!(r.body, b"abcde");
    assert!(r.headers.iter().any(|(k, v)| k == "X-A" && v == "b"));
    let reqs = srv.requests();
    assert_eq!(reqs.len(), 1);
    let sent = &reqs[0];
    assert!(
        sent.starts_with(&format!(
            "POST /v1/push?x=1 HTTP/1.1\r\nHost: relay.test:{}\r\nConnection: close\r\n",
            srv.port()
        )),
        "{sent}"
    );
    assert!(sent.contains("Authorization: Bearer TESTKEY-token\r\n"));
    assert!(sent.contains("Content-Length: 7\r\n"));
    assert!(!sent.to_ascii_lowercase().contains("cookie"));
    assert!(sent.ends_with("\r\n\r\n{\"a\":1}"));
    {
        let calls = trust.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "relay.test");
        assert_eq!(calls[0].1, vec![leaf.cert.clone()]);
    }
    // Nothing is kept between exchanges: a second one handshakes anew and
    // asks the platform again (no resumption).
    let r = ex.exchange(get(&format!("{origin}/again"))).unwrap();
    assert_eq!(r.status, 201);
    assert_eq!(trust.calls.lock().unwrap().len(), 2);
    assert_eq!(srv.conns.load(Ordering::Acquire), 2);
}

#[test]
fn the_platform_sees_the_chain_leaf_first() {
    let root = Ca::root("throwaway root");
    let mid = root.intermediate("throwaway intermediate");
    let leaf = mid.leaf(&["relay.test"], 2099);
    let srv = Server::start(
        Some(server_config(
            vec![leaf.cert.clone(), mid.cert.clone()],
            &leaf.key,
        )),
        ok(b"hi"),
    );
    let trust = WebPkiTrust::new(&[&root.cert]);
    let origin = format!("https://relay.test:{}", srv.port());
    let r = exchange(&origin, trust.clone(), policy())
        .exchange(get(&format!("{origin}/")))
        .unwrap();
    assert_eq!(r.body, b"hi");
    let calls = trust.calls.lock().unwrap();
    assert_eq!(calls[0].1, vec![leaf.cert.clone(), mid.cert.clone()]);
}

#[test]
fn a_platform_refusal_fails_the_exchange() {
    let ca = Ca::root("throwaway root");
    let leaf = ca.leaf(&["relay.test"], 2099);
    let srv = Server::start(Some(leaf_server(&leaf)), ok(b"never"));
    let trust = FixedTrust::new(Err("untrusted\nroot".into()));
    let origin = format!("https://relay.test:{}", srv.port());
    let m =
        transport(exchange(&origin, trust.clone(), policy()).exchange(get(&format!("{origin}/"))));
    assert!(m.contains("certificate was refused"), "{m}");
    assert!(m.contains("untrusted root"), "{m}");
    assert!(!m.contains('\n'));
    assert_eq!(trust.calls.lock().unwrap().len(), 1);
    assert!(
        srv.requests().is_empty(),
        "a request went out over a refused chain"
    );
}

#[test]
fn a_chain_from_an_unknown_ca_is_refused() {
    let ca = Ca::root("throwaway root");
    let other = Ca::root("someone else's root");
    let leaf = other.leaf(&["relay.test"], 2099);
    let srv = Server::start(Some(leaf_server(&leaf)), ok(b"never"));
    let origin = format!("https://relay.test:{}", srv.port());
    let m = transport(
        exchange(&origin, WebPkiTrust::new(&[&ca.cert]), policy())
            .exchange(get(&format!("{origin}/"))),
    );
    assert!(m.contains("certificate was refused"), "{m}");
    assert!(srv.requests().is_empty());
}

#[test]
fn an_expired_certificate_is_refused() {
    let ca = Ca::root("throwaway root");
    let leaf = ca.leaf(&["relay.test"], 2021);
    let srv = Server::start(Some(leaf_server(&leaf)), ok(b"never"));
    let origin = format!("https://relay.test:{}", srv.port());
    let m = transport(
        exchange(&origin, WebPkiTrust::new(&[&ca.cert]), policy())
            .exchange(get(&format!("{origin}/"))),
    );
    assert!(m.contains("certificate was refused"), "{m}");
    assert!(m.to_ascii_lowercase().contains("expired"), "{m}");
    assert!(srv.requests().is_empty());
}

/// The name is checked in Rust before the platform is asked, so even a
/// platform that accepts everything cannot bind a connection to a
/// certificate for another host.
#[test]
fn a_wrong_host_is_refused_even_by_an_accepting_platform() {
    let ca = Ca::root("throwaway root");
    let leaf = ca.leaf(&["other.test"], 2099);
    let srv = Server::start(Some(leaf_server(&leaf)), ok(b"never"));
    let origin = format!("https://relay.test:{}", srv.port());
    let yes = FixedTrust::new(Ok(()));
    let m =
        transport(exchange(&origin, yes.clone(), policy()).exchange(get(&format!("{origin}/"))));
    assert!(m.contains("certificate was refused"), "{m}");
    assert!(
        yes.calls.lock().unwrap().is_empty(),
        "the platform was asked"
    );
    let webpki = WebPkiTrust::new(&[&ca.cert]);
    transport(exchange(&origin, webpki, policy()).exchange(get(&format!("{origin}/"))));
    // Dialled by address, a certificate naming only a host is wrong too.
    let ip = format!("https://127.0.0.1:{}", srv.port());
    transport(exchange(&ip, yes.clone(), policy()).exchange(get(&format!("{ip}/"))));
    assert!(srv.requests().is_empty());
}

#[test]
fn an_address_certificate_is_checked_by_address() {
    let ca = Ca::root("throwaway root");
    let leaf = ca.leaf(&["127.0.0.1"], 2099);
    let srv = Server::start(Some(leaf_server(&leaf)), ok(b"by ip"));
    let trust = WebPkiTrust::new(&[&ca.cert]);
    let origin = format!("https://127.0.0.1:{}", srv.port());
    let r = exchange(&origin, trust.clone(), policy())
        .exchange(get(&format!("{origin}/")))
        .unwrap();
    assert_eq!(r.body, b"by ip");
    assert_eq!(trust.calls.lock().unwrap()[0].0, "127.0.0.1");
}

/// The platform judges the chain; whether the server holds the leaf's key
/// stays with the provider's own handshake-signature check.
#[test]
fn the_handshake_signature_is_still_checked() {
    let ca = Ca::root("throwaway root");
    let leaf = ca.leaf(&["relay.test"], 2099);
    let impostor = ca.leaf(&["relay.test"], 2099);
    let srv = Server::start(
        Some(server_config(vec![leaf.cert.clone()], &impostor.key)),
        ok(b"never"),
    );
    let yes = FixedTrust::new(Ok(()));
    let origin = format!("https://relay.test:{}", srv.port());
    let m =
        transport(exchange(&origin, yes.clone(), policy()).exchange(get(&format!("{origin}/"))));
    assert!(m.contains("BadSignature"), "{m}");
    assert_eq!(yes.calls.lock().unwrap().len(), 1);
    assert!(srv.requests().is_empty());
}

#[test]
fn the_origin_pin_holds() {
    let ca = Ca::root("throwaway root");
    let leaf = ca.leaf(&["relay.test", "other.test"], 2099);
    let srv = Server::start(Some(leaf_server(&leaf)), ok(b"never"));
    let yes = FixedTrust::new(Ok(()));
    let p = srv.port();
    let ex = exchange(&format!("https://relay.test:{p}"), yes.clone(), policy());
    for url in [
        format!("https://other.test:{p}/x"),
        format!("http://relay.test:{p}/x"),
        format!("https://relay.test:{}/x", p.wrapping_add(1)),
        format!("https://relay.test.other.test:{p}/x"),
        format!("https://u@relay.test:{p}/x"),
        format!("https://relay.test:{p}"),
    ] {
        match ex.exchange(get(&url)) {
            Err(ExchangeError::Policy(_)) => {}
            other => panic!("{url}: {other:?}"),
        }
    }
    assert_eq!(
        srv.conns.load(Ordering::Acquire),
        0,
        "something was dialled"
    );
    assert!(yes.calls.lock().unwrap().is_empty());
}

#[test]
fn redirects_are_refused() {
    let ca = Ca::root("throwaway root");
    let leaf = ca.leaf(&["relay.test"], 2099);
    for status in [
        "301 Moved Permanently",
        "302 Found",
        "307 Temporary Redirect",
        "308 Permanent Redirect",
    ] {
        let srv = Server::start(
            Some(leaf_server(&leaf)),
            Reply::Bytes(
                format!("HTTP/1.1 {status}\r\nLocation: https://elsewhere.test/\r\nContent-Length: 0\r\n\r\n")
                    .into_bytes(),
            ),
        );
        let origin = format!("https://relay.test:{}", srv.port());
        match exchange(&origin, WebPkiTrust::new(&[&ca.cert]), policy())
            .exchange(get(&format!("{origin}/")))
        {
            Err(ExchangeError::Policy(m)) => assert!(m.contains("redirect"), "{m}"),
            other => panic!("{status}: {other:?}"),
        }
        assert_eq!(
            srv.conns.load(Ordering::Acquire),
            1,
            "the redirect was followed"
        );
    }
}

#[test]
fn oversized_bodies_are_refused() {
    let ca = Ca::root("throwaway root");
    let leaf = ca.leaf(&["relay.test"], 2099);
    let trust = WebPkiTrust::new(&[&ca.cert]);
    let big = vec![b'x'; 1025];
    let mut chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
    for _ in 0..3 {
        chunked.extend_from_slice(b"200\r\n");
        chunked.extend_from_slice(&[b'y'; 0x200]);
        chunked.extend_from_slice(b"\r\n");
    }
    chunked.extend_from_slice(b"0\r\n\r\n");
    let mut to_eof = b"HTTP/1.1 200 OK\r\n\r\n".to_vec();
    to_eof.extend_from_slice(&big);
    for reply in [ok(&big), Reply::Bytes(chunked), Reply::Bytes(to_eof)] {
        let srv = Server::start(Some(leaf_server(&leaf)), reply);
        let origin = format!("https://relay.test:{}", srv.port());
        let m = transport(
            exchange(&origin, trust.clone(), policy()).exchange(get(&format!("{origin}/"))),
        );
        assert_eq!(m, "answer too large");
    }
    // Exactly the cap is fine.
    let srv = Server::start(Some(leaf_server(&leaf)), ok(&big[..1024]));
    let origin = format!("https://relay.test:{}", srv.port());
    let r = exchange(&origin, trust, policy())
        .exchange(get(&format!("{origin}/")))
        .unwrap();
    assert_eq!(r.body.len(), 1024);
}

#[test]
fn a_cut_tls_stream_is_not_an_answer() {
    let ca = Ca::root("throwaway root");
    let leaf = ca.leaf(&["relay.test"], 2099);
    let trust = WebPkiTrust::new(&[&ca.cert]);
    let unframed = b"HTTP/1.1 200 OK\r\n\r\npartial".to_vec();
    let srv = Server::start(Some(leaf_server(&leaf)), Reply::Cut(unframed.clone()));
    let origin = format!("https://relay.test:{}", srv.port());
    let m =
        transport(exchange(&origin, trust.clone(), policy()).exchange(get(&format!("{origin}/"))));
    assert!(m.contains("cut"), "{m}");
    // The same bytes ended with close_notify are a whole answer.
    let srv = Server::start(Some(leaf_server(&leaf)), Reply::Bytes(unframed));
    let origin = format!("https://relay.test:{}", srv.port());
    let r = exchange(&origin, trust.clone(), policy())
        .exchange(get(&format!("{origin}/")))
        .unwrap();
    assert_eq!(r.body, b"partial");
    // An answer complete by its own length survives a missing close_notify.
    let srv = Server::start(
        Some(leaf_server(&leaf)),
        Reply::Cut(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nfull".to_vec()),
    );
    let origin = format!("https://relay.test:{}", srv.port());
    let r = exchange(&origin, trust, policy())
        .exchange(get(&format!("{origin}/")))
        .unwrap();
    assert_eq!(r.body, b"full");
}

#[test]
fn the_deadline_bounds_a_silent_server() {
    let ca = Ca::root("throwaway root");
    let leaf = ca.leaf(&["relay.test"], 2099);
    let srv = Server::start(Some(leaf_server(&leaf)), Reply::Silent);
    let origin = format!("https://relay.test:{}", srv.port());
    let p = ExchangePolicy {
        deadline: Duration::from_millis(500),
        ..policy()
    };
    let started = Instant::now();
    let r =
        exchange(&origin, WebPkiTrust::new(&[&ca.cert]), p).exchange(get(&format!("{origin}/")));
    let took = started.elapsed();
    assert_eq!(r, Err(ExchangeError::Timeout));
    assert!(
        took < Duration::from_millis(1500),
        "took {took:?} against 500 ms"
    );
}

#[test]
fn plain_http_follows_the_address_policy() {
    let srv = Server::start(None, ok(b"plain"));
    let no = FixedTrust::new(Err("never asked".into()));
    // Loopback over plain http is allowed.
    let origin = format!("http://127.0.0.1:{}", srv.port());
    let r = exchange(&origin, no.clone(), policy())
        .exchange(get(&format!("{origin}/p")))
        .unwrap();
    assert_eq!(r.body, b"plain");
    assert!(srv.requests()[0].starts_with(&format!(
        "GET /p HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n",
        srv.port()
    )));
    let origin = format!("http://localhost.test:{}", srv.port());
    assert!(
        exchange(&origin, no.clone(), policy())
            .exchange(get(&format!("{origin}/")))
            .is_ok()
    );
    // Public, partly public, private without the opt-in and never-dialled
    // addresses are refused before anything is dialled.
    let refused = [
        ("http://93.184.216.34", policy()),
        ("http://public.test", policy()),
        ("http://mixed.test", policy()),
        (
            "http://public.test",
            ExchangePolicy {
                allow_http_private: true,
                ..policy()
            },
        ),
        ("http://192.168.1.2", policy()),
        ("http://[fd00::1]", policy()),
        ("https://0.0.0.0", policy()),
        ("https://[ff02::1]", policy()),
        ("https://255.255.255.255", policy()),
    ];
    for (origin, p) in refused {
        match exchange(origin, no.clone(), p).exchange(get(&format!("{origin}/"))) {
            Err(ExchangeError::Policy(_)) => {}
            other => panic!("{origin}: {other:?}"),
        }
    }
    assert_eq!(srv.conns.load(Ordering::Acquire), 2);
    assert!(no.calls.lock().unwrap().is_empty());
}

#[test]
fn secrets_stay_out_of_errors_and_debug() {
    let srv = Server::start(None, ok(b""));
    let no = FixedTrust::new(Err("never asked".into()));
    let origin = format!("http://127.0.0.1:{}", srv.port());
    let ex = exchange(&origin, no, policy());
    let r = ex.exchange(HttpRequest {
        method: "GET".into(),
        url: format!("{origin}/"),
        headers: vec![("Authorization".into(), "TESTKEY-secret\r\nX: y".into())],
        body: Vec::new(),
    });
    let m = transport(r);
    assert!(!m.contains("TESTKEY"), "{m}");
    // Refused before anything was dialled.
    assert_eq!(srv.conns.load(Ordering::Acquire), 0);
    let d = format!("{ex:?}");
    assert!(d.contains(&origin) && !d.contains("TESTKEY"), "{d}");
}
