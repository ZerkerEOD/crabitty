//! WP-0's RPK spike (`docs/specs/supporter-services.md` 5.1, the
//! "Unverified" item; 27.3 row 0): two rustls 0.23.46 endpoints with the
//! aws-lc-rs provider complete a mutual RFC 7250 raw-public-key TLS 1.3
//! handshake over loopback TCP with exactly the parameters of 5.1:
//!
//! - TLS 1.3 only (rustls built without `tls12`); cipher suites
//!   `TLS_AES_256_GCM_SHA384` and `TLS_CHACHA20_POLY1305_SHA256`;
//! - key exchange group X25519MLKEM768 only;
//! - signature scheme `ecdsa_secp256r1_sha256` only;
//! - raw public keys for server and client, client authentication
//!   mandatory;
//! - no early data (`max_early_data_size = 0`), no tickets
//!   (`send_tls13_tickets = 0`, no resumption store on the client);
//! - ALPN `TLS_ALPN`, SNI the constant `TLS_SNI`;
//! - the private keys are `hermitty_crypto::Identity` behind the
//!   `KeySigner` seam (fixed `r ‖ s` signatures re-encoded as DER for TLS).
//!
//! It also checks that both ends derive the same exporter value and that a
//! client pinning another daemon key fails the handshake. The building
//! blocks here (the signer adapter, the SPKI encoding, the two verifiers)
//! are the spike's; WP-TLS owns their product form in `src/`.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;

use hermitty_crypto::{Identity, KeySigner, PublicKey, context};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{
    CryptoProvider, WebPkiSupportedAlgorithms, aws_lc_rs, verify_tls13_signature_with_raw_key,
};
use rustls::pki_types::{CertificateDer, ServerName, SubjectPublicKeyInfoDer, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::sign::{CertifiedKey, Signer, SigningKey};
use rustls::{
    CipherSuite, ClientConfig, ClientConnection, DigitallySignedStruct, DistinguishedName, Error,
    NamedGroup, ProtocolVersion, ServerConfig, ServerConnection, SignatureAlgorithm,
    SignatureScheme, StreamOwned,
};

/// DER of a P-256 SubjectPublicKeyInfo up to the point (RFC 5480):
/// SEQUENCE { SEQUENCE { id-ecPublicKey, prime256v1 }, BIT STRING (0 unused
/// bits) }, followed by the 65-byte SEC1 point.
const SPKI_P256_PREFIX: [u8; 26] = [
    0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a,
    0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00,
];

fn spki(k: &PublicKey) -> Vec<u8> {
    let mut v = SPKI_P256_PREFIX.to_vec();
    v.extend_from_slice(&k.sec1());
    v
}

/// The P-256 key in an SPKI, or `None` for anything else.
fn key_of_spki(der: &[u8]) -> Option<PublicKey> {
    let point = der.strip_prefix(&SPKI_P256_PREFIX[..])?;
    PublicKey::from_sec1(point).ok()
}

fn der_integer(out: &mut Vec<u8>, x: &[u8]) {
    let first = x.iter().position(|&b| b != 0).unwrap_or(x.len() - 1);
    let x = &x[first..];
    let pad = x[0] & 0x80 != 0;
    out.push(0x02);
    out.push(u8::try_from(x.len() + usize::from(pad)).unwrap());
    if pad {
        out.push(0);
    }
    out.extend_from_slice(x);
}

/// A fixed `r ‖ s` ECDSA signature as the DER `Ecdsa-Sig-Value` TLS uses.
fn fixed_to_der(sig: &[u8; 64]) -> Vec<u8> {
    let mut body = Vec::with_capacity(72);
    der_integer(&mut body, &sig[..32]);
    der_integer(&mut body, &sig[32..]);
    let mut out = vec![0x30, u8::try_from(body.len()).unwrap()];
    out.extend(body);
    out
}

struct RpkKey {
    signer: Arc<dyn KeySigner>,
    spki: Vec<u8>,
}

impl std::fmt::Debug for RpkKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RpkKey")
    }
}

impl SigningKey for RpkKey {
    fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn Signer>> {
        offered
            .contains(&SignatureScheme::ECDSA_NISTP256_SHA256)
            .then(|| Box::new(RpkSigner(Arc::clone(&self.signer))) as Box<dyn Signer>)
    }

    fn public_key(&self) -> Option<SubjectPublicKeyInfoDer<'_>> {
        Some(SubjectPublicKeyInfoDer::from(self.spki.as_slice()))
    }

    fn algorithm(&self) -> SignatureAlgorithm {
        SignatureAlgorithm::ECDSA
    }
}

struct RpkSigner(Arc<dyn KeySigner>);

impl std::fmt::Debug for RpkSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RpkSigner")
    }
}

impl Signer for RpkSigner {
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, Error> {
        self.0
            .sign(message)
            .map(|s| fixed_to_der(&s))
            .map_err(|_| Error::General("signing failed".into()))
    }

    fn scheme(&self) -> SignatureScheme {
        SignatureScheme::ECDSA_NISTP256_SHA256
    }
}

