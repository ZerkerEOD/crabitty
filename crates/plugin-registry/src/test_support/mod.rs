//! Test helpers: temporary directories, a throwaway certificate authority
//! generated per run, and a local HTTP(S) server on 127.0.0.1 with an
//! ephemeral port whose replies a test scripts, including hostile ones.
//! Nothing here talks to any other host.

#![allow(dead_code)]

pub mod minisign;

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use p256::ecdsa::signature::Signer as _;
use p256::pkcs8::EncodePrivateKey as _;
use sha2::Digest as _;

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique() -> u64 {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    t ^ (n << 48) ^ u64::from(std::process::id())
}

/// A directory removed when dropped.
pub struct TempDir(PathBuf);

impl TempDir {
    /// A new empty directory under the system temporary directory.
    pub fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!(
            "registry-test-{tag}-{}-{:x}",
            std::process::id(),
            unique()
        ));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }

    /// Its path.
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A P-256 key for rcgen, signing with the pure-Rust `p256` crate.
struct P256Key {
    sk: p256::ecdsa::SigningKey,
    public: Vec<u8>,
}

impl P256Key {
    fn generate() -> Self {
        // A fresh scalar per call: SHA-256 of a unique value (never zero
        // or out of range in practice; retried if so).
        loop {
            let seed = sha2::Sha256::digest(unique().to_le_bytes());
            if let Ok(sk) = p256::ecdsa::SigningKey::from_slice(&seed) {
                let public = sk.verifying_key().to_sec1_point(false).as_bytes().to_vec();
                return Self { sk, public };
            }
        }
    }

    fn pkcs8_pem(&self) -> String {
        self.sk
            .to_pkcs8_pem(p256::pkcs8::LineEnding::LF)
            .unwrap()
            .to_string()
    }
}

impl rcgen::PublicKeyData for P256Key {
    fn der_bytes(&self) -> &[u8] {
        &self.public
    }
    fn algorithm(&self) -> &'static rcgen::SignatureAlgorithm {
        &rcgen::PKCS_ECDSA_P256_SHA256
    }
}

impl rcgen::SigningKey for P256Key {
    fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
        let sig: p256::ecdsa::Signature = self.sk.sign(msg);
        Ok(sig.to_der().as_bytes().to_vec())
    }
}

/// A committed RSA key for the server certificate where the platform's
/// TLS server cannot use the generated P-256 key: SChannel's PKCS#8 import
/// (native-tls `Identity::from_pkcs8`) accepts RSA keys only. A THROWAWAY
/// TEST KEY: it protects nothing; the certificates around it are still
/// generated per run.
struct RsaTestKey {
    public: Vec<u8>,
}

const RSA_TEST_KEY_PEM: &str = include_str!("THROWAWAY-TLS-TEST-KEY.pem");

impl RsaTestKey {
    fn load() -> Self {
        let hex = include_str!("THROWAWAY-TLS-TEST-KEY.pkcs1.hex").trim();
        let public = (0..hex.len() / 2)
            .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap())
            .collect();
        Self { public }
    }
}

impl rcgen::PublicKeyData for RsaTestKey {
    fn der_bytes(&self) -> &[u8] {
        &self.public
    }
    fn algorithm(&self) -> &'static rcgen::SignatureAlgorithm {
        &rcgen::PKCS_RSA_SHA256
    }
}

/// Which key the server certificate gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeafKey {
    /// A P-256 key generated now.
    Generated,
    /// The committed throwaway RSA key.
    Rsa,
}

impl LeafKey {
    /// What the platform's TLS server accepts.
    pub fn platform() -> Self {
        if cfg!(windows) {
            Self::Rsa
        } else {
            Self::Generated
        }
    }
}

/// A throwaway CA and a server certificate it issued.
pub struct TestPki {
    /// The CA certificate (DER), the only root the test client trusts.
    pub ca_der: Vec<u8>,
    /// The server's certificate chain (PEM: leaf then CA).
    pub chain_pem: String,
    /// The server's certificate alone (PEM).
    pub leaf_pem: String,
    /// The server's key (PKCS#8 PEM).
    pub key_pem: String,
}

impl TestPki {
    /// A CA and a leaf for `dns` names plus the IP 127.0.0.1 when
    /// `with_loopback_ip`.
    pub fn new(dns: &[&str], with_loopback_ip: bool) -> Self {
        Self::with_leaf(dns, with_loopback_ip, LeafKey::platform())
    }

