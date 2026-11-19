//! The relay protocol's client side (`docs/specs/remote-sessions.md` 15.3,
//! 15.4). The Go relay (`internal/relay` in the services repository)
//! implements the server side from the same section; both sides check
//! each other's samples (`tests/fixtures/relay_samples.json` here, the Go
//! repository's `internal/relay/testdata/relay_samples.json` there).
//!
//! The hosted relay additions (`docs/specs/supporter-services.md` 10.1 to
//! 10.4) are in [`hosted`] (grant enrolment and renewal, push
//! registration and sending) and [`push`] (`K_push`, collapse ids, the
//! sealed payload, trial decryption); their bytes are fixed in this
//! crate's `WIRE.md`, with vectors for the Go relay in
//! `tests/fixtures/push_vectors.json` and `hosted_samples.json`.
//!
//! No network code lives here: every exchange goes through [`Exchange`],
//! which the daemon implements over the plugin tool's `net-fetch` helper
//! with the relay address policy (WP-RELAYD), and tests implement with an
//! in-process fake relay. The [`RelayAgent`] (the daemon key's requests)
//! and the [`Watcher`] (one relay's inbox for a device key) are state
//! machines over an injected [`Clock`]; a [`Sequencer`] shared by both
//! gives every signed request its seq and refuses a second request of one
//! key and role to one relay while the first is in flight.
//!
//! The relay is untrusted (threat model B5, B6): every answer is size-,
//! depth- and shape-checked ([`answers`]), errors never echo the relay's
//! text, and nothing a relay says moves the seq counter or the watcher's
//! view of a host except an authenticated notice. Secrets (the enrolment
//! token, `K_notify`) are wiped on drop and never shown by `Debug` or in
//! errors; the identity's private key stays inside aws-lc.

#![forbid(unsafe_code)]

pub mod agent;
pub mod answers;
pub mod clock;
pub mod encoding;
#[doc(hidden)]
pub mod fuzz;
pub mod hosted;
pub mod notice;
pub mod push;
pub mod seq;
pub mod watcher;

use crabitty_crypto::zeroize::Zeroizing;
use crabitty_crypto::{Identity, KeySigner};

pub use agent::{BeatResult, Intervals, RelayAgent};
pub use answers::{
    DaemonState, DaemonStatus, EnrollAnswer, ErrorCode, InboxNotice, InboxPage, NoticeKind,
    ServiceEnd,
};
pub use clock::{Clock, ManualClock, SystemClock};
pub use hosted::{
    PushOutcome, PushProvider, PushToken, SignedBy, check_grant, delete_push, enroll_with_grant,
    register_push, renew_grant, send_push,
};
pub use notice::{Notice, NoticeHost, NotifyKey, open_notice, seal_notice};
pub use push::{
    PushDelivery, PushPayload, PushReceiver, Received, collapse_id, k_collapse, k_push, open_push,
    open_push_indexed, seal_push,
};
pub use seq::{MemorySeqStore, Role, SeqStore, Sequencer, Ticket};
pub use watcher::{HeldWatch, WatchView, Watcher, WatcherEvent};

/// Largest request body (spec 15.3.1).
pub const MAX_BODY: usize = 16 << 10;
/// The relay's clock window for signed requests: `|time − now| ≤ 300 s`.
pub const CLOCK_WINDOW_MS: u64 = 300_000;

/// Signing context of a request: `PROTOCOL_CONTEXT ‖ " relay request v1"`.
#[must_use]
pub fn request_context() -> String {
    format!("{} relay request v1", crabitty_brand::PROTOCOL_CONTEXT)
}

/// Signing context of the enrolment proof.
#[must_use]
pub fn enroll_context() -> String {
    format!("{} relay enroll v1", crabitty_brand::PROTOCOL_CONTEXT)
}

/// Sealing context of a notice.
#[must_use]
pub fn notice_context() -> String {
    format!("{} notice v1", crabitty_brand::PROTOCOL_CONTEXT)
}

