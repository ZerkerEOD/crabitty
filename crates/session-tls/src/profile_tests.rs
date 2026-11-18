//! Spec 5.1 parameter by parameter on real loopback handshakes (23.1; the
//! TLS row of 27.3: "the 5.1 parameter list each asserted by a test"). Our
//! client and server meet raw rustls peers that offer more than the profile
//! (every aws-lc-rs group, suite and scheme): our side must pick or demand
//! exactly the profile, and refuse peers that cannot meet it. Our client's
//! ClientHello is parsed byte by byte. Nothing here relies on rustls being
//! built without `tls12` or `ring` (a workspace test build has both).
//!
//! | 5.1 parameter | tests |
//! |---|---|
//! | TLS 1.3 only | `client_hello_offers_exactly_the_profile`, `a_tls12_client_hello_gets_an_alert`, `the_server_negotiates_only_the_profile_with_a_permissive_client` |
//! | the two cipher suites | `client_hello_offers_exactly_the_profile`, `the_server_refuses_clients_outside_the_profile` (AES-128 only), `our_client_refuses_servers_outside_the_profile`, `the_configurations_restrict_the_provider` |
//! | X25519MLKEM768 only | `client_hello_offers_exactly_the_profile` (groups, one key share), `the_server_refuses_clients_outside_the_profile` (X25519 only, P-256 only), `our_client_refuses_servers_outside_the_profile` |
//! | `ecdsa_secp256r1_sha256` only | `client_hello_offers_exactly_the_profile`, `the_server_negotiates_only_the_profile_with_a_permissive_client` (the scheme the server signed with), `the_server_refuses_clients_outside_the_profile` (Ed25519 client key, no P-256 scheme), `our_client_refuses_servers_outside_the_profile` (Ed25519 server key) |
//! | raw public keys both ways, client auth mandatory | `client_hello_offers_exactly_the_profile` (both certificate types), `the_server_negotiates_only_the_profile_with_a_permissive_client`, `the_server_refuses_clients_outside_the_profile` (no client certificate, no RPK negotiation) |
//! | 0-RTT off, no tickets, no resumption | `no_tickets_no_resumption_no_early_data_from_our_server`, `our_client_keeps_no_tickets_and_never_resumes`, `client_hello_offers_exactly_the_profile` (no early_data, no pre_shared_key), `the_configurations_restrict_the_provider` |
//! | ALPN `TLS_ALPN` | `client_hello_offers_exactly_the_profile`, `the_server_refuses_clients_outside_the_profile` (other or no ALPN), `our_client_refuses_servers_outside_the_profile` (no ALPN) |
//! | SNI `TLS_SNI` | `client_hello_offers_exactly_the_profile`, `the_server_refuses_clients_outside_the_profile` (other SNI) |

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use hermitty_crypto::{Identity, KeySigner};
use hermitty_session_transport::PeerKind;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{AlwaysResolvesClientRawPublicKeys, ResolvesClientCert};
use rustls::crypto::{CryptoProvider, aws_lc_rs, verify_tls13_signature_with_raw_key};
use rustls::pki_types::{
    CertificateDer, PrivatePkcs8KeyDer, ServerName, SubjectPublicKeyInfoDer, UnixTime,
};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::server::{AlwaysResolvesServerRawPublicKeys, ServerSessionMemoryCache};
use rustls::sign::CertifiedKey;
use rustls::{
    CipherSuite, ClientConfig, ClientConnection, DigitallySignedStruct, DistinguishedName,
    HandshakeKind, NamedGroup, ProtocolVersion, ServerConfig, ServerConnection, SignatureScheme,
    StreamOwned,
};

use crate::rpk::{certified, spki};
use crate::{
    ConnPolicy, Duplex, Negotiated, PinnedKeys, TlsError, TlsProfile, TlsTransport, client_config,
    server_config,
};

const TIMEOUT: Duration = Duration::from_secs(10);

fn identity() -> Arc<Identity> {
    Arc::new(Identity::generate().unwrap())
}

fn all_schemes() -> Vec<SignatureScheme> {
    vec![
        SignatureScheme::ED25519,
        SignatureScheme::ECDSA_NISTP384_SHA384,
        SignatureScheme::RSA_PSS_SHA256,
        SignatureScheme::ECDSA_NISTP256_SHA256,
    ]
}

/// A permissive verifier for raw rustls peers: any raw public key, any of
/// `schemes`; records the scheme the other side signed with.
#[derive(Debug)]
struct AnyRpk {
    schemes: Vec<SignatureScheme>,
    rpk: bool,
    signed_with: Mutex<Option<SignatureScheme>>,
}

