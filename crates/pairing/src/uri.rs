//! The pairing URI (spec 7.2) and the re-join URI (11.3): encoders
//! (`Display`) and strict parsers (fuzzed as `pair_uri`). Normative in
//! `WIRE.md`.
//!
//! `<PAIR_URI_SCHEME>:v1?d=…&n=…&e=…&b=…&t=…&i=…&s=…&x=…&r=…[&j=…]`, the
//! parameters in this order, each at most once, no others; binary values
//! base64url without padding; `n`, `b` and each endpoint of `e`
//! percent-encoded (every byte but RFC 3986's unreserved characters, as
//! `%` and two upper-case hex digits; `,` separates the endpoints). At
//! most 1 024 bytes.
//!
//! The parser accepts exactly what the encoder writes (one spelling per
//! value): `parse(s)?.to_string() == s` for every accepted `s`.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use crabitty_broker_client::{TICKET_LEN, Ticket};
use crabitty_crypto::KeyId;
use crabitty_crypto::zeroize::Zeroizing;
use crabitty_grant::{Service, ServiceUrl};
use crabitty_session_proto::text::{NAME_MAX, is_clean};

use crate::{PairError, Role, Secret};

/// The longest URI accepted (7.2).
pub const MAX_URI: usize = 1024;
/// The most direct endpoints in a pairing URI (7.2).
pub const MAX_ENDPOINTS: usize = 4;
/// The most parameters in either form.
const MAX_PARAMS: usize = 10;

/// An invitation as shown in a QR code or pasted (7.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairUri {
    /// The daemon key's id (the pin).
    pub daemon_key_id: KeyId,
    /// The daemon's name (at most 64 bytes, clean).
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
        if unreserved(b) {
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

fn role_of(s: &str) -> Result<Role, PairError> {
    Ok(match s {
        "ro" => Role::ReadOnly,
        "rw" => Role::ReadWrite,
        "ad" => Role::Admin,
        _ => return Err(PairError::Invalid("pairing URI (role)")),
    })
}

impl PairUri {
    /// Parses a pairing URI strictly (7.2): the scheme and `v1`, the
    /// parameters in order with no other, every value in its one
    /// spelling; `e` or `b`+`t` (or both); `j` only last.
    pub fn parse(s: &str) -> Result<Self, PairError> {
        let mut p = Params::split(s, Form::Pair)?;
        let daemon_key_id = KeyId(p.req("d")?.b64::<16>("pairing URI (d)")?.into_array());
        let daemon_name = p.req("n")?.pct("pairing URI (n)")?;
        if !is_clean(&daemon_name, NAME_MAX) {
            return Err(PairError::Invalid("pairing URI (daemon name)"));
        }
        let endpoints = match p.opt("e") {
            Some(v) => endpoints(v.0)?,
            None => Vec::new(),
        };
        let broker = match (p.opt("b"), p.opt("t")) {
            (Some(b), Some(t)) => {
                let url = b.pct("pairing URI (b)")?;
                check_service_url(&url, Service::Tunnel)?;
                let raw = t.b64::<TICKET_LEN>("pairing URI (t)")?;
                let ticket = Ticket::from_bytes(&raw.0[..])
                    .map_err(|_| PairError::Invalid("pairing URI (ticket)"))?;
                Some((url, ticket))
            }
            (None, None) => None,
            _ => return Err(PairError::Invalid("pairing URI (b and t go together)")),
        };
        if endpoints.is_empty() && broker.is_none() {
            return Err(PairError::Invalid(
                "pairing URI (no route: neither e nor b and t)",
            ));
        }
        let inv_id = p.req("i")?.b64::<16>("pairing URI (i)")?.into_array();
        let secret = Secret::new(&p.req("s")?.b64::<32>("pairing URI (s)")?.0[..]);
        let expires_ms = p.req("x")?.decimal()?;
        let role = role_of(p.req("r")?.0)?;
        let join = match p.opt("j") {
            Some(v) => Some(Secret::new(&v.b64::<32>("pairing URI (j)")?.0[..])),
            None => None,
        };
        p.end()?;
        Ok(Self {
            daemon_key_id,
            daemon_name,
            endpoints,
            broker,
            inv_id,
            secret,
            expires_ms,
            role,
            join,
        })
    }
}

impl std::fmt::Display for PairUri {
    /// The URI. It carries the secret: shown, pasted or scanned only, never
    /// logged (7.2).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut s = format!(
            "{}:v1?d={}&n=",
            crabitty_brand::PAIR_URI_SCHEME,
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
        let s = Zeroizing::new(s);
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
    /// Parses a re-join URI strictly (11.3; the rules of
    /// [`PairUri::parse`]): `k=join`, then `m`, `i`, `j` and `x`, all
    /// required, in this order.
    pub fn parse(s: &str) -> Result<Self, PairError> {
        let mut p = Params::split(s, Form::Join)?;
        if p.req("k")?.0 != "join" {
            return Err(PairError::Invalid("join URI (k)"));
        }
        let sync_url = p.req("m")?.pct("join URI (m)")?;
        check_service_url(&sync_url, Service::Sync)?;
        let mailbox_id = p.req("i")?.b64::<16>("join URI (i)")?.into_array();
        let join = Secret::new(&p.req("j")?.b64::<32>("join URI (j)")?.0[..]);
        let expires_ms = p.req("x")?.decimal()?;
        p.end()?;
        Ok(Self {
            sync_url,
            mailbox_id,
            join,
            expires_ms,
        })
    }
}

impl std::fmt::Display for JoinUri {
    /// The URI. It carries the join secret: shown or pasted only, never
    /// logged (11.3).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut s = format!("{}:v1?k=join&m=", crabitty_brand::PAIR_URI_SCHEME);
        pct(&mut s, &self.sync_url);
        s.push_str("&i=");
        s.push_str(&b64(&self.mailbox_id));
        s.push_str("&j=");
        s.push_str(&b64(self.join.as_bytes()));
        s.push_str(&format!("&x={}", self.expires_ms));
        let s = Zeroizing::new(s);
        f.write_str(&s)
    }
}

