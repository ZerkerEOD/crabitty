//! Pre-sealed notices (spec 15.3): `0x01 ‖ nonce ‖ ChaCha20-Poly1305(
//! K_notify, nonce, plaintext, aad = notice_aad(handle))`, sealed by the
//! host daemon when it grants a watch and opened by the watcher. The relay
//! stores and delivers them but cannot read or alter them.

use hermitty_crypto::zeroize::{Zeroize as _, Zeroizing};
use serde::{Deserialize, Serialize};

use crate::RelayError;
use crate::answers::{MAX_DEPTH, MAX_NOTICE_PLAINTEXT, NoticeKind, json_shape_ok};

/// Longest host label or tag kept from an opened notice, in bytes.
pub const MAX_LABEL: usize = 255;
/// Most tags kept from an opened notice.
pub const MAX_TAGS: usize = 16;

/// A watch's notice key `K_notify` (32 random bytes, spec 15.2). Wiped
/// on drop; its `Debug` shows nothing of it.
#[derive(Clone)]
pub struct NotifyKey(Zeroizing<[u8; 32]>);

impl NotifyKey {
    /// From its bytes (the caller wipes its own copy).
    #[must_use]
    pub fn from_bytes(k: [u8; 32]) -> Self {
        Self(Zeroizing::new(k))
    }

    /// The key bytes (for the secret store).
    #[must_use]
    pub fn bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl std::fmt::Debug for NotifyKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NotifyKey(..)")
    }
}

/// The host a notice is about (the `host` object of spec 12.1).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NoticeHost {
    /// Host id (spec 12.1: 16 lowercase hex digits).
    pub id: String,
    /// Label.
    pub label: String,
    /// Tags.
    pub tags: Vec<String>,
}

/// A notice's plaintext: `{"v":1,"kind":…,"host":{"id","label","tags"},
/// "prepared_at":ms}` (spec 15.3), at most 1 KiB.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Notice {
    /// Kind (checked against the clear kind of the inbox entry).
    pub kind: NoticeKind,
    /// The host.
    pub host: NoticeHost,
    /// When the host daemon sealed it (Unix ms, the host's clock).
    pub prepared_at: u64,
}

#[derive(Serialize)]
struct NoticeOut<'a> {
    v: u64,
    kind: &'a str,
    host: &'a NoticeHost,
    prepared_at: u64,
}

// Fields are only added within version 1 (spec 12.1), so a watcher
// ignores unknown fields of a plaintext a newer host sealed rather than
// drop its alert; `v` must be 1.
#[derive(Deserialize)]
struct NoticeIn {
    v: u64,
    kind: String,
    host: NoticeHost,
    prepared_at: u64,
}

impl Notice {
    /// The plaintext JSON (fields in the order of spec 15.3). Refused when
    /// it would exceed 1 KiB.
    pub fn to_json(&self) -> Result<Zeroizing<Vec<u8>>, RelayError> {
        let out = NoticeOut {
            v: 1,
            kind: self.kind.as_str(),
            host: &self.host,
            prepared_at: self.prepared_at,
        };
        let json = Zeroizing::new(
            serde_json::to_vec(&out).map_err(|_| RelayError::Invalid("notice encoding"))?,
        );
        if json.len() > MAX_NOTICE_PLAINTEXT {
            return Err(RelayError::Invalid(
                "notice over 1 KiB (shorten the label or tags)",
            ));
        }
        Ok(json)
    }

    /// Parses an opened plaintext: at most 1 KiB, `v` 1, a known kind, the
    /// host's strings sanitised (control and bidi characters removed,
    /// clipped to 255 bytes, at most 16 tags): the label comes from the
    /// watched host, which the watcher does not control.
    pub fn from_json(b: &[u8]) -> Result<Self, RelayError> {
        let bad = |m: &str| RelayError::Malformed(format!("notice: {m}"));
        if b.len() > MAX_NOTICE_PLAINTEXT || !json_shape_ok(b, MAX_DEPTH) {
            return Err(bad("over its caps"));
        }
        let n: NoticeIn = serde_json::from_slice(b).map_err(|_| bad("bad JSON"))?;
        if n.v != 1 {
            return Err(bad("unknown version"));
        }
        let kind = NoticeKind::from_wire(&n.kind).ok_or_else(|| bad("unknown kind"))?;
        Ok(Self {
            kind,
            host: NoticeHost {
                id: sanitise(&n.host.id),
                label: sanitise(&n.host.label),
                tags: n
                    .host
                    .tags
                    .iter()
                    .take(MAX_TAGS)
                    .map(|t| sanitise(t))
                    .collect(),
            },
            prepared_at: n.prepared_at,
        })
    }
}

