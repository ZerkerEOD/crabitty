//! The hosted relay's additions to the Phase 5 protocol
//! (`docs/specs/supporter-services.md` 10.1, 10.3; byte layout in this
//! crate's `WIRE.md`): enrolment with a relay grant instead of an
//! enrolment token, grant renewal, push registration by a device and push
//! sending by a daemon.
//!
//! A grant is opaque here: this crate checks only its outer form (so it
//! fits a header) and never parses, logs or shows it; the grant crate
//! parses grants and requests them (it depends on this crate, not the
//! other way round). Push tokens are the provider's address of one app
//! installation and are kept out of `Debug` and errors too.

use hermitty_crypto::KeySigner;
use hermitty_crypto::zeroize::Zeroizing;
use serde::Serialize;

use crate::agent::Intervals;
use crate::answers::{self, EnrollAnswer, ErrorCode, expect_status};
use crate::encoding::{b64_encode, hex_encode};
use crate::{
    Clock, Exchange, HttpRequest, RelayError, RelayUrl, Role, Sequencer, SignedCall,
    enroll_proof_bytes, grant_header_name, public_key_header_name,
};

/// The `Authorization` scheme of grant enrolment (10.1), sent exactly so.
pub const GRANT_SCHEME: &str = "Grant";
/// The longest grant token (spec 9.2).
pub const MAX_GRANT: usize = 2048;
/// The longest push token (10.3).
pub const MAX_PUSH_TOKEN: usize = 4096;
/// The longest sealed push payload a daemon sends (10.3).
pub const MAX_SEALED_PUSH: usize = 640;

/// Checks a grant token's outer form without interpreting it: 1 to 2 048
/// bytes of the base64url alphabet with exactly one `.` between two
/// non-empty parts (spec 9.2). The grant crate parses grants; this is
/// only what a header needs. The error never contains the token.
pub fn check_grant(g: &str) -> Result<(), RelayError> {
    let bad = RelayError::Invalid("relay grant (a token of at most 2 048 bytes)");
    if g.is_empty() || g.len() > MAX_GRANT {
        return Err(bad);
    }
    let Some((a, b)) = g.split_once('.') else {
        return Err(bad);
    };
    let part_ok = |p: &str| {
        !p.is_empty()
            && p.bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    };
    if !part_ok(a) || !part_ok(b) {
        return Err(bad);
    }
    Ok(())
}

/// The key, sequencer and clock a signed request needs (spec 15.3): the
/// relay, the signing key (a daemon or a device key), the process's
/// [`Sequencer`] (shared with the relay agent and the watchers, so one key
/// never has two requests in flight to one relay) and a clock for the
/// time header.
#[derive(Clone, Copy)]
pub struct SignedBy<'a> {
    /// The relay.
    pub relay: &'a RelayUrl,
    /// The signing key.
    pub key: &'a dyn KeySigner,
    /// The process's sequencer.
    pub seqs: &'a Sequencer,
    /// The clock of the time header.
    pub clock: &'a dyn Clock,
}

impl std::fmt::Debug for SignedBy<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignedBy")
            .field("relay", &self.relay.origin())
            .field("key", &self.key.key_id().hex())
            .finish_non_exhaustive()
    }
}

impl SignedBy<'_> {
    fn call(&self, role: Role) -> SignedCall<'_> {
        SignedCall {
            relay: self.relay,
            id: self.key,
            seqs: self.seqs,
            clock: self.clock,
            role,
        }
    }
}

#[derive(Serialize)]
struct EnrollBody<'a> {
    key: &'a str,
    pop: &'a str,
    interval_s: u64,
    deadline_s: u64,
}

/// Enrols `key` with `relay` by presenting a relay grant (10.1): `POST
/// /v1/enroll` with `Authorization: Grant <grant>` and the Phase 5 body,
/// whose `pop` signs `PROTOCOL_CONTEXT ‖ " relay enroll v1" ‖ 0x00 ‖
/// SHA-256(grant) ‖ key point`. The answer is the Phase 5 one and its key
/// id must be `key`'s. Re-enrolling is idempotent at the relay; the relay
/// records the grant's expiry and limits.
///
/// [`crate::RelayAgent::enroll_with_grant`] does the same and starts the
/// agent's heartbeats; this function is for a caller that keeps its own
/// schedule.
pub fn enroll_with_grant(
    ex: &dyn Exchange,
    relay: &RelayUrl,
    key: &dyn KeySigner,
    grant: &str,
    intervals: Intervals,
) -> Result<EnrollAnswer, RelayError> {
    check_grant(grant)?;
    let iv = intervals.check()?;
    let point = key.public().sec1();
    let pop = key
        .sign(&enroll_proof_bytes(grant, &point))
        .map_err(|_| RelayError::Invalid("enrolment proof (the key could not sign)"))?;
    let (k, p) = (b64_encode(&point), b64_encode(&pop));
    let body = serde_json::to_vec(&EnrollBody {
        key: &k,
        pop: &p,
        interval_s: iv.interval_s,
        deadline_s: iv.deadline_s,
    })
    .map_err(|_| RelayError::Invalid("enrolment body"))?;
    // The header value is a copy of the grant that the exchange owns (and
    // passes to the helper process); as with the Phase 5 token, it is not
    // wiped (a grant is useless without the key it names, spec 9.2).
    let r = HttpRequest {
        method: "POST".into(),
        url: relay.url("/v1/enroll"),
        headers: vec![
            ("Authorization".into(), format!("{GRANT_SCHEME} {grant}")),
            ("Content-Type".into(), "application/json".into()),
        ],
        body,
    };
    let answer = ex.exchange(r).map_err(RelayError::Exchange)?;
    expect_status(&answer, 201)?;
    let a = answers::parse_enroll(&answer.body)?;
    if a.daemon != key.key_id().0 {
        return Err(RelayError::Malformed(
            "enrolment answer: another key id".into(),
        ));
    }
    Ok(a)
}

