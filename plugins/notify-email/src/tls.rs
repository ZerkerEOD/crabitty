//! TLS for SMTP: rustls with the ring provider and the Mozilla root list
//! (`webpki-roots`), TLS 1.2 and 1.3 (rustls's safe defaults), the server
//! certificate checked against the configured host name. The sandbox
//! gives the plugin no access to the system's certificate files, so the
//! roots travel with the plugin (ADR 0108, Phase 5 amendment).
//!
//! Tests trust a throwaway CA only through [`RustlsConnect::with_root`],
//! which exists only in this crate's test build (`#[cfg(test)]`).

use std::net::TcpStream;
use std::sync::Arc;

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

use crate::smtp::{Failure, Stream, TlsConnect};

/// A TLS client configuration.
#[derive(Clone)]
pub struct RustlsConnect {
    config: Arc<ClientConfig>,
}

impl std::fmt::Debug for RustlsConnect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RustlsConnect")
    }
}

fn config(roots: RootCertStore) -> Result<ClientConfig, String> {
    Ok(
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
}

impl RustlsConnect {
    /// The shipped configuration: the Mozilla roots.
    pub fn mozilla() -> Result<Self, String> {
        let roots = RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        Ok(Self {
            config: Arc::new(config(roots)?),
        })
    }

    /// Trusts exactly this DER certificate (tests only).
    #[cfg(test)]
    pub fn with_root(der: &[u8]) -> Self {
        let mut roots = RootCertStore::empty();
        roots
            .add(rustls::pki_types::CertificateDer::from(der.to_vec()))
            .unwrap();
        Self {
            config: Arc::new(config(roots).unwrap()),
        }
    }
}

impl TlsConnect for RustlsConnect {
    fn connect(&self, server_name: &str, tcp: TcpStream) -> Result<Box<dyn Stream>, Failure> {
        let name = ServerName::try_from(server_name.to_owned())
            .map_err(|_| Failure::fatal("the host is not a valid TLS server name"))?;
        let conn = ClientConnection::new(self.config.clone(), name)
            .map_err(|e| Failure::fatal(format!("TLS setup failed: {e}")))?;
        let mut s = StreamOwned::new(conn, tcp);
        while s.conn.is_handshaking() {
            if let Err(e) = s.conn.complete_io(&mut s.sock) {
                return Err(handshake_failure(&e));
            }
        }
        Ok(Box::new(s))
    }
}

/// A failed handshake: a certificate the roots do not vouch for (or for
/// another name) is not retried; network trouble is.
fn handshake_failure(e: &std::io::Error) -> Failure {
    match e.get_ref().and_then(|i| i.downcast_ref::<rustls::Error>()) {
        Some(rustls::Error::InvalidCertificate(c)) => {
            Failure::fatal(format!("the server's TLS certificate was refused: {c:?}"))
        }
        Some(other) => Failure::fatal(format!("the TLS handshake failed: {other}")),
        None => Failure::retry(format!("the TLS handshake failed ({})", e.kind())),
    }
}
