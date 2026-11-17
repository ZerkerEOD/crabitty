//! `net-connect.connect` for service plugins (remote-sessions spec 14.2,
//! 16.2; ADR 0114): the broker resolves the name, checks the grant and
//! every address, connects within 10 seconds and passes the connected
//! socket to the sandboxed plugin as `fs.open` passes files. The plugin
//! carries its own TLS.
//!
//! Rules (each tested):
//! - Only `host:port` exactly as a `net.connect:<host>:<port>` grant names
//!   it (host compared case-insensitively; no wildcards).
//! - Loopback, private, link-local and the other special ranges of
//!   [`crate::net::is_special`] are refused unless the grant names that
//!   address literally (an IP literal, or `localhost` resolving only to
//!   loopback). A DNS name resolving to any special address is refused as a
//!   whole (DNS rebinding and split-horizon answers).
//! - The broker connects only to the addresses it resolved and checked
//!   itself, in order; the plugin never resolves.

use std::net::{IpAddr, SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use hermitty_plugin_rpc::api::WitError;

use crate::net::{Resolver, is_special};

/// Connect deadline (spec 16.2: 10 s), over every address tried.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Longest host name accepted.
pub const MAX_HOST: usize = 253;

/// Whether `host` has the shape of a DNS name or an IP literal.
fn valid_host(host: &str) -> bool {
    if host.is_empty() || host.len() > MAX_HOST {
        return false;
    }
    if host.parse::<IpAddr>().is_ok() {
        return true;
    }
    host.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

/// The addresses to connect to, after every check. `admitted` says whether
/// a grant names exactly this `host:port`.
pub fn plan(
    admitted: bool,
    host: &str,
    port: u16,
    resolver: &dyn Resolver,
) -> Result<Vec<SocketAddr>, WitError> {
    let admitted = if admitted {
        Admitted::Manifest
    } else {
        Admitted::No
    };
    plan_with(admitted, false, host, port, resolver)
}

/// Which grant names the target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admitted {
    /// None.
    No,
    /// A `net.connect` grant of the plugin's manifest.
    Manifest,
    /// The notification channel's own endpoint during its `deliver` call
    /// (`crate::net::CallNet::grant`): never "literal", so a special
    /// address needs the channel's `allow_private`.
    Call,
}

/// [`plan`] with the grant that admitted the target and whether the
/// target's host is the running `deliver` call's `allow_private` host
/// (`private_ok`: a name may then resolve to special addresses, and a
/// call grant may name one).
pub fn plan_with(
    admitted: Admitted,
    private_ok: bool,
    host: &str,
    port: u16,
    resolver: &dyn Resolver,
) -> Result<Vec<SocketAddr>, WitError> {
    if !valid_host(host) || port == 0 {
        return Err(WitError::Invalid(
            "a host name or address and a port".into(),
        ));
    }
    if admitted == Admitted::No {
        return Err(WitError::Denied(format!("net.connect:{host}:{port}")));
    }
    let by_call = admitted == Admitted::Call;
    if let Ok(ip) = host.parse::<IpAddr>() {
        if by_call && is_special(ip) && !private_ok {
            return Err(WitError::Denied(format!(
                "{host} is a local or private address"
            )));
        }
        // An address the grant names literally: special ranges allowed.
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let addrs = resolver
        .resolve(&host.to_ascii_lowercase(), port)
        .map_err(|e| WitError::Other(crate::sanitize::line(&e, 256)))?;
    if addrs.is_empty() {
        return Err(WitError::Other("the name has no addresses".into()));
    }
    let localhost = host.eq_ignore_ascii_case("localhost");
    if localhost && by_call && !private_ok {
        return Err(WitError::Denied(
            "localhost needs the channel's allow_private".into(),
        ));
    }
    if localhost {
        if addrs.iter().all(|a| a.ip().is_loopback()) {
            return Ok(addrs);
        }
        return Err(WitError::Denied(
            "localhost resolves to an address that is not loopback".into(),
        ));
    }
    if !private_ok && addrs.iter().any(|a| is_special(a.ip())) {
        return Err(WitError::Denied(format!(
            "{host} resolves to a local or private address"
        )));
    }
    Ok(addrs)
}

/// Connects to the planned addresses in order within [`CONNECT_TIMEOUT`]
/// (overall).
pub fn connect(addrs: &[SocketAddr], timeout: Duration) -> Result<TcpStream, WitError> {
    let end = Instant::now() + timeout;
    let mut last = String::from("no address");
    for a in addrs {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(WitError::Other("timed out".into()));
        }
        match TcpStream::connect_timeout(a, left) {
            Ok(s) => {
                // The address actually connected to is one we checked.
                if s.peer_addr().ok().map(|p| p.ip()) != Some(a.ip()) {
                    return Err(WitError::Other("connected to an unexpected peer".into()));
                }
                return Ok(s);
            }
            Err(e) => last = e.to_string(),
        }
    }
    Err(WitError::Other(crate::sanitize::line(&last, 256)))
}

/// The connected socket as a descriptor the RPC passes (Unix). Windows:
/// sockets are not passed in Phase 5 (`unsupported`).
#[cfg(unix)]
pub fn into_file(s: TcpStream) -> Result<std::fs::File, WitError> {
    let fd: std::os::fd::OwnedFd = s.into();
    Ok(std::fs::File::from(fd))
}

/// Windows: not supported yet.
#[cfg(not(unix))]
pub fn into_file(s: TcpStream) -> Result<std::fs::File, WitError> {
    drop(s);
    Err(WitError::Unsupported(
        "net.connect is not available on this platform yet".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::net::TcpListener;

    struct Fake(HashMap<String, Vec<IpAddr>>);

    impl Resolver for Fake {
        fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, String> {
            self.0
                .get(host)
                .map(|v| v.iter().map(|ip| SocketAddr::new(*ip, port)).collect())
                .ok_or_else(|| "not found".into())
        }
    }

    fn dns() -> Fake {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        Fake(
            [
                ("smtp.example.com".to_owned(), vec![ip("93.184.216.34")]),
                ("rebind.example.com".to_owned(), vec![ip("127.0.0.1")]),
                (
                    "split.example.com".to_owned(),
                    vec![ip("93.184.216.34"), ip("10.0.0.5")],
                ),
                ("lan.example.com".to_owned(), vec![ip("192.168.1.10")]),
                ("ll.example.com".to_owned(), vec![ip("169.254.1.1")]),
                ("v6.example.com".to_owned(), vec![ip("fd00::1")]),
                (
                    "mapped.example.com".to_owned(),
                    vec![ip("::ffff:127.0.0.1")],
                ),
                ("localhost".to_owned(), vec![ip("127.0.0.1"), ip("::1")]),
            ]
            .into_iter()
            .collect(),
        )
    }

    fn denied<T: std::fmt::Debug>(r: Result<T, WitError>) {
        assert!(matches!(r, Err(WitError::Denied(_))), "{r:?}");
    }

    #[test]
    fn a_call_grant_is_never_literal() {
        let call =
            |private_ok, host: &str| plan_with(Admitted::Call, private_ok, host, 587, &dns());
        assert_eq!(
            call(false, "smtp.example.com").unwrap(),
            vec!["93.184.216.34:587".parse::<SocketAddr>().unwrap()]
        );
        for host in [
            "127.0.0.1",
            "10.0.0.5",
            "localhost",
            "rebind.example.com",
            "split.example.com",
            "lan.example.com",
            "mapped.example.com",
        ] {
            denied(call(false, host));
        }
        // The channel's allow_private host may be private.
        assert_eq!(
            call(true, "lan.example.com").unwrap(),
            vec!["192.168.1.10:587".parse::<SocketAddr>().unwrap()]
        );
        assert!(call(true, "10.0.0.5").is_ok());
        assert!(call(true, "localhost").is_ok());
        denied(plan_with(
            Admitted::No,
            true,
            "smtp.example.com",
            587,
            &dns(),
        ));
        // A manifest grant keeps its rules; allow_private extends them to
        // a name resolving to a private address.
        assert!(plan_with(Admitted::Manifest, false, "10.0.0.5", 587, &dns()).is_ok());
        denied(plan_with(
            Admitted::Manifest,
            false,
            "lan.example.com",
            587,
            &dns(),
        ));
        assert!(plan_with(Admitted::Manifest, true, "lan.example.com", 587, &dns()).is_ok());
    }

    #[test]
    fn only_the_granted_target() {
        denied(plan(false, "smtp.example.com", 587, &dns()));
        assert_eq!(
            plan(true, "smtp.example.com", 587, &dns()).unwrap(),
            vec!["93.184.216.34:587".parse::<SocketAddr>().unwrap()]
        );
        for bad in ["", "a b", "-x.example", "x..y", "x/y", &"a".repeat(254)] {
            assert!(
                matches!(plan(true, bad, 1, &dns()), Err(WitError::Invalid(_))),
                "{bad:?}"
            );
        }
        assert!(matches!(
            plan(true, "smtp.example.com", 0, &dns()),
            Err(WitError::Invalid(_))
        ));
    }

    #[test]
    fn names_resolving_to_special_addresses_are_refused() {
        for host in [
            "rebind.example.com",
            "split.example.com",
            "lan.example.com",
            "ll.example.com",
            "v6.example.com",
            "mapped.example.com",
        ] {
            denied(plan(true, host, 25, &dns()));
        }
    }

    #[test]
    fn literal_special_addresses_and_localhost_when_granted() {
        assert_eq!(plan(true, "127.0.0.1", 25, &dns()).unwrap().len(), 1);
        assert_eq!(plan(true, "192.168.1.10", 25, &dns()).unwrap().len(), 1);
        assert_eq!(plan(true, "::1", 25, &dns()).unwrap().len(), 1);
        assert_eq!(plan(true, "localhost", 25, &dns()).unwrap().len(), 2);
        let evil = Fake(
            [(
                "localhost".to_owned(),
                vec!["93.184.216.34".parse().unwrap()],
            )]
            .into_iter()
            .collect(),
        );
        denied(plan(true, "localhost", 25, &evil));
    }

    #[test]
    fn connects_to_the_checked_address_and_passes_a_descriptor() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let addrs = plan(true, "127.0.0.1", port, &dns()).unwrap();
        let s = connect(&addrs, CONNECT_TIMEOUT).unwrap();
        assert_eq!(s.peer_addr().unwrap().port(), port);
        #[cfg(unix)]
        {
            use std::io::Write as _;
            let mut f = into_file(s).unwrap();
            f.write_all(b"x").unwrap();
            let (mut peer, _) = l.accept().unwrap();
            let mut b = [0u8; 1];
            std::io::Read::read_exact(&mut peer, &mut b).unwrap();
            assert_eq!(&b, b"x");
        }
        // Nothing listens: an error, not a hang.
        drop(l);
        let r = connect(&addrs, Duration::from_secs(2));
        assert!(r.is_err());
    }
}