fn certified(signer: Arc<dyn KeySigner>) -> Arc<CertifiedKey> {
    let spki = spki(&signer.public());
    let cert = CertificateDer::from(spki.clone());
    Arc::new(CertifiedKey::new(
        vec![cert],
        Arc::new(RpkKey { signer, spki }),
    ))
}

fn verify13(
    algs: &WebPkiSupportedAlgorithms,
    message: &[u8],
    cert: &CertificateDer<'_>,
    dss: &DigitallySignedStruct,
) -> Result<HandshakeSignatureValid, Error> {
    if dss.scheme != SignatureScheme::ECDSA_NISTP256_SHA256 || key_of_spki(cert).is_none() {
        return Err(Error::General(
            "only ecdsa_secp256r1_sha256 over P-256".into(),
        ));
    }
    verify_tls13_signature_with_raw_key(
        message,
        &SubjectPublicKeyInfoDer::from(cert.as_ref()),
        dss,
        algs,
    )
}

/// The client's verifier: exactly the pinned daemon key.
#[derive(Debug)]
struct PinnedServer {
    pinned: Vec<u8>,
    algs: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for PinnedServer {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        if intermediates.is_empty() && end_entity.as_ref() == self.pinned.as_slice() {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(Error::General("daemon key changed".into()))
        }
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(Error::General("TLS 1.2 refused".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify13(&self.algs, message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ECDSA_NISTP256_SHA256]
    }

    fn requires_raw_public_keys(&self) -> bool {
        true
    }
}

/// The daemon's verifier: any valid P-256 key, learned here and looked up
/// in the registry after the handshake (spec 5.1).
#[derive(Debug)]
struct AnyP256Client {
    algs: WebPkiSupportedAlgorithms,
}

impl ClientCertVerifier for AnyP256Client {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        if intermediates.is_empty() && key_of_spki(end_entity).is_some() {
            Ok(ClientCertVerified::assertion())
        } else {
            Err(Error::General("not a P-256 raw public key".into()))
        }
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(Error::General("TLS 1.2 refused".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify13(&self.algs, message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ECDSA_NISTP256_SHA256]
    }

    fn requires_raw_public_keys(&self) -> bool {
        true
    }
}

fn provider() -> Arc<CryptoProvider> {
    let mut p = aws_lc_rs::default_provider();
    p.cipher_suites = vec![
        aws_lc_rs::cipher_suite::TLS13_AES_256_GCM_SHA384,
        aws_lc_rs::cipher_suite::TLS13_CHACHA20_POLY1305_SHA256,
    ];
    p.kx_groups = vec![aws_lc_rs::kx_group::X25519MLKEM768];
    Arc::new(p)
}

fn server_config(daemon: Arc<dyn KeySigner>) -> Arc<ServerConfig> {
    let p = provider();
    let algs = p.signature_verification_algorithms;
    let mut c = ServerConfig::builder_with_provider(p)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_client_cert_verifier(Arc::new(AnyP256Client { algs }))
        .with_cert_resolver(Arc::new(
            rustls::server::AlwaysResolvesServerRawPublicKeys::new(certified(daemon)),
        ));
    c.alpn_protocols = vec![hermitty_brand::TLS_ALPN.as_bytes().to_vec()];
    c.max_early_data_size = 0;
    c.send_tls13_tickets = 0;
    c.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
    Arc::new(c)
}

fn client_config(device: Arc<dyn KeySigner>, daemon: &PublicKey) -> Arc<ClientConfig> {
    let p = provider();
    let algs = p.signature_verification_algorithms;
    let mut c = ClientConfig::builder_with_provider(p)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedServer {
            pinned: spki(daemon),
            algs,
        }))
        .with_client_cert_resolver(Arc::new(
            rustls::client::AlwaysResolvesClientRawPublicKeys::new(certified(device)),
        ));
    c.alpn_protocols = vec![hermitty_brand::TLS_ALPN.as_bytes().to_vec()];
    c.resumption = rustls::client::Resumption::disabled();
    c.enable_early_data = false;
    Arc::new(c)
}

/// What one end saw after its handshake.
#[derive(Debug, PartialEq, Eq)]
struct Seen {
    version: Option<ProtocolVersion>,
    suite: Option<CipherSuite>,
    group: Option<NamedGroup>,
    alpn: Option<Vec<u8>>,
    peer: Option<Vec<u8>>,
    exporter: [u8; 32],
}

fn seen(c: &rustls::CommonState, exp: [u8; 32]) -> Seen {
    Seen {
        version: c.protocol_version(),
        suite: c.negotiated_cipher_suite().map(|s| s.suite()),
        group: c.negotiated_key_exchange_group().map(|g| g.name()),
        alpn: c.alpn_protocol().map(<[u8]>::to_vec),
        peer: c
            .peer_certificates()
            .and_then(|p| p.first())
            .map(|d| d.as_ref().to_vec()),
        exporter: exp,
    }
}

fn exporter_label() -> Vec<u8> {
    context::ctx(context::exporter::PAIR)
}

/// Runs a handshake between a daemon and a device over loopback TCP, then
/// one round trip of application data. Returns what each end saw, or the
/// client's handshake error.
fn run(
    daemon: Arc<dyn KeySigner>,
    device: Arc<dyn KeySigner>,
    pin: &PublicKey,
) -> Result<(Seen, Seen, Option<String>), String> {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let scfg = server_config(daemon);
    let server = thread::spawn(move || -> Result<(Seen, Option<String>), String> {
        let (sock, _) = listener.accept().map_err(|e| e.to_string())?;
        let mut tls = StreamOwned::new(ServerConnection::new(scfg).unwrap(), sock);
        while tls.conn.is_handshaking() {
            tls.conn
                .complete_io(&mut tls.sock)
                .map_err(|e| e.to_string())?;
        }
        let mut exp = [0u8; 32];
        tls.conn
            .export_keying_material(&mut exp, &exporter_label(), None)
            .map_err(|e| e.to_string())?;
        let sni = tls.conn.server_name().map(str::to_owned);
        let mut ping = [0u8; 5];
        tls.read_exact(&mut ping).map_err(|e| e.to_string())?;
        assert_eq!(&ping, b"ping!");
        tls.write_all(b"pong!").map_err(|e| e.to_string())?;
        tls.flush().map_err(|e| e.to_string())?;
        Ok((seen(&tls.conn, exp), sni))
    });
    let ccfg = client_config(device, pin);
    let name = ServerName::try_from(hermitty_brand::TLS_SNI).unwrap();
    let sock = TcpStream::connect(addr).unwrap();
    let mut tls = StreamOwned::new(ClientConnection::new(ccfg, name).unwrap(), sock);
    let client = (|| -> Result<Seen, String> {
        while tls.conn.is_handshaking() {
            tls.conn
                .complete_io(&mut tls.sock)
                .map_err(|e| e.to_string())?;
        }
        tls.write_all(b"ping!").map_err(|e| e.to_string())?;
        let mut pong = [0u8; 5];
        tls.read_exact(&mut pong).map_err(|e| e.to_string())?;
        assert_eq!(&pong, b"pong!");
        let mut exp = [0u8; 32];
        tls.conn
            .export_keying_material(&mut exp, &exporter_label(), None)
            .map_err(|e| e.to_string())?;
        Ok(seen(&tls.conn, exp))
    })();
    drop(tls);
    let srv = server.join().unwrap();
    let c = client?;
    let (s, sni) = srv?;
    Ok((c, s, sni))
}

#[test]
fn mutual_raw_public_key_tls13_handshake_with_the_section_5_profile() {
    let daemon = Arc::new(Identity::generate().unwrap());
    let device = Arc::new(Identity::generate().unwrap());
    let daemon_pub = daemon.public();
    let device_pub = device.public();
    let (c, s, sni) = run(daemon, device, &daemon_pub).expect("handshake");

    for end in [&c, &s] {
        assert_eq!(end.version, Some(ProtocolVersion::TLSv1_3));
        assert!(matches!(
            end.suite,
            Some(
                CipherSuite::TLS13_AES_256_GCM_SHA384 | CipherSuite::TLS13_CHACHA20_POLY1305_SHA256
            )
        ));
        assert_eq!(end.group, Some(NamedGroup::X25519MLKEM768));
        assert_eq!(
            end.alpn.as_deref(),
            Some(hermitty_brand::TLS_ALPN.as_bytes())
        );
    }
    // Raw public keys both ways: each end holds the other's SPKI, not a
    // certificate.
    assert_eq!(c.peer, Some(spki(&daemon_pub)));
    assert_eq!(s.peer, Some(spki(&device_pub)));
    assert_eq!(
        key_of_spki(s.peer.as_deref().unwrap()).unwrap().key_id(),
        device_pub.key_id()
    );
    // Same exporter on both ends; the constant SNI arrived.
    assert_eq!(c.exporter, s.exporter);
    assert_ne!(c.exporter, [0; 32]);
    assert_eq!(sni.as_deref(), Some(hermitty_brand::TLS_SNI));
}

#[test]
fn a_client_pinning_another_daemon_key_fails_the_handshake() {
    let daemon = Arc::new(Identity::generate().unwrap());
    let device = Arc::new(Identity::generate().unwrap());
    let other = Identity::generate().unwrap().public();
    let err = run(daemon, device, &other).expect_err("must fail");
    assert!(err.contains("daemon key changed"), "{err}");
}

#[test]
fn the_der_re_encoding_of_fixed_signatures_is_minimal() {
    let mut sig = [0u8; 64];
    sig[31] = 1; // r = 1
    sig[32] = 0x80; // s has its top bit set: needs a 0x00 pad
    let der = fixed_to_der(&sig);
    assert_eq!(&der[..5], &[0x30, 3 + 35, 0x02, 0x01, 0x01]);
    assert_eq!(&der[5..8], &[0x02, 0x21, 0x00]);
    assert_eq!(der.len(), 2 + 3 + 35);
}
