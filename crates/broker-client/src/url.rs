//! Broker URLs (spec 8.7, 9.5): `wss://host[:port][/path]` (also written
//! `https://`, the service URL's form), plain `ws://` (or `http://`) only to
//! loopback or, with `allow_plain_private`, to private and link-local
//! addresses. The host of a plain URL must be an address literal or
//! `localhost`, so the check is on what will be dialled; the address
//! policy checks the resolved addresses again (8.7).
//!
//! No credential (the caller strips it: `ServiceUrl::base`), no query, no
//! fragment. The path, if any, is a prefix the broker's endpoints sit
//! below (`/v1/daemon`, `/v1/r/<id>`, `/v1/d/<id>`), for a broker behind a
//! reverse proxy.

use std::net::IpAddr;

/// The longest URL accepted.
const MAX_URL: usize = 2048;
/// The longest path prefix (9.5).
const MAX_PATH: usize = 256;
/// The longest host name (RFC 1035).
const MAX_HOST: usize = 253;

/// A parsed broker URL (without credential).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrokerUrl {
    tls: bool,
    /// Lowercase host name, IPv4 literal, or IPv6 literal without brackets.
    host: String,
    port: u16,
    /// Empty, or starting with `/` and not ending with one.
    path: String,
}

/// Loopback, RFC 1918, RFC 6598, link-local, IPv6 unique local and
/// link-local (the Phase 5 relay's private set, Phase 5 spec 15.4). An
/// IPv4-mapped IPv6 address is judged as its IPv4 address.
pub(crate) fn is_private(a: IpAddr) -> bool {
    match canonical(a) {
        IpAddr::V4(v) => {
            let o = v.octets();
            v.is_loopback()
                || v.is_private()
                || v.is_link_local()
                || (o[0] == 100 && (o[1] & 0xC0) == 64)
        }
        IpAddr::V6(v) => {
            let s = v.segments();
            v.is_loopback() || (s[0] & 0xFE00) == 0xFC00 || (s[0] & 0xFFC0) == 0xFE80
        }
    }
}

/// `a` with an IPv4-mapped IPv6 address turned into its IPv4 address.
pub(crate) fn canonical(a: IpAddr) -> IpAddr {
    match a {
        IpAddr::V6(v) => v.to_ipv4_mapped().map_or(a, IpAddr::V4),
        a @ IpAddr::V4(_) => a,
    }
}

fn strip_prefix_ci<'a>(s: &'a str, p: &str) -> Option<&'a str> {
    (s.len() >= p.len() && s.as_bytes()[..p.len()].eq_ignore_ascii_case(p.as_bytes()))
        .then(|| &s[p.len()..])
}

fn host_ok(h: &str) -> bool {
    !h.is_empty()
        && h.len() <= MAX_HOST
        && h.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

impl BrokerUrl {
    /// Parses `s`; `allow_plain_private` is `broker.allow_plain_private`
    /// (8.7). The error never quotes the input (a pasted URL may carry a
    /// credential).
    pub fn parse(s: &str, allow_plain_private: bool) -> Result<Self, String> {
        let bad = |what: &str| format!("broker URL ({what})");
        if s.len() > MAX_URL {
            return Err(bad("too long"));
        }
        if !s.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(bad("not printable ASCII"));
        }
        let (tls, rest) = if let Some(r) = strip_prefix_ci(s, "wss://") {
            (true, r)
        } else if let Some(r) = strip_prefix_ci(s, "https://") {
            (true, r)
        } else if let Some(r) = strip_prefix_ci(s, "ws://") {
            (false, r)
        } else if let Some(r) = strip_prefix_ci(s, "http://") {
            (false, r)
        } else {
            return Err(bad("scheme"));
        };
        if rest.contains(['?', '#']) {
            return Err(bad("query or fragment"));
        }
        let (authority, path) = match rest.find('/') {
            Some(i) => rest.split_at(i),
            None => (rest, ""),
        };
        if authority.contains('@') {
            return Err(bad("a credential is not part of a broker URL"));
        }
        let path = path.trim_end_matches('/');
        if path.len() > MAX_PATH
            || !path
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/-._~".contains(&b) || b == b'%')
            || path.contains("//")
            || path.split('/').any(|seg| seg == "." || seg == "..")
        {
            return Err(bad("path"));
        }
        let (host, port) = if let Some(r) = authority.strip_prefix('[') {
            let (h, after) = r.split_once(']').ok_or_else(|| bad("host"))?;
            let a: std::net::Ipv6Addr = h.parse().map_err(|_| bad("host"))?;
            let port = match after {
                "" => None,
                p => Some(p.strip_prefix(':').ok_or_else(|| bad("host"))?),
            };
            (a.to_string(), port)
        } else {
            let (h, port) = match authority.rsplit_once(':') {
                Some((h, p)) => (h, Some(p)),
                None => (authority, None),
            };
            if !host_ok(h) {
                return Err(bad("host"));
            }
            // A name whose last label is a number is an IPv4 address to
            // other URL parsers: only the dotted-quad form is accepted.
            let last = h.rsplit('.').next().unwrap_or(h).to_ascii_lowercase();
            let numeric = last.bytes().all(|b| b.is_ascii_digit())
                || last
                    .strip_prefix("0x")
                    .is_some_and(|x| x.bytes().all(|b| b.is_ascii_hexdigit()));
            if numeric && h.parse::<std::net::Ipv4Addr>().is_err() {
                return Err(bad("host"));
            }
            (h.to_ascii_lowercase(), port)
        };
        let port = match port {
            None => {
                if tls {
                    443
                } else {
                    80
                }
            }
            Some(p) => {
                if p.is_empty() || p.len() > 5 || !p.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(bad("port"));
                }
                match p.parse::<u16>() {
                    Ok(n) if n > 0 => n,
                    _ => return Err(bad("port")),
                }
            }
        };
        if !tls {
            let allowed = match host.parse::<IpAddr>() {
                Ok(a) if canonical(a).is_loopback() => true,
                Ok(a) => allow_plain_private && is_private(a),
                Err(_) => host == "localhost",
            };
            if !allowed {
                return Err(bad(
                    "plain ws only to loopback, or to a private address with the opt-in",
                ));
            }
        }
        Ok(Self {
            tls,
            host,
            port,
            path: path.to_owned(),
        })
    }

    /// Whether the outer connection is TLS (`wss`).
    #[must_use]
    pub fn is_tls(&self) -> bool {
        self.tls
    }

    /// The host (a lowercase name, or an address literal without
    /// brackets).
    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }

    /// The port.
    #[must_use]
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The `Host` header's value: the host (IPv6 in brackets) with the
    /// port when it is not the scheme's default.
    #[must_use]
    pub fn host_header(&self) -> String {
        let h = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        let default = if self.tls { 443 } else { 80 };
        if self.port == default {
            h
        } else {
            format!("{h}:{}", self.port)
        }
    }

    /// The request path of an endpoint (`suffix` starts with `/`).
    #[must_use]
    pub fn endpoint(&self, suffix: &str) -> String {
        format!("{}{suffix}", self.path)
    }
}

