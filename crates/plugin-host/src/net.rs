//! The network broker's policy layer (spec 6.9): `net.fetch` for
//! components.
//!
//! The broker parses the URL, matches it against the plugin's granted
//! `net:` patterns, resolves the name, refuses loopback, link-local,
//! private and other special addresses unless the pattern names the host
//! literally, hands the request to the [`NetTransport`] pinned to the
//! addresses it checked (so a second lookup cannot rebind the name),
//! follows redirects itself (each target checked again, at most
//! [`MAX_REDIRECTS`]) and caps sizes, time and concurrency. It adds
//! nothing to a request: no cookies, no cache, no credentials of its own
//! (and `Authorization` is dropped when a redirect leaves the origin).
//!
//! The transport (TLS with the platform's roots) is injected. This crate
//! does not link an HTTPS stack: [`UnavailableTransport`] is the default
//! until the registry work's transport (ADR 0108: one HTTPS stack in the
//! product) is wired in by the shell.

use std::net::{IpAddr, SocketAddr, ToSocketAddrs as _};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Largest request or response body.
pub const MAX_BODY: usize = 8 << 20;
/// Default timeout.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_millis(15_000);
/// Longest timeout a plugin may ask for.
pub const MAX_TIMEOUT: Duration = Duration::from_millis(60_000);
/// Requests in flight per plugin.
pub const MAX_CONCURRENT: usize = 4;
/// Redirects followed.
pub const MAX_REDIRECTS: usize = 5;
/// Most request headers.
pub const MAX_HEADERS: usize = 64;

/// Why a fetch failed (mapped to the WIT `error`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NetError {
    /// No granted pattern matches (`denied`).
    Denied(String),
    /// Malformed request or over a limit (`invalid`).
    Invalid(String),
    /// Too many requests in flight (`limited`).
    Limited,
    /// No transport in this build (`unsupported`).
    Unsupported(String),
    /// The transport failed (`other`).
    Failed(String),
}

/// A parsed `http(s)` URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Url {
    /// `https` or `http`.
    pub scheme: String,
    /// Host, lower-case; IPv6 without brackets.
    pub host: String,
    /// Port (explicit or the scheme's default).
    pub port: u16,
    /// Path and query, starting with `/`.
    pub path: String,
}

impl Url {
    /// Parses an absolute `http` or `https` URL. User info, fragments and
    /// non-ASCII hosts are refused.
    pub fn parse(s: &str) -> Result<Self, String> {
        if s.len() > 8192 || s.chars().any(|c| c.is_control() || c == ' ') {
            return Err("bad characters or too long".into());
        }
        let (scheme, rest) = s.split_once("://").ok_or("not an absolute URL")?;
        let scheme = scheme.to_ascii_lowercase();
        let default_port = match scheme.as_str() {
            "https" => 443,
            "http" => 80,
            _ => return Err(format!("scheme {scheme:?} is not allowed")),
        };
        let rest = rest.split('#').next().unwrap_or("");
        let (authority, path) = match rest.find(['/', '?']) {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        let path = if path.starts_with('?') {
            format!("/{path}")
        } else {
            path.to_owned()
        };
        if authority.contains('@') {
            return Err("credentials in URLs are not allowed".into());
        }
        let (host, port) = if let Some(r) = authority.strip_prefix('[') {
            let (h, after) = r.split_once(']').ok_or("bad IPv6 literal")?;
            let port = match after.strip_prefix(':') {
                Some(p) => Some(p),
                None if after.is_empty() => None,
                None => return Err("bad authority".into()),
            };
            h.parse::<std::net::Ipv6Addr>()
                .map_err(|_| "bad IPv6 literal")?;
            (h.to_ascii_lowercase(), port)
        } else {
            match authority.rsplit_once(':') {
                Some((h, p)) => (h.to_ascii_lowercase(), Some(p)),
                None => (authority.to_ascii_lowercase(), None),
            }
        };
        let port = match port {
            Some(p) => p.parse::<u16>().map_err(|_| "bad port")?,
            None => default_port,
        };
        if host.is_empty()
            || host.len() > 253
            || !host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':'))
        {
            return Err("bad host".into());
        }
        Ok(Self {
            scheme,
            host,
            port,
            path,
        })
    }

    /// `scheme://host:port`.
    pub fn origin(&self) -> String {
        format!("{}://{}:{}", self.scheme, self.host, self.port)
    }

    /// Back to text.
    pub fn to_url_string(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        format!("{}://{}:{}{}", self.scheme, host, self.port, self.path)
    }

    /// Resolves `location` (absolute, or relative to this URL).
    pub fn join(&self, location: &str) -> Result<Self, String> {
        if location.contains("://") {
            return Self::parse(location);
        }
        if location.starts_with("//") {
            return Self::parse(&format!("{}:{location}", self.scheme));
        }
        let path = if location.starts_with('/') {
            location.to_owned()
        } else {
            let base = self.path.split('?').next().unwrap_or("/");
            let dir = &base[..base.rfind('/').map_or(0, |i| i + 1)];
            format!("{dir}{location}")
        };
        Self::parse(&format!(
            "{}://{}{}",
            self.scheme,
            if self.host.contains(':') {
                format!("[{}]:{}", self.host, self.port)
            } else {
                format!("{}:{}", self.host, self.port)
            },
            path
        ))
    }
}

