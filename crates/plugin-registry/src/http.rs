//! The HTTPS transport (ADR 0108 amendment 2026-11-16, "Registry
//! transport"; plugins spec 6.9 and 10).
//!
//! One small reusable type for the registry client and the plugin host's
//! network broker:
//!
//! - **TLS and trust are the platform's**: `native-tls` (OpenSSL on Linux,
//!   dynamically linked from the system; SChannel on Windows) with the
//!   operating system's root store. No bundled root list.
//! - **Blocking**, no async runtime: requests run on the caller's thread
//!   (the tool's main thread, or a plugin's worker).
//! - **Nothing ambient**: no cookies, no cache, no `User-Agent`, `Accept`
//!   or `Accept-Encoding` added (so no decompression either), no
//!   credentials; URLs with user information are refused; framing and
//!   hop-by-hop headers from the caller are refused.
//! - **Redirects are the caller's**: [`HttpsTransport::send`] never follows
//!   one; [`HttpsTransport::send_following`] follows only targets the
//!   caller's policy accepts, drops credentials on a change of origin, and
//!   stops at a hop limit or a loop.
//! - **Bounded**: a response size cap (checked against `Content-Length`
//!   first, then while reading), a connect timeout and a whole-request
//!   deadline that also covers a slowly dripping body.
//! - **HTTPS only**, except plain HTTP to a loopback address when the
//!   options allow it (the broker's literally declared loopback patterns,
//!   and tests); the resolved address is checked too.
//! - **Address policy**: an optional predicate over every resolved address
//!   (the broker refuses private and link-local ranges with it).
//!
//! Proxies: none by default; [`ProxyMode::FromEnvironment`] uses the
//! standard `HTTPS_PROXY`/`ALL_PROXY`/`NO_PROXY` variables (the system
//! setting on Linux). Through a proxy the address policy sees the proxy's
//! address, not the target's.

use std::collections::HashSet;
use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use ureq::config::AutoHeaderValue;
use ureq::http;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};

use crate::transport::{ErrorKind, Fetched, Transport, TransportError, Validators};
use crate::url::{Scheme, Url};

/// Default connect timeout.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Default whole-request deadline (spec 4.6: 60 s for the broker).
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// Default response body cap (spec 4.6: 8 MiB per body for the broker).
pub const MAX_BODY: u64 = 8 << 20;
/// Default redirect hop limit.
pub const MAX_REDIRECTS: usize = 5;
/// Largest response header block.
const MAX_HEADER_BYTES: usize = 64 * 1024;
/// Most request headers a caller may add.
const MAX_REQUEST_HEADERS: usize = 64;

/// Which proxy, if any.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProxyMode {
    /// Connect directly.
    #[default]
    None,
    /// The standard proxy environment variables, when set.
    FromEnvironment,
}

/// Whether plain `http://` is allowed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlainHttp {
    /// Never.
    #[default]
    Never,
    /// Only to a loopback host (`localhost` or a loopback literal), and
    /// only when every resolved address is a loopback address.
    LoopbackOnly,
}

/// A predicate over resolved addresses: `true` allows connecting.
pub type AddressPolicy = Arc<dyn Fn(&SocketAddr) -> bool + Send + Sync>;

/// Transport options.
#[derive(Clone)]
pub struct HttpOptions {
    /// Connect timeout.
    pub connect_timeout: Duration,
    /// Deadline for the whole request, body included.
    pub timeout: Duration,
    /// Response body cap (a request can lower it).
    pub max_body: u64,
    /// Proxy.
    pub proxy: ProxyMode,
    /// Plain HTTP.
    pub plain_http: PlainHttp,
    /// Address policy; `None` allows every address.
    pub address_policy: Option<AddressPolicy>,
}

impl Default for HttpOptions {
    fn default() -> Self {
        Self {
            connect_timeout: CONNECT_TIMEOUT,
            timeout: REQUEST_TIMEOUT,
            max_body: MAX_BODY,
            proxy: ProxyMode::None,
            plain_http: PlainHttp::Never,
            address_policy: None,
        }
    }
}

