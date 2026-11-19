//! Parsers of the relay's answers (spec 15.3, 15.3.1). The relay is
//! untrusted (threat model B5/B6): every answer is checked against a size
//! cap and a nesting cap before JSON parsing, then against the frozen
//! shape (unknown, repeated and missing fields, `null`, negative and
//! fractional numbers are refused), and finally against the protocol's
//! own rules (cursor order, page size, encodings). Errors carry only this
//! crate's own fixed texts, never text from the answer.

use serde::Deserialize;

use crate::encoding::{b64_decode, hex_decode};
use crate::{HttpResponse, RelayError};

/// Largest answer body other than an inbox page.
pub const MAX_ANSWER: usize = 4 << 10;
/// Largest error body read (`{"error":"<code>"}`); a longer one is
/// classified as an unknown error without parsing.
pub const MAX_ERROR_ANSWER: usize = 256;
/// Most notices in one inbox page (spec 15.3.1).
pub const MAX_PAGE: usize = 100;
/// Largest sealed notice: an empty-plaintext seal plus 1 KiB of plaintext.
pub const MAX_SEALED: usize = crabitty_crypto::SEAL_OVERHEAD + MAX_NOTICE_PLAINTEXT;
/// Largest notice plaintext (spec 15.3).
pub const MAX_NOTICE_PLAINTEXT: usize = 1 << 10;
/// Largest inbox page: 100 notices, each with a base64url sealed notice of
/// at most 1 053 bytes (1 404 characters) and its other fields (at most
/// about 150 bytes), with room to spare.
pub const MAX_INBOX_ANSWER: usize = 192 << 10;
/// Most `service_ends` entries in one inbox page (supporter-services
/// spec 10.1; one per watch a device can hold, `WIRE.md`).
pub const MAX_SERVICE_ENDS: usize = 256;
/// Deepest JSON nesting of any answer (an inbox page: object, array,
/// object) and of a notice plaintext (object, object, array).
pub const MAX_DEPTH: usize = 3;

/// The relay's request error codes (spec 15.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ErrorCode {
    /// `bad_request`.
    BadRequest,
    /// `unauthorized`: unknown key, bad signature, bad or used-up token.
    Unauthorized,
    /// `stale`: the request time is outside ±300 s of the relay's clock.
    Stale,
    /// `replay`: the seq is not above the last accepted one.
    Replay,
    /// `limited`.
    Limited,
    /// `not_found`.
    NotFound,
    /// `too_large`.
    TooLarge,
    /// `internal`: the relay itself failed.
    Internal,
    /// `lapsed` (402): the daemon's relay grant expired without renewal
    /// (supporter-services spec 10.1); renew it with a fresh grant.
    Lapsed,
    /// `not_entitled` (402): the grant was refused (10.1).
    NotEntitled,
    /// `gone` (410): the push target's provider token is dead; drop the
    /// target (10.3).
    Gone,
    /// No parsable code, or one this client does not know (never echoed).
    Unknown,
}

impl ErrorCode {
    /// The wire spelling (`unknown` for [`ErrorCode::Unknown`]).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BadRequest => "bad_request",
            Self::Unauthorized => "unauthorized",
            Self::Stale => "stale",
            Self::Replay => "replay",
            Self::Limited => "limited",
            Self::NotFound => "not_found",
            Self::TooLarge => "too_large",
            Self::Internal => "internal",
            Self::Lapsed => "lapsed",
            Self::NotEntitled => "not_entitled",
            Self::Gone => "gone",
            Self::Unknown => "unknown",
        }
    }

    fn from_wire(s: &str) -> Self {
        match s {
            "bad_request" => Self::BadRequest,
            "unauthorized" => Self::Unauthorized,
            "stale" => Self::Stale,
            "replay" => Self::Replay,
            "limited" => Self::Limited,
            "not_found" => Self::NotFound,
            "too_large" => Self::TooLarge,
            "internal" => Self::Internal,
            "lapsed" => Self::Lapsed,
            "not_entitled" => Self::NotEntitled,
            "gone" => Self::Gone,
            _ => Self::Unknown,
        }
    }
}

