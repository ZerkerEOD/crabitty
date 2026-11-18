//! Direct endpoints and host names (mobile spec 7.2): `ip:port`,
//! `[ipv6]:port` or `host:port`. Names are resolved by the agent itself
//! (the platform resolver through `std::net::ToSocketAddrs`) on a helper
//! thread, so a slow resolver cannot hold a connect beyond its budget;
//! every address must be a unicast address (a VPN may use any range). A
//! name that does not resolve in time, or resolves to nothing usable, is
//! "host unreachable".

use std::net::{IpAddr, SocketAddr, ToSocketAddrs as _};
use std::sync::mpsc;
use std::time::Duration;

/// The longest endpoint text (as `session-transport`'s endpoints and the
/// known-daemons file).
const ENDPOINT_MAX: usize = 255;
/// The addresses taken from one name (the first ones the resolver gave).
const ADDRS_PER_NAME: usize = 4;

/// A parsed endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Endpoint {
    /// An address literal.
    Addr(SocketAddr),
    /// A host name (lowercase) and a port.
    Name(String, u16),
}

impl Endpoint {
    /// Parses `s` (trimmed). The error text never quotes the input.
    pub(crate) fn parse(s: &str) -> Result<Self, &'static str> {
        let s = s.trim();
        if s.is_empty() || s.len() > ENDPOINT_MAX {
            return Err("an address is 1 to 255 characters");
        }
        if let Ok(a) = hermitty_session_transport::parse_endpoint(s) {
            return Ok(Self::Addr(a));
        }
        if s.starts_with('[') || s.contains('%') {
            return Err("a malformed address");
        }
        let (host, port) = s.rsplit_once(':').ok_or("an address needs a port")?;
        let port: u16 = port
            .parse()
            .ok()
            .filter(|p| *p != 0 && port.bytes().all(|b| b.is_ascii_digit()))
            .ok_or("an address needs a port from 1 to 65535")?;
        if !is_host_name(host) {
            return Err("a malformed host name");
        }
        // A dotted-decimal name that is not an address (`1.2.3`) is refused
        // rather than handed to a resolver that may read it as one.
        if host.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
            return Err("a malformed address");
        }
        Ok(Self::Name(host.to_ascii_lowercase(), port))
    }

    /// The text kept in the known-daemons file.
    pub(crate) fn text(&self) -> String {
        match self {
            Self::Addr(a) => hermitty_session_transport::format_endpoint(*a),
            Self::Name(h, p) => format!("{h}:{p}"),
        }
    }

    /// The addresses to dial, resolved within `budget`.
    pub(crate) fn resolve(&self, budget: Duration) -> Result<Vec<SocketAddr>, String> {
        match self {
            Self::Addr(a) => {
                if unicast(a.ip()) {
                    Ok(vec![*a])
                } else {
                    Err("the address is not a unicast address".into())
                }
            }
            Self::Name(h, p) => resolve_name(h.clone(), *p, budget),
        }
    }
}

