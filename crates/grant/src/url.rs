//! Service URLs (spec 9.5): `https://[credential@]host[:port][/path]`,
//! plus `http://` only to loopback, or to private and link-local addresses
//! with the service kind's opt-in (the broker's `allow_plain_private`,
//! 8.7). No query, no fragment; the credential at most 128 bytes of
//! printable ASCII without `:`, `/`, `@`; the path at most 256 bytes.
//! Complete (WP-0); fuzzed by WP-GRANTC (`service_url`).
//!
//! The credential is held in a buffer wiped on drop; `Debug` and
//! `Display` show the URL redacted (`https://••••@host`), so neither a log
//! line nor a panic message can carry it.

use std::net::IpAddr;

use hermitty_crypto::zeroize::Zeroizing;

use crate::{GrantError, Service};

/// The longest URL accepted (the `ServiceSet` cap).
const MAX_URL: usize = 2048;
/// The longest credential (9.5).
const MAX_CREDENTIAL: usize = 128;
/// The longest path (9.5).
const MAX_PATH: usize = 256;
/// The longest host name (RFC 1035).
const MAX_HOST: usize = 253;
/// What the redacted form shows in place of a credential.
pub(crate) const MASK: &str = "\u{2022}\u{2022}\u{2022}\u{2022}";

/// A parsed service URL. The credential is opaque to every component
/// (9.1).
#[derive(Clone, PartialEq, Eq)]
pub struct ServiceUrl {
    kind: Service,
    https: bool,
    /// Lowercase host name, IPv4 literal, or `[IPv6]` literal.
    host: String,
    port: Option<u16>,
    /// Empty or starting with `/`.
    path: String,
    credential: Option<Zeroizing<String>>,
}

impl ServiceUrl {
    /// Parses `s` for service `kind`; plain `http` only to loopback.
    pub fn parse(s: &str, kind: Service) -> Result<Self, GrantError> {
        Self::parse_with(s, kind, false)
    }

    /// [`ServiceUrl::parse`], with plain `http` also to private and
    /// link-local addresses when `allow_plain_private` (8.7).
    pub fn parse_with(
        s: &str,
        kind: Service,
        allow_plain_private: bool,
    ) -> Result<Self, GrantError> {
        if s.len() > MAX_URL {
            return Err(GrantError::Invalid("service URL (too long)"));
        }
        if !s.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(GrantError::Invalid("service URL (not printable ASCII)"));
        }
        let (https, rest) = if let Some(r) = strip_prefix_ci(s, "https://") {
            (true, r)
        } else if let Some(r) = strip_prefix_ci(s, "http://") {
            (false, r)
        } else {
            return Err(GrantError::Invalid("service URL (scheme)"));
        };
        if rest.contains(['?', '#']) {
            return Err(GrantError::Invalid("service URL (query or fragment)"));
        }
        let (authority, path) = match rest.find('/') {
            Some(i) => rest.split_at(i),
            None => (rest, ""),
        };
        if path.len() > MAX_PATH {
            return Err(GrantError::Invalid("service URL (path too long)"));
        }
        if !path_ok(path) {
            return Err(GrantError::Invalid("service URL (path)"));
        }
        let (credential, hostport) = match authority.rsplit_once('@') {
            Some((c, h)) => (Some(c), h),
            None => (None, authority),
        };
        if credential.is_some_and(|c| !credential_ok(c)) {
            return Err(GrantError::Invalid("service URL (credential)"));
        }
        let (host, port) = split_host_port(hostport)?;
        let ip = host_ip(&host);
        if !https {
            let allowed = match ip {
                Some(a) if a.is_loopback() => true,
                Some(a) => allow_plain_private && is_private(a),
                None => host == "localhost",
            };
            if !allowed {
                return Err(GrantError::Invalid(
                    "service URL (plain http only to loopback or an allowed private address)",
                ));
            }
        }
        Ok(Self {
            kind,
            https,
            host,
            port,
            path: path.to_owned(),
            credential: credential.map(|c| Zeroizing::new(c.to_owned())),
        })
    }

    /// The service this URL is for.
    #[must_use]
    pub fn kind(&self) -> Service {
        self.kind
    }

    /// The URL without its credential (what TOML stores, 9.5).
    #[must_use]
    pub fn base(&self) -> String {
        self.render(None)
    }

    /// The origin (`scheme://host[:port]`), which the exchange pins (9.6).
    #[must_use]
    pub fn origin(&self) -> String {
        let mut s = self.render(None);
        s.truncate(s.len() - self.path.len());
        s
    }

    /// The URL of an endpoint below this URL's path (`suffix` starts with
    /// `/`, for example `/v1/grant`), without the credential: a trailing
    /// `/` of the path is not doubled (`https://h/base/` and
    /// `https://h/base` both give `https://h/base/v1/grant`).
    #[must_use]
    pub fn endpoint(&self, suffix: &str) -> String {
        let mut s = self.base();
        if s.ends_with('/') {
            s.pop();
        }
        s.push_str(suffix);
        s
    }

    /// The credential, if any (the bearer of `/v1/grant` and `/v1/deny`).
    #[must_use]
    pub fn credential(&self) -> Option<&str> {
        self.credential.as_ref().map(|c| c.as_str())
    }

    /// The URL with its credential replaced by `••••` (9.5).
    #[must_use]
    pub fn redacted(&self) -> String {
        self.render(self.credential.as_ref().map(|_| MASK))
    }

    /// The same URL with another credential (or none).
    #[must_use]
    pub fn with_credential(&self, credential: Option<&str>) -> Option<Self> {
        let mut u = self.clone();
        u.credential = None;
        if let Some(c) = credential {
            // Checked in place: a probe URL built around it would be one
            // more copy of the credential that nothing wipes.
            if !credential_ok(c) {
                return None;
            }
            u.credential = Some(Zeroizing::new(c.to_owned()));
        }
        Some(u)
    }

    fn render(&self, credential: Option<&str>) -> String {
        let mut s = String::from(if self.https { "https://" } else { "http://" });
        if let Some(c) = credential {
            s.push_str(c);
            s.push('@');
        }
        s.push_str(&self.host);
        if let Some(p) = self.port {
            s.push(':');
            s.push_str(&p.to_string());
        }
        s.push_str(&self.path);
        s
    }
}

