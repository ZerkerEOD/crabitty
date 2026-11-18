//! The origin pin and the address policy of an exchange (spec 7.6; the
//! Phase 5 relay rule, remote-sessions spec 15.4, as the desktop daemon
//! applies it before its network helper runs):
//! - the request URL's origin must be the one the exchange is pinned to;
//!   its request-target printable ASCII starting with `/`, no fragment;
//! - the exchange resolves the host itself and dials only the addresses
//!   it checked (at most [`MAX_ADDRS`]);
//! - unspecified, multicast and broadcast addresses are never dialled;
//!   `https` may reach any other address (a service on the LAN is fine);
//! - plain `http` only when every address is loopback, or private or
//!   link-local with `allow_http_private`.

use std::net::{IpAddr, SocketAddr, ToSocketAddrs as _};

use hermitty_relay_client::{ExchangeError, RelayUrl};

/// Most addresses tried for one exchange.
pub(crate) const MAX_ADDRS: usize = 16;

/// Resolves a host name (tests replace the system resolver).
pub(crate) trait Resolve: Send + Sync {
    /// The addresses of `host` (no brackets) at `port`.
    fn resolve(&self, host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>>;
}

/// The platform resolver through `std::net::ToSocketAddrs` (7.2).
pub(crate) struct SystemResolver;

impl Resolve for SystemResolver {
    fn resolve(&self, host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
        Ok((host, port).to_socket_addrs()?.collect())
    }
}

fn unmapped(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(a) => a.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 @ IpAddr::V4(_) => v4,
    }
}

/// Loopback, private (RFC 1918, IPv6 unique local) or link-local.
pub(crate) fn is_lan(ip: IpAddr) -> bool {
    match unmapped(ip) {
        IpAddr::V4(a) => a.is_loopback() || a.is_private() || a.is_link_local(),
        IpAddr::V6(a) => {
            let s = a.segments();
            a.is_loopback() || (s[0] & 0xfe00) == 0xfc00 || (s[0] & 0xffc0) == 0xfe80
        }
    }
}

/// Whether `ip` may be dialled for an exchange.
pub(crate) fn check_addr(ip: IpAddr, https: bool, allow_http_private: bool) -> Result<(), String> {
    let ip = unmapped(ip);
    let never =
        ip.is_unspecified() || ip.is_multicast() || matches!(ip, IpAddr::V4(a) if a.is_broadcast());
    if never {
        return Err(format!("{ip} is not a host address"));
    }
    if https || ip.is_loopback() || (allow_http_private && is_lan(ip)) {
        return Ok(());
    }
    if allow_http_private {
        Err(format!(
            "plain http only to private or loopback addresses, not {ip}"
        ))
    } else {
        Err(format!(
            "plain http only to this device (or to private addresses when allowed), not {ip}"
        ))
    }
}

/// Checks `url` against the pinned `origin`; returns the request-target.
pub(crate) fn check_url<'u>(origin: &RelayUrl, url: &'u str) -> Result<&'u str, ExchangeError> {
    let policy = |m: &str| ExchangeError::Policy(m.to_owned());
    let (scheme, rest) = url.split_once("://").ok_or_else(|| policy("not a URL"))?;
    let slash = rest.find('/').ok_or_else(|| policy("no request-target"))?;
    let (authority, target) = rest.split_at(slash);
    if target.len() > 8192 || !target.bytes().all(|b| b.is_ascii_graphic() && b != b'#') {
        return Err(policy("request-target is not printable ASCII"));
    }
    let asked = RelayUrl::parse(&format!("{scheme}://{authority}"))
        .map_err(|_| policy("not a service URL"))?;
    if asked.origin() != origin.origin() {
        return Err(ExchangeError::Policy(format!(
            "{} is not the service this exchange is pinned to ({})",
            asked.origin(),
            origin.origin()
        )));
    }
    Ok(target)
}

/// The checked addresses of the pinned origin.
pub(crate) fn addresses(
    origin: &RelayUrl,
    resolver: &dyn Resolve,
    allow_http_private: bool,
) -> Result<Vec<SocketAddr>, ExchangeError> {
    let host = origin.host();
    let port = origin.port();
    let literal = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    let found: Vec<SocketAddr> = match literal.parse::<IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, port)],
        Err(_) => resolver
            .resolve(literal, port)
            .map_err(|_| ExchangeError::Transport(format!("{host} did not resolve")))?,
    };
    // The resolver's order (its address preference), without repeats.
    let mut addrs: Vec<SocketAddr> = Vec::new();
    for a in found {
        if !addrs.contains(&a) {
            addrs.push(a);
        }
    }
    addrs.truncate(MAX_ADDRS);
    if addrs.is_empty() {
        return Err(ExchangeError::Transport(format!("{host} has no address")));
    }
    // A host that resolves partly to a refused address is refused whole.
    for a in &addrs {
        check_addr(a.ip(), origin.is_https(), allow_http_private).map_err(ExchangeError::Policy)?;
    }
    Ok(addrs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_rules() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        for never in [
            "0.0.0.0",
            "::",
            "224.0.0.1",
            "255.255.255.255",
            "ff02::1",
            "::ffff:0.0.0.0",
        ] {
            assert!(check_addr(ip(never), true, true).is_err(), "{never}");
        }
        for any in [
            "93.184.216.34",
            "10.0.0.1",
            "127.0.0.1",
            "2606:2800:220:1::1",
        ] {
            assert!(check_addr(ip(any), true, false).is_ok(), "{any}");
        }
        assert!(check_addr(ip("127.0.0.1"), false, false).is_ok());
        assert!(check_addr(ip("::1"), false, false).is_ok());
        assert!(check_addr(ip("192.168.1.2"), false, false).is_err());
        assert!(check_addr(ip("192.168.1.2"), false, true).is_ok());
        assert!(check_addr(ip("fe80::1"), false, true).is_ok());
        assert!(check_addr(ip("fd00::1"), false, true).is_ok());
        for public in [
            "93.184.216.34",
            "100.64.0.1",
            "::ffff:8.8.8.8",
            "2606:2800:220:1::1",
        ] {
            assert!(check_addr(ip(public), false, true).is_err(), "{public}");
        }
    }

    #[test]
    fn urls_must_match_the_pinned_origin() {
        let o = RelayUrl::parse("https://relay.example").unwrap();
        assert_eq!(
            check_url(&o, "https://relay.example/v1/x?y=1").unwrap(),
            "/v1/x?y=1"
        );
        assert_eq!(check_url(&o, "HTTPS://Relay.Example:443/a").unwrap(), "/a");
        for bad in [
            "https://relay.example.evil/a",
            "https://evil/a",
            "http://relay.example/a",
            "https://relay.example:444/a",
            "https://user@relay.example/a",
            "https://relay.example",
            "https://relay.example/a b",
            "https://relay.example/a#frag",
            "https://relay.example/a\r\nX: y",
            "relay.example/a",
        ] {
            assert!(
                matches!(check_url(&o, bad), Err(ExchangeError::Policy(_))),
                "{bad}"
            );
        }
    }
}