impl AnyRpk {
    fn new(schemes: Vec<SignatureScheme>, rpk: bool) -> Arc<Self> {
        Arc::new(Self {
            schemes,
            rpk,
            signed_with: Mutex::new(None),
        })
    }

    fn verify(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        *self.signed_with.lock().unwrap() = Some(dss.scheme);
        verify_tls13_signature_with_raw_key(
            message,
            &SubjectPublicKeyInfoDer::from(cert.as_ref()),
            dss,
            &aws_lc_rs::default_provider().signature_verification_algorithms,
        )
    }
}

impl ServerCertVerifier for AnyRpk {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("no TLS 1.2 here".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.verify(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.schemes.clone()
    }

    fn requires_raw_public_keys(&self) -> bool {
        self.rpk
    }
}

impl ClientCertVerifier for AnyRpk {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("no TLS 1.2 here".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.verify(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.schemes.clone()
    }

    fn requires_raw_public_keys(&self) -> bool {
        self.rpk
    }
}

/// A client certificate resolver that does not negotiate raw public keys.
#[derive(Debug)]
struct NotRpk(Arc<CertifiedKey>);

impl ResolvesClientCert for NotRpk {
    fn resolve(&self, _: &[&[u8]], _: &[SignatureScheme]) -> Option<Arc<CertifiedKey>> {
        Some(self.0.clone())
    }

    fn has_certs(&self) -> bool {
        true
    }
}

/// An Ed25519 raw public key (generated per run; a test key).
fn ed25519_key() -> Arc<CertifiedKey> {
    let pkcs8 = ::aws_lc_rs::signature::Ed25519KeyPair::generate_pkcs8(
        &::aws_lc_rs::rand::SystemRandom::new(),
    )
    .unwrap();
    let der = PrivatePkcs8KeyDer::from(pkcs8.as_ref().to_vec());
    let key = aws_lc_rs::sign::any_eddsa_type(&der).unwrap();
    let spki = key.public_key().unwrap().as_ref().to_vec();
    Arc::new(CertifiedKey::new(vec![CertificateDer::from(spki)], key))
}

/// Everything aws-lc-rs offers (TLS 1.3 suites; every group).
fn permissive_provider() -> CryptoProvider {
    let mut p = aws_lc_rs::default_provider();
    p.cipher_suites = aws_lc_rs::ALL_CIPHER_SUITES
        .iter()
        .copied()
        .filter(|s| s.version() == &rustls::version::TLS13)
        .collect();
    p.kx_groups = aws_lc_rs::ALL_KX_GROUPS.to_vec();
    p
}

/// A raw rustls client.
struct RawClient {
    provider: CryptoProvider,
    verifier: Arc<AnyRpk>,
    cert: Option<Arc<CertifiedKey>>,
    rpk_cert: bool,
    alpn: Vec<Vec<u8>>,
    sni: &'static str,
    resumption: bool,
}

impl RawClient {
    fn permissive(device: Arc<dyn KeySigner>) -> Self {
        Self {
            provider: permissive_provider(),
            verifier: AnyRpk::new(all_schemes(), true),
            cert: Some(certified(device)),
            rpk_cert: true,
            alpn: vec![b"h2".to_vec(), TlsProfile::ALPN.as_bytes().to_vec()],
            sni: TlsProfile::SNI,
            resumption: false,
        }
    }