impl std::fmt::Debug for ServiceUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("ServiceUrl").field(&self.redacted()).finish()
    }
}

impl std::fmt::Display for ServiceUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.redacted())
    }
}

/// A credential (9.5): 1 to 128 bytes of printable ASCII without `:`,
/// `/`, `@` (nor `?` or `#`, which would end the authority).
fn credential_ok(c: &str) -> bool {
    !c.is_empty()
        && c.len() <= MAX_CREDENTIAL
        && c.bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b':' | b'/' | b'@' | b'?' | b'#'))
}

/// A path (9.5): empty, or `/` followed by RFC 3986 path characters
/// without percent-encoding (so no other URL parser reads it differently),
/// with no dot segments and no empty segments (one trailing `/` aside).
fn path_ok(path: &str) -> bool {
    if path.is_empty() {
        return true;
    }
    let chars_ok = path
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:/".contains(&b));
    let Some(body) = path.strip_prefix('/') else {
        return false;
    };
    let body = body.strip_suffix('/').unwrap_or(body);
    chars_ok
        && (body.is_empty()
            || body
                .split('/')
                .all(|seg| !seg.is_empty() && seg != "." && seg != ".."))
}

fn strip_prefix_ci<'a>(s: &'a str, p: &str) -> Option<&'a str> {
    let head = s.get(..p.len())?;
    head.eq_ignore_ascii_case(p).then(|| &s[p.len()..])
}

fn split_host_port(hp: &str) -> Result<(String, Option<u16>), GrantError> {
    let bad = || GrantError::Invalid("service URL (host)");
    let (host, port) = if let Some(rest) = hp.strip_prefix('[') {
        let (h, after) = rest.split_once(']').ok_or_else(bad)?;
        let _: std::net::Ipv6Addr = h.parse().map_err(|_| bad())?;
        let port = match after {
            "" => None,
            p => Some(p.strip_prefix(':').ok_or_else(bad)?),
        };
        (format!("[{}]", h.to_ascii_lowercase()), port)
    } else {
        let (h, port) = match hp.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (hp, None),
        };
        let valid = !h.is_empty()
            && h.len() <= MAX_HOST
            && h.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            });
        if !valid {
            return Err(bad());
        }
        // A name whose last label is a number is an IPv4 address to other
        // URL parsers (WHATWG's "ends in a number"): only the plain
        // dotted-quad form is accepted, so every reader sees one address.
        let last = h.rsplit('.').next().unwrap_or(h).to_ascii_lowercase();
        let numeric = last.bytes().all(|b| b.is_ascii_digit())
            || last
                .strip_prefix("0x")
                .is_some_and(|x| x.bytes().all(|b| b.is_ascii_hexdigit()));
        if numeric && h.parse::<std::net::Ipv4Addr>().is_err() {
            return Err(bad());
        }
        (h.to_ascii_lowercase(), port)
    };
    let port = match port {
        None => None,
        Some(p) => {
            let digits_ok = !p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit());
            let n: u16 = p
                .parse()
                .ok()
                .filter(|n| digits_ok && *n != 0)
                .ok_or(GrantError::Invalid("service URL (port)"))?;
            Some(n)
        }
    };
    Ok((host, port))
}

