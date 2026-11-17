//! The grant service client (9.3; bodies normative in `WIRE.md`, shared
//! fixtures in `tests/fixtures/requests.json` and `answers.json`):
//! `POST /v1/grant` and `POST /v1/deny` over the exchange seam.
//!
//! The credential goes only into the `Authorization` header of a request
//! to the URL's own origin (the exchange pins it, 9.6); the request URL
//! never carries it. The header value is built once, into the request the
//! exchange takes by value; the exchange wipes it after use (the daemon's
//! `net-fetch` exchange zeroises every header value), see `WIRE.md`
//! "Credential copies".

use std::collections::BTreeMap;

use hermitty_crypto::KeyId;
use hermitty_relay_client::answers::json_shape_ok;
use hermitty_relay_client::encoding::{b64_encode, hex_decode, hex_encode};
use hermitty_relay_client::{Exchange, ExchangeError, HttpRequest, HttpResponse};
use serde::{Deserialize, Serialize};

use crate::{Grant, GrantError, GrantOutcome, Platform, ServiceUrl, Subject};

/// Subjects per `POST /v1/grant` (9.3).
pub(crate) const MAX_SUBJECTS: usize = 16;
/// Subjects per `POST /v1/deny` (9.3).
pub(crate) const MAX_DENY: usize = 64;
/// Every body, both ways (9.3).
pub(crate) const MAX_BODY: usize = 16 << 10;
/// A subject's optional name (9.3).
pub(crate) const MAX_NAME: usize = 64;
/// A refusal's reason as kept (9.3).
pub(crate) const MAX_REASON: usize = 256;
/// An error code (`WIRE.md`).
const MAX_CODE: usize = 32;
/// Answer nesting: object, `grants` array, entry object.
const MAX_ANSWER_DEPTH: usize = 3;

/// The request path of `POST /v1/grant`.
pub(crate) const GRANT_PATH: &str = "/v1/grant";
/// The request path of `POST /v1/deny`.
pub(crate) const DENY_PATH: &str = "/v1/deny";
/// The request path of `GET /v1/grant-key`.
pub(crate) const GRANT_KEY_PATH: &str = "/v1/grant-key";

#[derive(Serialize)]
struct GrantRequestJson<'a> {
    v: u64,
    subjects: Vec<SubjectJson<'a>>,
}

#[derive(Serialize)]
struct SubjectJson<'a> {
    key: String,
    class: &'static str,
    platform: &'static str,
    install_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
}