/// Removes control and bidirectional-formatting characters and clips to
/// [`MAX_LABEL`] bytes at a character boundary.
#[must_use]
pub fn sanitise(s: &str) -> String {
    let mut out = String::with_capacity(s.len().min(MAX_LABEL));
    for c in s.chars() {
        let bidi = matches!(c, '\u{200e}' | '\u{200f}' | '\u{061c}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
        if c.is_control() || bidi {
            continue;
        }
        if out.len() + c.len_utf8() > MAX_LABEL {
            break;
        }
        out.push(c);
    }
    out
}

/// Seals a notice for `handle` with a random nonce (spec 15.3). The
/// caller counts seals per key (at most 2^24, ADR 0113): a watch seals
/// two notices and re-seals only when the label or tags change.
pub fn seal_notice(k: &NotifyKey, handle: &[u8; 16], n: &Notice) -> Result<Vec<u8>, RelayError> {
    let p = n.to_json()?;
    let sealed = hermitty_crypto::seal(k.bytes(), &crate::notice_aad(handle), &p);
    if sealed.is_empty() {
        return Err(RelayError::Invalid("sealing failed"));
    }
    Ok(sealed)
}

/// [`seal_notice`] with a given nonce, for fixtures only: a nonce must
/// never be used twice with one key.
#[doc(hidden)]
pub fn seal_notice_with_nonce(
    k: &NotifyKey,
    nonce: &[u8; 12],
    handle: &[u8; 16],
    n: &Notice,
) -> Result<Vec<u8>, RelayError> {
    let p = n.to_json()?;
    let sealed = hermitty_crypto::seal_with_nonce(k.bytes(), nonce, &crate::notice_aad(handle), &p);
    if sealed.is_empty() {
        return Err(RelayError::Invalid("sealing failed"));
    }
    Ok(sealed)
}

/// Opens a sealed notice for `handle`: `None` if it does not
/// authenticate under `k` with that handle, or its plaintext is not a
/// valid notice. The plaintext buffer is wiped.
#[must_use]
pub fn open_notice(k: &NotifyKey, handle: &[u8; 16], sealed: &[u8]) -> Option<Notice> {
    let mut p = hermitty_crypto::open(k.bytes(), &crate::notice_aad(handle), sealed)?;
    let n = Notice::from_json(&p).ok();
    p.zeroize();
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notice(kind: NoticeKind) -> Notice {
        Notice {
            kind,
            host: NoticeHost {
                id: "3f9c0a1e5b7d2c48".into(),
                label: "prod1".into(),
                tags: vec!["prod".into()],
            },
            prepared_at: 1_800_000_000_000,
        }
    }

    #[test]
    fn seal_and_open_round_trip_bound_to_the_handle() {
        let k = NotifyKey::from_bytes([7; 32]);
        let h = [1; 16];
        let s = seal_notice(&k, &h, &notice(NoticeKind::Unreachable)).unwrap();
        assert_eq!(
            open_notice(&k, &h, &s),
            Some(notice(NoticeKind::Unreachable))
        );
        assert_eq!(open_notice(&k, &[2; 16], &s), None);
        assert_eq!(open_notice(&NotifyKey::from_bytes([8; 32]), &h, &s), None);
        let mut t = s.clone();
        *t.last_mut().unwrap() ^= 1;
        assert_eq!(open_notice(&k, &h, &t), None);
    }

    #[test]
    fn oversize_notice_is_refused_and_labels_are_sanitised() {
        let mut n = notice(NoticeKind::Recovered);
        n.host.label = "x".repeat(2000);
        assert!(n.to_json().is_err());
        let parsed = Notice::from_json(
            concat!(
                r#"{"v":1,"kind":"recovered","host":{"id":"a","label":"bad\u001b[31m"#,
                r#"\u202eevil","tags":[]},"prepared_at":5,"later":"ignored"}"#
            )
            .as_bytes(),
        )
        .unwrap();
        assert_eq!(parsed.host.label, "bad[31mevil");
        assert!(Notice::from_json(br#"{"v":2,"kind":"recovered","host":{"id":"a","label":"","tags":[]},"prepared_at":5}"#).is_err());
        assert!(
            Notice::from_json(
                br#"{"v":1,"kind":"gone","host":{"id":"a","label":"","tags":[]},"prepared_at":5}"#
            )
            .is_err()
        );
        assert_eq!(sanitise(&"é".repeat(200)).len(), 254);
    }

    #[test]
    fn notify_key_debug_hides_the_key() {
        let k = NotifyKey::from_bytes([0xab; 32]);
        assert_eq!(format!("{k:?}"), "NotifyKey(..)");
    }
}
