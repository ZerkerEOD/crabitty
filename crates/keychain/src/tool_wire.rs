//! The `secret` helper format (`docs/specs/remote-sessions.md` 18.3,
//! 26.2). Complete (WP-0).
//!
//! The session daemon links no GIO (spec 3.2), so it reaches the Secret
//! Service through the plugin tool's `secret` subcommand, one process per
//! operation: the request on the helper's standard input, the response on
//! its standard output. WP-TOOL serves it; this crate's `tool` backend
//! (WP-CRYPTO) calls it.
//!
//! - Request: `b"HSS1"`, `op: u8` (1 get, 2 set, 3 delete, 4 probe,
//!   5 purge), `service: str` (at most 256 B), `name: str` (at most 256 B),
//!   and for `set` only `value: str` (at most 64 KiB). `probe` carries
//!   empty `service` and `name`; `purge` an empty `name`.
//! - Response: `b"HSR1"`, `status: u8` (0 ok, 1 not found, 2 unavailable:
//!   no session bus, no Secret Service or no default collection, 3 failed,
//!   4 locked: the keyring is there but locked, or its unlock prompt was
//!   dismissed), `value_or_message: str` (at most 64 KiB; the value for a
//!   successful `get`, the number of entries removed in decimal for a
//!   successful `purge`, else a message or empty).
//! - Only status 2 lets the headless chain move to a weaker backend; 4
//!   ends the call (spec 18.3), so a daemon started before the keyring is
//!   unlocked never creates a second identity elsewhere.
//! - `str` is a `u32` little-endian length and that many UTF-8 bytes.
//!   Lengths are checked against the cap before anything is allocated;
//!   trailing bytes are refused.

/// Request magic.
pub const REQUEST_MAGIC: [u8; 4] = *b"HSS1";
/// Response magic.
pub const RESPONSE_MAGIC: [u8; 4] = *b"HSR1";
/// Cap of `service` and `name`.
pub const NAME_MAX: usize = 256;
/// Cap of a value or message.
pub const VALUE_MAX: usize = 64 << 10;

/// An operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SecretRequest {
    /// Read a secret.
    Get {
        /// Service.
        service: String,
        /// Name.
        name: String,
    },
    /// Store a secret.
    Set {
        /// Service.
        service: String,
        /// Name.
        name: String,
        /// Value.
        value: String,
    },
    /// Remove a secret.
    Delete {
        /// Service.
        service: String,
        /// Name.
        name: String,
    },
    /// Is the Secret Service reachable and unlocked?
    Probe,
    /// Remove every secret of a service.
    Purge {
        /// Service.
        service: String,
    },
}

/// A response status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecretStatus {
    /// Done (for `get`: found).
    Ok = 0,
    /// No such secret.
    NotFound = 1,
    /// No session bus, no Secret Service, or no default collection.
    Unavailable = 2,
    /// Anything else.
    Failed = 3,
    /// The keyring is there but locked (its default collection is locked,
    /// or the unlock prompt was dismissed).
    Locked = 4,
}

/// A response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretResponse {
    /// Status.
    pub status: SecretStatus,
    /// The value of a successful `get`, else a message (may be empty).
    pub value_or_message: String,
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u32).to_le_bytes());
    out.extend_from_slice(s.as_bytes());
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        if self.0.len() < n {
            return Err("truncated".into());
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }
    fn str(&mut self, max: usize, what: &str) -> Result<String, String> {
        let l = self.take(4)?;
        let n = u32::from_le_bytes([l[0], l[1], l[2], l[3]]) as usize;
        if n > max {
            return Err(format!("{what} longer than {max} bytes"));
        }
        String::from_utf8(self.take(n)?.to_vec()).map_err(|_| format!("{what} is not UTF-8"))
    }
    fn end(&self) -> Result<(), String> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err("trailing bytes".into())
        }
    }
}

/// Encodes a request. Strings over their caps are a caller bug and are
/// encoded anyway; the decoder refuses them.
#[must_use]
pub fn encode_request(r: &SecretRequest) -> Vec<u8> {
    let mut out = REQUEST_MAGIC.to_vec();
    match r {
        SecretRequest::Get { service, name } => {
            out.push(1);
            put_str(&mut out, service);
            put_str(&mut out, name);
        }
        SecretRequest::Set {
            service,
            name,
            value,
        } => {
            out.push(2);
            put_str(&mut out, service);
            put_str(&mut out, name);
            put_str(&mut out, value);
        }
        SecretRequest::Delete { service, name } => {
            out.push(3);
            put_str(&mut out, service);
            put_str(&mut out, name);
        }
        SecretRequest::Probe => {
            out.push(4);
            put_str(&mut out, "");
            put_str(&mut out, "");
        }
        SecretRequest::Purge { service } => {
            out.push(5);
            put_str(&mut out, service);
            put_str(&mut out, "");
        }
    }
    out
}

