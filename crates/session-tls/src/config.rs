//! The client and server configurations and the verifiers of spec 5.1
//! (`PinnedServer`, `Registry`).
//!
//! A workspace build turns on rustls's `tls12` and `ring` features through
//! other crates (ADR 0131, "WP-0 outcomes"), so nothing here relies on a
//! compile-time absence: the provider is aws-lc-rs with exactly the two
//! suites, the one group and the one signature algorithm of 5.1; the
//! protocol versions are TLS 1.3 alone; and both verifiers refuse every
//! other signature scheme and every key that is not a P-256 raw public key.

use std::sync::{Arc, OnceLock};

use crabitty_crypto::{KeyId, KeySigner, PublicKey};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{
    CryptoProvider, WebPkiSupportedAlgorithms, aws_lc_rs, verify_tls13_signature_with_raw_key,
};
use rustls::pki_types::{CertificateDer, ServerName, SubjectPublicKeyInfoDer, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, DistinguishedName, OtherError,
    ServerConfig, SignatureScheme,
};

use crate::rpk::{certified, key_of_spki, spki};
use crate::{PinnedKeys, TlsError, TlsProfile};

/// The signature verification algorithms of 5.1: `ecdsa_secp256r1_sha256`
/// over P-256 keys only (aws-lc-rs maps the scheme to P-384 and P-521 keys
/// too), taken from the aws-lc-rs provider and made `'static` once.
fn verify_algs() -> WebPkiSupportedAlgorithms {
    static ALGS: OnceLock<WebPkiSupportedAlgorithms> = OnceLock::new();
    *ALGS.get_or_init(|| {
        let all = aws_lc_rs::default_provider().signature_verification_algorithms;
        let p256 = |a: &&'static dyn rustls::pki_types::SignatureVerificationAlgorithm| {
            a.public_key_alg_id() == rustls::pki_types::alg_id::ECDSA_P256
        };
        let mapping: Vec<_> = all
            .mapping
            .iter()
            .filter(|(s, _)| *s == TlsProfile::SIGNATURE_SCHEME)
            .map(|(s, algs)| {
                let only: Vec<_> = algs.iter().copied().filter(p256).collect();
                let only: &'static [_] = Box::leak(only.into_boxed_slice());
                (*s, only)
            })
            .collect();
        let used: Vec<_> = mapping
            .iter()
            .flat_map(|(_, a)| a.iter().copied())
            .collect();
        WebPkiSupportedAlgorithms {
            all: Box::leak(used.into_boxed_slice()),
            mapping: Box::leak(mapping.into_boxed_slice()),
        }
    })
}

/// The aws-lc-rs provider restricted to 5.1: the two suites in preference
/// order, X25519MLKEM768 alone, `ecdsa_secp256r1_sha256` alone.
pub(crate) fn provider() -> Arc<CryptoProvider> {
    let mut p = aws_lc_rs::default_provider();
    p.cipher_suites = vec![
        aws_lc_rs::cipher_suite::TLS13_AES_256_GCM_SHA384,
        aws_lc_rs::cipher_suite::TLS13_CHACHA20_POLY1305_SHA256,
    ];
    p.kx_groups = vec![aws_lc_rs::kx_group::X25519MLKEM768];
    p.signature_verification_algorithms = verify_algs();
    debug_assert!(
        p.cipher_suites
            .iter()
            .map(|s| s.suite())
            .eq(TlsProfile::CIPHER_SUITES)
    );
    debug_assert!(p.kx_groups.iter().map(|g| g.name()).eq([TlsProfile::GROUP]));
    Arc::new(p)
}

/// The one check both verifiers make on a CertificateVerify: the scheme of
/// 5.1 over a P-256 raw public key, verified by aws-lc-rs.
fn verify13(
    message: &[u8],
    cert: &CertificateDer<'_>,
    dss: &DigitallySignedStruct,
) -> Result<HandshakeSignatureValid, rustls::Error> {
    if dss.scheme != TlsProfile::SIGNATURE_SCHEME || key_of_spki(cert).is_none() {
        return Err(rustls::Error::PeerIncompatible(
            rustls::PeerIncompatible::NoSignatureSchemesInCommon,
        ));
    }
    verify_tls13_signature_with_raw_key(
        message,
        &SubjectPublicKeyInfoDer::from(cert.as_ref()),
        dss,
        &verify_algs(),
    )
}

/// The daemon presented a key other than the pinned one(s). Carried out of
/// rustls inside `CertificateError::Other` so the handshake can answer
/// [`TlsError::KeyChanged`].
#[derive(Debug)]
pub(crate) struct KeyMismatch {
    pub(crate) pinned: KeyId,
    pub(crate) presented: Option<KeyId>,
}

impl std::fmt::Display for KeyMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("daemon key changed")
    }
}

impl std::error::Error for KeyMismatch {}

/// The client's verifier (5.1): exactly the pinned daemon key, or during an
/// announced rotation the current or the next key (7.7). Anything else is
/// "daemon key changed", never auto-accepted.
#[derive(Debug)]
pub(crate) struct PinnedServer {
    /// The current key (named in [`TlsError::KeyChanged`]).
    current: KeyId,
    /// The SPKIs accepted.
    accepted: Vec<Vec<u8>>,
    /// Key ids accepted (the pairing URI's pin, 7.2).
    ids: Vec<KeyId>,
    /// Any valid P-256 key (the short form's first step, 7.6).
    any: bool,
}

