//! The phone's HTTPS exchange and platform-trust verifier
//! (`docs/specs/mobile.md` 7.6, 11.7; ADR 0134).
//!
//! Relay, grant and sync requests go through [`HttpsExchange`], an
//! implementation of `relay_client::Exchange` over rustls with aws-lc-rs:
//! TLS 1.3 only, origin pinned per exchange, no redirects, no proxy, no
//! cookies, bounded bodies, a deadline, and the Phase 5 address policy.
//! Certificate chains are validated by the platform ([`ChainVerifier`],
//! implemented by the phone core over the `PlatformTrust` foreign trait);
//! [`PlatformVerifier`] keeps rustls's own handshake-signature checks. The
//! broker client's outer `wss` uses the same verifier through
//! `TrustRoots::Verifier` (18.6).
//!
//! The public signatures are fixed by W0 (integration-owned, spec 23.1);
//! MNET fills the bodies. Until then a chain is refused and an exchange
//! fails with "not implemented"; nothing panics.

use std::sync::Arc;
use std::time::Duration;

use hermitty_relay_client::{Exchange, ExchangeError, HttpRequest, HttpResponse, RelayUrl};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{WebPkiSupportedAlgorithms, verify_tls12_signature, verify_tls13_signature};
pub use rustls::pki_types::CertificateDer;
use rustls::pki_types::{ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};

/// The text of every stub error until MNET lands.
pub const NOT_IMPLEMENTED: &str = "not implemented";

/// Validates a server's certificate chain with the platform's trust store
/// and TLS server policy (Android `X509TrustManagerExtensions`, iOS
/// `SecTrust`; 7.6).
pub trait ChainVerifier: Send + Sync {
    /// `chain` is DER, leaf first; `host` the name the client dialled.
    fn verify(&self, host: &str, chain: &[CertificateDer<'_>]) -> Result<(), String>;
}

/// A rustls server certificate verifier: the chain through a
/// [`ChainVerifier`], the handshake signatures through the aws-lc-rs
/// provider's own algorithms (7.6).
pub struct PlatformVerifier {
    chain: Arc<dyn ChainVerifier>,
    algorithms: WebPkiSupportedAlgorithms,
}

impl std::fmt::Debug for PlatformVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlatformVerifier").finish_non_exhaustive()
    }
}

impl PlatformVerifier {
    /// A verifier over `v`.
    #[must_use]
    pub fn new(v: Arc<dyn ChainVerifier>) -> Arc<Self> {
        Arc::new(Self {
            chain: v,
            algorithms: rustls::crypto::aws_lc_rs::default_provider()
                .signature_verification_algorithms,
        })
    }
}

impl ServerCertVerifier for PlatformVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let _ = (
            &self.chain,
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        );
        Err(rustls::Error::General(NOT_IMPLEMENTED.into()))
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

/// The limits of one exchange (7.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExchangePolicy {
    /// Plain `http` to private addresses (otherwise loopback only).
    pub allow_http_private: bool,
    /// The largest response body accepted.
    pub max_body: usize,
    /// The whole exchange's deadline (15 s).
    pub deadline: Duration,
}

/// HTTP/1.1 over rustls to one pinned origin (7.6).
#[derive(Debug)]
pub struct HttpsExchange {
    origin: RelayUrl,
    verifier: Arc<PlatformVerifier>,
    policy: ExchangePolicy,
}

impl HttpsExchange {
    /// An exchange that sends requests only to `origin`, verifying its
    /// chain with `v`.
    #[must_use]
    pub fn pinned(origin: &RelayUrl, v: Arc<PlatformVerifier>, p: ExchangePolicy) -> Self {
        Self {
            origin: origin.clone(),
            verifier: v,
            policy: p,
        }
    }
}

impl Exchange for HttpsExchange {
    fn exchange(&self, r: HttpRequest) -> Result<HttpResponse, ExchangeError> {
        let _ = (&self.origin, &self.verifier, self.policy, r);
        Err(ExchangeError::Transport(NOT_IMPLEMENTED.into()))
    }
}