fn host_ip(host: &str) -> Option<IpAddr> {
    let h = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    h.parse().ok()
}

/// Loopback, RFC 1918, RFC 6598, link-local, IPv6 unique local and
/// link-local (the Phase 5 relay's private set, Phase 5 spec 15.4).
fn is_private(a: IpAddr) -> bool {
    match a {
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

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "TESTKEY-0123456789";

    fn p(s: &str) -> Result<ServiceUrl, GrantError> {
        ServiceUrl::parse(s, Service::Relay)
    }

    #[test]
    fn splits_the_credential_and_redacts_it_everywhere() {
        let u = p(&format!("https://{KEY}@Relay.Example:8443/base")).unwrap();
        assert_eq!(u.credential(), Some(KEY));
        assert_eq!(u.base(), "https://relay.example:8443/base");
        assert_eq!(u.origin(), "https://relay.example:8443");
        assert_eq!(
            u.redacted(),
            format!("https://{MASK}@relay.example:8443/base")
        );
        for shown in [format!("{u:?}"), format!("{u}"), u.redacted()] {
            assert!(!shown.contains(KEY), "{shown}");
            assert!(!shown.contains("TESTKEY"), "{shown}");
        }
        let none = p("https://relay.example").unwrap();
        assert_eq!(none.credential(), None);
        assert_eq!(none.redacted(), "https://relay.example");
        assert_eq!(
            none.with_credential(Some(KEY)).unwrap().credential(),
            Some(KEY)
        );
        assert!(none.with_credential(Some("a:b")).is_none());
    }

    #[test]
    fn refuses_what_9_5_refuses() {
        for bad in [
            "ftp://h",
            "https://",
            "https://h?x=1",
            "https://h#f",
            "https://@h",
            "https://a:b@h",
            "https://a/b@h",
            "https://h:0",
            "https://h:65536",
            "https://h:12a",
            "https://-h",
            "https://h h",
            "https://[::1",
            "https://[nope]",
            "https://h/../x",
            "http://relay.example",
            "http://10.0.0.1",
            "http://[fe80::1]",
            "https://h/%2e%2e/x",
            "https://h/a%20b",
            "https://h//x",
            "https://h/./x",
            "https://h/a/.",
            "https://h/a/..",
            "https://h/a\\b",
            "https://h/a@b",
            "https://127.1",
            "https://0x7f000001",
            "https://2130706433",
            "https://h.123",
            "https://h.0x1f",
            "https://01.2.3.4",
            "https://h\u{e9}",
            "https://h.example.",
        ] {
            assert!(p(bad).is_err(), "{bad}");
        }
        for ok in [
            "https://h/",
            "https://h/a/b/",
            "https://h.example/v-1.2/~x",
            "https://192.168.1.1:443/x",
            "https://h.0x1g",
            "https://a\\b@h",
            "HTTPS://H",
        ] {
            assert!(p(ok).is_ok(), "{ok}");
        }
        let long_cred = format!("https://{}@h", "c".repeat(129));
        assert!(p(&long_cred).is_err());
        let long_path = format!("https://h/{}", "p".repeat(256));
        assert!(p(&long_path).is_err());
    }

    #[test]
    fn plain_http_needs_loopback_or_the_private_opt_in() {
        for ok in [
            "http://127.0.0.1:8080",
            "http://[::1]:9",
            "http://localhost/x",
        ] {
            assert!(p(ok).is_ok(), "{ok}");
        }
        for private in [
            "http://10.1.2.3",
            "http://192.168.1.1:80",
            "http://100.64.0.7",
            "http://169.254.0.1",
            "http://[fd00::1]",
            "http://[fe80::1]",
        ] {
            assert!(p(private).is_err(), "{private}");
            assert!(
                ServiceUrl::parse_with(private, Service::Tunnel, true).is_ok(),
                "{private}"
            );
        }
        assert!(ServiceUrl::parse_with("http://8.8.8.8", Service::Tunnel, true).is_err());
        assert!(ServiceUrl::parse_with("http://100.128.0.1", Service::Tunnel, true).is_err());
    }
}