impl fmt::Debug for HttpOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpOptions")
            .field("connect_timeout", &self.connect_timeout)
            .field("timeout", &self.timeout)
            .field("max_body", &self.max_body)
            .field("proxy", &self.proxy)
            .field("plain_http", &self.plain_http)
            .field("address_policy", &self.address_policy.is_some())
            .finish()
    }
}

/// Whether an address is publicly routable: not loopback, private
/// (RFC 1918, unique local), link-local, CGNAT, unspecified, multicast,
/// documentation or otherwise reserved. For the broker's policy.
pub fn is_public(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || o[0] == 0
                || (o[0] == 100 && (64..128).contains(&o[1]))
                || (o[0] == 192 && o[1] == 0 && o[2] == 0)
                || (o[0] == 198 && (18..20).contains(&o[1]))
                || o[0] >= 240)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public(&IpAddr::V4(v4));
            }
            let s = v6.segments();
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00
                || (s[0] & 0xffc0) == 0xfe80
                || (s[0] == 0x2001 && s[1] == 0x0db8)
                || (s[0] == 0x64 && s[1] == 0xff9b))
        }
    }
}

/// One request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpRequest {
    /// Method (upper case token).
    pub method: String,
    /// Absolute URL.
    pub url: String,
    /// Headers the caller adds. Never `Host`, `Content-Length`,
    /// `Transfer-Encoding`, `Connection` or other hop-by-hop headers.
    pub headers: Vec<(String, String)>,
    /// Body (empty: none).
    pub body: Vec<u8>,
    /// A shorter deadline than the transport's.
    pub timeout: Option<Duration>,
    /// A smaller body cap than the transport's.
    pub max_body: Option<u64>,
}

impl HttpRequest {
    /// `GET url`.
    pub fn get(url: impl Into<String>) -> Self {
        Self {
            method: "GET".into(),
            url: url.into(),
            headers: Vec::new(),
            body: Vec::new(),
            timeout: None,
            max_body: None,
        }
    }
}

/// One response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpResponse {
    /// Status code.
    pub status: u16,
    /// Headers, names in lower case.
    pub headers: Vec<(String, String)>,
    /// Body (at most the cap).
    pub body: Vec<u8>,
}

impl HttpResponse {
    /// The first value of a header (name in any case).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// The `Location` of a redirect response (301, 302, 303, 307, 308).
    pub fn redirect_location(&self) -> Option<&str> {
        if matches!(self.status, 301 | 302 | 303 | 307 | 308) {
            self.header("location")
        } else {
            None
        }
    }
}

/// The resolver: the system resolver, then the address checks.
struct PolicyResolver {
    inner: DefaultResolver,
    plain_http: PlainHttp,
    policy: Option<AddressPolicy>,
}

impl fmt::Debug for PolicyResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PolicyResolver").finish_non_exhaustive()
    }
}

/// Marker error from the resolver, mapped back to [`ErrorKind::Refused`].
#[derive(Debug)]
struct AddressRefused(String);

impl fmt::Display for AddressRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AddressRefused {}

impl Resolver for PolicyResolver {
    fn resolve(
        &self,
        uri: &http::Uri,
        config: &ureq::config::Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let all = self.inner.resolve(uri, config, timeout)?;
        let plain = uri.scheme_str() == Some("http");
        if plain && self.plain_http == PlainHttp::Never {
            return Err(ureq::Error::Other(Box::new(AddressRefused(
                "plain http is not allowed".into(),
            ))));
        }
        let mut out = self.inner.empty();
        for a in all.iter() {
            let loopback_ok = !plain || a.ip().is_loopback();
            let policy_ok = self.policy.as_ref().is_none_or(|p| p(a));
            if loopback_ok && policy_ok {
                out.push(*a);
            }
        }
        if out.is_empty() {
            return Err(ureq::Error::Other(Box::new(AddressRefused(format!(
                "{} resolves only to addresses that are not allowed",
                uri.host().unwrap_or("?")
            )))));
        }
        Ok(out)
    }
}

/// The HTTPS transport.
pub struct HttpsTransport {
    agent: ureq::Agent,
    options: HttpOptions,
}

impl fmt::Debug for HttpsTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpsTransport")
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