// ---------------------------------------------------------------- parsing

#[derive(Clone, Copy)]
enum Form {
    Pair,
    Join,
}

/// The parameters of a URI, consumed in order.
struct Params<'a> {
    list: Vec<(&'a str, &'a str)>,
    next: usize,
}

/// One parameter value.
struct Value<'a>(&'a str);

/// Decoded bytes, wiped on drop.
struct Bytes<const N: usize>(Zeroizing<[u8; N]>);

impl<const N: usize> Bytes<N> {
    fn into_array(self) -> [u8; N] {
        *self.0
    }
}

impl<'a> Params<'a> {
    fn split(s: &'a str, form: Form) -> Result<Self, PairError> {
        if s.len() > MAX_URI {
            return Err(PairError::Invalid(match form {
                Form::Pair => "pairing URI (over 1 024 bytes)",
                Form::Join => "join URI (over 1 024 bytes)",
            }));
        }
        let rest = s
            .strip_prefix(crabitty_brand::PAIR_URI_SCHEME)
            .and_then(|r| r.strip_prefix(":v1?"))
            .ok_or(PairError::Invalid(match form {
                Form::Pair => "pairing URI (scheme or version)",
                Form::Join => "join URI (scheme or version)",
            }))?;
        let mut list = Vec::with_capacity(MAX_PARAMS);
        for part in rest.split('&') {
            if list.len() == MAX_PARAMS {
                return Err(PairError::Invalid("URI (too many parameters)"));
            }
            let (k, v) = part
                .split_once('=')
                .ok_or(PairError::Invalid("URI (a parameter without =)"))?;
            list.push((k, v));
        }
        Ok(Self { list, next: 0 })
    }

    /// The next parameter if it is `key`.
    fn opt(&mut self, key: &str) -> Option<Value<'a>> {
        let (k, v) = *self.list.get(self.next)?;
        if k != key {
            return None;
        }
        self.next += 1;
        Some(Value(v))
    }

    /// The next parameter, which must be `key`.
    fn req(&mut self, key: &str) -> Result<Value<'a>, PairError> {
        self.opt(key).ok_or(PairError::Invalid(
            "URI (a required parameter is missing or out of order)",
        ))
    }

    /// No parameter may remain (unknown, repeated or out of order).
    fn end(&self) -> Result<(), PairError> {
        if self.next == self.list.len() {
            Ok(())
        } else {
            Err(PairError::Invalid(
                "URI (an unknown, repeated or misplaced parameter)",
            ))
        }
    }
}

fn unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~')
}