/// The signed-request header names, in order: key id, seq, time,
/// signature (`<Brand>-Key`, …; spec 15.3).
#[must_use]
pub fn header_names() -> [String; 4] {
    let p = crabitty_brand::PROTOCOL_HEADER_PREFIX;
    [
        format!("{p}-Key"),
        format!("{p}-Seq"),
        format!("{p}-Time"),
        format!("{p}-Signature"),
    ]
}

/// The bytes a request signature covers (spec 15.3), complete:
/// `context ‖ 0x00 ‖ METHOD ‖ 0x00 ‖ path-and-query ‖ 0x00 ‖ seq (u64 BE) ‖
/// time (u64 BE) ‖ SHA-256(body)`.
#[must_use]
pub fn signed_bytes(
    method: &str,
    path_and_query: &str,
    seq: u64,
    time_ms: u64,
    body: &[u8],
) -> Vec<u8> {
    let mut out = request_context().into_bytes();
    out.push(0);
    out.extend_from_slice(method.as_bytes());
    out.push(0);
    out.extend_from_slice(path_and_query.as_bytes());
    out.push(0);
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(&time_ms.to_be_bytes());
    out.extend_from_slice(&crabitty_crypto::sha256(body));
    out
}

/// The bytes the enrolment proof `pop` signs (spec 15.3), complete:
/// `enroll context ‖ 0x00 ‖ SHA-256(token) ‖ key point (65 bytes)`.
#[must_use]
pub fn enroll_proof_bytes(token: &str, point: &[u8; crabitty_crypto::SEC1_LEN]) -> Vec<u8> {
    let mut out = enroll_context().into_bytes();
    out.push(0);
    out.extend_from_slice(&crabitty_crypto::sha256(token.as_bytes()));
    out.extend_from_slice(point);
    out
}

/// The AEAD associated data of a sealed notice (spec 15.3), complete:
/// `notice context ‖ 0x00 ‖ handle`.
#[must_use]
pub fn notice_aad(handle: &[u8; 16]) -> Vec<u8> {
    let mut out = notice_context().into_bytes();
    out.push(0);
    out.extend_from_slice(handle);
    out
}

/// The grant header of push registration (`<Brand>-Grant`, spec 10.3).
#[must_use]
pub fn grant_header_name() -> String {
    format!("{}-Grant", crabitty_brand::PROTOCOL_HEADER_PREFIX)
}

/// The public-key header a device's push requests carry
/// (`<Brand>-Public-Key`: base64url of the 65-byte SEC1 point; `WIRE.md`).
#[must_use]
pub fn public_key_header_name() -> String {
    format!("{}-Public-Key", crabitty_brand::PROTOCOL_HEADER_PREFIX)
}

/// [`signed_headers`] for any [`KeySigner`] (a key that may live in a
/// store that signs without exporting it). A failed signature is
/// [`RelayError::Invalid`]; nothing is sent then.
pub fn signed_headers_with(
    key: &dyn KeySigner,
    method: &str,
    path: &str,
    body: &[u8],
    seq: u64,
    time_ms: u64,
) -> Result<Vec<(String, String)>, RelayError> {
    let sig = key
        .sign(&signed_bytes(method, path, seq, time_ms, body))
        .map_err(|_| RelayError::Invalid("request signature (the key could not sign)"))?;
    let [k, s, t, g] = header_names();
    Ok(vec![
        (k, key.key_id().hex()),
        (s, seq.to_string()),
        (t, time_ms.to_string()),
        (g, encoding::b64_encode(&sig)),
    ])
}

/// The four signed-request headers for a request, in the order of
/// [`header_names`]: the key id (32 lowercase hex digits), the seq and the
/// time (canonical decimal), and the base64url signature over
/// [`signed_bytes`]. `path` is the request-target exactly as it will be
/// sent (path and query, spec 15.3.1).
#[must_use]
pub fn signed_headers(
    id: &Identity,
    method: &str,
    path: &str,
    body: &[u8],
    seq: u64,
    time_ms: u64,
) -> Vec<(String, String)> {
    let sig = id.sign(&signed_bytes(method, path, seq, time_ms, body));
    let [k, s, t, g] = header_names();
    vec![
        (k, id.key_id().hex()),
        (s, seq.to_string()),
        (t, time_ms.to_string()),
        (g, encoding::b64_encode(&sig)),
    ]
}