fn map_error(e: ureq::Error) -> TransportError {
    use ureq::Error as E;
    let kind = match &e {
        E::Timeout(_) => ErrorKind::Timeout,
        E::BodyExceedsLimit(_) | E::LargeResponseHeader(..) => ErrorKind::TooLarge,
        E::NativeTls(_) | E::Tls(_) | E::Der(_) | E::TlsRequired => ErrorKind::Tls,
        E::HostNotFound | E::ConnectionFailed | E::ConnectProxyFailed(_) => ErrorKind::Connect,
        E::RequireHttpsOnly(_) => ErrorKind::Refused,
        E::BadUri(_) | E::Http(_) | E::InvalidProxyUrl => ErrorKind::InvalidUrl,
        E::Protocol(_) => ErrorKind::Protocol,
        E::TooManyRedirects | E::RedirectFailed => ErrorKind::TooManyRedirects,
        E::Other(o) if o.is::<AddressRefused>() => ErrorKind::Refused,
        E::Io(io) => match io.kind() {
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => ErrorKind::Timeout,
            std::io::ErrorKind::UnexpectedEof => ErrorKind::Protocol,
            std::io::ErrorKind::ConnectionRefused => ErrorKind::Connect,
            _ => {
                // Some TLS failures surface as I/O errors carrying the
                // TLS library's error.
                if io.get_ref().is_some_and(|inner| {
                    inner
                        .to_string()
                        .to_ascii_lowercase()
                        .contains("certificate")
                }) {
                    ErrorKind::Tls
                } else {
                    ErrorKind::Protocol
                }
            }
        },
        _ => ErrorKind::Other,
    };
    let message = match kind {
        ErrorKind::Tls => format!("TLS: {e}"),
        ErrorKind::Timeout => format!("timed out: {e}"),
        ErrorKind::TooLarge => format!("response too large: {e}"),
        _ => e.to_string(),
    };
    TransportError::new(kind, message)
}

/// Header names a caller may never set.
fn forbidden_header(name: &str) -> bool {
    const NAMES: &[&str] = &[
        "host",
        "content-length",
        "transfer-encoding",
        "connection",
        "keep-alive",
        "upgrade",
        "te",
        "trailer",
        "expect",
        "proxy-authorization",
        "proxy-connection",
    ];
    NAMES.iter().any(|n| n.eq_ignore_ascii_case(name))
}

fn credential_header(name: &str) -> bool {
    ["authorization", "cookie", "proxy-authorization"]
        .iter()
        .any(|n| n.eq_ignore_ascii_case(name))
}

impl HttpsTransport {
    /// A transport with the platform's TLS and trust store.
    pub fn new(options: HttpOptions) -> Self {
        Self::build(options, RootCerts::PlatformVerifier)
    }

    /// A transport that trusts only `roots` (DER certificates) instead of
    /// the platform store. Tests only: never available to shipped code.
    #[cfg(test)]
    pub(crate) fn with_test_roots(options: HttpOptions, roots: &[Vec<u8>]) -> Self {
        let certs = roots
            .iter()
            .map(|d| ureq::tls::Certificate::from_der(d).to_owned())
            .collect();
        Self::build(options, RootCerts::Specific(Arc::new(certs)))
    }

    fn build(options: HttpOptions, roots: RootCerts) -> Self {
        let tls = TlsConfig::builder()
            .provider(TlsProvider::NativeTls)
            .root_certs(roots)
            .build();
        let proxy = match options.proxy {
            ProxyMode::None => None,
            ProxyMode::FromEnvironment => ureq::Proxy::try_from_env(),
        };
        let config = ureq::Agent::config_builder()
            .tls_config(tls)
            .proxy(proxy)
            .https_only(options.plain_http == PlainHttp::Never)
            .http_status_as_error(false)
            .max_redirects(0)
            .user_agent(AutoHeaderValue::None)
            .accept(AutoHeaderValue::None)
            .accept_encoding(AutoHeaderValue::None)
            .max_response_header_size(MAX_HEADER_BYTES)
            .timeout_connect(Some(options.connect_timeout))
            .timeout_global(Some(options.timeout))
            .build();
        let resolver = PolicyResolver {
            inner: DefaultResolver::default(),
            plain_http: options.plain_http,
            policy: options.address_policy.clone(),
        };
        let agent = ureq::Agent::with_parts(config, DefaultConnector::default(), resolver);
        Self { agent, options }
    }

