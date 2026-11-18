//! The broker control socket's messages (spec 8.2, 8.3, 8.4, 8.5; the
//! normative bytes are the Go broker's `internal/broker/WIRE.md`).
//!
//! Each is one strict JSON object of at most 4 KiB in a text message, with
//! a `t` member naming it. Reading follows the Go broker's rules (amended
//! at J1): valid UTF-8; exactly the type's members, **each at most once**
//! (a duplicate member is refused, at the top level and inside `limits`);
//! members in any order; binary values canonical base64url without
//! padding; ids lowercase hex; integers non-negative decimal without sign,
//! fraction or exponent (`-0` refused), at most 2^64 − 1; no nesting but
//! `limits` (an object of integers) and `tids` (an array of strings);
//! `"limit": null` in `refused` reads as absent. Writing puts `t` first.
//! Readers compare JSON values, never bytes.

use std::collections::BTreeMap;
use std::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::json;

/// The largest control message (8.2).
pub const MAX_CONTROL: usize = 4 << 10;
/// Ticket ids in one `deny` (8.5).
pub const MAX_DENY: usize = 64;
/// Named limits in `ok` (a grant's `lim` holds at most 32, 9.2).
const MAX_LIMITS: usize = 32;
/// A limit name's length.
const MAX_LIMIT_NAME: usize = 64;
/// A refusal's reason.
const MAX_REASON: usize = 256;

/// A control-socket message.
///
/// `Debug` never shows a rendezvous's accept token (a single-use bearer
/// secret, 8.4).
#[derive(Clone, PartialEq, Eq)]
pub enum ControlMsg {
    /// Broker → daemon, first: prove the key (8.3).
    Challenge {
        /// 32 random bytes.
        nonce: [u8; 32],
        /// The broker's clock (ms).
        time_ms: u64,
    },
    /// Daemon → broker: the key, the routing id and the signature of 8.3.
    Register {
        /// The daemon key (65-byte SEC1 point).
        key: [u8; 65],
        /// The routing id.
        routing_id: [u8; 16],
        /// Fixed-form signature.
        sig: [u8; 64],
    },
    /// Broker → daemon: registered, with the named limits in force (9.4).
    Ok {
        /// Limit name → value.
        limits: BTreeMap<String, u64>,
    },
    /// Broker → daemon: a client arrived; open `/v1/d/<conn>` (8.4).
    Rendezvous {
        /// The connection id.
        conn: [u8; 16],
        /// The single-use accept token.
        accept: [u8; 16],
    },
    /// Daemon → broker: refuse these ticket ids (8.5).
    Deny {
        /// Ticket ids (1 to 64).
        tids: Vec<[u8; 16]>,
    },
    /// Broker → daemon: a client or the registration was refused (8.6).
    Refused {
        /// The reason (at most 256 bytes).
        reason: String,
        /// The named limit, when the reason is a limit.
        limit: Option<String>,
    },
}

impl fmt::Debug for ControlMsg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Challenge { time_ms, .. } => f
                .debug_struct("Challenge")
                .field("time_ms", time_ms)
                .finish_non_exhaustive(),
            Self::Register { routing_id, .. } => f
                .debug_struct("Register")
                .field("routing_id", &hex(routing_id))
                .finish_non_exhaustive(),
            Self::Ok { limits } => f.debug_struct("Ok").field("limits", limits).finish(),
            Self::Rendezvous { conn, .. } => f
                .debug_struct("Rendezvous")
                .field("conn", &hex(conn))
                .field("accept", &"<redacted>")
                .finish(),
            Self::Deny { tids } => f.debug_struct("Deny").field("tids", &tids.len()).finish(),
            Self::Refused { reason, limit } => f
                .debug_struct("Refused")
                .field("reason", reason)
                .field("limit", limit)
                .finish(),
        }
    }
}