#[derive(Serialize)]
struct GrantBody<'a> {
    grant: &'a str,
}

/// Renews the daemon's relay grant (10.1): the signed request `PUT
/// /v1/daemon/grant` with body `{"grant": <token>}` in the daemon role,
/// answered `204`. A renewal ends a `lapsed` state at the relay.
pub fn renew_grant(ex: &dyn Exchange, by: &SignedBy<'_>, grant: &str) -> Result<(), RelayError> {
    check_grant(grant)?;
    let body =
        serde_json::to_vec(&GrantBody { grant }).map_err(|_| RelayError::Invalid("grant body"))?;
    by.call(Role::Daemon)
        .send(ex, "PUT", "/v1/daemon/grant", body)
        .and_then(|a| expect_status(&a, 204))
}

/// A push provider (10.3). `apns` and `fcm` are answered `bad_request`
/// by relays until Phase 7 configures them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PushProvider {
    /// `fake` (tests).
    Fake,
    /// `unifiedpush`.
    UnifiedPush,
    /// `apns` (Phase 7).
    Apns,
    /// `fcm` (Phase 7).
    Fcm,
}

impl PushProvider {
    /// The wire spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fake => "fake",
            Self::UnifiedPush => "unifiedpush",
            Self::Apns => "apns",
            Self::Fcm => "fcm",
        }
    }

    /// The provider of a wire spelling.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        [Self::Fake, Self::UnifiedPush, Self::Apns, Self::Fcm]
            .into_iter()
            .find(|p| p.as_str() == s)
    }
}

/// A push token: the provider's address of one app installation (a
/// UnifiedPush endpoint URL, later an APNs or FCM token). 1 to 4 096
/// bytes of printable ASCII; the relay checks the rest (its address
/// policy for `unifiedpush`). Wiped on drop; `Debug` shows only its
/// length.
#[derive(Clone, PartialEq, Eq)]
pub struct PushToken(Zeroizing<String>);

impl PushToken {
    /// Checks and wraps a token.
    pub fn parse(s: &str) -> Result<Self, RelayError> {
        if s.is_empty() || s.len() > MAX_PUSH_TOKEN || !s.bytes().all(|c| c.is_ascii_graphic()) {
            return Err(RelayError::Invalid(
                "push token (1 to 4 096 printable ASCII bytes without spaces)",
            ));
        }
        Ok(Self(Zeroizing::new(s.to_owned())))
    }

    /// The token.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for PushToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PushToken({} bytes)", self.0.len())
    }
}

#[derive(Serialize)]
struct RegisterBody<'a> {
    provider: &'a str,
    token: &'a str,
}

/// The headers of a device's push request after the signed ones: its
/// public key (the relay may not know the device key yet) and the grant
/// when one is given.
fn device_headers(
    key: &dyn KeySigner,
    grant: Option<&str>,
) -> Result<Vec<(String, String)>, RelayError> {
    let mut h = vec![(public_key_header_name(), b64_encode(&key.public().sec1()))];
    if let Some(g) = grant {
        check_grant(g)?;
        h.push((grant_header_name(), g.to_owned()));
    }
    Ok(h)
}

/// Registers the device for push with `relay` (10.3): the signed request
/// `POST /v1/push` in the device role, with `<Brand>-Public-Key` and, when
/// the relay runs a `static` or `remote` authorizer, `<Brand>-Grant: <the
/// device's relay grant>`; body `{"provider": …, "token": …}`. Answers the
/// `push_id` of the `201` answer (a 128-bit capability: whoever holds it
/// can push to this device, so it is handed only to paired daemons).
pub fn register_push(
    ex: &dyn Exchange,
    by: &SignedBy<'_>,
    grant: Option<&str>,
    provider: PushProvider,
    token: &PushToken,
) -> Result<[u8; 16], RelayError> {
    let extra = device_headers(by.key, grant)?;
    // The body (with the token) is owned by the exchange from here on, as
    // every request body is.
    let body = serde_json::to_vec(&RegisterBody {
        provider: provider.as_str(),
        token: token.as_str(),
    })
    .map_err(|_| RelayError::Invalid("push registration body"))?;
    let a = by
        .call(Role::Device)
        .send_with(ex, "POST", "/v1/push", body, extra)?;
    expect_status(&a, 201)?;
    answers::parse_push_registration(&a.body)
}