impl std::fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Checks the structure of a JSON text before it is parsed: nesting at
/// most `max_depth`, and no `-` or `.` outside strings (every number of
/// the protocol is a non-negative integer, 15.3.1; exponents are refused
/// by the typed parse). Strings are skipped with their escapes; whether
/// the text is valid JSON is left to the parser.
#[must_use]
pub fn json_shape_ok(b: &[u8], max_depth: usize) -> bool {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for &c in b {
        if in_string {
            if escaped {
                escaped = false;
            } else if c == b'\\' {
                escaped = true;
            } else if c == b'"' {
                in_string = false;
            }
            continue;
        }
        match c {
            b'"' => in_string = true,
            b'{' | b'[' => {
                depth += 1;
                if depth > max_depth {
                    return false;
                }
            }
            b'}' | b']' => match depth.checked_sub(1) {
                Some(d) => depth = d,
                None => return false,
            },
            b'-' | b'.' => return false,
            _ => {}
        }
    }
    true
}

/// Parses a JSON body of at most `cap` bytes into `T` after the shape
/// check.
pub(crate) fn strict_json<'a, T: Deserialize<'a>>(
    body: &'a [u8],
    cap: usize,
    what: &'static str,
) -> Result<T, RelayError> {
    if body.len() > cap {
        return Err(RelayError::Malformed(format!("{what}: over its size cap")));
    }
    if !json_shape_ok(body, MAX_DEPTH) {
        return Err(RelayError::Malformed(format!("{what}: bad JSON structure")));
    }
    serde_json::from_slice(body).map_err(|_| RelayError::Malformed(format!("{what}: bad JSON")))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ErrorJson<'a> {
    #[serde(borrow)]
    error: std::borrow::Cow<'a, str>,
}

/// Classifies an error answer: the code of a well-formed `{error: code}`
/// body of at most [`MAX_ERROR_ANSWER`] bytes, else
/// [`ErrorCode::Unknown`].
#[must_use]
pub fn error_code(body: &[u8]) -> ErrorCode {
    if body.len() > MAX_ERROR_ANSWER || !json_shape_ok(body, 1) {
        return ErrorCode::Unknown;
    }
    serde_json::from_slice::<ErrorJson<'_>>(body)
        .map_or(ErrorCode::Unknown, |e| ErrorCode::from_wire(&e.error))
}

/// Checks a response's status: `Ok` for `want`, a [`RelayError::Relay`]
/// for an error status, [`RelayError::Malformed`] for anything else
/// (redirects included: they are refused, spec 15.4).
pub(crate) fn expect_status(r: &HttpResponse, want: u16) -> Result<(), RelayError> {
    match r.status {
        s if s == want => Ok(()),
        s @ 400..=599 => Err(RelayError::Relay {
            status: s,
            code: error_code(&r.body),
        }),
        300..=399 => Err(RelayError::Malformed("redirect refused".into())),
        _ => Err(RelayError::Malformed("unexpected status".into())),
    }
}

/// The relay's answer to `POST /v1/enroll`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnrollAnswer {
    /// The enrolled key id (checked to be the sender's).
    pub daemon: [u8; 16],
    /// The relay's interval floor in seconds.
    pub min_interval_s: u64,
    /// The relay's clock (Unix ms).
    pub relay_time: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnrollJson<'a> {
    #[serde(borrow)]
    daemon: std::borrow::Cow<'a, str>,
    min_interval_s: u64,
    relay_time: u64,
}