pub(crate) fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex<const N: usize>(s: &str) -> Result<[u8; N], &'static str> {
    let b = s.as_bytes();
    if b.len() != 2 * N {
        return Err("id length");
    }
    let digit = |c: u8| match c {
        b'0'..=b'9' => Ok(c - b'0'),
        b'a'..=b'f' => Ok(c - b'a' + 10),
        _ => Err("id is not lowercase hex"),
    };
    let mut out = [0; N];
    for (i, o) in out.iter_mut().enumerate() {
        *o = digit(b[2 * i])? << 4 | digit(b[2 * i + 1])?;
    }
    Ok(out)
}

pub(crate) fn b64(b: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(b)
}

/// Canonical base64url without padding of exactly `N` bytes. The length
/// is checked on the text before decoding (nothing is allocated for an
/// oversized value).
pub(crate) fn unb64<const N: usize>(s: &str) -> Result<[u8; N], &'static str> {
    if s.len() != (N * 8).div_ceil(6) {
        return Err("binary value length");
    }
    let v = URL_SAFE_NO_PAD
        .decode(s)
        .map_err(|_| "binary value is not base64url")?;
    if b64(&v) != s {
        return Err("binary value is not canonical base64url");
    }
    v.try_into().map_err(|_| "binary value length")
}

/// One JSON value as the strict reader sees it: no booleans, no negative
/// or fractional numbers, no duplicate members.
enum J {
    Str(String),
    Num(u64),
    Null,
    Obj(Vec<(String, J)>),
    Arr(Vec<J>),
}

struct JVisitor;

impl<'de> Visitor<'de> for JVisitor {
    type Value = J;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a strict control-message value")
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<J, E> {
        Ok(J::Num(v))
    }

    // serde_json hands every negative integer here, and `-0` and every
    // number with a fraction, an exponent or beyond 2^64 − 1 to
    // `visit_f64`: all refused.
    fn visit_i64<E: de::Error>(self, _: i64) -> Result<J, E> {
        Err(E::custom("negative number"))
    }

    fn visit_f64<E: de::Error>(self, _: f64) -> Result<J, E> {
        Err(E::custom("not a non-negative integer"))
    }

    fn visit_bool<E: de::Error>(self, _: bool) -> Result<J, E> {
        Err(E::custom("boolean"))
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<J, E> {
        Ok(J::Str(v.to_owned()))
    }

    fn visit_string<E: de::Error>(self, v: String) -> Result<J, E> {
        Ok(J::Str(v))
    }

    fn visit_unit<E: de::Error>(self) -> Result<J, E> {
        Ok(J::Null)
    }

    fn visit_none<E: de::Error>(self) -> Result<J, E> {
        Ok(J::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<J, A::Error> {
        let mut v = Vec::new();
        while let Some(e) = seq.next_element::<J>()? {
            // The longest legal array is a deny list.
            if v.len() >= MAX_DENY {
                return Err(de::Error::custom("array too long"));
            }
            v.push(e);
        }
        Ok(J::Arr(v))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<J, A::Error> {
        let mut v: Vec<(String, J)> = Vec::new();
        while let Some(k) = map.next_key::<String>()? {
            // Names compare after unescaping, as the Go reader does.
            if v.iter().any(|(n, _)| *n == k) {
                return Err(de::Error::custom("duplicate member"));
            }
            if v.len() > MAX_LIMITS {
                return Err(de::Error::custom("too many members"));
            }
            let e = map.next_value::<J>()?;
            v.push((k, e));
        }
        Ok(J::Obj(v))
    }
}

impl<'de> Deserialize<'de> for J {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(JVisitor)
    }
}

/// The members of one message, by name.
struct Members(Vec<(String, J)>);

impl Members {
    /// Refuses any member not in `allowed`.
    fn only(&self, allowed: &[&str]) -> Result<(), &'static str> {
        if self.0.iter().all(|(n, _)| allowed.contains(&n.as_str())) {
            Ok(())
        } else {
            Err("unknown member")
        }
    }

    fn get(&self, name: &str) -> Option<&J> {
        self.0.iter().find(|(n, _)| n == name).map(|(_, v)| v)
    }

    fn str(&self, name: &str) -> Result<&str, &'static str> {
        match self.get(name) {
            Some(J::Str(s)) => Ok(s),
            _ => Err("missing or non-string member"),
        }
    }

    fn num(&self, name: &str) -> Result<u64, &'static str> {
        match self.get(name) {
            Some(J::Num(n)) => Ok(*n),
            _ => Err("missing or non-integer member"),
        }
    }
}

