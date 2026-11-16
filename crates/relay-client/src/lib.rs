//! The relay protocol's client side (`docs/specs/remote-sessions.md` 15.3,
//! 15.4). The Go relay (`internal/relay` in the services repository)
//! implements the server side from the same section and verifies the
//! fixtures in `tests/fixtures/`.
//!
//! No network code lives here: every exchange goes through [`Exchange`],
//! which the daemon implements over the plugin tool's `net-fetch` helper
//! with the relay address policy (WP-RELAYD), and tests implement with an
//! in-process fake relay.
//!
//! WP-0 skeleton: [`signed_bytes`], [`enroll_proof_bytes`],
//! [`notice_aad`] and the header names are complete (they are byte-exact
//! parts of the contract); signing, the agent and the watcher answer "not
//! implemented" until WP-RELAYC (wave 2) implements them.

#![forbid(unsafe_code)]

#[doc(hidden)]
pub mod fuzz;

use hermitty_crypto::Identity;

/// Signing context of a request: `PROTOCOL_CONTEXT ‖ " relay request v1"`.
#[must_use]
pub fn request_context() -> String {
    format!("{} relay request v1", hermitty_brand::PROTOCOL_CONTEXT)
}

/// Signing context of the enrolment proof.
#[must_use]
pub fn enroll_context() -> String {
    format!("{} relay enroll v1", hermitty_brand::PROTOCOL_CONTEXT)
}

/// Sealing context of a notice.
#[must_use]
pub fn notice_context() -> String {
    format!("{} notice v1", hermitty_brand::PROTOCOL_CONTEXT)
}

/// The signed-request header names, in order: key id, seq, time,
/// signature (`<Brand>-Key`, …; spec 15.3).
#[must_use]
pub fn header_names() -> [String; 4] {
    let p = hermitty_brand::PROTOCOL_HEADER_PREFIX;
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
    out.extend_from_slice(&hermitty_crypto::sha256(body));
    out
}

/// The bytes the enrolment proof `pop` signs (spec 15.3), complete:
/// `enroll context ‖ 0x00 ‖ SHA-256(token) ‖ key point (65 bytes)`.
#[must_use]
pub fn enroll_proof_bytes(token: &str, point: &[u8; hermitty_crypto::SEC1_LEN]) -> Vec<u8> {
    let mut out = enroll_context().into_bytes();
    out.push(0);
    out.extend_from_slice(&hermitty_crypto::sha256(token.as_bytes()));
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

/// The four signed-request headers for a request.
///
/// WP-0 skeleton: empty (WP-RELAYC).
#[must_use]
pub fn signed_headers(
    id: &Identity,
    method: &str,
    path: &str,
    body: &[u8],
    seq: u64,
    time_ms: u64,
) -> Vec<(String, String)> {
    let _ = (id, method, path, body, seq, time_ms);
    Vec::new()
}

/// An HTTP request for the [`Exchange`].
#[derive(Clone, Debug, PartialEq, Eq)]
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

/// One HTTP exchange, one at a time per signing key (spec 15.3).
pub trait Exchange: Send + Sync {
    /// Sends a request and returns the response.
    fn exchange(&self, r: HttpRequest) -> Result<HttpResponse, ExchangeError>;
}

/// A relay protocol error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelayError {
    /// The exchange failed.
    Exchange(ExchangeError),
    /// The relay answered `{error: code}` (spec 15.3's codes).
    Relay {
        /// HTTP status.
        status: u16,
        /// Error code.
        code: String,
    },
    /// The answer was malformed or over its cap.
    Malformed(String),
    /// Not implemented by this build (WP-0 skeleton).
    Unsupported,
}

impl std::fmt::Display for RelayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Exchange(e) => e.fmt(f),
            Self::Relay { status, code } => write!(f, "relay refused ({status}): {code}"),
            Self::Malformed(m) => write!(f, "malformed relay answer: {m}"),
            Self::Unsupported => f.write_str("the relay client is not implemented yet"),
        }
    }
}

impl std::error::Error for RelayError {}

/// The daemon key's requests: enrol, heartbeat, bye, watches, status.
/// WP-0 skeleton; WP-RELAYC implements.
#[derive(Debug, Default)]
pub struct RelayAgent {
    _skeleton: (),
}

impl RelayAgent {
    /// Sends a heartbeat. WP-0 skeleton: refused.
    pub fn heartbeat(&mut self, ex: &dyn Exchange) -> Result<(), RelayError> {
        let _ = ex;
        Err(RelayError::Unsupported)
    }
}

/// A device key's inbox reads and acknowledgements for one relay.
/// WP-0 skeleton; WP-RELAYC implements.
#[derive(Debug, Default)]
pub struct Watcher {
    _skeleton: (),
}

impl Watcher {
    /// One long poll. WP-0 skeleton: refused.
    pub fn poll_inbox(&mut self, ex: &dyn Exchange) -> Result<Vec<Vec<u8>>, RelayError> {
        let _ = ex;
        Err(RelayError::Unsupported)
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
        assert_eq!(&rest[36..], &hermitty_crypto::sha256(b""));
        assert_eq!(rest.len(), 36 + 32);
    }

    #[test]
    fn contexts_and_headers_follow_the_brand() {
        let p = hermitty_brand::PROTOCOL_CONTEXT;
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
}