impl PinnedServer {
    pub(crate) fn new(daemon: &PinnedKeys) -> Self {
        match daemon {
            PinnedKeys::One(k) => Self {
                current: k.key_id(),
                accepted: vec![spki(k)],
                ids: Vec::new(),
                any: false,
            },
            PinnedKeys::Rotating { current, next } => Self {
                current: current.key_id(),
                accepted: vec![spki(current), spki(next)],
                ids: Vec::new(),
                any: false,
            },
            PinnedKeys::KeyId(id) => Self {
                current: *id,
                accepted: Vec::new(),
                ids: vec![*id],
                any: false,
            },
            PinnedKeys::Learn => Self {
                current: KeyId([0; 16]),
                accepted: Vec::new(),
                ids: Vec::new(),
                any: true,
            },
        }
    }
}

impl ServerCertVerifier for PinnedServer {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let presented = end_entity.as_ref();
        if intermediates.is_empty() && self.accepted.iter().any(|a| a.as_slice() == presented) {
            return Ok(ServerCertVerified::assertion());
        }
        if intermediates.is_empty()
            && let Some(k) = key_of_spki(presented)
            && (self.any || self.ids.contains(&k.key_id()))
        {
            return Ok(ServerCertVerified::assertion());
        }
        Err(rustls::Error::InvalidCertificate(CertificateError::Other(
            OtherError(Arc::new(KeyMismatch {
                pinned: self.current,
                presented: key_of_spki(presented).map(|k| k.key_id()),
            })),
        )))
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.2 is refused".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify13(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![TlsProfile::SIGNATURE_SCHEME]
    }

    fn requires_raw_public_keys(&self) -> bool {
        true
    }
}

/// The daemon's verifier (5.1, "Registry"): client authentication is
/// mandatory and any valid P-256 raw public key passes at the TLS layer; the
/// daemon looks the key up in its registry after the handshake, so an
/// unknown and a revoked key take the same path with the same timing, and
/// no registry lock is ever taken inside rustls.
#[derive(Debug)]
pub(crate) struct Registry;

impl ClientCertVerifier for Registry {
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
    ) -> Result<ClientCertVerified, rustls::Error> {
        if intermediates.is_empty() && key_of_spki(end_entity).is_some() {
            Ok(ClientCertVerified::assertion())
        } else {
            // Not a P-256 raw public key (another algorithm or curve, a
            // chain, an X.509 certificate).
            Err(rustls::Error::InvalidCertificate(
                CertificateError::BadEncoding,
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.2 is refused".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify13(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![TlsProfile::SIGNATURE_SCHEME]
    }

    fn requires_raw_public_keys(&self) -> bool {
        true
    }
}

fn profile_error(e: rustls::Error) -> TlsError {
    TlsError::Handshake(format!("configuration refused: {e}"))
}

fn alpn() -> Vec<Vec<u8>> {
    vec![TlsProfile::ALPN.as_bytes().to_vec()]
}

pub(crate) fn client(
    device: Arc<dyn KeySigner>,
    daemon: PinnedKeys,
) -> Result<Arc<ClientConfig>, TlsError> {
    let mut c = ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(profile_error)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedServer::new(&daemon)))
        .with_client_cert_resolver(Arc::new(
            rustls::client::AlwaysResolvesClientRawPublicKeys::new(certified(device)),
        ));
    c.alpn_protocols = alpn();
    // No resumption store, so no tickets kept and no PSK or early data offered.
    c.resumption = rustls::client::Resumption::disabled();
    c.enable_early_data = false;
    c.enable_sni = true;
    c.enable_secret_extraction = false;
    c.key_log = Arc::new(rustls::NoKeyLog);
    c.cert_compressors = Vec::new();
    c.cert_decompressors = Vec::new();
    Ok(Arc::new(c))
}

pub(crate) fn server(daemon: Arc<dyn KeySigner>) -> Result<Arc<ServerConfig>, TlsError> {
    let mut c = ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(profile_error)?
        .with_client_cert_verifier(Arc::new(Registry))
        .with_cert_resolver(Arc::new(
            rustls::server::AlwaysResolvesServerRawPublicKeys::new(certified(daemon)),
        ));
    c.alpn_protocols = alpn();
    c.max_early_data_size = TlsProfile::MAX_EARLY_DATA;
    c.send_tls13_tickets = TlsProfile::TICKETS;
    c.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
    c.send_half_rtt_data = false;
    c.enable_secret_extraction = false;
    c.key_log = Arc::new(rustls::NoKeyLog);
    c.cert_compressors = Vec::new();
    c.cert_decompressors = Vec::new();
    // Our preference order, not the client's: both ends are ours anyway.
    c.ignore_client_order = true;
    Ok(Arc::new(c))
}

/// The pinned key a [`KeyMismatch`] names, for callers holding a rustls
/// error from a client handshake.
pub(crate) fn key_mismatch(e: &rustls::Error) -> Option<(KeyId, Option<KeyId>)> {
    match e {
        rustls::Error::InvalidCertificate(CertificateError::Other(o)) => {
            o.0.downcast_ref::<KeyMismatch>()
                .map(|m| (m.pinned, m.presented))
        }
        _ => None,
    }
}

/// The key a verified peer presented.
pub(crate) fn peer_key_of(conn: &rustls::CommonState) -> Option<PublicKey> {
    match conn.peer_certificates() {
        Some([one]) => key_of_spki(one.as_ref()),
        _ => None,
    }
}