/// Parses a `201` enrolment answer body.
pub fn parse_enroll(body: &[u8]) -> Result<EnrollAnswer, RelayError> {
    let j: EnrollJson<'_> = strict_json(body, MAX_ANSWER, "enrolment answer")?;
    let daemon = hex_decode::<16>(&j.daemon)
        .ok_or_else(|| RelayError::Malformed("enrolment answer: bad key id".into()))?;
    Ok(EnrollAnswer {
        daemon,
        min_interval_s: j.min_interval_s,
        relay_time: j.relay_time,
    })
}

/// A daemon's state at the relay (spec 15.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DaemonState {
    /// Heartbeats arrive.
    Alive,
    /// Past its deadline.
    Unreachable,
    /// After `bye`, until the next heartbeat.
    Paused,
}

/// The relay's answer to `GET /v1/status`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DaemonStatus {
    /// State.
    pub state: DaemonState,
    /// Last heartbeat (Unix ms, the relay's clock).
    pub last_seen: u64,
    /// Interval in seconds.
    pub interval_s: u64,
    /// Deadline in seconds.
    pub deadline_s: u64,
    /// Number of watches of this daemon.
    pub watches: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StatusJson<'a> {
    #[serde(borrow)]
    state: std::borrow::Cow<'a, str>,
    last_seen: u64,
    interval_s: u64,
    deadline_s: u64,
    watches: u64,
}

/// Parses a `200` status answer body.
pub fn parse_status(body: &[u8]) -> Result<DaemonStatus, RelayError> {
    let j: StatusJson<'_> = strict_json(body, MAX_ANSWER, "status answer")?;
    let state = match &*j.state {
        "alive" => DaemonState::Alive,
        "unreachable" => DaemonState::Unreachable,
        "paused" => DaemonState::Paused,
        _ => return Err(RelayError::Malformed("status answer: unknown state".into())),
    };
    Ok(DaemonStatus {
        state,
        last_seen: j.last_seen,
        interval_s: j.interval_s,
        deadline_s: j.deadline_s,
        watches: j.watches,
    })
}

/// A notice's clear kind (and, inside the seal, its sealed kind).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NoticeKind {
    /// The host went past its deadline.
    Unreachable,
    /// The host's heartbeats resumed.
    Recovered,
}

impl NoticeKind {
    /// The wire spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unreachable => "unreachable",
            Self::Recovered => "recovered",
        }
    }

    pub(crate) fn from_wire(s: &str) -> Option<Self> {
        match s {
            "unreachable" => Some(Self::Unreachable),
            "recovered" => Some(Self::Recovered),
            _ => None,
        }
    }
}

/// One inbox entry as the relay delivers it (still sealed).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InboxNotice {
    /// Cursor (per device, only grows).
    pub cursor: u64,
    /// Watch handle.
    pub handle: [u8; 16],
    /// Clear kind (checked against the sealed kind when opened).
    pub kind: NoticeKind,
    /// The sealed notice (framing checked: version byte and length).
    pub sealed: Vec<u8>,
    /// When the relay fired it (Unix ms, the relay's clock).
    pub fired_at: u64,
}

/// A watch whose daemon's hosted relay service ends (supporter-services
/// spec 9.8, 10.1): the relay lists it from 24 h before the daemon's
/// grant expires until the daemon renews it, so a silent stop is never
/// mistaken for "host is fine".
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ServiceEnd {
    /// Watch handle.
    pub handle: [u8; 16],
    /// When monitoring ends (Unix ms, the relay's clock).
    pub ends_ms: u64,
}