impl std::fmt::Display for BrokerUrl {
    /// The URL in its `wss://` / `ws://` form (what `TicketIssued` carries).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let scheme = if self.tls { "wss" } else { "ws" };
        write!(f, "{scheme}://{}{}", self.host_header(), self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Result<BrokerUrl, String> {
        BrokerUrl::parse(s, false)
    }

    #[test]
    fn forms() {
        let u = p("wss://Broker.Example:8443/base/").unwrap();
        assert!(u.is_tls());
        assert_eq!(u.host(), "broker.example");
        assert_eq!(u.port(), 8443);
        assert_eq!(u.host_header(), "broker.example:8443");
        assert_eq!(u.endpoint("/v1/daemon"), "/base/v1/daemon");
        assert_eq!(u.to_string(), "wss://broker.example:8443/base");
        let u = p("https://broker.example").unwrap();
        assert_eq!((u.port(), u.host_header()), (443, "broker.example".into()));
        assert_eq!(u.endpoint("/v1/daemon"), "/v1/daemon");
        let u = p("ws://[::1]:9000").unwrap();
        assert_eq!(u.host(), "::1");
        assert_eq!(u.host_header(), "[::1]:9000");
        assert_eq!(p("ws://localhost").unwrap().port(), 80);
        assert!(p("http://127.0.0.1:1").is_ok());
        assert_eq!(BrokerUrl::parse(&u.to_string(), false), Ok(u));
    }

    #[test]
    fn plain_needs_loopback_or_the_private_opt_in() {
        for s in [
            "ws://broker.example",
            "ws://8.8.8.8",
            "ws://[2001:db8::1]",
            "ws://192.168.1.2:80",
            "ws://10.0.0.1",
            "ws://169.254.0.1",
            "ws://[fd00::1]",
            "ws://[fe80::1]",
            "ws://100.64.0.1",
            "ws://[::ffff:192.168.1.2]",
        ] {
            assert!(p(s).is_err(), "{s}");
        }
        for s in [
            "ws://192.168.1.2:80",
            "ws://10.0.0.1",
            "ws://169.254.0.1",
            "ws://[fd00::1]",
            "ws://[fe80::1]",
            "ws://100.64.0.1",
            "ws://[::ffff:192.168.1.2]",
        ] {
            assert!(BrokerUrl::parse(s, true).is_ok(), "{s}");
        }
        for s in ["ws://broker.example", "ws://8.8.8.8", "ws://[2001:db8::1]"] {
            assert!(BrokerUrl::parse(s, true).is_err(), "{s}");
        }
        assert!(p("ws://[::ffff:127.0.0.1]").is_ok());
    }

    #[test]
    fn refusals_never_quote_the_input() {
        for s in [
            "",
            "ftp://x",
            "wss://TESTKEY-secret@broker.example",
            "wss://broker.example?x=1",
            "wss://broker.example#f",
            "wss://broker.example:0",
            "wss://broker.example:65536",
            "wss://broker.example:+1",
            "wss://bro ker",
            "wss://-a.example",
            "wss://1.2.3",
            "wss://0x7f.1",
            "wss://[::1",
            "wss://[zz]",
            "wss://h/a//b",
            "wss://h/../b",
            "wss://h/a b",
        ] {
            let e = p(s).unwrap_err();
            assert!(!e.contains("TESTKEY"), "{e}");
        }
    }
}