/// The enrolment proof `pop` for `token`: a signature over
/// [`enroll_proof_bytes`] with the identity's own point.
#[must_use]
pub fn enroll_pop(id: &Identity, token: &EnrollToken) -> [u8; crabitty_crypto::SIGNATURE_LEN] {
    id.sign(&enroll_proof_bytes(token.as_str(), &id.public().sec1()))
}

/// An enrolment token (spec 15.3.1): 1 to 256 bytes of printable ASCII.
/// Wiped on drop; `Debug` shows nothing of it.
#[derive(Clone)]
pub struct EnrollToken(Zeroizing<String>);

impl EnrollToken {
    /// From the text of a token file line or standard input. Surrounding
    /// whitespace is removed (as the relay trims its token file, and as
    /// HTTP trims header values); the rest must be 1 to 256 bytes of
    /// printable ASCII.
    pub fn parse(s: &str) -> Result<Self, RelayError> {
        let t = s.trim_matches(|c: char| c.is_ascii_whitespace());
        if t.is_empty() || t.len() > 256 || !t.bytes().all(|c| (0x20..=0x7e).contains(&c)) {
            return Err(RelayError::Invalid(
                "enrolment token (1 to 256 printable ASCII bytes)",
            ));
        }
        Ok(Self(Zeroizing::new(t.to_string())))
    }

    /// The token text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for EnrollToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EnrollToken(..)")
    }
}

/// A relay's base URL: `http` or `https`, a host (name, IPv4 or bracketed
/// IPv6) and an optional port, with no user information, path, query or
/// fragment (signatures cover the request-target as sent, so a relay
/// cannot live under a path prefix). Whether the address may be used is
/// the daemon's relay address policy (spec 15.4), not decided here.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RelayUrl {
    origin: String,
    https: bool,
    host: String,
    port: u16,
}

impl RelayUrl {
    /// Parses `scheme://host[:port][/]`. Scheme and host are lower-cased.
    pub fn parse(s: &str) -> Result<Self, RelayError> {
        let bad = RelayError::Invalid("relay URL (scheme://host[:port])");
        if s.len() > 2048 {
            return Err(bad);
        }
        let (scheme, rest) = s.split_once("://").ok_or(bad.clone())?;
        let https = match scheme.to_ascii_lowercase().as_str() {
            "https" => true,
            "http" => false,
            _ => return Err(bad),
        };
        let auth = rest.strip_suffix('/').unwrap_or(rest);
        if auth.is_empty() {
            return Err(bad);
        }
        let (host, port) = if let Some(v6) = auth.strip_prefix('[') {
            let (h, after) = v6.split_once(']').ok_or(bad.clone())?;
            if h.is_empty()
                || !h
                    .bytes()
                    .all(|c| c.is_ascii_hexdigit() || c == b':' || c == b'.')
            {
                return Err(bad);
            }
            let port = match after {
                "" => None,
                p => Some(p.strip_prefix(':').ok_or(bad.clone())?),
            };
            (format!("[{}]", h.to_ascii_lowercase()), port)
        } else {
            let (h, port) = match auth.split_once(':') {
                Some((h, p)) => (h, Some(p)),
                None => (auth, None),
            };
            if h.is_empty()
                || h.len() > 253
                || !h
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'.')
            {
                return Err(bad);
            }
            (h.to_ascii_lowercase(), port)
        };
        let default = if https { 443 } else { 80 };
        let port = match port {
            None => default,
            Some(p) => encoding::parse_decimal(p)
                .and_then(|n| u16::try_from(n).ok())
                .filter(|&n| n != 0)
                .ok_or(bad)?,
        };
        let scheme = if https { "https" } else { "http" };
        let origin = if port == default {
            format!("{scheme}://{host}")
        } else {
            format!("{scheme}://{host}:{port}")
        };
        Ok(Self {
            origin,
            https,
            host,
            port,
        })
    }

    /// `scheme://host[:port]` (the port only when not the default).
    #[must_use]
    pub fn origin(&self) -> &str {
        &self.origin
    }

    /// Whether the scheme is `https`.
    #[must_use]
    pub fn is_https(&self) -> bool {
        self.https
    }

    /// The host (IPv6 in brackets).
    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }

    /// The port (the scheme's default when none was given).
    #[must_use]
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The absolute URL of a request-target.
    #[must_use]
    pub fn url(&self, target: &str) -> String {
        format!("{}{target}", self.origin)
    }
}