/// One inbox page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InboxPage {
    /// The notices, in cursor order.
    pub notices: Vec<InboxNotice>,
    /// The largest cursor returned, or the request's `after`.
    pub next: u64,
    /// The optional `service_ends` field (10.1; empty when absent).
    pub service_ends: Vec<ServiceEnd>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoticeJson<'a> {
    cursor: u64,
    #[serde(borrow)]
    handle: std::borrow::Cow<'a, str>,
    #[serde(borrow)]
    kind: std::borrow::Cow<'a, str>,
    #[serde(borrow)]
    sealed: std::borrow::Cow<'a, str>,
    fired_at: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ServiceEndJson<'a> {
    #[serde(borrow)]
    handle: std::borrow::Cow<'a, str>,
    ends_ms: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InboxJson<'a> {
    #[serde(borrow)]
    notices: Vec<NoticeJson<'a>>,
    next: u64,
    // Optional (10.1); `null` is refused like every other `null`.
    #[serde(borrow, default)]
    service_ends: Vec<ServiceEndJson<'a>>,
}

/// Checks a sealed notice's framing as the relay does: version byte and a
/// length between an empty and a 1 KiB plaintext.
#[must_use]
pub fn sealed_framing_ok(b: &[u8]) -> bool {
    (crabitty_crypto::SEAL_OVERHEAD..=MAX_SEALED).contains(&b.len())
        && b[0] == crabitty_crypto::SEAL_VERSION
}