    /// The options.
    pub fn options(&self) -> &HttpOptions {
        &self.options
    }

    /// Checks a URL against the transport's scheme rules. A query is
    /// allowed here (the relay inbox's request-targets carry one,
    /// remote-sessions 15.3.1) and checked by [`split_query`]; the
    /// returned [`Url`] is the URL without it. Registry fetches stay
    /// query-free (`Transport::fetch`).
    pub fn check_url(&self, url: &str) -> Result<Url, TransportError> {
        let (base, _) = split_query(url)?;
        let u = Url::parse(base).map_err(|e| TransportError::new(ErrorKind::InvalidUrl, e.0))?;
        match u.scheme() {
            Scheme::Https => Ok(u),
            Scheme::Http
                if self.options.plain_http == PlainHttp::LoopbackOnly && u.is_loopback_host() =>
            {
                Ok(u)
            }
            Scheme::Http => Err(TransportError::new(
                ErrorKind::Refused,
                format!("{u}: plain http is not allowed"),
            )),
            Scheme::File => Err(TransportError::new(
                ErrorKind::InvalidUrl,
                format!("{u}: not an https URL"),
            )),
        }
    }

    /// Performs exactly one request; a redirect comes back as a response.
    pub fn send(&self, req: &HttpRequest) -> Result<HttpResponse, TransportError> {
        let url = self.check_url(&req.url)?;
        if req.headers.len() > MAX_REQUEST_HEADERS {
            return Err(TransportError::new(
                ErrorKind::InvalidUrl,
                "too many headers",
            ));
        }
        let method = http::Method::from_bytes(req.method.as_bytes())
            .map_err(|_| TransportError::new(ErrorKind::InvalidUrl, "bad method"))?;
        // The checked URL plus the checked query, unchanged: signatures
        // cover the exact request-target.
        let target = match split_query(&req.url)?.1 {
            Some(q) => format!("{url}?{q}"),
            None => url.to_string(),
        };
        let mut b = http::Request::builder().method(method).uri(target);
        for (k, v) in &req.headers {
            if forbidden_header(k) {
                return Err(TransportError::new(
                    ErrorKind::Refused,
                    format!("header {:?} may not be set", crate::url::clip(k)),
                ));
            }
            b = b.header(k.as_str(), v.as_str());
        }
        let cap = req
            .max_body
            .map_or(self.options.max_body, |m| m.min(self.options.max_body));
        let bad = |e: http::Error| TransportError::new(ErrorKind::InvalidUrl, e.to_string());
        // No body: no `Content-Length: 0` either.
        let mut resp = if req.body.is_empty() {
            self.run(b.body(()).map_err(bad)?, req.timeout)
        } else {
            self.run(b.body(req.body.clone()).map_err(bad)?, req.timeout)
        }?;
        let status = resp.status().as_u16();
        let headers: Vec<(String, String)> = resp
            .headers()
            .iter()
            .map(|(k, v)| {
                (
                    k.as_str().to_ascii_lowercase(),
                    String::from_utf8_lossy(v.as_bytes()).into_owned(),
                )
            })
            .collect();
        if let Some(len) = resp.body().content_length()
            && len > cap
        {
            return Err(TransportError::new(
                ErrorKind::TooLarge,
                format!("response too large: {len} bytes, at most {cap}"),
            ));
        }
        let body = resp
            .body_mut()
            .with_config()
            .limit(cap)
            .read_to_vec()
            .map_err(map_error)?;
        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }

    fn run<B: ureq::AsSendBody>(
        &self,
        request: http::Request<B>,
        timeout: Option<Duration>,
    ) -> Result<http::Response<ureq::Body>, TransportError> {
        let mut cfg = self.agent.configure_request(request);
        if let Some(t) = timeout {
            cfg = cfg.timeout_global(Some(t.min(self.options.timeout)));
        }
        self.agent.run(cfg.build()).map_err(map_error)
    }