impl std::fmt::Display for RelayUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.origin)
    }
}

/// An HTTP request for the [`Exchange`].
#[derive(Clone, PartialEq, Eq)]
pub struct HttpRequest {
    /// `GET`, `POST`, `PUT`, `DELETE`.
    pub method: String,
    /// Absolute URL.
    pub url: String,
    /// Headers.
    pub headers: Vec<(String, String)>,
    /// Body (at most 16 KiB).
    pub body: Vec<u8>,
}

impl HttpRequest {
    /// The request-target (path and query) of the URL, as signed.
    #[must_use]
    pub fn target(&self) -> &str {
        let rest = self.url.split_once("://").map_or("", |(_, r)| r);
        rest.find('/').map_or("/", |i| &rest[i..])
    }

    /// The value of a header (names match case-insensitively).
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Shows the method, URL, header names and body length; header values
/// only for headers that are neither credentials nor signatures
/// (`Authorization` carries the enrolment token or a grant, `<Brand>-Grant`
/// a grant).
impl std::fmt::Debug for HttpRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let sig = &header_names()[3];
        let grant = grant_header_name();
        let headers: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(n, v)| {
                if n.eq_ignore_ascii_case("authorization")
                    || n.eq_ignore_ascii_case(sig)
                    || n.eq_ignore_ascii_case(&grant)
                {
                    (n.as_str(), "..")
                } else {
                    (n.as_str(), v.as_str())
                }
            })
            .collect();
        f.debug_struct("HttpRequest")
            .field("method", &self.method)
            .field("url", &self.url)
            .field("headers", &headers)
            .field("body_len", &self.body.len())
            .finish()
    }
}

/// An HTTP response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpResponse {
    /// Status.
    pub status: u16,
    /// Headers.
    pub headers: Vec<(String, String)>,
    /// Body.
    pub body: Vec<u8>,
}

/// Why an exchange failed before a response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExchangeError {
    /// The address policy refused the URL (spec 15.4).
    Policy(String),
    /// Connecting, TLS or the helper failed.
    Transport(String),
    /// Timed out.
    Timeout,
}

impl std::fmt::Display for ExchangeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Policy(m) => write!(f, "relay address refused: {m}"),
            Self::Transport(m) => write!(f, "relay unreachable: {m}"),
            Self::Timeout => f.write_str("relay timed out"),
        }
    }
}

impl std::error::Error for ExchangeError {}

/// One HTTP exchange. Implementations send exactly the request given
/// (no redirects followed, no headers added that change the
/// request-target) and must not log header values. The client never
/// calls it twice at once for one key, role and relay ([`Sequencer`]).
pub trait Exchange: Send + Sync {
    /// Sends a request and returns the response.
    fn exchange(&self, r: HttpRequest) -> Result<HttpResponse, ExchangeError>;
}