/// One `net:` pattern: `scheme://host[:port][/path-prefix*]`, the host
/// with an optional leading `*.` label wildcard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pattern {
    scheme: String,
    /// Host without the wildcard.
    host: String,
    wildcard: bool,
    port: Option<u16>,
    /// Path; `prefix` when it ended in `*`.
    path: String,
    prefix: bool,
}

impl Pattern {
    /// Parses a pattern from a manifest `net:` scope entry.
    pub fn parse(s: &str) -> Result<Self, String> {
        let (scheme, rest) = s.split_once("://").ok_or("pattern needs a scheme")?;
        let scheme = scheme.to_ascii_lowercase();
        if scheme != "https" && scheme != "http" {
            return Err("pattern scheme must be https or http".into());
        }
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/*"),
        };
        let (wildcard, authority) = match authority.strip_prefix("*.") {
            Some(a) => (true, a),
            None => (false, authority),
        };
        // Parse the authority like a URL's to share the host rules.
        let u = Url::parse(&format!("{scheme}://{authority}/"))?;
        let explicit_port = authority.rsplit_once(':').is_some() && !authority.ends_with(']');
        let (path, prefix) = match path.strip_suffix('*') {
            Some(p) => (p.to_owned(), true),
            None => (path.to_owned(), false),
        };
        if path.contains('*') {
            return Err("`*` only at the end of the path".into());
        }
        if wildcard && u.host.parse::<IpAddr>().is_ok() {
            return Err("no wildcard on an address".into());
        }
        Ok(Self {
            scheme,
            host: u.host,
            wildcard,
            port: explicit_port.then_some(u.port),
            path,
            prefix,
        })
    }

    /// Whether `url` matches.
    pub fn matches(&self, url: &Url) -> bool {
        if url.scheme != self.scheme {
            return false;
        }
        let host_ok = if self.wildcard {
            url.host
                .strip_suffix(&self.host)
                .is_some_and(|h| h.ends_with('.') && h.len() > 1)
        } else {
            url.host == self.host
        };
        if !host_ok {
            return false;
        }
        let default_port = if self.scheme == "https" { 443 } else { 80 };
        if url.port != self.port.unwrap_or(default_port) {
            return false;
        }
        if self.prefix {
            url.path.starts_with(&self.path)
        } else {
            url.path == self.path || url.path.split('?').next() == Some(self.path.as_str())
        }
    }

    /// The pattern names this host literally (an address or `localhost`,
    /// without a wildcard): special addresses are allowed for it.
    pub fn names_host_literally(&self) -> bool {
        !self.wildcard && (self.host.parse::<IpAddr>().is_ok() || self.host == "localhost")
    }
}

/// Loopback, private, link-local, unspecified, multicast, shared and
/// documentation ranges: not reachable unless named literally.
pub fn is_special(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => {
            let o = a.octets();
            a.is_loopback()
                || a.is_private()
                || a.is_link_local()
                || a.is_unspecified()
                || a.is_broadcast()
                || a.is_multicast()
                || a.is_documentation()
                || o[0] == 0
                || (o[0] == 100 && (64..128).contains(&o[1]))
                || (o[0] == 192 && o[1] == 0 && o[2] == 0)
                || o[0] >= 240
        }
        IpAddr::V6(a) => {
            let s = a.segments();
            if let Some(v4) = a.to_ipv4_mapped() {
                return is_special(IpAddr::V4(v4));
            }
            a.is_loopback()
                || a.is_unspecified()
                || a.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00
                || (s[0] & 0xffc0) == 0xfe80
                || (s[0] & 0xffc0) == 0xfec0
                || (s[0] == 0x2001 && s[1] == 0x0db8)
                || (s[0] == 0x0064 && s[1] == 0xff9b)
                || (s[0] == 0x2002)
        }
    }
}

/// A request as the transport receives it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetRequest {
    /// Method (upper case token).
    pub method: String,
    /// The URL.
    pub url: Url,
    /// Connect only to these addresses (checked by the broker).
    pub addrs: Vec<SocketAddr>,
    /// Headers as the plugin sent them (filtered).
    pub headers: Vec<(String, String)>,
    /// Body.
    pub body: Vec<u8>,
    /// Time left.
    pub timeout: Duration,
}

/// A response from the transport.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetResponse {
    /// Status.
    pub status: u16,
    /// Headers.
    pub headers: Vec<(String, String)>,
    /// Body (at most the limit given).
    pub body: Vec<u8>,
}

/// Performs one HTTP exchange: TLS with the platform's roots for `https`,
/// connecting only to `request.addrs`, never following redirects, no
/// cookies, no cache, no credentials of its own, the system proxy setting
/// only. A body over `max_body` fails.
pub trait NetTransport: Send + Sync {
    /// One exchange.
    fn send(&self, request: &NetRequest, max_body: usize) -> Result<NetResponse, NetError>;
}

/// The default transport: no HTTPS stack linked into the host yet (see
/// the module documentation); every request fails with `unsupported`
/// after every policy check passed.
#[derive(Debug, Default)]
pub struct UnavailableTransport;

impl NetTransport for UnavailableTransport {
    fn send(&self, _: &NetRequest, _: usize) -> Result<NetResponse, NetError> {
        Err(NetError::Unsupported(
            "HTTPS for plugins is not available in this build".into(),
        ))
    }
}

/// Name resolution.
pub trait Resolver: Send + Sync {
    /// Addresses of `host:port`.
    fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, String>;
}

/// The system resolver.
#[derive(Debug, Default)]
pub struct SystemResolver;

impl Resolver for SystemResolver {
    fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, String> {
        (host, port)
            .to_socket_addrs()
            .map(Iterator::collect)
            .map_err(|e| e.to_string())
    }
}

/// Headers the broker refuses to pass (connection management is the
/// transport's; cookies and proxy credentials would be ambient state).
fn forbidden_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "host"
            | "content-length"
            | "transfer-encoding"
            | "connection"
            | "keep-alive"
            | "upgrade"
            | "te"
            | "trailer"
            | "proxy-authorization"
            | "proxy-connection"
            | "cookie"
    )
}

/// The plugin's request, as WIT gives it.
#[derive(Clone, Debug, Default)]
pub struct FetchRequest {
    /// Method.
    pub method: String,
    /// URL.
    pub url: String,
    /// Headers.
    pub headers: Vec<(String, String)>,
    /// Body.
    pub body: Vec<u8>,
    /// Timeout in ms.
    pub timeout_ms: Option<u32>,
}

/// Counts requests in flight for one plugin.
#[derive(Debug, Default)]
pub struct InFlight(AtomicUsize);

struct Slot<'a>(&'a InFlight);

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Checks and performs one fetch. `patterns` are the plugin's granted
/// `net:` scope entries; `on_use` is called with the host of every request
/// sent (the capability log).
pub fn fetch(
    patterns: &[String],
    request: FetchRequest,
    transport: &dyn NetTransport,
    resolver: &dyn Resolver,
    in_flight: &InFlight,
    on_use: &mut dyn FnMut(&Url),
) -> Result<NetResponse, NetError> {
    fetch_with(
        patterns, None, request, transport, resolver, in_flight, on_use,
    )
}

/// What one notification channel's `deliver` call adds to the plugin's
/// grants (remote-sessions spec 14.1, owner question 32), set by the host
/// for the duration of that call only.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CallNet {
    /// The channel's `allow_private` host: exactly this host
    /// (case-insensitive) may resolve to private and other special
    /// addresses.
    pub allow_private: Option<String>,
    /// The channel's own endpoint as one capability string:
    /// `net:<scheme>://<host>:<port>/*` (every path of exactly that
    /// origin) or `net.connect:<host>:<port>`.
    pub grant: Option<String>,
}

impl CallNet {
    /// The `net:` grant as a pattern: exactly one origin (no wildcard,
    /// an explicit port, every path). Anything else grants nothing.
    pub fn fetch_pattern(&self) -> Option<Pattern> {
        let p = self.grant.as_deref()?.strip_prefix("net:")?;
        let host_part = p.split_once("://")?.1;
        let authority = &host_part[..host_part.find('/')?];
        let explicit_port = authority.rsplit_once(':').is_some() && !authority.ends_with(']');
        let pat = Pattern::parse(p).ok()?;
        (explicit_port && !pat.wildcard && pat.prefix && pat.path == "/").then_some(pat)
    }

    /// Whether `host` is the `allow_private` host.
    pub fn excepts(&self, host: &str) -> bool {
        self.allow_private
            .as_deref()
            .is_some_and(|h| h.eq_ignore_ascii_case(host))
    }
}

/// [`fetch`] with a notification channel's `allow_private` exception
/// (remote-sessions spec 14.1): `private_host`, exactly (case-insensitive),
/// may resolve to private and other special addresses. Nothing else
/// changes: the pattern must still match, plain `http` still needs a
/// literal pattern, and a redirect to another host gets no exception.
pub fn fetch_with(
    patterns: &[String],
    private_host: Option<&str>,
    request: FetchRequest,
    transport: &dyn NetTransport,
    resolver: &dyn Resolver,
    in_flight: &InFlight,
    on_use: &mut dyn FnMut(&Url),
) -> Result<NetResponse, NetError> {
    let call = CallNet {
        allow_private: private_host.map(str::to_owned),
        grant: None,
    };
    fetch_for_call(
        patterns, &call, request, transport, resolver, in_flight, on_use,
    )
}

/// [`fetch_with`] during a channel's `deliver` call: besides the
/// manifest's patterns, the channel's own endpoint ([`CallNet::grant`])
/// is admitted. That grant never names a host literally: a private or
/// other special address needs the channel's `allow_private` for that
/// host; plain `http` under it goes only to the `allow_private` host and
/// only when every address it resolves to is special (never in clear
/// text over the internet); and a request it admitted follows no
/// redirect that leaves its origin.
pub fn fetch_for_call(
    patterns: &[String],
    call: &CallNet,
    request: FetchRequest,
    transport: &dyn NetTransport,
    resolver: &dyn Resolver,
    in_flight: &InFlight,
    on_use: &mut dyn FnMut(&Url),
) -> Result<NetResponse, NetError> {
    let call_pattern = call.fetch_pattern();
    if patterns.is_empty() && call_pattern.is_none() {
        return Err(NetError::Denied("net".into()));
    }
    let patterns: Vec<Pattern> = patterns
        .iter()
        .filter_map(|p| Pattern::parse(p).ok())
        .collect();
    let method = request.method.to_ascii_uppercase();
    if method.is_empty() || method.len() > 16 || !method.bytes().all(|b| b.is_ascii_uppercase()) {
        return Err(NetError::Invalid("bad method".into()));
    }
    if request.body.len() > MAX_BODY {
        return Err(NetError::Invalid("request body over 8 MiB".into()));
    }
    if request.headers.len() > MAX_HEADERS {
        return Err(NetError::Invalid("too many headers".into()));
    }
    let mut headers = Vec::new();
    for (k, v) in request.headers {
        if k.is_empty()
            || k.len() > 128
            || !k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || v.len() > 8192
            || v.chars().any(|c| c.is_control())
        {
            return Err(NetError::Invalid(format!("bad header {k:?}")));
        }
        if forbidden_header(&k) {
            return Err(NetError::Invalid(format!(
                "header {k:?} is set by the host"
            )));
        }
        headers.push((k, v));
    }
    let timeout = request
        .timeout_ms
        .map_or(DEFAULT_TIMEOUT, |t| Duration::from_millis(u64::from(t)))
        .min(MAX_TIMEOUT);
    if in_flight.0.fetch_add(1, Ordering::AcqRel) >= MAX_CONCURRENT {
        in_flight.0.fetch_sub(1, Ordering::AcqRel);
        return Err(NetError::Limited);
    }
    let _slot = Slot(in_flight);
    let start = Instant::now();
    let mut url = Url::parse(&request.url).map_err(NetError::Invalid)?;
    let mut method = method;
    let mut body = request.body;
    for hop in 0..=MAX_REDIRECTS {
        // The denial names the origin only: a path or query can carry a
        // token (Telegram, Slack and Discord put it in the path).
        let (literal, by_call) = match patterns.iter().find(|p| p.matches(&url)) {
            Some(p) => (p.names_host_literally(), false),
            None if call_pattern.as_ref().is_some_and(|p| p.matches(&url)) => (false, true),
            None => return Err(NetError::Denied(format!("net:{}", url.origin()))),
        };
        if url.scheme == "http" && !literal && !by_call {
            return Err(NetError::Denied(
                "plain http only to a host the pattern names literally".into(),
            ));
        }
        let addrs = resolver
            .resolve(&url.host, url.port)
            .map_err(NetError::Failed)?;
        if addrs.is_empty() {
            return Err(NetError::Failed("the name has no addresses".into()));
        }
        let excepted = call.excepts(&url.host);
        if by_call
            && url.scheme == "http"
            && !(excepted && addrs.iter().all(|a| is_special(a.ip())))
        {
            return Err(NetError::Denied(
                "plain http only to the channel's allow_private host on a private address".into(),
            ));
        }
        if !literal && !excepted && addrs.iter().any(|a| is_special(a.ip())) {
            return Err(NetError::Denied(format!(
                "{} resolves to a local or private address",
                url.host
            )));
        }
        let left = timeout
            .checked_sub(start.elapsed())
            .ok_or_else(|| NetError::Failed("timed out".into()))?;
        on_use(&url);
        let req = NetRequest {
            method: method.clone(),
            url: url.clone(),
            addrs,
            headers: headers.clone(),
            body: body.clone(),
            timeout: left,
        };
        let resp = transport.send(&req, MAX_BODY)?;
        if resp.body.len() > MAX_BODY {
            return Err(NetError::Invalid("response body over 8 MiB".into()));
        }
        if !matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
            return Ok(resp);
        }
        if hop == MAX_REDIRECTS {
            return Err(NetError::Failed("too many redirects".into()));
        }
        let location = resp
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("location"))
            .map(|(_, v)| v.clone())
            .ok_or_else(|| NetError::Failed("redirect without a location".into()))?;
        let next = url.join(&location).map_err(NetError::Failed)?;
        if by_call && next.origin() != url.origin() {
            return Err(NetError::Denied(
                "a redirect leaves the channel's endpoint".into(),
            ));
        }
        if next.origin() != url.origin() {
            headers.retain(|(k, _)| !k.eq_ignore_ascii_case("authorization"));
        }
        if matches!(resp.status, 301..=303) && method != "GET" && method != "HEAD" {
            method = "GET".into();
            body.clear();
        }
        url = next;
    }
    Err(NetError::Failed("too many redirects".into()))
}

/// `message` without `url`'s path and query: what the host logs or
/// returns about a request names its origin only, because a path or query
/// can carry a token (remote-sessions threat model: secrets in URLs). Any
/// text quoting the request URL, whole or from its path on, is cut to the
/// origin.
pub fn scrub_url(message: &str, url: &str) -> String {
    let Ok(u) = Url::parse(url) else {
        // Not a URL we would send: nothing of it may appear either.
        return if url.len() > 1 && message.contains(url) {
            message.replace(url, "<url>")
        } else {
            message.to_owned()
        };
    };
    let origin = u.origin();
    let mut out = message.replace(url, &origin);
    out = out.replace(&u.to_url_string(), &origin);
    if u.path.len() > 1 {
        out = out.replace(&u.path, "/\u{2026}");
        // The path without its query, and the query alone.
        if let Some((p, q)) = u.path.split_once('?') {
            if p.len() > 1 {
                out = out.replace(p, "/\u{2026}");
            }
            if !q.is_empty() {
                out = out.replace(q, "\u{2026}");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn denials_and_errors_name_the_origin_never_the_path() {
        let token_url = "https://api.telegram.org/bot123456:SECRET-tok/sendMessage?chat_id=9";
        let r = fetch_with(
            &["https://example.com/*".into()],
            None,
            FetchRequest {
                method: "POST".into(),
                url: token_url.into(),
                headers: Vec::new(),
                body: Vec::new(),
                timeout_ms: None,
            },
            &NoNet,
            &NoResolve,
            &InFlight::default(),
            &mut |_| {},
        );
        match r {
            Err(NetError::Denied(m)) => {
                assert_eq!(m, "net:https://api.telegram.org:443");
            }
            other => panic!("{other:?}"),
        }
        for m in [
            format!("connect to {token_url} failed"),
            "GET /bot123456:SECRET-tok/sendMessage?chat_id=9: 404".to_owned(),
            "bad request: /bot123456:SECRET-tok/sendMessage".to_owned(),
            "query chat_id=9 rejected".to_owned(),
        ] {
            let s = scrub_url(&m, token_url);
            assert!(
                !s.contains("SECRET") && !s.contains("chat_id"),
                "{m} -> {s}"
            );
        }
        assert_eq!(
            scrub_url("timed out", token_url),
            "timed out",
            "nothing else changes"
        );
        let hook = "https://hooks.slack.com/services/T0/B0/XSECRETX";
        let s = scrub_url(&format!("refused: {hook}"), hook);
        assert_eq!(s, "refused: https://hooks.slack.com:443");
    }

    struct NoNet;
    impl NetTransport for NoNet {
        fn send(&self, _: &NetRequest, _: usize) -> Result<NetResponse, NetError> {
            Err(NetError::Failed("no network in tests".into()))
        }
    }
    struct NoResolve;
    impl Resolver for NoResolve {
        fn resolve(&self, _: &str, _: u16) -> Result<Vec<std::net::SocketAddr>, String> {
            Err("no resolver in tests".into())
        }
    }

    #[test]
    fn urls_and_patterns() {
        let u = Url::parse("https://API.example.com/v1/x?y=1#frag").unwrap();
        assert_eq!(u.host, "api.example.com");
        assert_eq!(u.port, 443);
        assert_eq!(u.path, "/v1/x?y=1");
        assert!(Url::parse("https://user:pw@example.com/").is_err());
        assert!(Url::parse("ftp://example.com/").is_err());
        assert!(Url::parse("https://[::1]:8443/").is_ok());
        let p = Pattern::parse("https://*.example.com/v1/*").unwrap();
        assert!(p.matches(&Url::parse("https://api.example.com/v1/x").unwrap()));
        assert!(!p.matches(&Url::parse("https://example.com/v1/x").unwrap()));
        assert!(!p.matches(&Url::parse("https://evil-example.com/v1/x").unwrap()));
        assert!(!p.matches(&Url::parse("https://api.example.com/v2/x").unwrap()));
        assert!(!p.matches(&Url::parse("http://api.example.com/v1/x").unwrap()));
        assert!(!p.matches(&Url::parse("https://api.example.com:444/v1/x").unwrap()));
        let exact = Pattern::parse("https://example.com/status").unwrap();
        assert!(exact.matches(&Url::parse("https://example.com/status").unwrap()));
        assert!(!exact.matches(&Url::parse("https://example.com/status2").unwrap()));
        let any = Pattern::parse("https://example.com").unwrap();
        assert!(any.matches(&Url::parse("https://example.com/anything").unwrap()));
        assert!(Pattern::parse("https://*.1.2.3.4/").is_err());
        assert!(
            Pattern::parse("http://127.0.0.1:8080/*")
                .unwrap()
                .names_host_literally()
        );
        let rel = Url::parse("https://a.example/x/y").unwrap();
        assert_eq!(rel.join("z").unwrap().path, "/x/z");
        assert_eq!(rel.join("/q").unwrap().path, "/q");
        assert_eq!(rel.join("https://b.example/").unwrap().host, "b.example");
    }

    #[test]
    fn special_addresses() {
        for a in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "0.0.0.0",
            "100.64.0.1",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
        ] {
            assert!(is_special(a.parse().unwrap()), "{a}");
        }
        assert!(!is_special("93.184.216.34".parse().unwrap()));
        assert!(!is_special("2606:2800:220:1::1".parse().unwrap()));
    }

    struct Map(Vec<(&'static str, &'static str)>);
    impl Resolver for Map {
        fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, String> {
            self.0
                .iter()
                .filter(|(h, _)| *h == host)
                .map(|(_, a)| Ok(SocketAddr::new(a.parse().unwrap(), port)))
                .collect()
        }
    }

    struct Script(Mutex<Vec<NetResponse>>, Mutex<Vec<NetRequest>>);
    impl NetTransport for Script {
        fn send(&self, r: &NetRequest, _: usize) -> Result<NetResponse, NetError> {
            self.1.lock().unwrap().push(r.clone());
            Ok(self.0.lock().unwrap().remove(0))
        }
    }

    fn resp(status: u16, location: Option<&str>) -> NetResponse {
        NetResponse {
            status,
            headers: location
                .map(|l| vec![("Location".to_owned(), l.to_owned())])
                .unwrap_or_default(),
            body: Vec::new(),
        }
    }

    #[test]
    fn the_allow_private_exception_names_one_host_for_one_call() {
        let resolver = Map(vec![
            ("ntfy.lan", "192.168.1.5"),
            ("other.lan", "192.168.1.6"),
        ]);
        let pats = vec!["https://*.lan/*".to_owned()];
        let inf = InFlight::default();
        let req = |url: &str| FetchRequest {
            method: "POST".into(),
            url: url.into(),
            ..Default::default()
        };
        let t = Script(
            Mutex::new(vec![
                resp(200, None),
                resp(302, Some("https://other.lan/x")),
            ]),
            Mutex::new(vec![]),
        );
        // Without the exception: refused (SSRF into the LAN).
        assert!(matches!(
            fetch(
                &pats,
                req("https://ntfy.lan/t"),
                &t,
                &resolver,
                &inf,
                &mut |_| {}
            ),
            Err(NetError::Denied(_))
        ));
        // With it, for exactly that host.
        let r = fetch_with(
            &pats,
            Some("NTFY.lan"),
            req("https://ntfy.lan/t"),
            &t,
            &resolver,
            &inf,
            &mut |_| {},
        );
        assert_eq!(r.unwrap().status, 200);
        assert!(matches!(
            fetch_with(
                &pats,
                Some("ntfy.lan"),
                req("https://other.lan/t"),
                &t,
                &resolver,
                &inf,
                &mut |_| {}
            ),
            Err(NetError::Denied(_))
        ));
        // A redirect from the excepted host to another private host: refused.
        assert!(matches!(
            fetch_with(
                &pats,
                Some("ntfy.lan"),
                req("https://ntfy.lan/t"),
                &t,
                &resolver,
                &inf,
                &mut |_| {}
            ),
            Err(NetError::Denied(_))
        ));
        // Plain http still needs a literal pattern.
        assert!(matches!(
            fetch_with(
                &["http://*.lan/*".to_owned()],
                Some("ntfy.lan"),
                req("http://ntfy.lan/t"),
                &t,
                &resolver,
                &inf,
                &mut |_| {}
            ),
            Err(NetError::Denied(_))
        ));
    }

    #[test]
    fn the_call_grant_admits_exactly_the_channels_endpoint() {
        let resolver = Map(vec![
            ("push.example.org", "93.184.216.34"),
            ("other.example.org", "93.184.216.35"),
            ("ntfy.lan", "192.168.1.5"),
            ("public.lan", "93.184.216.36"),
            ("192.168.1.5", "192.168.1.5"),
        ]);
        let inf = InFlight::default();
        let req = |url: &str| FetchRequest {
            method: "POST".into(),
            url: url.into(),
            ..Default::default()
        };
        let t = Script(
            Mutex::new(vec![
                resp(200, None),
                resp(302, Some("https://other.example.org/x")),
                resp(302, Some("/same-origin")),
                resp(200, None),
                resp(200, None),
                resp(200, None),
            ]),
            Mutex::new(vec![]),
        );
        let call = |grant: &str, private: Option<&str>| CallNet {
            allow_private: private.map(str::to_owned),
            grant: Some(grant.to_owned()),
        };
        let go = |c: &CallNet, url: &str| {
            fetch_for_call(&[], c, req(url), &t, &resolver, &inf, &mut |_| {})
        };
        let g = call("net:https://push.example.org:8443/*", None);
        // No manifest pattern at all: the call grant alone admits its
        // origin, every path.
        assert_eq!(
            go(&g, "https://push.example.org:8443/a/b?c")
                .unwrap()
                .status,
            200
        );
        // Another port, scheme or host: denied, and the denial names no path.
        for bad in [
            "https://push.example.org/a",
            "http://push.example.org:8443/a",
            "https://other.example.org:8443/a",
            "https://x.push.example.org:8443/a",
        ] {
            match go(&g, bad) {
                Err(NetError::Denied(m)) => assert!(!m.contains("/a"), "{m}"),
                other => panic!("{bad}: {other:?}"),
            }
        }
        // A redirect leaving the origin is not followed.
        assert!(matches!(
            go(&g, "https://push.example.org:8443/t"),
            Err(NetError::Denied(_))
        ));
        // Within the origin it is.
        assert_eq!(
            go(&g, "https://push.example.org:8443/t").unwrap().status,
            200
        );
        // A private address needs allow_private for that host.
        let lan = call("net:https://ntfy.lan:443/*", None);
        assert!(matches!(
            go(&lan, "https://ntfy.lan/t"),
            Err(NetError::Denied(_))
        ));
        let lan = call("net:https://ntfy.lan:443/*", Some("ntfy.lan"));
        assert_eq!(go(&lan, "https://ntfy.lan/t").unwrap().status, 200);
        // An address literal in the grant is not "named literally".
        let lit = call("net:https://192.168.1.5:443/*", None);
        assert!(matches!(
            go(&lit, "https://192.168.1.5/t"),
            Err(NetError::Denied(_))
        ));
        // Plain http: only to the allow_private host on private addresses.
        let h = call("net:http://ntfy.lan:80/*", None);
        assert!(matches!(
            go(&h, "http://ntfy.lan/t"),
            Err(NetError::Denied(_))
        ));
        let h = call("net:http://public.lan:80/*", Some("public.lan"));
        assert!(matches!(
            go(&h, "http://public.lan/t"),
            Err(NetError::Denied(_))
        ));
        let h = call("net:http://ntfy.lan:80/*", Some("ntfy.lan"));
        assert_eq!(go(&h, "http://ntfy.lan/t").unwrap().status, 200);
        // Grants that are not exactly one origin grant nothing.
        for g in [
            "net:https://*.example.org:443/*",
            "net:https://push.example.org/*",
            "net:https://push.example.org:443/a/*",
            "net:https://push.example.org:443/",
            "net.connect:push.example.org:443",
            "https://push.example.org:443/*",
        ] {
            assert!(call(g, None).fetch_pattern().is_none(), "{g}");
        }
    }

    #[test]
    fn policy() {
        let resolver = Map(vec![
            ("api.example.com", "93.184.216.34"),
            ("other.example.com", "93.184.216.35"),
            ("rebind.example.com", "127.0.0.1"),
            ("localhost", "127.0.0.1"),
        ]);
        let pats = vec!["https://api.example.com/*".to_owned()];
        let inf = InFlight::default();
        let req = |url: &str| FetchRequest {
            method: "get".into(),
            url: url.into(),
            headers: vec![("Authorization".into(), "Bearer t".into())],
            ..Default::default()
        };
        let mut used = Vec::new();
        let t = Script(Mutex::new(vec![resp(200, None)]), Mutex::new(vec![]));
        let r = fetch(
            &pats,
            req("https://api.example.com/x"),
            &t,
            &resolver,
            &inf,
            &mut |u| used.push(u.host.clone()),
        );
        assert_eq!(r.unwrap().status, 200);
        assert_eq!(used, ["api.example.com"]);
        let sent = t.1.lock().unwrap();
        assert_eq!(sent[0].addrs[0].ip().to_string(), "93.184.216.34");
        drop(sent);
        // No pattern.
        assert!(matches!(
            fetch(
                &[],
                req("https://api.example.com/"),
                &t,
                &resolver,
                &inf,
                &mut |_| {}
            ),
            Err(NetError::Denied(_))
        ));
        // Not matching.
        assert!(matches!(
            fetch(
                &pats,
                req("https://other.example.com/"),
                &t,
                &resolver,
                &inf,
                &mut |_| {}
            ),
            Err(NetError::Denied(_))
        ));
        // A name resolving to loopback is refused.
        let wild = vec!["https://*.example.com/*".to_owned()];
        assert!(matches!(
            fetch(
                &wild,
                req("https://rebind.example.com/"),
                &t,
                &resolver,
                &inf,
                &mut |_| {}
            ),
            Err(NetError::Denied(_))
        ));
        // Plain http only to a literal pattern.
        let local = vec!["http://localhost:8080/*".to_owned()];
        let t = Script(Mutex::new(vec![resp(204, None)]), Mutex::new(vec![]));
        assert_eq!(
            fetch(
                &local,
                req("http://localhost:8080/x"),
                &t,
                &resolver,
                &inf,
                &mut |_| {}
            )
            .unwrap()
            .status,
            204
        );
        // Redirect to a host outside the patterns is refused; within, the
        // Authorization header is dropped when the origin changes.
        let t = Script(
            Mutex::new(vec![resp(302, Some("https://other.example.com/"))]),
            Mutex::new(vec![]),
        );
        assert!(matches!(
            fetch(
                &pats,
                req("https://api.example.com/x"),
                &t,
                &resolver,
                &inf,
                &mut |_| {}
            ),
            Err(NetError::Denied(_))
        ));
        let t = Script(
            Mutex::new(vec![
                resp(302, Some("https://other.example.com/y")),
                resp(200, None),
            ]),
            Mutex::new(vec![]),
        );
        fetch(
            &wild,
            req("https://api.example.com/x"),
            &t,
            &resolver,
            &inf,
            &mut |_| {},
        )
        .unwrap();
        let sent = t.1.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert!(sent[0].headers.iter().any(|(k, _)| k == "Authorization"));
        assert!(sent[1].headers.is_empty());
        drop(sent);
        // Forbidden headers.
        let mut bad = req("https://api.example.com/");
        bad.headers.push(("Cookie".into(), "a=b".into()));
        assert!(matches!(
            fetch(&pats, bad, &t, &resolver, &inf, &mut |_| {}),
            Err(NetError::Invalid(_))
        ));
        // The default transport says unsupported only after the checks.
        assert!(matches!(
            fetch(
                &pats,
                req("https://api.example.com/"),
                &UnavailableTransport,
                &resolver,
                &inf,
                &mut |_| {}
            ),
            Err(NetError::Unsupported(_))
        ));
        // Concurrency.
        let full = InFlight(AtomicUsize::new(MAX_CONCURRENT));
        assert_eq!(
            fetch(
                &pats,
                req("https://api.example.com/"),
                &t,
                &resolver,
                &full,
                &mut |_| {}
            ),
            Err(NetError::Limited)
        );
    }
}