    /// Performs a request and follows redirects that `allow(from, to)`
    /// accepts, at most `max_hops` of them. A redirect the policy refuses,
    /// a loop or too many hops is an error. On a change of origin the
    /// credential headers (`Authorization`, `Cookie`) are dropped; `303`,
    /// and `301`/`302` after a method other than `GET`/`HEAD`, continue
    /// as `GET` without a body.
    pub fn send_following(
        &self,
        mut req: HttpRequest,
        max_hops: usize,
        allow: &mut dyn FnMut(&Url, &Url) -> bool,
    ) -> Result<HttpResponse, TransportError> {
        let mut seen: HashSet<String> = HashSet::new();
        let mut hops = 0;
        loop {
            let from = self.check_url(&req.url)?;
            // The full URL, query included: `/a?x` redirecting to `/a` is
            // not a loop. Redirect targets never carry a query (`resolve`).
            seen.insert(req.url.clone());
            let resp = self.send(&req)?;
            let Some(location) = resp.redirect_location() else {
                return Ok(resp);
            };
            let to = from.resolve(location).map_err(|e| {
                TransportError::new(ErrorKind::Refused, format!("redirect refused: {e}"))
            })?;
            if hops >= max_hops {
                return Err(TransportError::new(
                    ErrorKind::TooManyRedirects,
                    format!("more than {max_hops} redirects"),
                ));
            }
            if seen.contains(&to.to_string()) {
                return Err(TransportError::new(
                    ErrorKind::TooManyRedirects,
                    format!("redirect loop at {to}"),
                ));
            }
            if !allow(&from, &to) {
                return Err(TransportError::new(
                    ErrorKind::Refused,
                    format!("redirect from {from} to {to} refused"),
                ));
            }
            // The target must also pass the scheme rules.
            self.check_url(&to.to_string())?;
            if !from.same_origin(&to) {
                req.headers.retain(|(k, _)| !credential_header(k));
            }
            let to_get = resp.status == 303
                || (matches!(resp.status, 301 | 302)
                    && !matches!(req.method.as_str(), "GET" | "HEAD"));
            if to_get {
                req.method = "GET".into();
                req.body.clear();
                req.headers
                    .retain(|(k, _)| !k.eq_ignore_ascii_case("content-type"));
            }
            req.url = to.to_string();
            hops += 1;
        }
    }
}

/// Longest query accepted after `?`.
pub const MAX_QUERY: usize = 1024;

/// Splits `url` at its first `?` and checks the query: printable ASCII
/// (no space, no control), no `#` (no fragment), no backslash, not empty
/// and at most [`MAX_QUERY`] bytes. The part before it is left to
/// [`Url::parse`], which refuses any `?`, `#` or backslash of its own.
pub(crate) fn split_query(url: &str) -> Result<(&str, Option<&str>), TransportError> {
    let Some((base, q)) = url.split_once('?') else {
        return Ok((url, None));
    };
    let bad = |m: &str| Err(TransportError::new(ErrorKind::InvalidUrl, m.to_owned()));
    if q.is_empty() {
        return bad("empty query");
    }
    if q.len() > MAX_QUERY {
        return bad("query too long");
    }
    if !q
        .bytes()
        .all(|b| b.is_ascii_graphic() && b != b'#' && b != b'\\')
    {
        return bad("query with a space, control, non-ASCII character, `#` or backslash");
    }
    Ok((base, Some(q)))
}

impl Transport for HttpsTransport {
    fn get(&self, url: &str, limit: usize) -> Result<Vec<u8>, String> {
        match self.fetch(url, limit, &Validators::default()) {
            Ok(Fetched::Body { bytes, .. }) => Ok(bytes),
            Ok(Fetched::NotModified) => Err("unexpected 304".into()),
            Err(e) => Err(e.message),
        }
    }