/// Deletes a push registration (`DELETE /v1/push/{push_id}`, device role,
/// the same extra headers as [`register_push`]), answered `204`. A
/// registration the relay does not hold (`not_found`) counts as deleted.
/// A device rotates its `push_id` by deleting and registering again.
pub fn delete_push(
    ex: &dyn Exchange,
    by: &SignedBy<'_>,
    grant: Option<&str>,
    push_id: &[u8; 16],
) -> Result<(), RelayError> {
    let extra = device_headers(by.key, grant)?;
    let target = format!("/v1/push/{}", hex_encode(push_id));
    match by
        .call(Role::Device)
        .send_with(ex, "DELETE", &target, Vec::new(), extra)
        .and_then(|a| expect_status(&a, 204))
    {
        Err(e) if e.code() == Some(ErrorCode::NotFound) => Ok(()),
        other => other,
    }
}

/// What a push send achieved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PushOutcome {
    /// `202`: the relay accepted it for delivery.
    Accepted,
    /// `410 {"error":"gone"}`: the provider says the token is dead; the
    /// daemon drops this target (10.3).
    Gone,
}

#[derive(Serialize)]
struct SendBody<'a> {
    sealed: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    collapse: Option<&'a str>,
}

/// Sends a sealed payload to a device (10.3): the signed request `POST
/// /v1/push/{push_id}/send` in the daemon role, body `{"sealed": <base64url,
/// at most 640 bytes>, "collapse": <32 lowercase hex, optional>}`. `202`
/// is [`PushOutcome::Accepted`], `410 gone` [`PushOutcome::Gone`]; every
/// other answer is an error (`429 limited` among them: this push is
/// dropped, nothing is queued). `sealed` must have the sealed framing
/// ([`crate::seal_push`]'s output).
pub fn send_push(
    ex: &dyn Exchange,
    by: &SignedBy<'_>,
    push_id: &[u8; 16],
    sealed: &[u8],
    collapse: Option<&[u8; 16]>,
) -> Result<PushOutcome, RelayError> {
    if sealed.len() < hermitty_crypto::SEAL_OVERHEAD
        || sealed.len() > MAX_SEALED_PUSH
        || sealed[0] != hermitty_crypto::SEAL_VERSION
    {
        return Err(RelayError::Invalid("sealed push payload"));
    }
    let s = b64_encode(sealed);
    let c = collapse.map(|c| hex_encode(c));
    let body = serde_json::to_vec(&SendBody {
        sealed: &s,
        collapse: c.as_deref(),
    })
    .map_err(|_| RelayError::Invalid("push body"))?;
    let target = format!("/v1/push/{}/send", hex_encode(push_id));
    let a = by.call(Role::Daemon).send(ex, "POST", &target, body)?;
    match expect_status(&a, 202) {
        Ok(()) => Ok(PushOutcome::Accepted),
        Err(e) if a.status == 410 && e.code() == Some(ErrorCode::Gone) => Ok(PushOutcome::Gone),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grant_form_is_checked_never_echoed() {
        assert!(check_grant("eyJ2IjoxfQ.c2ln").is_ok());
        for bad in [
            "",
            "nodot",
            ".x",
            "x.",
            "a.b.c",
            "a b.c",
            "a+b.c",
            "a=.b",
            "é.b",
        ] {
            let e = check_grant(bad).unwrap_err();
            assert!(bad.is_empty() || !e.to_string().contains(bad), "{bad}");
        }
        assert!(check_grant(&format!("{}.b", "a".repeat(2046))).is_ok());
        assert!(check_grant(&format!("{}.b", "a".repeat(2047))).is_err());
    }

    #[test]
    fn providers_and_tokens() {
        for p in ["fake", "unifiedpush", "apns", "fcm"] {
            assert_eq!(PushProvider::parse(p).unwrap().as_str(), p);
        }
        assert_eq!(PushProvider::parse("FAKE"), None);
        let t = PushToken::parse("https://push.example/abc").unwrap();
        assert_eq!(format!("{t:?}"), "PushToken(24 bytes)");
        assert!(PushToken::parse("").is_err());
        assert!(PushToken::parse("has space").is_err());
        assert!(PushToken::parse(&"a".repeat(4097)).is_err());
        assert!(PushToken::parse(&"a".repeat(4096)).is_ok());
    }
}