fn hex_digit(c: Option<u8>) -> Option<u8> {
    match c? {
        c @ b'0'..=b'9' => Some(c - b'0'),
        c @ b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

impl Value<'_> {
    /// Exactly `N` bytes of base64url without padding, in its canonical
    /// spelling (no padding, zero trailing bits).
    fn b64<const N: usize>(&self, what: &'static str) -> Result<Bytes<N>, PairError> {
        if self.0.len() != (N * 4).div_ceil(3) {
            return Err(PairError::Invalid(what));
        }
        let mut buf = Zeroizing::new(vec![0u8; N + 3]);
        let n = URL_SAFE_NO_PAD
            .decode_slice(self.0, &mut buf[..])
            .map_err(|_| PairError::Invalid(what))?;
        if n != N {
            return Err(PairError::Invalid(what));
        }
        let mut out = Zeroizing::new([0u8; N]);
        out.copy_from_slice(&buf[..N]);
        Ok(Bytes(out))
    }

    /// Percent-decoded UTF-8 text in its canonical spelling: unreserved
    /// characters literal, every other byte as `%` and two upper-case hex
    /// digits.
    fn pct(&self, what: &'static str) -> Result<String, PairError> {
        let b = self.0.as_bytes();
        let mut out = Vec::with_capacity(b.len());
        let mut i = 0;
        while i < b.len() {
            let c = b[i];
            if unreserved(c) {
                out.push(c);
                i += 1;
            } else if c == b'%' {
                let (Some(h), Some(l)) = (
                    hex_digit(b.get(i + 1).copied()),
                    hex_digit(b.get(i + 2).copied()),
                ) else {
                    return Err(PairError::Invalid(what));
                };
                let v = h << 4 | l;
                if unreserved(v) {
                    return Err(PairError::Invalid(what));
                }
                out.push(v);
                i += 3;
            } else {
                return Err(PairError::Invalid(what));
            }
        }
        String::from_utf8(out).map_err(|_| PairError::Invalid(what))
    }

    /// A canonical decimal `u64` (no sign, no leading zero).
    fn decimal(&self) -> Result<u64, PairError> {
        let s = self.0;
        let bad = || PairError::Invalid("URI (expiry)");
        if s.is_empty() || s.len() > 20 || !s.bytes().all(|c| c.is_ascii_digit()) {
            return Err(bad());
        }
        if s.len() > 1 && s.starts_with('0') {
            return Err(bad());
        }
        s.parse().map_err(|_| bad())
    }
}

/// The `e` list: 1 to 4 canonical socket addresses (`ip:port`,
/// `[ipv6]:port`), port not 0, address not unspecified.
fn endpoints(v: &str) -> Result<Vec<String>, PairError> {
    let mut out = Vec::new();
    for part in v.split(',') {
        if out.len() == MAX_ENDPOINTS {
            return Err(PairError::Invalid("pairing URI (more than 4 endpoints)"));
        }
        let e = Value(part).pct("pairing URI (endpoint)")?;
        let a: std::net::SocketAddr = e
            .parse()
            .map_err(|_| PairError::Invalid("pairing URI (endpoint)"))?;
        if a.to_string() != e || a.port() == 0 || a.ip().is_unspecified() {
            return Err(PairError::Invalid("pairing URI (endpoint)"));
        }
        out.push(e);
    }
    Ok(out)
}

/// A service URL without credential (the broker's `b`, the sync `m`).
fn check_service_url(u: &str, kind: Service) -> Result<(), PairError> {
    match ServiceUrl::parse_with(u, kind, true) {
        Ok(p) if p.credential().is_none() => Ok(()),
        _ => Err(PairError::Invalid("URI (service URL)")),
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
        let scheme = format!("{}:v1?d=", crabitty_brand::PAIR_URI_SCHEME);
        assert!(s.starts_with(&scheme), "{s}");
        let q = &s[scheme.len() - 2..];
        assert_eq!(
            q,
            "d=AAAAAAAAAAAAAAAAAAAAAA&n=build%20box&e=100.64.0.7%3A7420,%5Bfd00%3A%3A7%5D%3A7420\
             &i=AQEBAQEBAQEBAQEBAQEBAQ&s=AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI&x=5&r=rw"
        );
        assert!(s.len() <= MAX_URI);
        assert_eq!(PairUri::parse(&s).unwrap(), u);
    }
}
