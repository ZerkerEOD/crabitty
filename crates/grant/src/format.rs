//! The grant token of 9.2 (`crates/grant/WIRE.md`, shared fixtures in
//! `tests/fixtures/grants.json`): strict parsing for clients, signature
//! verification for fixtures and self-tests only, and the encoder the
//! in-process fake service signs with.
//!
//! `<base64url(payload)>.<base64url(signature)>`, at most 2 048 bytes;
//! the payload is UTF-8 JSON with exactly the fields `v`, `svc`, `sub`,
//! `acct`, `iat`, `exp` and `lim`; the signature is Ed25519 over
//! `GRANT_CONTEXT ‖ 0x00 ‖ <the ASCII of the first part>`.

use std::collections::BTreeMap;
use std::fmt;

use hermitty_crypto::KeyId;
use hermitty_relay_client::answers::json_shape_ok;
use hermitty_relay_client::encoding::{b64_decode, b64_encode, hex_decode};
use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

use crate::{Grant, GrantError, Service};

/// The largest grant token (9.2).
pub(crate) const MAX_GRANT: usize = 2048;
/// The most `lim` entries (9.2).
pub(crate) const MAX_LIMITS: usize = 32;
/// The longest limit name (`WIRE.md`).
pub(crate) const MAX_LIMIT_NAME: usize = 64;
/// The longest lifetime a grant may state (`exp ≤ iat + 7 days`, 9.2).
pub(crate) const MAX_LIFETIME_S: u64 = 7 * 24 * 60 * 60;
/// The only payload version.
const VERSION: u64 = 1;
/// Payload nesting: the object and `lim`.
const MAX_DEPTH: usize = 2;
/// An Ed25519 signature.
const SIG_LEN: usize = 64;

/// The decoded payload. Field order is the encoding order (`WIRE.md`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Payload {
    pub v: u64,
    pub svc: String,
    pub sub: String,
    pub acct: String,
    pub iat: u64,
    pub exp: u64,
    pub lim: Limits,
}

/// `lim`: at most 32 entries, valid names, no name twice.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub(crate) struct Limits(pub BTreeMap<String, u64>);

impl<'de> Deserialize<'de> for Limits {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Limits;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an object of named limits")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<Limits, A::Error> {
                use serde::de::Error as _;
                let mut out = BTreeMap::new();
                while let Some((k, v)) = m.next_entry::<String, u64>()? {
                    if out.len() == MAX_LIMITS {
                        return Err(A::Error::custom("too many limits"));
                    }
                    if !limit_name_ok(&k) {
                        return Err(A::Error::custom("limit name"));
                    }
                    if out.insert(k, v).is_some() {
                        return Err(A::Error::custom("limit named twice"));
                    }
                }
                Ok(Limits(out))
            }
        }
        d.deserialize_map(V)
    }
}

/// A limit name: 1 to 64 bytes of dot-separated labels, each
/// `[a-z][a-z0-9_]*` (`WIRE.md`; the Go services' rule). Names are
/// protocol; their values are data a client never interprets (9.4).
pub(crate) fn limit_name_ok(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= MAX_LIMIT_NAME
        && n.split('.').all(|l| {
            l.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
                && l.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        })
}

/// The largest `iat` or `exp`: Unix seconds fit in a signed 64-bit integer
/// on both sides (`WIRE.md`).
pub(crate) const MAX_TIME_S: u64 = i64::MAX as u64;

/// 32 lowercase hex digits.
fn hex16(s: &str) -> Option<[u8; 16]> {
    hex_decode::<16>(s)
}

/// Parses and checks a token; also returns the payload (for the fake's
/// and the fixtures' own checks).
pub(crate) fn parse_full(s: &str) -> Result<(Grant, Payload), GrantError> {
    let bad = GrantError::Invalid;
    if s.len() > MAX_GRANT {
        return Err(bad("grant (over 2 048 bytes)"));
    }
    let (p, sig) = s.split_once('.').ok_or(bad("grant (no separator)"))?;
    if p.is_empty() || sig.contains('.') {
        return Err(bad("grant (shape)"));
    }
    let payload = b64_decode(p).ok_or(bad("grant (payload encoding)"))?;
    let sig = b64_decode(sig).ok_or(bad("grant (signature encoding)"))?;
    if sig.len() != SIG_LEN {
        return Err(bad("grant (signature length)"));
    }
    if !json_shape_ok(&payload, MAX_DEPTH) {
        return Err(bad("grant (payload structure)"));
    }
    let c: Payload = serde_json::from_slice(&payload).map_err(|_| bad("grant (payload)"))?;
    if c.v != VERSION {
        return Err(bad("grant (version)"));
    }
    let svc = Service::parse(&c.svc).ok_or(bad("grant (service)"))?;
    let sub = hex16(&c.sub).ok_or(bad("grant (subject)"))?;
    hex16(&c.acct).ok_or(bad("grant (account)"))?;
    if c.exp > MAX_TIME_S || c.exp < c.iat || c.exp - c.iat > MAX_LIFETIME_S {
        return Err(bad("grant (lifetime)"));
    }
    let g = Grant {
        svc,
        sub: KeyId(sub),
        exp_s: c.exp,
        raw: s.to_owned(),
    };
    Ok((g, c))
}

pub(crate) fn parse(s: &str) -> Result<Grant, GrantError> {
    parse_full(s).map(|(g, _)| g)
}

/// The signed bytes: `GRANT_CONTEXT ‖ 0x00 ‖ first part`.
pub(crate) fn signed_bytes(first_part: &str) -> Vec<u8> {
    let ctx = hermitty_brand::GRANT_CONTEXT.as_bytes();
    let mut m = Vec::with_capacity(ctx.len() + 1 + first_part.len());
    m.extend_from_slice(ctx);
    m.push(0);
    m.extend_from_slice(first_part.as_bytes());
    m
}