impl ControlMsg {
    /// The JSON text of this message (`t` first).
    #[must_use]
    pub fn to_json(&self) -> String {
        // serde_json's map keeps insertion order only with a feature this
        // workspace does not enable, so `t` is written first by hand.
        let rest = match self {
            Self::Challenge { nonce, time_ms } => {
                json!({"nonce": b64(nonce), "time": time_ms})
            }
            Self::Register {
                key,
                routing_id,
                sig,
            } => json!({
                "key": b64(key),
                "routing_id": hex(routing_id),
                "sig": b64(sig),
            }),
            Self::Ok { limits } => json!({"limits": limits}),
            Self::Rendezvous { conn, accept } => {
                json!({"conn": hex(conn), "accept": b64(accept)})
            }
            Self::Deny { tids } => {
                json!({"tids": tids.iter().map(|t| hex(t)).collect::<Vec<_>>()})
            }
            Self::Refused { reason, limit } => match limit {
                Some(l) => json!({"reason": reason, "limit": l}),
                None => json!({"reason": reason}),
            },
        };
        let body = rest.to_string();
        // `rest` is a non-empty object: `{` + members + `}`.
        format!(
            "{{\"t\":{}{}{}",
            serde_json::Value::from(self.kind()),
            if body.len() > 2 { "," } else { "" },
            &body[1..]
        )
    }