#[derive(Serialize)]
struct DenyJson {
    subs: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantAnswerJson {
    grants: Vec<EntryJson>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EntryJson {
    sub: String,
    grant: Option<String>,
    error: Option<String>,
    reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ErrorJson {
    error: String,
}

/// A subject name as sent: at most 64 bytes, no control or format
/// characters (it reaches the supporter service's device list, 14.2).
pub(crate) fn name_ok(n: &str) -> bool {
    !n.is_empty() && n.len() <= MAX_NAME && !n.chars().any(unprintable)
}

/// Control characters and the invisible format characters that reorder or
/// hide text (bidirectional overrides and isolates, zero-width characters,
/// the byte order mark).
fn unprintable(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
}

/// An error code: 1 to 32 bytes of `a-z`, `0-9`, `_`.
pub(crate) fn code_ok(c: &str) -> bool {
    !c.is_empty()
        && c.len() <= MAX_CODE
        && c.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// A refusal's reason as kept: unprintable characters replaced by spaces,
/// trimmed, at most 256 bytes (cut at a character boundary). Shown on the
/// desktop services page only, never interpreted.
pub(crate) fn sanitise_reason(r: &str) -> String {
    let mut out = String::with_capacity(r.len().min(MAX_REASON));
    for c in r.chars().map(|c| if unprintable(c) { ' ' } else { c }) {
        if out.len() + c.len_utf8() > MAX_REASON {
            break;
        }
        out.push(c);
    }
    out.trim().to_owned()
}

/// The `POST /v1/grant` body for `subjects` (checked: 1 to 16, distinct
/// keys, a known platform, valid names).
pub(crate) fn grant_body(subjects: &[Subject]) -> Result<Vec<u8>, GrantError> {
    if subjects.is_empty() || subjects.len() > MAX_SUBJECTS {
        return Err(GrantError::Invalid("grant request (1 to 16 subjects)"));
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::with_capacity(subjects.len());
    for s in subjects {
        if !seen.insert(s.key.key_id()) {
            return Err(GrantError::Invalid("grant request (a subject twice)"));
        }
        if s.platform == Platform::Other {
            return Err(GrantError::Invalid("grant request (platform)"));
        }
        if s.name.as_deref().is_some_and(|n| !name_ok(n)) {
            return Err(GrantError::Invalid("grant request (subject name)"));
        }
        out.push(SubjectJson {
            key: b64_encode(&s.key.sec1()),
            class: s.class.as_str(),
            platform: s.platform.as_str(),
            install_id: hex_encode(&s.install_id),
            name: s.name.as_deref(),
        });
    }
    serde_json::to_vec(&GrantRequestJson {
        v: 1,
        subjects: out,
    })
    .map_err(|_| GrantError::Invalid("grant request"))
}

/// The `POST /v1/deny` body (1 to 64 distinct subjects; the client sends
/// nothing for none).
pub(crate) fn deny_body(subs: &[KeyId]) -> Result<Vec<u8>, GrantError> {
    if subs.is_empty() || subs.len() > MAX_DENY {
        return Err(GrantError::Invalid("deny request (1 to 64 subjects)"));
    }
    if subs.iter().collect::<std::collections::BTreeSet<_>>().len() != subs.len() {
        return Err(GrantError::Invalid("deny request (a subject twice)"));
    }
    serde_json::to_vec(&DenyJson {
        subs: subs.iter().map(KeyId::hex).collect(),
    })
    .map_err(|_| GrantError::Invalid("deny request"))
}

/// A POST of `body` to `path` below `url`, with the credential as the
/// bearer when the URL has one.
fn post(url: &ServiceUrl, path: &str, body: Vec<u8>) -> HttpRequest {
    let mut headers = vec![("Content-Type".to_owned(), "application/json".to_owned())];
    if let Some(c) = url.credential() {
        let mut v = String::with_capacity("Bearer ".len() + c.len());
        v.push_str("Bearer ");
        v.push_str(c);
        headers.push(("Authorization".to_owned(), v));
    }
    HttpRequest {
        method: "POST".to_owned(),
        url: url.endpoint(path),
        headers,
        body,
    }
}

/// `text` with every occurrence of the URL's credential masked: text that
/// came from elsewhere (an exchange's error, a service's reason) is kept,
/// but never with the credential in it, even when a broken helper or a
/// hostile service echoes the bearer.
fn scrub(text: &str, url: &ServiceUrl) -> String {
    match url.credential() {
        Some(c) if text.contains(c) => text.replace(c, crate::url::MASK),
        _ => text.to_owned(),
    }
}

/// The exchange's failure, in this crate's words (the exchange's own text
/// is kept, scrubbed of the credential: it names an address or a cause).
fn exchange_error(e: &ExchangeError, url: &ServiceUrl) -> GrantError {
    GrantError::Exchange(match e {
        ExchangeError::Policy(m) => format!("address refused: {}", scrub(m, url)),
        ExchangeError::Transport(m) => scrub(m, url),
        ExchangeError::Timeout => "timed out".to_owned(),
    })
}

/// The service's error code of a well-formed `{"error": code}` body, else
/// `unknown`; nothing else of the body is kept.
pub(crate) fn error_code(body: &[u8]) -> String {
    if body.len() > MAX_BODY || !json_shape_ok(body, 1) {
        return "unknown".to_owned();
    }
    match serde_json::from_slice::<ErrorJson>(body) {
        Ok(e) if code_ok(&e.error) => e.error,
        _ => "unknown".to_owned(),
    }
}

/// `Ok` for `want`; the service's code for an error status; redirects and
/// anything else refused.
fn expect_status(r: &HttpResponse, want: u16) -> Result<(), GrantError> {
    match r.status {
        s if s == want => Ok(()),
        s @ 400..=599 => Err(GrantError::Service {
            status: s,
            code: error_code(&r.body),
        }),
        300..=399 => Err(GrantError::Invalid("answer (redirect refused)")),
        _ => Err(GrantError::Invalid("answer (unexpected status)")),
    }
}

/// Parses a `200` answer of `POST /v1/grant` for `subs` (the requested
/// subjects, in order) sent to `url`: every subject answered exactly once,
/// every grant parsed and naming its entry's subject and the URL's
/// service. Outcomes are returned in request order; reasons are scrubbed
/// of the credential, then sanitised.
pub(crate) fn parse_grant_answer(
    body: &[u8],
    subs: &[KeyId],
    url: &ServiceUrl,
) -> Result<Vec<GrantOutcome>, GrantError> {
    let svc = url.kind();
    let bad = GrantError::Invalid;
    if body.len() > MAX_BODY {
        return Err(bad("grant answer (over 16 KiB)"));
    }
    if !json_shape_ok(body, MAX_ANSWER_DEPTH) {
        return Err(bad("grant answer (structure)"));
    }
    let a: GrantAnswerJson = serde_json::from_slice(body).map_err(|_| bad("grant answer"))?;
    if a.grants.len() != subs.len() {
        return Err(bad("grant answer (subject count)"));
    }
    let index: BTreeMap<KeyId, usize> = subs.iter().enumerate().map(|(i, k)| (*k, i)).collect();
    let mut out: Vec<Option<GrantOutcome>> = vec![None; subs.len()];
    for e in a.grants {
        let sub = KeyId(hex_decode::<16>(&e.sub).ok_or(bad("grant answer (subject)"))?);
        let slot = index
            .get(&sub)
            .and_then(|&i| out.get_mut(i))
            .ok_or(bad("grant answer (unrequested subject)"))?;
        if slot.is_some() {
            return Err(bad("grant answer (subject twice)"));
        }
        let outcome = match (e.grant, e.error, e.reason) {
            (Some(g), None, None) => {
                let g = Grant::parse(&g)?;
                if g.sub != sub || g.svc != svc {
                    return Err(bad("grant answer (grant for another subject or service)"));
                }
                GrantOutcome::Granted(g)
            }
            (None, Some(code), reason) => {
                if !code_ok(&code) {
                    return Err(bad("grant answer (error code)"));
                }
                GrantOutcome::Refused {
                    sub,
                    code,
                    reason: reason
                        .map(|r| sanitise_reason(&scrub(&r, url)))
                        .unwrap_or_default(),
                }
            }
            _ => return Err(bad("grant answer (entry shape)")),
        };
        *slot = Some(outcome);
    }
    // Every slot is filled: as many entries as subjects, none twice.
    Ok(out.into_iter().flatten().collect())
}

pub(crate) fn request_grants(
    ex: &dyn Exchange,
    url: &ServiceUrl,
    subjects: &[Subject],
) -> Result<Vec<GrantOutcome>, GrantError> {
    let body = grant_body(subjects)?;
    let subs: Vec<KeyId> = subjects.iter().map(|s| s.key.key_id()).collect();
    let answer = ex
        .exchange(post(url, GRANT_PATH, body))
        .map_err(|e| exchange_error(&e, url))?;
    expect_status(&answer, 200)?;
    parse_grant_answer(&answer.body, &subs, url)
}

pub(crate) fn deny(ex: &dyn Exchange, url: &ServiceUrl, subs: &[KeyId]) -> Result<(), GrantError> {
    if subs.is_empty() {
        return Ok(());
    }
    let body = deny_body(subs)?;
    let answer = ex
        .exchange(post(url, DENY_PATH, body))
        .map_err(|e| exchange_error(&e, url))?;
    expect_status(&answer, 204)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasons_are_sanitised_and_capped() {
        assert_eq!(sanitise_reason(" a\u{202e}b\nc\u{0}d "), "a b c d");
        let long = "\u{e9}".repeat(200);
        let s = sanitise_reason(&long);
        assert!(s.len() <= MAX_REASON && s.len() >= MAX_REASON - 1);
        assert!(s.chars().all(|c| c == '\u{e9}'));
    }

    #[test]
    fn error_codes_are_classified_never_echoed() {
        assert_eq!(error_code(br#"{"error":"not_entitled"}"#), "not_entitled");
        assert_eq!(error_code(br#"{"error":"Not Entitled"}"#), "unknown");
        assert_eq!(error_code(br#"{"error":"x","reason":"y"}"#), "unknown");
        assert_eq!(error_code(b"<html>"), "unknown");
        assert_eq!(error_code(&[b'{'; 20]), "unknown");
    }

    #[test]
    fn names_refuse_control_and_format_characters() {
        assert!(name_ok("laptop"));
        assert!(!name_ok(""));
        assert!(!name_ok("a\u{202e}b"));
        assert!(!name_ok("a\tb"));
        assert!(!name_ok(&"n".repeat(65)));
        assert!(name_ok(&"n".repeat(64)));
    }
}