/// Whether the token's signature verifies under `grant_key` (fixtures and
/// self-tests only; never an authorisation input on a client, 9.2).
pub(crate) fn verify(raw: &str, grant_key: &[u8; 32]) -> bool {
    let Some((p, sig)) = raw.split_once('.') else {
        return false;
    };
    let Some(sig) = b64_decode(sig) else {
        return false;
    };
    let Ok(sig) = <[u8; SIG_LEN]>::try_from(sig.as_slice()) else {
        return false;
    };
    hermitty_crypto::ed25519_verify(grant_key, &signed_bytes(p), &sig)
}

/// Encodes a payload and signs it with `sign` (the fake's key). The
/// payload is encoded without whitespace, fields in declaration order and
/// `lim` sorted by name: the spelling Go's `encoding/json` produces for
/// the same claims, so both sides' tokens are byte-identical (`WIRE.md`).
pub(crate) fn encode(p: &Payload, sign: impl FnOnce(&[u8]) -> [u8; SIG_LEN]) -> String {
    let json = serde_json::to_vec(p).unwrap_or_default();
    let first = b64_encode(&json);
    let sig = sign(&signed_bytes(&first));
    format!("{first}.{}", b64_encode(&sig))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload_json(j: &str) -> String {
        format!("{}.{}", b64_encode(j.as_bytes()), b64_encode(&[0; 64]))
    }

    const SUB: &str = "00112233445566778899aabbccddeeff";
    const ACCT: &str = "ffeeddccbbaa99887766554433221100";

    fn good(lim: &str) -> String {
        format!(
            r#"{{"v":1,"svc":"relay","sub":"{SUB}","acct":"{ACCT}","iat":100,"exp":200,"lim":{lim}}}"#
        )
    }

    #[test]
    fn parses_the_fields_a_client_reads() {
        let g = parse(&payload_json(&good(r#"{"example.limit":3}"#))).unwrap();
        assert_eq!(g.svc, Service::Relay);
        assert_eq!(g.sub.hex(), SUB);
        assert_eq!(g.exp_s, 200);
    }

    #[test]
    fn refuses_what_the_wire_refuses() {
        let cases = [
            good("null"),
            good(r#"{"example.limit":-1}"#),
            good(r#"{"example.limit":1.5}"#),
            good(r#"{"example.limit":1e3}"#),
            good(r#"{"example.limit":18446744073709551616}"#),
            good(r#"{"Example":1}"#),
            good(r#"{"a..b":1}"#),
            good(r#"{"example.1x":1}"#),
            good(r#"{"_a":1}"#),
            good("{}")
                .replace(r#""iat":100"#, r#""iat":9223372036854775807"#)
                .replace(r#""exp":200"#, r#""exp":9223372036854775808"#),
            good(r#"{".a":1}"#),
            good(r#"{"":1}"#),
            good(r#"{"a":1,"a":2}"#),
            good(r#"{"a":{"b":1}}"#),
            good(r#"[]"#),
            good(r#"{}"#).replace(r#""v":1"#, r#""v":2"#),
            good(r#"{}"#).replace("relay", "Relay"),
            good(r#"{}"#).replace(SUB, &SUB.to_uppercase()),
            good(r#"{}"#).replace(ACCT, &ACCT[..30]),
            good(r#"{}"#).replace(r#""exp":200"#, r#""exp":99"#),
            good(r#"{}"#).replace(r#""exp":200"#, r#""exp":604901"#),
            good(r#"{}"#).replace(r#","lim":{}"#, ""),
            good(r#"{}"#).replace(r#""v":1"#, r#""v":1,"x":0"#),
            good(r#"{}"#).replace(r#""v":1"#, r#""v":1,"v":1"#),
        ];
        for j in cases {
            assert!(parse(&payload_json(&j)).is_err(), "{j}");
        }
        let many: Vec<String> = (0..33).map(|i| format!(r#""l{i}":1"#)).collect();
        let j = good(&format!("{{{}}}", many.join(",")));
        assert!(parse(&payload_json(&j)).is_err());
        let ok: Vec<String> = (0..32).map(|i| format!(r#""l{i}":1"#)).collect();
        assert!(parse(&payload_json(&good(&format!("{{{}}}", ok.join(","))))).is_ok());
        // The lifetime bound is inclusive.
        let edge = good("{}").replace(r#""exp":200"#, r#""exp":604900"#);
        assert!(parse(&payload_json(&edge)).is_ok());
    }

    #[test]
    fn refuses_bad_token_shapes() {
        let p = b64_encode(good("{}").as_bytes());
        let s = b64_encode(&[0; 64]);
        for bad in [
            String::new(),
            p.clone(),
            format!(".{s}"),
            format!("{p}."),
            format!("{p}.{s}.{s}"),
            format!("{p}={s}"),
            format!("{p}.{}", b64_encode(&[0; 63])),
            format!("{p}.{}", b64_encode(&[0; 65])),
            format!("{p}.{s}="),
            format!("{p} .{s}"),
            format!("{}.{s}", p.replace('e', "+")),
            format!("{}.{s}", "A".repeat(MAX_GRANT)),
        ] {
            assert!(parse(&bad).is_err(), "{bad}");
        }
        assert!(parse(&format!("{p}.{s}")).is_ok());
    }

    #[test]
    fn signed_bytes_carry_the_context_and_a_zero() {
        let m = signed_bytes("abc");
        let ctx = hermitty_brand::GRANT_CONTEXT.as_bytes();
        assert_eq!(&m[..ctx.len()], ctx);
        assert_eq!(m[ctx.len()], 0);
        assert_eq!(&m[ctx.len() + 1..], b"abc");
    }
}