    /// As [`new`](Self::new), with a chosen server key.
    pub fn with_leaf(dns: &[&str], with_loopback_ip: bool, leaf_key: LeafKey) -> Self {
        let ca_key = P256Key::generate();
        let mut ca = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        ca.distinguished_name
            .push(rcgen::DnType::CommonName, "throwaway registry test CA");
        ca.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::CrlSign,
            rcgen::KeyUsagePurpose::DigitalSignature,
        ];
        ca.not_before = rcgen::date_time_ymd(2020, 1, 1);
        ca.not_after = rcgen::date_time_ymd(2099, 1, 1);
        ca.serial_number = Some(rcgen::SerialNumber::from(unique() >> 1));
        let ca_cert = ca.self_signed(&ca_key).unwrap();
        let issuer = rcgen::Issuer::new(ca, &ca_key);

        let mut leaf =
            rcgen::CertificateParams::new(dns.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>())
                .unwrap();
        if with_loopback_ip {
            leaf.subject_alt_names
                .push(rcgen::SanType::IpAddress([127, 0, 0, 1].into()));
        }
        leaf.distinguished_name
            .push(rcgen::DnType::CommonName, "throwaway registry test server");
        leaf.is_ca = rcgen::IsCa::NoCa;
        leaf.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
        leaf.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        leaf.not_before = rcgen::date_time_ymd(2020, 1, 1);
        leaf.not_after = rcgen::date_time_ymd(2099, 1, 1);
        leaf.serial_number = Some(rcgen::SerialNumber::from(unique() >> 1));
        let (leaf_cert, key_pem) = match leaf_key {
            LeafKey::Generated => {
                let k = P256Key::generate();
                (leaf.signed_by(&k, &issuer).unwrap(), k.pkcs8_pem())
            }
            LeafKey::Rsa => (
                leaf.signed_by(&RsaTestKey::load(), &issuer).unwrap(),
                RSA_TEST_KEY_PEM.to_owned(),
            ),
        };
        Self {
            ca_der: ca_cert.der().to_vec(),
            chain_pem: format!("{}{}", leaf_cert.pem(), ca_cert.pem()),
            leaf_pem: leaf_cert.pem(),
            key_pem,
        }
    }
}

/// A request as the server saw it.
#[derive(Clone, Debug)]
pub struct SeenRequest {
    /// Method.
    pub method: String,
    /// Path.
    pub path: String,
    /// Headers, names in lower case.
    pub headers: Vec<(String, String)>,
}