/// A relay protocol error. Its texts are this crate's own: nothing the
/// relay sent appears in them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelayError {
    /// The exchange failed.
    Exchange(ExchangeError),
    /// The relay answered an error status (spec 15.3's codes).
    Relay {
        /// HTTP status.
        status: u16,
        /// Error code.
        code: ErrorCode,
    },
    /// The answer was malformed or over its cap.
    Malformed(String),
    /// A caller-supplied value is invalid.
    Invalid(&'static str),
    /// A request of the same key and role to this relay is in flight.
    Busy,
    /// The seq counter could not be advanced durably (nothing was sent).
    Seq(String),
    /// The agent is not enrolled with this relay.
    NotEnrolled,
}

impl RelayError {
    /// The relay's error code, if it answered one.
    #[must_use]
    pub fn code(&self) -> Option<ErrorCode> {
        match self {
            Self::Relay { code, .. } => Some(*code),
            _ => None,
        }
    }
}

impl std::fmt::Display for RelayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Exchange(e) => e.fmt(f),
            Self::Relay {
                code: ErrorCode::Stale,
                ..
            } => f.write_str(
                "relay refused the request time: this clock and the relay's differ by more than 300 s",
            ),
            Self::Relay {
                code: ErrorCode::Lapsed,
                ..
            } => f.write_str(
                "relay refused (402): lapsed (the daemon's relay grant expired without renewal)",
            ),
            Self::Relay {
                code: ErrorCode::Gone,
                ..
            } => f.write_str("relay refused (410): gone (the push target no longer exists)"),
            Self::Relay { status, code } => write!(f, "relay refused ({status}): {code}"),
            Self::Malformed(m) => write!(f, "malformed relay answer: {m}"),
            Self::Invalid(m) => write!(f, "invalid {m}"),
            Self::Busy => f.write_str("a request of this key to this relay is already in flight"),
            Self::Seq(m) => write!(f, "request counter: {m}"),
            Self::NotEnrolled => f.write_str("not enrolled with this relay"),
        }
    }
}

impl std::error::Error for RelayError {}

/// One signed exchange: takes a ticket (seq, one in flight), signs with
/// the clock's wall time, sends, and keeps the ticket until the answer or
/// the failure.
pub(crate) struct SignedCall<'a> {
    pub relay: &'a RelayUrl,
    pub id: &'a dyn KeySigner,
    pub seqs: &'a Sequencer,
    pub clock: &'a dyn Clock,
    pub role: Role,
}