/// Decodes and checks a request.
pub fn decode_request(b: &[u8]) -> Result<SecretRequest, String> {
    let mut r = Reader(b);
    if r.take(4)? != REQUEST_MAGIC {
        return Err("bad magic".into());
    }
    let op = r.u8()?;
    let service = r.str(NAME_MAX, "service")?;
    let name = r.str(NAME_MAX, "name")?;
    let req = match op {
        1 => SecretRequest::Get { service, name },
        2 => {
            let value = r.str(VALUE_MAX, "value")?;
            SecretRequest::Set {
                service,
                name,
                value,
            }
        }
        3 => SecretRequest::Delete { service, name },
        4 if service.is_empty() && name.is_empty() => SecretRequest::Probe,
        4 => return Err("probe with a service or name".into()),
        5 if name.is_empty() => SecretRequest::Purge { service },
        5 => return Err("purge with a name".into()),
        _ => return Err("unknown operation".into()),
    };
    r.end()?;
    Ok(req)
}

/// Encodes a response.
#[must_use]
pub fn encode_response(r: &SecretResponse) -> Vec<u8> {
    let mut out = RESPONSE_MAGIC.to_vec();
    out.push(r.status as u8);
    put_str(&mut out, &r.value_or_message);
    out
}

/// Decodes and checks a response.
pub fn decode_response(b: &[u8]) -> Result<SecretResponse, String> {
    let mut r = Reader(b);
    if r.take(4)? != RESPONSE_MAGIC {
        return Err("bad magic".into());
    }
    let status = match r.u8()? {
        0 => SecretStatus::Ok,
        1 => SecretStatus::NotFound,
        2 => SecretStatus::Unavailable,
        3 => SecretStatus::Failed,
        4 => SecretStatus::Locked,
        _ => return Err("unknown status".into()),
    };
    let value_or_message = r.str(VALUE_MAX, "value")?;
    r.end()?;
    Ok(SecretResponse {
        status,
        value_or_message,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn golden_and_round_trip() {
        let get = SecretRequest::Get {
            service: "s".into(),
            name: "n".into(),
        };
        assert_eq!(
            encode_request(&get),
            [
                b'H', b'S', b'S', b'1', 1, 1, 0, 0, 0, b's', 1, 0, 0, 0, b'n'
            ]
        );
        for req in [
            get,
            SecretRequest::Set {
                service: "svc".into(),
                name: "k".into(),
                value: "v".repeat(10),
            },
            SecretRequest::Delete {
                service: "svc".into(),
                name: "k".into(),
            },
            SecretRequest::Probe,
            SecretRequest::Purge {
                service: "svc".into(),
            },
        ] {
            assert_eq!(decode_request(&encode_request(&req)).unwrap(), req);
        }
        assert_eq!(
            encode_request(&SecretRequest::Purge {
                service: "s".into()
            }),
            [b'H', b'S', b'S', b'1', 5, 1, 0, 0, 0, b's', 0, 0, 0, 0]
        );
        let locked = SecretResponse {
            status: SecretStatus::Locked,
            value_or_message: String::new(),
        };
        assert_eq!(
            encode_response(&locked),
            [b'H', b'S', b'R', b'1', 4, 0, 0, 0, 0]
        );
        assert_eq!(decode_response(&encode_response(&locked)).unwrap(), locked);
        let resp = SecretResponse {
            status: SecretStatus::Unavailable,
            value_or_message: "locked".into(),
        };
        assert_eq!(encode_response(&resp)[..6], [b'H', b'S', b'R', b'1', 2, 6]);
        assert_eq!(decode_response(&encode_response(&resp)).unwrap(), resp);
    }

    #[test]
    fn hostile_input_is_refused() {
        let mut long = REQUEST_MAGIC.to_vec();
        long.push(1);
        long.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode_request(&long).is_err());
        let mut trailing = encode_request(&SecretRequest::Probe);
        trailing.push(0);
        assert!(decode_request(&trailing).is_err());
        let mut bad_op = encode_request(&SecretRequest::Probe);
        bad_op[4] = 9;
        assert!(decode_request(&bad_op).is_err());
        // A purge names no entry.
        let mut purge_name = encode_request(&SecretRequest::Delete {
            service: "s".into(),
            name: "n".into(),
        });
        purge_name[4] = 5;
        assert!(decode_request(&purge_name).is_err());
        assert!(decode_request(b"HSS").is_err());
        assert!(decode_request(b"XXXX\x01").is_err());
        let mut not_utf8 = REQUEST_MAGIC.to_vec();
        not_utf8.extend_from_slice(&[1, 1, 0, 0, 0, 0xff, 0, 0, 0, 0]);
        assert!(decode_request(&not_utf8).is_err());
        let mut status = encode_response(&SecretResponse {
            status: SecretStatus::Ok,
            value_or_message: String::new(),
        });
        status[4] = 7;
        assert!(decode_response(&status).is_err());
        for cut in 0..9 {
            let full = encode_request(&SecretRequest::Get {
                service: "a".into(),
                name: "b".into(),
            });
            if cut < full.len() {
                assert!(decode_request(&full[..cut]).is_err());
            }
        }
    }
}