/// RFC 1123 host name: labels of letters, digits and hyphens, 1 to 63
/// bytes, not starting or ending with a hyphen; at most 253 bytes; a
/// trailing dot allowed.
fn is_host_name(h: &str) -> bool {
    let h = h.strip_suffix('.').unwrap_or(h);
    !h.is_empty()
        && h.len() <= 253
        && h.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

/// Whether `a` may be dialled as a direct endpoint: any unicast address
/// (7.2), so not unspecified, multicast or the IPv4 broadcast address
/// (IPv4-mapped IPv6 addresses are judged as IPv4).
pub(crate) fn unicast(a: IpAddr) -> bool {
    let a = match a {
        IpAddr::V6(v) => v.to_ipv4_mapped().map_or(IpAddr::V6(v), IpAddr::V4),
        v4 => v4,
    };
    match a {
        IpAddr::V4(v) => !(v.is_unspecified() || v.is_multicast() || v.is_broadcast()),
        IpAddr::V6(v) => !(v.is_unspecified() || v.is_multicast()),
    }
}

/// Resolves `host:port` on a helper thread, waiting at most `budget`. A
/// resolver that answers later is left to finish on its own; its answer
/// is dropped.
fn resolve_name(host: String, port: u16, budget: Duration) -> Result<Vec<SocketAddr>, String> {
    if budget.is_zero() {
        return Err("no time left to resolve the host name".into());
    }
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("agent-resolve".into())
        .spawn(move || {
            let r = (host.as_str(), port)
                .to_socket_addrs()
                .map(|i| i.take(64).collect::<Vec<_>>());
            let _ = tx.send(r);
        })
        .map_err(|_| "the resolver did not start".to_owned())?;
    let addrs = match rx.recv_timeout(budget) {
        Ok(Ok(a)) => a,
        Ok(Err(_)) => return Err("the host name does not resolve".into()),
        Err(_) => return Err("the host name did not resolve in time".into()),
    };
    let out: Vec<SocketAddr> = addrs
        .into_iter()
        .filter(|a| unicast(a.ip()))
        .take(ADDRS_PER_NAME)
        .collect();
    if out.is_empty() {
        return Err("the host name has no usable address".into());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literals_and_names_parse() {
        assert_eq!(
            Endpoint::parse(" 192.168.1.5:7443 ").unwrap(),
            Endpoint::Addr("192.168.1.5:7443".parse().unwrap())
        );
        assert_eq!(
            Endpoint::parse("[fd00::5]:7443").unwrap().text(),
            "[fd00::5]:7443"
        );
        assert_eq!(
            Endpoint::parse("Build-Box.lan:7443").unwrap(),
            Endpoint::Name("build-box.lan".into(), 7443)
        );
        assert_eq!(
            Endpoint::parse("host.example.:1").unwrap().text(),
            "host.example.:1"
        );
        for bad in [
            "",
            "host",
            "host:",
            "host:0",
            "host:65536",
            "host:+1",
            "-host:1",
            "ho_st:1",
            "a..b:1",
            "[fe80::1%eth0]:1",
            "[::1]",
            "1.2.3:4",
            "http://host:1",
            "host:1/x",
            "user@host:1",
        ] {
            assert!(Endpoint::parse(bad).is_err(), "{bad:?}");
        }
        assert!(Endpoint::parse(&format!("{}:1", "a".repeat(64))).is_err());
        assert!(Endpoint::parse(&format!("{}.b:1", "a".repeat(63))).is_ok());
    }

    #[test]
    fn only_unicast_addresses_are_dialled() {
        for ok in [
            "127.0.0.1",
            "10.0.0.1",
            "100.64.0.1",
            "::1",
            "fd00::1",
            "2001:db8::1",
        ] {
            assert!(unicast(ok.parse().unwrap()), "{ok}");
        }
        for bad in [
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "::",
            "ff02::1",
            "::ffff:224.0.0.1",
            "::ffff:0.0.0.0",
        ] {
            assert!(!unicast(bad.parse().unwrap()), "{bad}");
        }
        let e = Endpoint::Addr("0.0.0.0:1".parse().unwrap());
        assert!(e.resolve(Duration::from_secs(1)).is_err());
    }

    #[test]
    fn localhost_resolves_to_loopback_within_its_budget() {
        let e = Endpoint::parse("localhost:7443").unwrap();
        let a = e.resolve(Duration::from_secs(5)).unwrap();
        assert!(!a.is_empty() && a.len() <= ADDRS_PER_NAME);
        assert!(a.iter().all(|a| a.ip().is_loopback() && a.port() == 7443));
        assert!(e.resolve(Duration::ZERO).is_err());
        // `.invalid` never resolves (RFC 6761).
        let bad = Endpoint::parse("nothing.invalid:1").unwrap();
        assert!(bad.resolve(Duration::from_secs(5)).is_err());
    }
}
