//! The pairing URI (spec 7.2) and the re-join URI (11.3). The encoders
//! are WP-0's; the strict parsers (fuzzed as `pair_uri`) and `WIRE.md`
//! are WP-PAIRF's.
//!
//! `<PAIR_URI_SCHEME>:v1?d=…&n=…&e=…&b=…&t=…&i=…&s=…&x=…&r=…[&j=…]`, the
//! parameters in this order, each at most once; binary values base64url
//! without padding; `n`, `b` and each endpoint of `e` percent-encoded
//! (everything but RFC 3986's unreserved characters; `,` separates the
//! endpoints). At most 1 024 bytes.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hermitty_broker_client::Ticket;
use hermitty_crypto::KeyId;

use crate::{PairError, Role, Secret};

/// The longest URI accepted (7.2).
pub const MAX_URI: usize = 1024;

/// An invitation as shown in a QR code or pasted (7.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairUri {
    /// The daemon key's id (the pin).
    pub daemon_key_id: KeyId,
    /// The daemon's name (at most 64 bytes).
    pub daemon_name: String,
    /// Direct endpoints (`ip:port` or `[ipv6]:port`, at most 4).
    pub endpoints: Vec<String>,
    /// The broker route: the broker URL (without credential) and a ticket.
    pub broker: Option<(String, Ticket)>,
    /// The invitation id.
    pub inv_id: [u8; 16],
    /// The invitation secret (32 bytes).
    pub secret: Secret,
    /// Expiry (Unix ms).
    pub expires_ms: u64,
    /// The offered role.
    pub role: Role,
    /// The join secret (11.3), from a device that holds `K_sync`.
    pub join: Option<Secret>,
}

fn pct(out: &mut String, s: &str) {
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
}

fn b64(b: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(b)
}

/// The URI's role letters (7.2).
pub(crate) fn role_code(r: Role) -> &'static str {
    match r {
        Role::ReadOnly => "ro",
        Role::ReadWrite => "rw",
        Role::Admin => "ad",
    }
}

impl PairUri {
    /// Parses a pairing URI strictly (7.2). Stub.
    pub fn parse(s: &str) -> Result<Self, PairError> {
        if s.len() > MAX_URI {
            return Err(PairError::Invalid("pairing URI (over 1 024 bytes)"));
        }
        Err(PairError::NotBuilt)
    }
}

impl std::fmt::Display for PairUri {
    /// The URI. It carries the secret: shown, pasted or scanned only, never
    /// logged (7.2).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut s = format!(
            "{}:v1?d={}&n=",
            hermitty_brand::PAIR_URI_SCHEME,
            b64(&self.daemon_key_id.0)
        );
        pct(&mut s, &self.daemon_name);
        if !self.endpoints.is_empty() {
            s.push_str("&e=");
            for (i, e) in self.endpoints.iter().enumerate() {
                if i > 0 {
                    s.push(',');
                }
                pct(&mut s, e);
            }
        }
        if let Some((url, ticket)) = &self.broker {
            s.push_str("&b=");
            pct(&mut s, url);
            s.push_str("&t=");
            s.push_str(&b64(&ticket.to_bytes()));
        }
        s.push_str("&i=");
        s.push_str(&b64(&self.inv_id));
        s.push_str("&s=");
        s.push_str(&b64(self.secret.as_bytes()));
        s.push_str(&format!(
            "&x={}&r={}",
            self.expires_ms,
            role_code(self.role)
        ));
        if let Some(j) = &self.join {
            s.push_str("&j=");
            s.push_str(&b64(j.as_bytes()));
        }
        f.write_str(&s)
    }
}

/// The re-join form (11.3): `<PAIR_URI_SCHEME>:v1?k=join&m=<sync service
/// URL without credential>&i=<mailbox id>&j=<j>&x=<expiry>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JoinUri {
    /// The sync service URL, without credential.
    pub sync_url: String,
    /// The mailbox id.
    pub mailbox_id: [u8; 16],
    /// The join secret (32 bytes).
    pub join: Secret,
    /// Expiry (Unix ms).
    pub expires_ms: u64,
}

impl JoinUri {
    /// Parses a re-join URI strictly. Stub.
    pub fn parse(s: &str) -> Result<Self, PairError> {
        let _ = s;
        Err(PairError::NotBuilt)
    }
}

impl std::fmt::Display for JoinUri {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut s = format!("{}:v1?k=join&m=", hermitty_brand::PAIR_URI_SCHEME);
        pct(&mut s, &self.sync_url);
        s.push_str("&i=");
        s.push_str(&b64(&self.mailbox_id));
        s.push_str("&j=");
        s.push_str(&b64(self.join.as_bytes()));
        s.push_str(&format!("&x={}", self.expires_ms));
        f.write_str(&s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_encoder_orders_and_escapes() {
        let u = PairUri {
            daemon_key_id: KeyId([0; 16]),
            daemon_name: "build box".into(),
            endpoints: vec!["100.64.0.7:7420".into(), "[fd00::7]:7420".into()],
            broker: None,
            inv_id: [1; 16],
            secret: Secret::new(&[2; 32]),
            expires_ms: 5,
            role: Role::ReadWrite,
            join: None,
        };
        let s = u.to_string();
        let scheme = format!("{}:v1?d=", hermitty_brand::PAIR_URI_SCHEME);
        assert!(s.starts_with(&scheme), "{s}");
        let q = &s[scheme.len() - 2..];
        assert_eq!(
            q,
            "d=AAAAAAAAAAAAAAAAAAAAAA&n=build%20box&e=100.64.0.7%3A7420,%5Bfd00%3A%3A7%5D%3A7420\
             &i=AQEBAQEBAQEBAQEBAQEBAQ&s=AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI&x=5&r=rw"
        );
        assert!(s.len() <= MAX_URI);
        assert!(matches!(PairUri::parse(&s), Err(PairError::NotBuilt)));
    }
}