    /// Registry fetches: `GET`, conditional when validators are given,
    /// redirects only within the same origin (and never to `http`).
    fn fetch(
        &self,
        url: &str,
        limit: usize,
        validators: &Validators,
    ) -> Result<Fetched, TransportError> {
        // Registry URLs stay as narrow as `Url::parse`: no query.
        Url::parse(url).map_err(|e| TransportError::new(ErrorKind::InvalidUrl, e.0))?;
        let mut req = HttpRequest::get(url);
        req.max_body = Some(limit as u64);
        if let Some(e) = &validators.etag {
            req.headers.push(("If-None-Match".into(), e.clone()));
        }
        if let Some(m) = &validators.last_modified {
            req.headers.push(("If-Modified-Since".into(), m.clone()));
        }
        let resp = self.send_following(req, MAX_REDIRECTS, &mut |from, to| from.same_origin(to))?;
        match resp.status {
            200 => Ok(Fetched::Body {
                validators: Validators {
                    etag: resp.header("etag").map(str::to_owned),
                    last_modified: resp.header("last-modified").map(str::to_owned),
                }
                .sanitised(),
                bytes: resp.body,
            }),
            304 if !validators.is_empty() => Ok(Fetched::NotModified),
            404 | 410 => Err(TransportError::new(
                ErrorKind::NotFound,
                format!("{url}: not found"),
            )),
            s => Err(TransportError::new(
                ErrorKind::Status(s),
                format!("{url}: HTTP status {s}"),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_addresses() {
        for (ip, public) in [
            ("8.8.8.8", true),
            ("127.0.0.1", false),
            ("10.1.2.3", false),
            ("172.16.0.1", false),
            ("192.168.1.1", false),
            ("169.254.169.254", false),
            ("100.64.0.1", false),
            ("0.0.0.0", false),
            ("255.255.255.255", false),
            ("::1", false),
            ("fe80::1", false),
            ("fd00::1", false),
            ("::ffff:10.0.0.1", false),
            ("::ffff:1.1.1.1", true),
            ("2606:4700::1111", true),
        ] {
            assert_eq!(is_public(&ip.parse().unwrap()), public, "{ip}");
        }
    }

    #[test]
    fn url_rules() {
        let t = HttpsTransport::new(HttpOptions::default());
        assert!(t.check_url("https://example.org/x").is_ok());
        assert_eq!(
            t.check_url("http://127.0.0.1:1/").unwrap_err().kind,
            ErrorKind::Refused
        );
        assert_eq!(
            t.check_url("https://u:p@example.org/").unwrap_err().kind,
            ErrorKind::InvalidUrl
        );
        let lo = HttpsTransport::new(HttpOptions {
            plain_http: PlainHttp::LoopbackOnly,
            ..HttpOptions::default()
        });
        assert!(lo.check_url("http://127.0.0.1:1/").is_ok());
        assert!(lo.check_url("http://example.org/").is_err());
        // A checked query is allowed; the rest of the URL stays as strict.
        assert!(
            t.check_url("https://example.org/v1/inbox?after=3&wait=25")
                .is_ok()
        );
        assert!(
            lo.check_url("http://127.0.0.1:1/v1/inbox?through=9")
                .is_ok()
        );
        for bad in [
            "https://example.org/x?",
            "https://example.org/x?a#b",
            "https://example.org/x#b",
            "https://example.org/x?a\\b",
            "https://example.org/x?a b",
            "https://example.org/x?a\u{7f}",
            "https://example.org/x?\u{e9}",
            "https://example.org/x?a\nb",
            "https://u@example.org/x?a=1",
            "https://example.org/../x?a=1",
            "https://example.org\\x?a=1",
        ] {
            assert_eq!(
                t.check_url(bad).unwrap_err().kind,
                ErrorKind::InvalidUrl,
                "{bad:?}"
            );
        }
        let long = format!("https://example.org/x?{}", "a".repeat(MAX_QUERY + 1));
        assert!(t.check_url(&long).is_err());
        let max = format!("https://example.org/x?{}", "a".repeat(MAX_QUERY));
        assert!(t.check_url(&max).is_ok());
        let mut r = HttpRequest::get("https://example.org/");
        r.headers
            .push(("Transfer-Encoding".into(), "chunked".into()));
        assert_eq!(t.send(&r).unwrap_err().kind, ErrorKind::Refused);
    }
}