impl SignedCall<'_> {
    pub(crate) fn send(
        &self,
        ex: &dyn Exchange,
        method: &str,
        target: &str,
        body: Vec<u8>,
    ) -> Result<HttpResponse, RelayError> {
        self.send_with(ex, method, target, body, Vec::new())
    }

    /// [`SignedCall::send`] with extra headers after the signed ones
    /// (the grant and public-key headers of push registration).
    pub(crate) fn send_with(
        &self,
        ex: &dyn Exchange,
        method: &str,
        target: &str,
        body: Vec<u8>,
        extra: Vec<(String, String)>,
    ) -> Result<HttpResponse, RelayError> {
        if body.len() > MAX_BODY {
            return Err(RelayError::Invalid("request body over 16 KiB"));
        }
        let ticket = self
            .seqs
            .begin(self.id.key_id(), self.role, self.relay.origin())?;
        let mut headers = signed_headers_with(
            self.id,
            method,
            target,
            &body,
            ticket.seq(),
            self.clock.wall_ms(),
        )?;
        headers.extend(extra);
        if !body.is_empty() {
            headers.push(("Content-Type".into(), "application/json".into()));
        }
        let r = HttpRequest {
            method: method.into(),
            url: self.relay.url(target),
            headers,
            body,
        };
        let answer = ex.exchange(r).map_err(RelayError::Exchange);
        drop(ticket);
        answer
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_bytes_layout() {
        let b = signed_bytes("POST", "/v1/heartbeat", 1, 2, b"");
        let ctx = request_context();
        assert!(b.starts_with(ctx.as_bytes()));
        let rest = &b[ctx.len()..];
        assert_eq!(&rest[..20], b"\0POST\0/v1/heartbeat\0");
        assert_eq!(&rest[20..28], &1u64.to_be_bytes());
        assert_eq!(&rest[28..36], &2u64.to_be_bytes());
        assert_eq!(&rest[36..], &crabitty_crypto::sha256(b""));
        assert_eq!(rest.len(), 36 + 32);
    }

    #[test]
    fn contexts_and_headers_follow_the_brand() {
        let p = crabitty_brand::PROTOCOL_CONTEXT;
        assert_eq!(request_context(), format!("{p} relay request v1"));
        assert_eq!(enroll_context(), format!("{p} relay enroll v1"));
        assert_eq!(notice_context(), format!("{p} notice v1"));
        let h = header_names();
        assert!(h[0].ends_with("-Key") && h[3].ends_with("-Signature"));
        let aad = notice_aad(&[9; 16]);
        assert_eq!(aad.len(), notice_context().len() + 1 + 16);
        let pop = enroll_proof_bytes("t", &[4; 65]);
        assert_eq!(pop.len(), enroll_context().len() + 1 + 32 + 65);
    }

    #[test]
    fn signed_headers_verify_and_are_canonical() {
        let id = Identity::generate().unwrap();
        let h = signed_headers(&id, "GET", "/v1/inbox?after=5&wait=25", b"", 7, 0);
        let names = header_names();
        assert_eq!(
            h.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>(),
            names.to_vec()
        );
        assert_eq!(h[0].1, id.key_id().hex());
        assert_eq!((h[1].1.as_str(), h[2].1.as_str()), ("7", "0"));
        let sig: [u8; 64] = encoding::b64_decode_len(&h[3].1, 64)
            .unwrap()
            .try_into()
            .unwrap();
        let msg = signed_bytes("GET", "/v1/inbox?after=5&wait=25", 7, 0, b"");
        assert!(crabitty_crypto::verify(&id.public(), &msg, &sig));
        assert!(!crabitty_crypto::verify(
            &id.public(),
            &signed_bytes("GET", "/v1/inbox?after=5&wait=24", 7, 0, b""),
            &sig
        ));
    }

    #[test]
    fn relay_urls() {
        let u = RelayUrl::parse("HTTPS://Relay.Example/").unwrap();
        assert_eq!(
            (u.origin(), u.port(), u.is_https()),
            ("https://relay.example", 443, true)
        );
        assert_eq!(u.url("/v1/heartbeat"), "https://relay.example/v1/heartbeat");
        let u = RelayUrl::parse("http://127.0.0.1:8787").unwrap();
        assert_eq!(
            (u.origin(), u.host(), u.port()),
            ("http://127.0.0.1:8787", "127.0.0.1", 8787)
        );
        let u = RelayUrl::parse("http://[::1]:80").unwrap();
        assert_eq!(u.origin(), "http://[::1]");
        for bad in [
            "ftp://x",
            "https://",
            "https://a/b",
            "https://u@a",
            "https://a?x=1",
            "https://a#f",
            "https://a:0",
            "https://a:65536",
            "https://a:08",
            "https://[::1",
            "https://[zz]",
            "relay.example",
        ] {
            assert!(RelayUrl::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn tokens_are_checked_and_never_shown() {
        let t = EnrollToken::parse("  enrol-token 2026 with spaces\n").unwrap();
        assert_eq!(t.as_str(), "enrol-token 2026 with spaces");
        assert_eq!(format!("{t:?}"), "EnrollToken(..)");
        assert!(EnrollToken::parse("").is_err());
        assert!(EnrollToken::parse(&"a".repeat(257)).is_err());
        assert!(EnrollToken::parse("tab\tinside").is_err());
        assert!(EnrollToken::parse("é").is_err());
        let r = HttpRequest {
            method: "POST".into(),
            url: "https://r/v1/enroll".into(),
            headers: vec![("Authorization".into(), "Bearer secret-token".into())],
            body: vec![],
        };
        assert!(!format!("{r:?}").contains("secret-token"));
        assert_eq!(r.target(), "/v1/enroll");
    }
}