    /// The message's `t`.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Challenge { .. } => "challenge",
            Self::Register { .. } => "register",
            Self::Ok { .. } => "ok",
            Self::Rendezvous { .. } => "rendezvous",
            Self::Deny { .. } => "deny",
            Self::Refused { .. } => "refused",
        }
    }

    /// Parses one message: at most [`MAX_CONTROL`] bytes, one JSON object,
    /// a known `t`, exactly its members each once, every value in its
    /// encoding and within its cap. The error never quotes the input.
    pub fn parse(s: &str) -> Result<Self, &'static str> {
        if s.len() > MAX_CONTROL {
            return Err("control message over 4 KiB");
        }
        let J::Obj(m) = serde_json::from_str::<J>(s).map_err(|_| "not strict JSON")? else {
            return Err("not a JSON object");
        };
        let m = Members(m);
        let t = m.str("t").map_err(|_| "no message type")?.to_owned();
        let msg = match t.as_str() {
            "challenge" => {
                m.only(&["t", "nonce", "time"])?;
                Self::Challenge {
                    nonce: unb64(m.str("nonce")?)?,
                    time_ms: m.num("time")?,
                }
            }
            "register" => {
                m.only(&["t", "key", "routing_id", "sig"])?;
                Self::Register {
                    key: unb64(m.str("key")?)?,
                    routing_id: unhex(m.str("routing_id")?)?,
                    sig: unb64(m.str("sig")?)?,
                }
            }
            "ok" => {
                m.only(&["t", "limits"])?;
                let Some(J::Obj(l)) = m.get("limits") else {
                    return Err("limits");
                };
                if l.len() > MAX_LIMITS {
                    return Err("limits");
                }
                let mut limits = BTreeMap::new();
                for (k, v) in l {
                    let J::Num(n) = v else {
                        return Err("limit value");
                    };
                    if k.is_empty() || k.len() > MAX_LIMIT_NAME {
                        return Err("limit name");
                    }
                    limits.insert(k.clone(), *n);
                }
                Self::Ok { limits }
            }
            "rendezvous" => {
                m.only(&["t", "conn", "accept"])?;
                Self::Rendezvous {
                    conn: unhex(m.str("conn")?)?,
                    accept: unb64(m.str("accept")?)?,
                }
            }
            "deny" => {
                m.only(&["t", "tids"])?;
                let Some(J::Arr(a)) = m.get("tids") else {
                    return Err("tids");
                };
                if a.is_empty() || a.len() > MAX_DENY {
                    return Err("deny list length");
                }
                let mut tids = Vec::with_capacity(a.len());
                for e in a {
                    let J::Str(s) = e else {
                        return Err("ticket id");
                    };
                    tids.push(unhex(s)?);
                }
                Self::Deny { tids }
            }
            "refused" => {
                m.only(&["t", "reason", "limit"])?;
                let reason = m.str("reason")?;
                if reason.len() > MAX_REASON {
                    return Err("refusal too long");
                }
                let limit = match m.get("limit") {
                    None | Some(J::Null) => None,
                    Some(J::Str(l)) if l.len() <= MAX_LIMIT_NAME => Some(l.clone()),
                    Some(_) => return Err("limit"),
                };
                Self::Refused {
                    reason: reason.to_owned(),
                    limit,
                }
            }
            _ => return Err("unknown message type"),
        };
        Ok(msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONCE: &str = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE";

    fn samples() -> Vec<ControlMsg> {
        let mut key = [9u8; 65];
        key[0] = 4;
        vec![
            ControlMsg::Challenge {
                nonce: [1; 32],
                time_ms: 1_763_300_000_000,
            },
            ControlMsg::Challenge {
                nonce: [1; 32],
                time_ms: u64::MAX,
            },
            ControlMsg::Register {
                key,
                routing_id: [0xab; 16],
                sig: [2; 64],
            },
            ControlMsg::Ok {
                limits: BTreeMap::from([("example.limit".to_string(), 4)]),
            },
            ControlMsg::Ok {
                limits: BTreeMap::new(),
            },
            ControlMsg::Rendezvous {
                conn: [3; 16],
                accept: [4; 16],
            },
            ControlMsg::Deny {
                tids: vec![[5; 16], [6; 16]],
            },
            ControlMsg::Refused {
                reason: "limit".into(),
                limit: Some("tunnel.clients".into()),
            },
            ControlMsg::Refused {
                reason: "conflict".into(),
                limit: None,
            },
        ]
    }

    #[test]
    fn every_message_round_trips_with_t_first() {
        for m in samples() {
            let j = m.to_json();
            assert!(j.len() <= MAX_CONTROL);
            assert!(j.starts_with(&format!("{{\"t\":\"{}\"", m.kind())), "{j}");
            assert_eq!(ControlMsg::parse(&j), Ok(m), "{j}");
        }
    }

    #[test]
    fn members_in_any_order_and_whitespace_are_read() {
        let j = format!(" {{ \"time\" : 7 , \"nonce\":\"{NONCE}\", \"t\":\"challenge\" }} ");
        assert_eq!(
            ControlMsg::parse(&j),
            Ok(ControlMsg::Challenge {
                nonce: [1; 32],
                time_ms: 7
            })
        );
    }

    #[test]
    fn limit_null_reads_as_absent() {
        assert_eq!(
            ControlMsg::parse(r#"{"t":"refused","reason":"full","limit":null}"#),
            Ok(ControlMsg::Refused {
                reason: "full".into(),
                limit: None
            })
        );
    }

    #[test]
    fn strictness() {
        let n = NONCE;
        let bad: Vec<String> = vec![
            r"[]".into(),
            r#""x""#.into(),
            r#"{"nonce":"AQ","time":1}"#.into(),
            r#"{"t":"nope"}"#.into(),
            r#"{"t":1}"#.into(),
            format!(r#"{{"t":"challenge","nonce":"{n}","time":1,"x":1}}"#),
            r#"{"t":"challenge","nonce":"AQ","time":1}"#.into(),
            format!(r#"{{"t":"challenge","nonce":"{n}","time":-1}}"#),
            format!(r#"{{"t":"challenge","nonce":"{n}","time":-0}}"#),
            format!(r#"{{"t":"challenge","nonce":"{n}","time":1.5}}"#),
            format!(r#"{{"t":"challenge","nonce":"{n}","time":1.0}}"#),
            format!(r#"{{"t":"challenge","nonce":"{n}","time":1e3}}"#),
            format!(r#"{{"t":"challenge","nonce":"{n}","time":18446744073709551616}}"#),
            format!(r#"{{"t":"challenge","nonce":"{n}","time":"1"}}"#),
            format!(r#"{{"t":"challenge","nonce":"{n}","time":true}}"#),
            format!(r#"{{"t":"challenge","nonce":"{n}","time":null}}"#),
            format!(r#"{{"t":"challenge","nonce":"{n}"}}"#),
            // Duplicate members (J1): the broker refuses them, so must we.
            format!(r#"{{"t":"challenge","nonce":"{n}","time":1,"time":2}}"#),
            format!(r#"{{"t":"challenge","t":"challenge","nonce":"{n}","time":1}}"#),
            format!(r#"{{"t":"challenge","nonce":"{n}","time":1,"t":"challenge"}}"#),
            r#"{"t":"ok","limits":{"a":1,"a":2}}"#.into(),
            r#"{"t":"ok","limits":{"a":{"b":1}}}"#.into(),
            r#"{"t":"ok","limits":{"a":-1}}"#.into(),
            r#"{"t":"ok","limits":{"":1}}"#.into(),
            r#"{"t":"ok","limits":[]}"#.into(),
            r#"{"t":"ok"}"#.into(),
            r#"{"t":"rendezvous","conn":"0303030303030303030303030303030G","accept":"BAQEBAQEBAQEBAQEBAQEBA"}"#.into(),
            r#"{"t":"rendezvous","conn":"03030303030303030303030303030303","accept":"BAQEBAQEBAQEBAQEBAQEBA=="}"#.into(),
            r#"{"t":"rendezvous","conn":"03030303030303030303030303030303","accept":"BAQEBAQEBAQEBAQEBAQEBB"}"#.into(),
            r#"{"t":"rendezvous","conn":"0303030303030303030303030303030A","accept":"BAQEBAQEBAQEBAQEBAQEBA"}"#.into(),
            r#"{"t":"deny","tids":[]}"#.into(),
            r#"{"t":"deny","tids":[1]}"#.into(),
            r#"{"t":"deny","tids":"05050505050505050505050505050505"}"#.into(),
            r#"{"t":"refused","reason":"x","limit":1}"#.into(),
            r#"{"t":"refused","limit":"x"}"#.into(),
            format!(r#"{{"t":"challenge","nonce":"{n}","time":1}} {{}}"#),
            format!(r#"{{"t":"challenge","nonce":"{n}","time":1"#),
        ];
        for b in &bad {
            assert!(ControlMsg::parse(b).is_err(), "{b}");
        }
        let many = format!(
            r#"{{"t":"deny","tids":[{}]}}"#,
            vec![r#""05050505050505050505050505050505""#; 65].join(",")
        );
        assert!(ControlMsg::parse(&many).is_err());
        let ok64 = format!(
            r#"{{"t":"deny","tids":[{}]}}"#,
            vec![r#""05050505050505050505050505050505""#; 64].join(",")
        );
        assert!(ControlMsg::parse(&ok64).is_ok());
        let huge = format!(
            r#"{{"t":"refused","reason":"{}"}}"#,
            "r".repeat(MAX_CONTROL)
        );
        assert!(ControlMsg::parse(&huge).is_err());
        let long = format!(r#"{{"t":"refused","reason":"{}"}}"#, "r".repeat(257));
        assert!(ControlMsg::parse(&long).is_err());
        let lim33: Vec<String> = (0..33).map(|i| format!("\"l{i}\":1")).collect();
        let j = format!(r#"{{"t":"ok","limits":{{{}}}}}"#, lim33.join(","));
        assert!(ControlMsg::parse(&j).is_err());
        let lim32: Vec<String> = (0..32).map(|i| format!("\"l{i}\":1")).collect();
        let j = format!(r#"{{"t":"ok","limits":{{{}}}}}"#, lim32.join(","));
        assert!(ControlMsg::parse(&j).is_ok());
    }

    #[test]
    fn debug_hides_the_accept_token() {
        let m = ControlMsg::Rendezvous {
            conn: [3; 16],
            accept: [0x5a; 16],
        };
        let d = format!("{m:?}");
        assert!(
            !d.contains(&b64(&[0x5a; 16])) && !d.contains("90, 90"),
            "{d}"
        );
        assert!(!d.contains(&hex(&[0x5a; 16])), "{d}");
    }
}
