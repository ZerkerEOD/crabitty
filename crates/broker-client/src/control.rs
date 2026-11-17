//! The broker control socket's messages (spec 8.2, 8.3, 8.4, 8.5).
//! Complete (WP-0).
//!
//! Each is one strict JSON object of at most 4 KiB in a text message, with
//! a `t` field naming it; unknown fields are refused; binary values are
//! base64url without padding, ids (routing, connection, ticket) lowercase
//! hex, integers non-negative (the Phase 5 relay's encoding rules).

use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;
use serde_json::{Map, Value, json};

/// The largest control message (8.2).
pub const MAX_CONTROL: usize = 4 << 10;
/// Ticket ids in one `deny` (8.5).
const MAX_DENY: usize = 64;
/// Named limits in `ok` (a grant's `lim` holds at most 32, 9.2).
const MAX_LIMITS: usize = 32;
/// A limit name's length.
const MAX_LIMIT_NAME: usize = 64;
/// A refusal's reason.
const MAX_REASON: usize = 256;

/// A control-socket message.
#[derive(Clone, Debug, PartialEq, Eq)]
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
        /// Ticket ids (at most 64).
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

fn hex(b: &[u8]) -> String {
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

fn b64(b: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(b)
}

fn unb64<const N: usize>(s: &str) -> Result<[u8; N], &'static str> {
    // Canonical only: decoding must re-encode to the same text.
    let v = URL_SAFE_NO_PAD
        .decode(s)
        .map_err(|_| "binary value is not base64url")?;
    if b64(&v) != s {
        return Err("binary value is not canonical base64url");
    }
    v.try_into().map_err(|_| "binary value length")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WChallenge {
    nonce: String,
    time: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WRegister {
    key: String,
    routing_id: String,
    sig: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WOk {
    limits: BTreeMap<String, u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WRendezvous {
    conn: String,
    accept: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WDeny {
    tids: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WRefused {
    reason: String,
    #[serde(default)]
    limit: Option<String>,
}

fn fields<T: for<'de> Deserialize<'de>>(m: Map<String, Value>) -> Result<T, &'static str> {
    serde_json::from_value(Value::Object(m)).map_err(|_| "fields")
}

impl ControlMsg {
    /// The JSON text of this message.
    #[must_use]
    pub fn to_json(&self) -> String {
        let v = match self {
            Self::Challenge { nonce, time_ms } => {
                json!({"t": "challenge", "nonce": b64(nonce), "time": time_ms})
            }
            Self::Register {
                key,
                routing_id,
                sig,
            } => json!({
                "t": "register",
                "key": b64(key),
                "routing_id": hex(routing_id),
                "sig": b64(sig),
            }),
            Self::Ok { limits } => json!({"t": "ok", "limits": limits}),
            Self::Rendezvous { conn, accept } => {
                json!({"t": "rendezvous", "conn": hex(conn), "accept": b64(accept)})
            }
            Self::Deny { tids } => {
                json!({"t": "deny", "tids": tids.iter().map(|t| hex(t)).collect::<Vec<_>>()})
            }
            Self::Refused { reason, limit } => match limit {
                Some(l) => json!({"t": "refused", "reason": reason, "limit": l}),
                None => json!({"t": "refused", "reason": reason}),
            },
        };
        v.to_string()
    }

    /// Parses one message: at most [`MAX_CONTROL`] bytes, one JSON object,
    /// a known `t`, exactly its fields, every value in its encoding and
    /// within its cap.
    pub fn parse(s: &str) -> Result<Self, &'static str> {
        if s.len() > MAX_CONTROL {
            return Err("control message over 4 KiB");
        }
        let Value::Object(mut m) = serde_json::from_str::<Value>(s).map_err(|_| "not JSON")? else {
            return Err("not a JSON object");
        };
        let Some(Value::String(t)) = m.remove("t") else {
            return Err("no message type");
        };
        let msg = match t.as_str() {
            "challenge" => {
                let w: WChallenge = fields(m)?;
                Self::Challenge {
                    nonce: unb64(&w.nonce)?,
                    time_ms: w.time,
                }
            }
            "register" => {
                let w: WRegister = fields(m)?;
                Self::Register {
                    key: unb64(&w.key)?,
                    routing_id: unhex(&w.routing_id)?,
                    sig: unb64(&w.sig)?,
                }
            }
            "ok" => {
                let w: WOk = fields(m)?;
                if w.limits.len() > MAX_LIMITS
                    || w.limits
                        .keys()
                        .any(|k| k.is_empty() || k.len() > MAX_LIMIT_NAME)
                {
                    return Err("limits");
                }
                Self::Ok { limits: w.limits }
            }
            "rendezvous" => {
                let w: WRendezvous = fields(m)?;
                Self::Rendezvous {
                    conn: unhex(&w.conn)?,
                    accept: unb64(&w.accept)?,
                }
            }
            "deny" => {
                let w: WDeny = fields(m)?;
                if w.tids.is_empty() || w.tids.len() > MAX_DENY {
                    return Err("deny list length");
                }
                Self::Deny {
                    tids: w.tids.iter().map(|t| unhex(t)).collect::<Result<_, _>>()?,
                }
            }
            "refused" => {
                let w: WRefused = fields(m)?;
                if w.reason.len() > MAX_REASON
                    || w.limit.as_ref().is_some_and(|l| l.len() > MAX_LIMIT_NAME)
                {
                    return Err("refusal too long");
                }
                Self::Refused {
                    reason: w.reason,
                    limit: w.limit,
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

    fn samples() -> Vec<ControlMsg> {
        let mut key = [9u8; 65];
        key[0] = 4;
        vec![
            ControlMsg::Challenge {
                nonce: [1; 32],
                time_ms: 1_763_300_000_000,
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
    fn every_message_round_trips() {
        for m in samples() {
            let j = m.to_json();
            assert!(j.len() <= MAX_CONTROL);
            assert_eq!(ControlMsg::parse(&j), Ok(m), "{j}");
        }
    }

    #[test]
    fn strictness() {
        for bad in [
            r#"[]"#,
            r#"{"nonce":"AQ","time":1}"#,
            r#"{"t":"nope"}"#,
            r#"{"t":"challenge","nonce":"AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE","time":1,"x":1}"#,
            r#"{"t":"challenge","nonce":"AQ","time":1}"#,
            r#"{"t":"challenge","nonce":"AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE","time":-1}"#,
            r#"{"t":"challenge","nonce":"AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE","time":1.5}"#,
            r#"{"t":"rendezvous","conn":"0303030303030303030303030303030G","accept":"BAQEBAQEBAQEBAQEBAQEBA"}"#,
            r#"{"t":"rendezvous","conn":"03030303030303030303030303030303","accept":"BAQEBAQEBAQEBAQEBAQEBA=="}"#,
            r#"{"t":"rendezvous","conn":"03030303030303030303030303030303","accept":"BAQEBAQEBAQEBAQEBAQEBB"}"#,
            r#"{"t":"rendezvous","conn":"0303030303030303030303030303030A","accept":"BAQEBAQEBAQEBAQEBAQEBA"}"#,
            r#"{"t":"deny","tids":[]}"#,
            r#"{"t":"ok"}"#,
        ] {
            assert!(ControlMsg::parse(bad).is_err(), "{bad}");
        }
        let huge = format!(
            r#"{{"t":"refused","reason":"{}"}}"#,
            "r".repeat(MAX_CONTROL)
        );
        assert!(ControlMsg::parse(&huge).is_err());
        let long = format!(r#"{{"t":"refused","reason":"{}"}}"#, "r".repeat(257));
        assert!(ControlMsg::parse(&long).is_err());
    }
}
