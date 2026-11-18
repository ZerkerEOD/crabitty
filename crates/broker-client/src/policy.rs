//! The outer connection's address policy (spec 8.7): the Phase 5 relay's
//! rule (Phase 5 spec 15.4) reused. Our code resolves the broker's host and
//! checks every address before anything is dialled; only checked
//! addresses are dialled; no redirects (the WebSocket handshake follows
//! none), no proxy. Over `wss` loopback, private and public addresses are
//! all allowed; plain `ws` only when every address is loopback, or private
//! or link-local with `allow_plain_private`. Unspecified, multicast and
//! broadcast addresses are never dialled.
//!
//! The policy also names the trust anchors of the outer TLS: the system's
//! roots (`rustls-native-certs`), or, in tests, an explicit root.

use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::Arc;

use rustls::pki_types::CertificateDer;

use crate::BrokerUrl;
use crate::url::{canonical, is_private};

/// The trust anchors of the outer `wss` connection (8.7).
#[derive(Clone, Debug, Default)]
pub enum TrustRoots {
    /// The system's roots (`rustls-native-certs`): the product's only
    /// setting.
    #[default]
    System,
    /// Exactly these roots (tests: an `rcgen` test CA; threat model 25).
    Only(Arc<Vec<CertificateDer<'static>>>),
    /// A whole verifier (Phase 7, mobile spec 7.6, 18.6): the phone's
    /// platform-trust verifier (`hermitty_mobile_net::PlatformVerifier`).
    /// The rest of the outer TLS profile is unchanged (TLS 1.3 only,
    /// aws-lc-rs, ALPN `http/1.1`, no resumption; `outer.rs`).
    Verifier(Arc<dyn rustls::client::danger::ServerCertVerifier>),
}

/// Equal when both name the same roots, or the same verifier object.
impl PartialEq for TrustRoots {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::System, Self::System) => true,
            (Self::Only(a), Self::Only(b)) => a == b,
            (Self::Verifier(a), Self::Verifier(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

impl Eq for TrustRoots {}

/// Which broker addresses may be dialled, and what the outer TLS trusts.
/// Construct with `AddressPolicy { allow_plain_private, ..Default::default() }`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AddressPolicy {
    /// Plain `ws://` to private and link-local addresses (8.7).
    pub allow_plain_private: bool,
    /// The outer TLS's trust anchors.
    pub roots: TrustRoots,
}

/// Whether `a` may be dialled at all.
fn dialable(a: IpAddr) -> bool {
    match canonical(a) {
        IpAddr::V4(v) => !(v.is_unspecified() || v.is_multicast() || v.is_broadcast()),
        IpAddr::V6(v) => !(v.is_unspecified() || v.is_multicast()),
    }
}

impl AddressPolicy {
    /// Resolves `host:port` and returns its addresses when every one may
    /// be dialled over TLS (no unspecified, multicast or broadcast
    /// address). The error never quotes the host.
    pub fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, String> {
        let addrs: Vec<SocketAddr> = match host.parse::<IpAddr>() {
            Ok(a) => vec![SocketAddr::new(a, port)],
            Err(_) => (host, port)
                .to_socket_addrs()
                .map_err(|_| "the broker's host does not resolve".to_owned())?
                .collect(),
        };
        if addrs.is_empty() {
            return Err("the broker's host has no address".into());
        }
        if !addrs.iter().all(|a| dialable(a.ip())) {
            return Err("the broker's host resolves to an address that is never dialled".into());
        }
        Ok(addrs)
    }

    /// The addresses to dial for `url`: [`AddressPolicy::resolve`], and for
    /// plain `ws` every address loopback, or private or link-local with
    /// the opt-in (a host that resolves partly elsewhere is refused whole).
    pub fn addresses(&self, url: &BrokerUrl) -> Result<Vec<SocketAddr>, String> {
        let addrs = self.resolve(url.host(), url.port())?;
        if !url.is_tls() {
            let ok = |a: IpAddr| {
                canonical(a).is_loopback() || (self.allow_plain_private && is_private(a))
            };
            if !addrs.iter().all(|a| ok(a.ip())) {
                return Err(
                    "plain ws only to loopback, or to private addresses with the opt-in".into(),
                );
            }
        }
        Ok(addrs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literals_and_never_dialled_addresses() {
        let p = AddressPolicy::default();
        assert_eq!(
            p.resolve("127.0.0.1", 9).unwrap(),
            vec!["127.0.0.1:9".parse().unwrap()]
        );
        assert!(p.resolve("8.8.8.8", 443).is_ok());
        for bad in [
            "0.0.0.0",
            "::",
            "224.0.0.1",
            "255.255.255.255",
            "ff02::1",
            "::ffff:0.0.0.0",
        ] {
            assert!(p.resolve(bad, 443).is_err(), "{bad}");
        }
    }

    #[test]
    fn localhost_resolves_to_loopback_only() {
        let p = AddressPolicy::default();
        let u = BrokerUrl::parse("ws://localhost:9", false).unwrap();
        // The container has a hosts file; if it does not resolve the
        // refusal is the right answer too.
        if let Ok(a) = p.addresses(&u) {
            assert!(a.iter().all(|a| a.ip().is_loopback()), "{a:?}");
        }
    }

    #[test]
    fn plain_private_needs_the_opt_in_at_resolution_too() {
        let u = BrokerUrl::parse("ws://192.168.1.2:80", true).unwrap();
        assert!(AddressPolicy::default().addresses(&u).is_err());
        let p = AddressPolicy {
            allow_plain_private: true,
            ..Default::default()
        };
        assert!(p.addresses(&u).is_ok());
        let w = BrokerUrl::parse("wss://192.168.1.2", false).unwrap();
        assert!(AddressPolicy::default().addresses(&w).is_ok());
    }
}
