//! The chain half of [`crate::PlatformVerifier`] (spec 7.6).
//!
//! Order of checks, each one refusing on its own:
//! 1. the leaf parses as an X.509 end-entity certificate and names the
//!    host that was dialled (rustls's own `verify_server_name`): a platform
//!    answer can never widen the name a connection is bound to, and a
//!    leaf that does not even parse never reaches the platform;
//! 2. the chain (leaf first, then the intermediates as the server sent
//!    them, at most [`MAX_CHAIN`]) goes to the platform's trust store and
//!    TLS server policy ([`crate::ChainVerifier`]: Android
//!    `X509TrustManagerExtensions`, iOS `SecTrust`), which decides trust
//!    anchors, validity dates, revocation and key usage.
//!
//! The handshake signatures stay with the aws-lc-rs provider's own
//! algorithms (`verify_tls13_signature` in `lib.rs`), so the platform
//! never decides whether the server holds the leaf's key.

use std::sync::Arc;

use rustls::client::danger::ServerCertVerified;
use rustls::client::verify_server_name;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::server::ParsedCertificate;
use rustls::{CertificateError, OtherError};

use crate::ChainVerifier;

/// Most certificates of one chain handed to the platform (a leaf and
/// intermediates; public chains have two to four).
pub(crate) const MAX_CHAIN: usize = 10;

/// Longest platform reason kept in an error.
const MAX_REASON: usize = 200;

/// The platform's refusal, as a certificate error.
#[derive(Debug)]
struct PlatformRefused(String);

impl std::fmt::Display for PlatformRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the platform refused the certificate chain: {}", self.0)
    }
}

impl std::error::Error for PlatformRefused {}

/// `why` without control characters, at most [`MAX_REASON`] bytes (the
/// shells' text goes into logs and the status line).
fn clean(why: &str) -> String {
    let mut out = String::new();
    for c in why.chars() {
        let c = if c.is_control() { ' ' } else { c };
        if out.len() + c.len_utf8() > MAX_REASON {
            break;
        }
        out.push(c);
    }
    out
}

/// The name the platform checks the chain against: the DNS name, or the
/// address literal (IPv6 without brackets).
pub(crate) fn host_of(name: &ServerName<'_>) -> Option<String> {
    match name {
        ServerName::DnsName(d) => Some(d.as_ref().to_owned()),
        ServerName::IpAddress(ip) => Some(std::net::IpAddr::from(*ip).to_string()),
        _ => None,
    }
}

fn refused(e: impl std::error::Error + Send + Sync + 'static) -> rustls::Error {
    rustls::Error::InvalidCertificate(CertificateError::Other(OtherError(Arc::new(e))))
}

/// Verifies `end_entity` and `intermediates` for `server_name` (see the
/// module text).
pub(crate) fn server_cert(
    platform: &dyn ChainVerifier,
    end_entity: &CertificateDer<'_>,
    intermediates: &[CertificateDer<'_>],
    server_name: &ServerName<'_>,
) -> Result<ServerCertVerified, rustls::Error> {
    let host = host_of(server_name).ok_or(rustls::Error::InvalidCertificate(
        CertificateError::NotValidForName,
    ))?;
    let parsed = ParsedCertificate::try_from(end_entity)?;
    verify_server_name(&parsed, server_name)?;
    if intermediates.len() >= MAX_CHAIN {
        return Err(refused(PlatformRefused(format!(
            "a chain of more than {MAX_CHAIN} certificates"
        ))));
    }
    let mut chain = Vec::with_capacity(1 + intermediates.len());
    chain.push(end_entity.clone());
    chain.extend(intermediates.iter().cloned());
    platform
        .verify(&host, &chain)
        .map_err(|why| refused(PlatformRefused(clean(&why))))?;
    Ok(ServerCertVerified::assertion())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasons_are_cleaned_and_bounded() {
        assert_eq!(clean("a\nb\u{1b}[31m"), "a b [31m");
        assert_eq!(clean(&"é".repeat(300)).len(), 200);
    }

    #[test]
    fn hosts_for_the_platform() {
        let n = ServerName::try_from("relay.example").unwrap();
        assert_eq!(host_of(&n).as_deref(), Some("relay.example"));
        let n = ServerName::try_from("::1").unwrap();
        assert_eq!(host_of(&n).as_deref(), Some("::1"));
        let n = ServerName::try_from("127.0.0.1").unwrap();
        assert_eq!(host_of(&n).as_deref(), Some("127.0.0.1"));
    }
}