impl SeenRequest {
    /// A header's value.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// What the server answers.
pub enum Reply {
    /// `200` with a body and extra headers.
    Ok(Vec<u8>, Vec<(String, String)>),
    /// Any status, headers and body.
    Status(u16, Vec<(String, String)>, Vec<u8>),
    /// Raw bytes written as they are, then the connection closes.
    Raw(Vec<u8>),
    /// A head, then the body one byte per `every`.
    Drip(Vec<u8>, Vec<u8>, Duration),
}

/// `200` with a body.
pub fn ok(body: impl Into<Vec<u8>>) -> Reply {
    Reply::Ok(body.into(), Vec::new())
}

/// A redirect.
pub fn redirect(code: u16, location: &str) -> Reply {
    Reply::Status(code, vec![("Location".into(), location.into())], Vec::new())
}

/// `404`.
pub fn not_found() -> Reply {
    Reply::Status(404, Vec::new(), b"not found".to_vec())
}

type Handler = dyn Fn(&SeenRequest) -> Reply + Send + Sync;

/// A local server.
pub struct Server {
    /// Its port on 127.0.0.1.
    pub port: u16,
    seen: Arc<Mutex<Vec<SeenRequest>>>,
    tls: bool,
}

impl Server {
    /// Starts a server; TLS with `pki` when given, plain HTTP otherwise.
    pub fn start(
        pki: Option<&TestPki>,
        handler: impl Fn(&SeenRequest) -> Reply + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let acceptor = pki.map(|p| {
            // SChannel (native-tls 0.2.18 `Identity::from_pkcs8`) attaches
            // the key to the leaf but returns the context of the LAST
            // certificate it read, so with the chain the identity is the
            // CA, which has no key, and every handshake fails. The client
            // trusts the CA directly, so the leaf alone is a complete
            // chain on every platform.
            let id = native_tls::Identity::from_pkcs8(p.leaf_pem.as_bytes(), p.key_pem.as_bytes())
                .unwrap();
            let mut b = native_tls::TlsAcceptor::builder(id);
            // The key lives in a legacy CryptoAPI RSA container on Windows
            // (native-tls imports it with PROV_RSA_FULL), which cannot make
            // the RSA-PSS signatures TLS 1.3 requires; the test server
            // offers TLS 1.2 there. The client side is unchanged.
            if cfg!(windows) {
                b.max_protocol_version(Some(native_tls::Protocol::Tlsv12));
            }
            Arc::new(b.build().unwrap())
        });
        let handler: Arc<Handler> = Arc::new(handler);
        let s = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let handler = Arc::clone(&handler);
                let seen = Arc::clone(&s);
                let acceptor = acceptor.clone();
                std::thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                    match acceptor {
                        Some(a) => {
                            match a.accept(stream) {
                                Ok(mut tls) => {
                                    serve_one(&mut tls, &*handler, &seen);
                                    let _ = tls.shutdown();
                                }
                                // Expected when a test's client refuses the
                                // certificate; printed for diagnosis.
                                Err(e) => eprintln!("test server: TLS accept failed: {e}"),
                            }
                        }
                        None => {
                            let mut stream = stream;
                            serve_one(&mut stream, &*handler, &seen);
                        }
                    }
                });
            }
        });
        Self {
            port,
            seen,
            tls: pki.is_some(),
        }
    }

    /// The base URL (`https://127.0.0.1:<port>`).
    pub fn url(&self, path: &str) -> String {
        let scheme = if self.tls { "https" } else { "http" };
        format!("{scheme}://127.0.0.1:{}{path}", self.port)
    }

    /// The requests seen so far.
    pub fn seen(&self) -> Vec<SeenRequest> {
        self.seen.lock().unwrap().clone()
    }

    /// Paths requested so far.
    pub fn paths(&self) -> Vec<String> {
        self.seen().into_iter().map(|r| r.path).collect()
    }
}

fn read_head(s: &mut impl Read) -> Option<SeenRequest> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        if buf.len() > 16 * 1024 || s.read(&mut byte).ok()? == 0 {
            return None;
        }
        buf.push(byte[0]);
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines = text.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let method = first.next()?.to_owned();
    let path = first.next()?.to_owned();
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect::<Vec<_>>();
    // Drain a request body, if any.
    if let Some(n) = headers
        .iter()
        .find(|(k, _)| k == "content-length")
        .and_then(|(_, v)| v.parse::<usize>().ok())
    {
        let mut body = vec![0u8; n.min(1 << 20)];
        s.read_exact(&mut body).ok()?;
    }
    Some(SeenRequest {
        method,
        path,
        headers,
    })
}

fn head(status: u16, headers: &[(String, String)], len: Option<usize>) -> Vec<u8> {
    let mut h = format!("HTTP/1.1 {status} X\r\nConnection: close\r\n");
    for (k, v) in headers {
        h.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Some(n) = len {
        h.push_str(&format!("Content-Length: {n}\r\n"));
    }
    h.push_str("\r\n");
    h.into_bytes()
}

fn serve_one<S: Read + Write>(s: &mut S, handler: &Handler, seen: &Mutex<Vec<SeenRequest>>) {
    let Some(req) = read_head(s) else { return };
    seen.lock().unwrap().push(req.clone());
    match handler(&req) {
        Reply::Ok(body, headers) => {
            let _ = s.write_all(&head(200, &headers, Some(body.len())));
            let _ = s.write_all(&body);
        }
        Reply::Status(code, headers, body) => {
            let _ = s.write_all(&head(code, &headers, Some(body.len())));
            let _ = s.write_all(&body);
        }
        Reply::Raw(bytes) => {
            let _ = s.write_all(&bytes);
        }
        Reply::Drip(head, body, every) => {
            let _ = s.write_all(&head);
            let _ = s.flush();
            for b in body {
                std::thread::sleep(every);
                if s.write_all(&[b]).is_err() || s.flush().is_err() {
                    return;
                }
            }
        }
    }
    let _ = s.flush();
}

/// A connection-level helper: whether anything at all connected.
pub fn connect_ok(port: u16) -> bool {
    TcpStream::connect(("127.0.0.1", port)).is_ok()
}