/// Parses a `200` inbox page for a request with `after`. The whole page
/// is refused (nothing of it is used) unless: at most 100 notices, every
/// cursor above `after` and strictly increasing, `next` equal to the last
/// cursor (or `after` when empty), handles as 32 lowercase hex digits,
/// kinds known, sealed notices as strict base64url with valid framing.
pub fn parse_inbox(body: &[u8], after: u64) -> Result<InboxPage, RelayError> {
    let j: InboxJson<'_> = strict_json(body, MAX_INBOX_ANSWER, "inbox answer")?;
    let bad = |m: &str| RelayError::Malformed(format!("inbox answer: {m}"));
    if j.notices.len() > MAX_PAGE {
        return Err(bad("too many notices"));
    }
    let mut last = after;
    let mut notices = Vec::with_capacity(j.notices.len());
    for n in j.notices {
        if n.cursor <= last {
            return Err(bad("cursor out of order"));
        }
        last = n.cursor;
        let handle = hex_decode::<16>(&n.handle).ok_or_else(|| bad("bad handle"))?;
        let kind = NoticeKind::from_wire(&n.kind).ok_or_else(|| bad("unknown kind"))?;
        if n.sealed.len() > MAX_SEALED.div_ceil(3) * 4 {
            return Err(bad("sealed notice too large"));
        }
        let sealed = b64_decode(&n.sealed).ok_or_else(|| bad("bad sealed encoding"))?;
        if !sealed_framing_ok(&sealed) {
            return Err(bad("bad sealed framing"));
        }
        notices.push(InboxNotice {
            cursor: n.cursor,
            handle,
            kind,
            sealed,
            fired_at: n.fired_at,
        });
    }
    if j.next != last {
        return Err(bad("next does not match the cursors"));
    }
    if j.service_ends.len() > MAX_SERVICE_ENDS {
        return Err(bad("too many service ends"));
    }
    let mut service_ends: Vec<ServiceEnd> = Vec::with_capacity(j.service_ends.len());
    for e in j.service_ends {
        let handle = hex_decode::<16>(&e.handle).ok_or_else(|| bad("bad service end handle"))?;
        if service_ends.iter().any(|s| s.handle == handle) {
            return Err(bad("repeated service end handle"));
        }
        service_ends.push(ServiceEnd {
            handle,
            ends_ms: e.ends_ms,
        });
    }
    Ok(InboxPage {
        notices,
        next: j.next,
        service_ends,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PushIdJson<'a> {
    #[serde(borrow)]
    push_id: std::borrow::Cow<'a, str>,
}

/// Parses a `201` push registration answer `{"push_id": <32 lowercase
/// hex>}` (supporter-services spec 10.3).
pub fn parse_push_registration(body: &[u8]) -> Result<[u8; 16], RelayError> {
    let j: PushIdJson<'_> = strict_json(body, MAX_ANSWER, "push registration answer")?;
    hex_decode::<16>(&j.push_id)
        .ok_or_else(|| RelayError::Malformed("push registration answer: bad push id".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Supporter-services 10.1 (J2): a deny-listed subject gets `402
    /// not_entitled` from the relay (sync answers 401 for the same case);
    /// the client reads it as `NotEntitled`, never as a transport failure.
    #[test]
    fn a_deny_listed_subject_is_not_entitled() {
        let r = HttpResponse {
            status: 402,
            headers: Vec::new(),
            body: br#"{"error":"not_entitled"}"#.to_vec(),
        };
        let e = expect_status(&r, 202).unwrap_err();
        assert!(matches!(
            e,
            RelayError::Relay {
                status: 402,
                code: ErrorCode::NotEntitled
            }
        ));
        assert_eq!(e.code(), Some(ErrorCode::NotEntitled));
    }

    #[test]
    fn shape_check_counts_depth_outside_strings_only() {
        assert!(json_shape_ok(br#"{"a":[{"b":"[[[[[[{{{{"}]}"#, 3));
        assert!(!json_shape_ok(br#"{"a":[{"b":[1]}]}"#, 3));
        assert!(!json_shape_ok(b"]", 3));
        assert!(!json_shape_ok(br#"{"a":-1}"#, 3));
        assert!(!json_shape_ok(br#"{"a":1.5}"#, 3));
        assert!(json_shape_ok(br#"{"a":"-1.5 \" ]]]"}"#, 1));
        assert!(!json_shape_ok(&[b'['; 100_000], 3));
    }

    #[test]
    fn error_codes_are_classified_never_echoed() {
        assert_eq!(error_code(br#"{"error":"replay"}"#), ErrorCode::Replay);
        assert_eq!(error_code(br#"{"error":"stale"}"#), ErrorCode::Stale);
        assert_eq!(
            error_code(br#"{"error":"you have been pwned"}"#),
            ErrorCode::Unknown
        );
        assert_eq!(
            error_code(br#"{"error":"replay","x":1}"#),
            ErrorCode::Unknown
        );
        assert_eq!(error_code(b"<html>"), ErrorCode::Unknown);
        let long = format!(r#"{{"error":"replay{}"}}"#, " ".repeat(300));
        assert_eq!(error_code(long.as_bytes()), ErrorCode::Unknown);
    }

    #[test]
    fn numbers_must_be_unsigned_integers() {
        let ok =
            br#"{"daemon":"698bea63dc44a344663ff1429aea1084","min_interval_s":10,"relay_time":1}"#;
        assert!(parse_enroll(ok).is_ok());
        for bad in [
            &br#"{"daemon":"698bea63dc44a344663ff1429aea1084","min_interval_s":-0,"relay_time":1}"#[..],
            br#"{"daemon":"698bea63dc44a344663ff1429aea1084","min_interval_s":1e1,"relay_time":1}"#,
            br#"{"daemon":"698bea63dc44a344663ff1429aea1084","min_interval_s":10.0,"relay_time":1}"#,
            br#"{"daemon":"698bea63dc44a344663ff1429aea1084","min_interval_s":18446744073709551616,"relay_time":1}"#,
            br#"{"daemon":"698bea63dc44a344663ff1429aea1084","min_interval_s":null,"relay_time":1}"#,
            br#"{"daemon":"698bea63dc44a344663ff1429aea1084","min_interval_s":10,"min_interval_s":10,"relay_time":1}"#,
            br#"{"daemon":"698BEA63DC44A344663FF1429AEA1084","min_interval_s":10,"relay_time":1}"#,
            br#"{"daemon":"698bea63dc44a344663ff1429aea1084","min_interval_s":10}"#,
            br#"{"daemon":"698bea63dc44a344663ff1429aea1084","min_interval_s":10,"relay_time":1} x"#,
        ] {
            assert!(parse_enroll(bad).is_err(), "{}", String::from_utf8_lossy(bad));
        }
    }
}