    fn config(&self) -> Arc<ClientConfig> {
        let b = ClientConfig::builder_with_provider(Arc::new(self.provider.clone()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(self.verifier.clone());
        let mut c = match (&self.cert, self.rpk_cert) {
            (None, _) => b.with_no_client_auth(),
            (Some(k), true) => b.with_client_cert_resolver(Arc::new(
                AlwaysResolvesClientRawPublicKeys::new(k.clone()),
            )),
            (Some(k), false) => b.with_client_cert_resolver(Arc::new(NotRpk(k.clone()))),
        };
        c.alpn_protocols = self.alpn.clone();
        if self.resumption {
            c.enable_early_data = true;
        } else {
            c.resumption = rustls::client::Resumption::disabled();
        }
        Arc::new(c)
    }
}

/// What a raw rustls client saw.
#[derive(Debug)]
struct RawSeen {
    version: Option<ProtocolVersion>,
    suite: Option<CipherSuite>,
    group: Option<NamedGroup>,
    alpn: Option<Vec<u8>>,
    peer: Option<Vec<u8>>,
    kind: Option<HandshakeKind>,
    tickets: u32,
    early_data_accepted: bool,
}

/// A raw client against our server (`accept_with`); after the handshake
/// one ping-pong. Returns what each side ended with.
fn raw_client_vs_our_server(
    client: Arc<ClientConfig>,
    sni: &str,
    server: Arc<ServerConfig>,
) -> (Result<RawSeen, String>, Result<Negotiated, TlsError>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = thread::spawn(move || {
        let (sock, _) = listener.accept().unwrap();
        let a = TlsTransport::accept_with(
            Duplex::tcp(sock).unwrap(),
            server,
            PeerKind::Tls,
            Instant::now() + TIMEOUT,
            ConnPolicy::default(),
        )?;
        let mut t = a.transport;
        let mut ping = [0u8; 4];
        t.read_exact(&mut ping)?;
        t.write_all(b"pong")?;
        t.flush()?;
        Ok(t.negotiated().unwrap().clone())
    });
    let name = ServerName::try_from(sni.to_owned()).unwrap();
    let sock = TcpStream::connect(addr).unwrap();
    sock.set_read_timeout(Some(TIMEOUT)).unwrap();
    let mut tls = StreamOwned::new(ClientConnection::new(client, name).unwrap(), sock);
    let seen = (|| -> Result<RawSeen, String> {
        while tls.conn.is_handshaking() {
            tls.conn
                .complete_io(&mut tls.sock)
                .map_err(|e| e.to_string())?;
        }
        tls.write_all(b"ping").map_err(|e| e.to_string())?;
        tls.flush().map_err(|e| e.to_string())?;
        let mut pong = [0u8; 4];
        tls.read_exact(&mut pong).map_err(|e| e.to_string())?;
        let c = &tls.conn;
        Ok(RawSeen {
            version: c.protocol_version(),
            suite: c.negotiated_cipher_suite().map(|s| s.suite()),
            group: c.negotiated_key_exchange_group().map(|g| g.name()),
            alpn: c.alpn_protocol().map(<[u8]>::to_vec),
            peer: c
                .peer_certificates()
                .and_then(|p| p.first())
                .map(|d| d.as_ref().to_vec()),
            kind: c.handshake_kind(),
            tickets: c.tls13_tickets_received(),
            early_data_accepted: c.is_early_data_accepted(),
        })
    })();
    drop(tls);
    (seen, srv.join().unwrap())
}

/// Our client (`connect_with`) against a raw rustls server; one
/// ping-pong. Returns our client's result and the server's handshake kind.
fn our_client_vs_raw_server(
    client: Arc<ClientConfig>,
    server: Arc<ServerConfig>,
) -> (Result<Negotiated, TlsError>, Option<HandshakeKind>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = thread::spawn(move || {
        let (sock, _) = listener.accept().unwrap();
        sock.set_read_timeout(Some(TIMEOUT)).unwrap();
        let mut tls = StreamOwned::new(ServerConnection::new(server).unwrap(), sock);
        while tls.conn.is_handshaking() {
            if tls.conn.complete_io(&mut tls.sock).is_err() {
                return None;
            }
        }
        let mut ping = [0u8; 4];
        tls.read_exact(&mut ping).ok()?;
        tls.write_all(b"pong").ok()?;
        tls.flush().ok()?;
        tls.conn.handshake_kind()
    });
    let r = (|| {
        let mut t = TlsTransport::connect_with(
            Duplex::tcp(TcpStream::connect(addr).unwrap()).unwrap(),
            client,
            PeerKind::Tls,
            Instant::now() + TIMEOUT,
            ConnPolicy::default(),
        )?;
        t.write_all(b"ping")?;
        t.flush()?;
        let mut pong = [0u8; 4];
        t.read_exact(&mut pong)?;
        Ok(t.negotiated().unwrap().clone())
    })();
    (r, srv.join().unwrap())
}

/// A raw server: our verifier side is permissive, the key and provider are
/// the test's.
fn raw_server(provider: CryptoProvider, key: Arc<CertifiedKey>, alpn: bool) -> ServerConfig {
    let mut c = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_client_cert_verifier(AnyRpk::new(all_schemes(), true))
        .with_cert_resolver(Arc::new(AlwaysResolvesServerRawPublicKeys::new(key)));
    if alpn {
        c.alpn_protocols = vec![TlsProfile::ALPN.as_bytes().to_vec()];
    }
    c
}

// ------------------------------------------------------------ ClientHello

/// One TLS extension: (type, body).
type Ext = (u16, Vec<u8>);

fn u16_at(b: &[u8], i: usize) -> u16 {
    u16::from_be_bytes([b[i], b[i + 1]])
}

/// The cipher suites and extensions of a ClientHello record.
fn parse_client_hello(rec: &[u8]) -> (Vec<u16>, Vec<Ext>) {
    assert_eq!(rec[0], 22, "a handshake record");
    let body = &rec[5..];
    assert_eq!(body[0], 1, "a ClientHello");
    let len = usize::from(body[1]) << 16 | usize::from(body[2]) << 8 | usize::from(body[3]);
    let ch = &body[4..4 + len];
    assert_eq!(u16_at(ch, 0), 0x0303, "legacy_version");
    let mut i = 2 + 32;
    let sid = usize::from(ch[i]);
    i += 1 + sid;
    let cs_len = usize::from(u16_at(ch, i));
    i += 2;
    let suites = (0..cs_len / 2).map(|k| u16_at(ch, i + 2 * k)).collect();
    i += cs_len;
    let comp = usize::from(ch[i]);
    assert_eq!(&ch[i + 1..i + 1 + comp], &[0], "null compression only");
    i += 1 + comp;
    let ext_len = usize::from(u16_at(ch, i));
    i += 2;
    let end = i + ext_len;
    assert_eq!(end, ch.len());
    let mut exts = Vec::new();
    while i < end {
        let t = u16_at(ch, i);
        let l = usize::from(u16_at(ch, i + 2));
        exts.push((t, ch[i + 4..i + 4 + l].to_vec()));
        i += 4 + l;
    }
    (suites, exts)
}

fn ext(exts: &[Ext], t: u16) -> Option<&[u8]> {
    exts.iter()
        .find(|(k, _)| *k == t)
        .map(|(_, v)| v.as_slice())
}

/// A list of u16 behind a length prefix of `prefix` bytes.
fn u16_list(b: &[u8], prefix: usize) -> Vec<u16> {
    let n = if prefix == 1 {
        usize::from(b[0])
    } else {
        usize::from(u16_at(b, 0))
    };
    assert_eq!(n + prefix, b.len());
    (0..n / 2).map(|k| u16_at(b, prefix + 2 * k)).collect()
}

/// Our client's first flight, as the server would receive it.
fn capture_client_hello(cfg: Arc<ClientConfig>) -> Vec<u8> {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let client = thread::spawn(move || {
        TlsTransport::connect_with(
            Duplex::tcp(TcpStream::connect(addr).unwrap()).unwrap(),
            cfg,
            PeerKind::Tls,
            Instant::now() + TIMEOUT,
            ConnPolicy::default(),
        )
        .map(drop)
    });
    let (mut sock, _) = listener.accept().unwrap();
    let mut head = [0u8; 5];
    sock.read_exact(&mut head).unwrap();
    let mut rec = head.to_vec();
    rec.resize(5 + usize::from(u16_at(&head, 3)), 0);
    sock.read_exact(&mut rec[5..]).unwrap();
    drop(sock);
    assert!(client.join().unwrap().is_err());
    rec
}

#[test]
fn client_hello_offers_exactly_the_profile() {
    let daemon = identity();
    let cfg = client_config(identity(), PinnedKeys::One(daemon.public())).unwrap();
    // Twice with one configuration: the second ClientHello offers no
    // resumption either.
    for _ in 0..2 {
        let rec = capture_client_hello(cfg.clone());
        assert!(rec.len() - 5 <= TlsProfile::CLIENT_HELLO_MAX);
        let (suites, exts) = parse_client_hello(&rec);
        // The two suites, nothing else (no renegotiation SCSV either: no
        // TLS 1.2 offered).
        assert_eq!(suites, [0x1302, 0x1303]);
        // supported_versions: TLS 1.3 only.
        assert_eq!(u16_list(ext(&exts, 43).unwrap(), 1), [0x0304]);
        // supported_groups: X25519MLKEM768 only, and one key share of it
        // (1184-byte ML-KEM key + 32-byte X25519 key).
        assert_eq!(u16_list(ext(&exts, 10).unwrap(), 2), [0x11EC]);
        let ks = ext(&exts, 51).unwrap();
        assert_eq!(usize::from(u16_at(ks, 0)) + 2, ks.len());
        assert_eq!(u16_at(ks, 2), 0x11EC);
        assert_eq!(usize::from(u16_at(ks, 4)), 1216);
        assert_eq!(ks.len(), 2 + 4 + 1216, "one key share only");
        // signature_algorithms: ecdsa_secp256r1_sha256 only; none for
        // certificates.
        assert_eq!(u16_list(ext(&exts, 13).unwrap(), 2), [0x0403]);
        assert!(ext(&exts, 50).is_none());
        // client_certificate_type and server_certificate_type: RawPublicKey
        // (2) only.
        assert_eq!(ext(&exts, 19), Some(&[1u8, 2][..]));
        assert_eq!(ext(&exts, 20), Some(&[1u8, 2][..]));
        // ALPN: the one protocol.
        let alpn = ext(&exts, 16).unwrap();
        let mut want = vec![0, 0, TlsProfile::ALPN.len() as u8];
        want.extend_from_slice(TlsProfile::ALPN.as_bytes());
        want[1] = (want.len() - 2) as u8;
        assert_eq!(alpn, want.as_slice());
        // SNI: the constant host name.
        let sni = ext(&exts, 0).unwrap();
        assert_eq!(sni[2], 0, "host_name");
        assert_eq!(&sni[5..], TlsProfile::SNI.as_bytes());
        // No early data, no PSK, no TLS 1.2 tickets.
        for none in [42, 41, 35] {
            assert!(ext(&exts, none).is_none(), "extension {none} offered");
        }
    }
}

/// A TLS 1.2 ClientHello (no supported_versions): ECDHE-ECDSA-AES128-GCM,
/// X25519, `ecdsa_secp256r1_sha256`.
fn tls12_client_hello() -> Vec<u8> {
    let mut ch = vec![0x03, 0x03];
    ch.extend([7u8; 32]);
    ch.push(0); // session id
    ch.extend([0, 2, 0xC0, 0x2B]); // cipher suites
    ch.extend([1, 0]); // compression
    let mut exts = Vec::new();
    exts.extend([0, 10, 0, 4, 0, 2, 0, 0x1D]); // supported_groups: x25519
    exts.extend([0, 11, 0, 2, 1, 0]); // ec_point_formats
    exts.extend([0, 13, 0, 4, 0, 2, 4, 3]); // signature_algorithms
    ch.extend((exts.len() as u16).to_be_bytes());
    ch.extend(exts);
    let mut hs = vec![1, 0];
    hs.extend((ch.len() as u16).to_be_bytes());
    hs.extend(ch);
    let mut rec = vec![22, 3, 1];
    rec.extend((hs.len() as u16).to_be_bytes());
    rec.extend(hs);
    rec
}

#[test]
fn a_tls12_client_hello_gets_an_alert() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let cfg = server_config(identity()).unwrap();
    let srv = thread::spawn(move || {
        let (sock, _) = listener.accept().unwrap();
        TlsTransport::accept_with(
            Duplex::tcp(sock).unwrap(),
            cfg,
            PeerKind::Tls,
            Instant::now() + TIMEOUT,
            ConnPolicy::default(),
        )
        .map(drop)
    });
    let mut sock = TcpStream::connect(addr).unwrap();
    sock.set_read_timeout(Some(TIMEOUT)).unwrap();
    sock.write_all(&tls12_client_hello()).unwrap();
    let mut answer = Vec::new();
    let _ = sock.read_to_end(&mut answer);
    // An alert record (protocol_version), never a ServerHello.
    assert!(!answer.is_empty());
    assert_eq!(answer[0], 21, "{answer:?}");
    assert_eq!(answer[answer.len() - 1], 70, "protocol_version");
    let err = srv.join().unwrap().unwrap_err();
    assert!(matches!(err, TlsError::Handshake(_)), "{err:?}");
}

#[test]
fn the_server_negotiates_only_the_profile_with_a_permissive_client() {
    let daemon = identity();
    let device = identity();
    let raw = RawClient::permissive(device.clone());
    let verifier = raw.verifier.clone();
    let (c, s) = raw_client_vs_our_server(
        raw.config(),
        TlsProfile::SNI,
        server_config(daemon.clone()).unwrap(),
    );
    let c = c.unwrap();
    let s = s.unwrap();
    assert_eq!(c.version, Some(ProtocolVersion::TLSv1_3));
    assert_eq!(s.version, ProtocolVersion::TLSv1_3);
    // Server preference: AES-256-GCM, though the client listed AES-128
    // first.
    assert_eq!(c.suite, Some(CipherSuite::TLS13_AES_256_GCM_SHA384));
    assert_eq!(s.suite, CipherSuite::TLS13_AES_256_GCM_SHA384);
    assert_eq!(c.group, Some(NamedGroup::X25519MLKEM768));
    assert_eq!(s.group, NamedGroup::X25519MLKEM768);
    assert_eq!(c.alpn.as_deref(), Some(TlsProfile::ALPN.as_bytes()));
    assert_eq!(s.alpn, TlsProfile::ALPN.as_bytes());
    assert_eq!(s.sni.as_deref(), Some(TlsProfile::SNI));
    // Raw public keys both ways.
    assert_eq!(c.peer, Some(spki(&daemon.public())));
    assert_eq!(s.peer_key, device.public());
    // The server signed with the one scheme, offered four.
    assert_eq!(
        *verifier.signed_with.lock().unwrap(),
        Some(SignatureScheme::ECDSA_NISTP256_SHA256)
    );
    assert_eq!(c.kind, Some(HandshakeKind::Full));
    assert_eq!(s.handshake, HandshakeKind::Full);
}

#[test]
fn the_server_accepts_chacha20_poly1305() {
    let device = identity();
    let mut raw = RawClient::permissive(device);
    raw.provider.cipher_suites = vec![aws_lc_rs::cipher_suite::TLS13_CHACHA20_POLY1305_SHA256];
    let (c, s) = raw_client_vs_our_server(
        raw.config(),
        TlsProfile::SNI,
        server_config(identity()).unwrap(),
    );
    assert_eq!(
        c.unwrap().suite,
        Some(CipherSuite::TLS13_CHACHA20_POLY1305_SHA256)
    );
    assert_eq!(
        s.unwrap().suite,
        CipherSuite::TLS13_CHACHA20_POLY1305_SHA256
    );
}

#[test]
fn the_server_refuses_clients_outside_the_profile() {
    type Change = fn(&mut RawClient);
    // (what, the client's change, the server's error)
    let cases: [(&str, Change, &str); 10] = [
        (
            "X25519 only",
            |r| r.provider.kx_groups = vec![aws_lc_rs::kx_group::X25519],
            "NoKxGroupsInCommon",
        ),
        (
            "P-256 ECDHE only",
            |r| r.provider.kx_groups = vec![aws_lc_rs::kx_group::SECP256R1],
            "NoKxGroupsInCommon",
        ),
        (
            "AES-128-GCM only",
            |r| r.provider.cipher_suites = vec![aws_lc_rs::cipher_suite::TLS13_AES_128_GCM_SHA256],
            "NoCipherSuitesInCommon",
        ),
        (
            "no ecdsa_secp256r1_sha256 for the server",
            |r| {
                r.verifier = AnyRpk::new(
                    vec![
                        SignatureScheme::ED25519,
                        SignatureScheme::ECDSA_NISTP384_SHA384,
                    ],
                    true,
                );
            },
            "NoSignatureSchemesInCommon",
        ),
        (
            "no client certificate",
            |r| r.cert = None,
            "IncorrectCertificateTypeExtension",
        ),
        // The client cannot sign with a scheme the server offers, so it
        // sends an empty Certificate.
        (
            "an Ed25519 client key",
            |r| r.cert = Some(ed25519_key()),
            "no certificates",
        ),
        (
            "a client key without raw public key negotiation",
            |r| {
                r.rpk_cert = false;
                r.verifier = AnyRpk::new(all_schemes(), false);
            },
            "IncorrectCertificateTypeExtension",
        ),
        (
            "another ALPN",
            |r| r.alpn = vec![b"h2".to_vec()],
            "any known protocol",
        ),
        ("no ALPN", |r| r.alpn = Vec::new(), "ALPN"),
        ("another SNI", |r| r.sni = "example.invalid", "SNI"),
    ];
    for (what, change, why) in cases {
        let mut raw = RawClient::permissive(identity());
        change(&mut raw);
        let (_, s) =
            raw_client_vs_our_server(raw.config(), raw.sni, server_config(identity()).unwrap());
        let err = s.expect_err(what).to_string();
        assert!(err.contains(why), "{what}: {err}");
    }
}

#[test]
fn no_tickets_no_resumption_no_early_data_from_our_server() {
    let cfg = server_config(identity()).unwrap();
    assert_eq!(cfg.max_early_data_size, 0);
    assert_eq!(cfg.send_tls13_tickets, 0);
    assert!(!cfg.send_half_rtt_data);
    // A client that keeps tickets and would send early data, twice.
    let mut raw = RawClient::permissive(identity());
    raw.resumption = true;
    let client = raw.config();
    for _ in 0..2 {
        let (c, s) = raw_client_vs_our_server(client.clone(), TlsProfile::SNI, cfg.clone());
        let c = c.unwrap();
        assert_eq!(c.tickets, 0);
        assert_eq!(c.kind, Some(HandshakeKind::Full));
        assert!(!c.early_data_accepted);
        assert_eq!(s.unwrap().handshake, HandshakeKind::Full);
    }
}

#[test]
fn our_client_keeps_no_tickets_and_never_resumes() {
    let daemon = identity();
    // Our own server configuration, changed to issue tickets, keep sessions
    // and accept early data.
    let mut generous = (*server_config(daemon.clone()).unwrap()).clone();
    generous.send_tls13_tickets = 4;
    generous.session_storage = ServerSessionMemoryCache::new(64);
    generous.max_early_data_size = 16 << 10;
    let generous = Arc::new(generous);
    let client = client_config(identity(), PinnedKeys::One(daemon.public())).unwrap();
    assert!(!client.enable_early_data);
    for _ in 0..2 {
        let (c, s) = our_client_vs_raw_server(client.clone(), generous.clone());
        assert_eq!(c.unwrap().handshake, HandshakeKind::Full);
        assert_eq!(s, Some(HandshakeKind::Full));
    }
}

#[test]
fn our_client_refuses_servers_outside_the_profile() {
    let daemon = identity();
    let p256 = certified(daemon.clone());
    // The control: a permissive raw server with the pinned P-256 key.
    let client = client_config(identity(), PinnedKeys::One(daemon.public())).unwrap();
    let (ok, _) = our_client_vs_raw_server(
        client.clone(),
        Arc::new(raw_server(permissive_provider(), p256.clone(), true)),
    );
    assert_eq!(ok.unwrap().group, NamedGroup::X25519MLKEM768);

    let mut x25519 = permissive_provider();
    x25519.kx_groups = vec![aws_lc_rs::kx_group::X25519];
    let mut aes128 = permissive_provider();
    aes128.cipher_suites = vec![aws_lc_rs::cipher_suite::TLS13_AES_128_GCM_SHA256];
    // (what, the server, our client's error)
    let cases = [
        (
            "X25519 only",
            raw_server(x25519, p256.clone(), true),
            "HandshakeFailure",
        ),
        (
            "AES-128-GCM only",
            raw_server(aes128, p256.clone(), true),
            "HandshakeFailure",
        ),
        (
            "no ALPN",
            raw_server(permissive_provider(), p256.clone(), false),
            "ALPN",
        ),
        // The server cannot sign with the one scheme we offer.
        (
            "an Ed25519 server key",
            raw_server(permissive_provider(), ed25519_key(), true),
            "HandshakeFailure",
        ),
    ];
    for (what, server, why) in cases {
        let (c, _) = our_client_vs_raw_server(client.clone(), Arc::new(server));
        let err = c.expect_err(what).to_string();
        assert!(err.contains(why), "{what}: {err}");
    }
}

/// J2: the pairing URI's key-id pin (7.2) accepts exactly the keys with
/// that id; the short form's learning pin (7.6) accepts any P-256 raw key
/// and nothing else.
#[test]
fn the_key_id_and_learning_pins() {
    let daemon = identity().public();
    let other = identity().public();
    let now = UnixTime::now();
    let name = ServerName::try_from(TlsProfile::SNI).unwrap();
    let by_id = crate::config::PinnedServer::new(&PinnedKeys::KeyId(daemon.key_id()));
    let learn = crate::config::PinnedServer::new(&PinnedKeys::Learn);
    let good = CertificateDer::from(spki(&daemon));
    let wrong = CertificateDer::from(spki(&other));
    assert!(
        by_id
            .verify_server_cert(&good, &[], &name, &[], now)
            .is_ok()
    );
    let e = by_id
        .verify_server_cert(&wrong, &[], &name, &[], now)
        .unwrap_err();
    assert_eq!(
        crate::config::key_mismatch(&e),
        Some((daemon.key_id(), Some(other.key_id())))
    );
    for k in [&good, &wrong] {
        assert!(learn.verify_server_cert(k, &[], &name, &[], now).is_ok());
        // Never a chain.
        assert!(
            learn
                .verify_server_cert(k, std::slice::from_ref(k), &name, &[], now)
                .is_err()
        );
    }
    let ed = ed25519_key().cert[0].clone();
    assert!(learn.verify_server_cert(&ed, &[], &name, &[], now).is_err());
    assert!(by_id.verify_server_cert(&ed, &[], &name, &[], now).is_err());
}

#[test]
fn the_verifiers_take_only_p256_raw_public_keys() {
    let daemon = identity().public();
    let ed = ed25519_key().cert[0].clone();
    let mut other_curve = spki(&daemon);
    other_curve[20] ^= 1; // the curve OID
    let now = UnixTime::now();
    let name = ServerName::try_from(TlsProfile::SNI).unwrap();
    let pinned = crate::config::PinnedServer::new(&PinnedKeys::One(daemon.clone()));
    let registry = crate::config::Registry;
    for bad in [ed.as_ref().to_vec(), other_curve] {
        let cert = CertificateDer::from(bad);
        let e = pinned
            .verify_server_cert(&cert, &[], &name, &[], now)
            .unwrap_err();
        assert_eq!(
            crate::config::key_mismatch(&e),
            Some((daemon.key_id(), None))
        );
        assert!(registry.verify_client_cert(&cert, &[], now).is_err());
    }
    let good = CertificateDer::from(spki(&daemon));
    assert!(registry.verify_client_cert(&good, &[], now).is_ok());
    assert!(
        pinned
            .verify_server_cert(&good, &[], &name, &[], now)
            .is_ok()
    );
    // A chain is not a raw public key.
    let chain = std::slice::from_ref(&good);
    assert!(registry.verify_client_cert(&good, chain, now).is_err());
    assert!(
        pinned
            .verify_server_cert(&good, chain, &name, &[], now)
            .is_err()
    );
    assert_eq!(
        ServerCertVerifier::supported_verify_schemes(&pinned),
        [TlsProfile::SIGNATURE_SCHEME]
    );
    assert_eq!(
        ClientCertVerifier::supported_verify_schemes(&registry),
        [TlsProfile::SIGNATURE_SCHEME]
    );
    assert!(ServerCertVerifier::requires_raw_public_keys(&pinned));
    assert!(ClientCertVerifier::requires_raw_public_keys(&registry));
    assert!(registry.offer_client_auth() && registry.client_auth_mandatory());
}

#[test]
fn the_configurations_restrict_the_provider() {
    let c = client_config(identity(), PinnedKeys::One(identity().public())).unwrap();
    let s = server_config(identity()).unwrap();
    for p in [c.crypto_provider(), s.crypto_provider()] {
        assert!(
            p.cipher_suites
                .iter()
                .map(|s| s.suite())
                .eq(TlsProfile::CIPHER_SUITES)
        );
        assert!(p.kx_groups.iter().map(|g| g.name()).eq([TlsProfile::GROUP]));
        let schemes: Vec<_> = p
            .signature_verification_algorithms
            .mapping
            .iter()
            .map(|(s, _)| *s)
            .collect();
        assert_eq!(schemes, [TlsProfile::SIGNATURE_SCHEME]);
        assert!(!p.signature_verification_algorithms.all.is_empty());
    }
    assert!(!c.enable_early_data);
    assert!(!c.enable_secret_extraction);
    assert!(!s.enable_secret_extraction);
    assert!(!c.key_log.will_log("CLIENT_RANDOM"));
    assert!(!s.key_log.will_log("CLIENT_RANDOM"));
    assert_eq!(c.alpn_protocols, [TlsProfile::ALPN.as_bytes()]);
    assert_eq!(s.alpn_protocols, [TlsProfile::ALPN.as_bytes()]);
    assert!(c.enable_sni);
    assert!(s.ignore_client_order);
}

#[test]
fn debug_output_names_no_key_material() {
    let daemon = identity();
    let device = identity();
    let c = client_config(device.clone(), PinnedKeys::One(daemon.public())).unwrap();
    let s = server_config(daemon.clone()).unwrap();
    let text = format!("{c:?} {s:?}");
    for id in [&daemon, &device] {
        let pkcs8 = id.pkcs8();
        // The private scalar follows the first OCTET STRING of 32 bytes.
        let at = pkcs8.windows(2).position(|w| w == [0x04, 0x20]).unwrap() + 2;
        let scalar = &pkcs8[at..at + 32];
        let hex: String = scalar.iter().map(|b| format!("{b:02x}")).collect();
        let dec = format!("{:?}", &scalar[..6]);
        assert!(!text.contains(&hex));
        assert!(!text.contains(dec.trim_end_matches(']')));
    }
}
