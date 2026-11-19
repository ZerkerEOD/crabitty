//! Push (`docs/specs/supporter-services.md` 10.3, 10.4; bytes in this
//! crate's `WIRE.md`): `K_push`, the collapse key and id, the sealed
//! payload, and the receiving side's trial decryption with its bounds.
//!
//! The payload carries an event kind, a session name and a title, never
//! command or output text (ADR 0113 7.1); [`PushPayload`] enforces the
//! field and size caps both when sealing and when opening. Nothing names
//! the sender in clear: a device trial-decrypts with the current and the
//! previous epoch's key of each daemon it is paired with, at most
//! [`MAX_TRIAL_KEYS`] attempts, and drops repeated event ids and events
//! older than a day ([`PushReceiver`]).

use std::collections::{HashSet, VecDeque};

use crabitty_crypto::zeroize::{Zeroize as _, Zeroizing};
use crabitty_crypto::{KeyId, context, hkdf_sha256, hmac_sha256};
use serde::{Deserialize, Serialize};

use crate::RelayError;
use crate::answers::json_shape_ok;
use crate::encoding::{b64_decode, hex_decode};

/// The most keys a device tries per payload (10.3).
pub const MAX_TRIAL_KEYS: usize = 128;
/// The most daemons a [`PushReceiver`] holds keys for (two epochs each:
/// [`MAX_TRIAL_KEYS`] keys).
pub const MAX_DAEMONS: usize = MAX_TRIAL_KEYS / 2;
/// Largest payload plaintext (10.3).
pub const MAX_PLAINTEXT: usize = 512;
/// Largest sealed payload: the plaintext cap plus the framing (version,
/// nonce, tag). The relay accepts up to 640 bytes (10.3).
pub const MAX_SEALED: usize = MAX_PLAINTEXT + crabitty_crypto::SEAL_OVERHEAD;
/// Length of an event id (a ULID in Crockford base32).
pub const ID_LEN: usize = 26;
/// Longest event kind, in bytes.
pub const MAX_KIND: usize = 64;
/// Longest session name, in bytes (10.3).
pub const MAX_SESSION: usize = 64;
/// Longest title, in bytes (10.3).
pub const MAX_TITLE: usize = 80;
/// Events older than this are dropped by the receiver (10.3).
pub const MAX_AGE_MS: u64 = 24 * 60 * 60 * 1000;
/// Events dated further than this into the receiver's future are dropped
/// (clock skew allowance; our choice, `WIRE.md`).
pub const MAX_FUTURE_MS: u64 = 10 * 60 * 1000;
/// Event ids a receiver remembers for deduplication (the oldest beyond
/// it are forgotten first).
pub const MAX_SEEN: usize = 4096;

const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// `K_push = HKDF-SHA256(K_notify(epoch), salt: none, info =
/// PROTOCOL_CONTEXT ‖ " push key v1", 32)` (10.3). Complete.
#[must_use]
pub fn k_push(k_notify: &[u8; 32]) -> [u8; 32] {
    hkdf_sha256(k_notify, &[], &context::ctx(context::kdf::PUSH_KEY))
}

/// `K_collapse = HKDF-SHA256(K_notify(epoch), salt: none, info =
/// PROTOCOL_CONTEXT ‖ " push collapse v1", 32)` (10.3, amended at
/// CRYPTO6): a key of its own, so `K_push` serves only the AEAD.
#[must_use]
pub fn k_collapse(k_notify: &[u8; 32]) -> [u8; 32] {
    hkdf_sha256(k_notify, &[], &context::ctx(context::kdf::PUSH_COLLAPSE))
}

/// `collapse = HMAC-SHA256(K_collapse, session id)[0..16]` (10.3): the
/// same session gives the same opaque id, so a provider shows only the
/// newest notification of a session; the relay learns nothing of the
/// session from it.
#[must_use]
pub fn collapse_id(k_notify: &[u8; 32], session_id: &str) -> [u8; 16] {
    let mut k = Zeroizing::new(k_collapse(k_notify));
    let mut tag = hmac_sha256(&*k, session_id.as_bytes());
    k.zeroize();
    let mut out = [0; 16];
    out.copy_from_slice(&tag[..16]);
    tag.zeroize();
    out
}

/// The AEAD associated data of a payload: `PROTOCOL_CONTEXT ‖ " push v1"
/// ‖ 0x00 ‖ push_id` (10.3).
#[must_use]
pub fn push_aad(push_id: &[u8; 16]) -> Vec<u8> {
    let mut out = context::ctx(context::aad::PUSH);
    out.push(0);
    out.extend_from_slice(push_id);
    out
}

/// A push payload's plaintext (10.3; at most 512 bytes of JSON). Never
/// command or output text. Build it with [`PushPayload::new`], which
/// enforces the caps; [`seal_push`] and [`open_push`] refuse a payload
/// that breaks them ([`PushPayload::check`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushPayload {
    /// The event's ULID (26 characters of Crockford base32, uppercase).
    pub id: String,
    /// The event type (1 to 64 bytes of printable ASCII without spaces,
    /// `"` or `\`; for example `command.finished` or
    /// `plugin:<id>/<name>`).
    pub kind: String,
    /// The session's name (at most 64 bytes, no control or bidirectional
    /// formatting characters).
    pub session: String,
    /// The title (at most 80 bytes, the same characters).
    pub title: String,
    /// When (Unix ms).
    pub at_ms: u64,
}

#[derive(Serialize)]
struct PayloadOut<'a> {
    v: u64,
    id: &'a str,
    kind: &'a str,
    session: &'a str,
    title: &'a str,
    at: u64,
}

// Fields are only added within version 1 (as for sealed notices), so a
// device ignores unknown fields of a payload a newer daemon sealed.
#[derive(Deserialize)]
struct PayloadIn {
    v: u64,
    id: String,
    kind: String,
    session: String,
    title: String,
    at: u64,
}

fn bidi(c: char) -> bool {
    matches!(c, '\u{200e}' | '\u{200f}' | '\u{061c}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Removes control and bidirectional-formatting characters and clips to
/// `cap` bytes at a character boundary.
fn clip(s: &str, cap: usize) -> String {
    let mut out = String::with_capacity(s.len().min(cap));
    for c in s.chars() {
        if c.is_control() || bidi(c) {
            continue;
        }
        if out.len() + c.len_utf8() > cap {
            break;
        }
        out.push(c);
    }
    out
}

fn text_ok(s: &str, cap: usize) -> bool {
    s.len() <= cap && !s.chars().any(|c| c.is_control() || bidi(c))
}

fn id_ok(s: &str) -> bool {
    s.len() == ID_LEN
        && s.bytes().all(|c| CROCKFORD.contains(&c))
        // 128 bits: the first character carries only three.
        && s.as_bytes()[0] <= b'7'
}

fn kind_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_KIND
        && s.bytes()
            .all(|c| c.is_ascii_graphic() && c != b'"' && c != b'\\')
}

impl PushPayload {
    /// A payload: `id` must be a ULID and `kind` an event type (else
    /// [`RelayError::Invalid`]); `session` and `title` lose control and
    /// bidirectional-formatting characters and are clipped to 64 and 80
    /// bytes at a character boundary.
    pub fn new(
        id: &str,
        kind: &str,
        session: &str,
        title: &str,
        at_ms: u64,
    ) -> Result<Self, RelayError> {
        let p = Self {
            id: id.to_owned(),
            kind: kind.to_owned(),
            session: clip(session, MAX_SESSION),
            title: clip(title, MAX_TITLE),
            at_ms,
        };
        p.check()?;
        Ok(p)
    }

    /// Whether every field is within its caps (the type's invariant; the
    /// fields are public, so sealing and opening check it again).
    pub fn check(&self) -> Result<(), RelayError> {
        if !id_ok(&self.id) {
            return Err(RelayError::Invalid("push event id (a ULID)"));
        }
        if !kind_ok(&self.kind) {
            return Err(RelayError::Invalid("push event kind"));
        }
        if !text_ok(&self.session, MAX_SESSION) {
            return Err(RelayError::Invalid("push session name (at most 64 bytes)"));
        }
        if !text_ok(&self.title, MAX_TITLE) {
            return Err(RelayError::Invalid("push title (at most 80 bytes)"));
        }
        Ok(())
    }

    /// The plaintext JSON `{"v":1,"id":…,"kind":…,"session":…,"title":…,
    /// "at":ms}` in that order (10.3), at most 512 bytes.
    pub fn to_json(&self) -> Result<Zeroizing<Vec<u8>>, RelayError> {
        self.check()?;
        let json = Zeroizing::new(
            serde_json::to_vec(&PayloadOut {
                v: 1,
                id: &self.id,
                kind: &self.kind,
                session: &self.session,
                title: &self.title,
                at: self.at_ms,
            })
            .map_err(|_| RelayError::Invalid("push payload encoding"))?,
        );
        if json.len() > MAX_PLAINTEXT {
            return Err(RelayError::Invalid("push payload over 512 bytes"));
        }
        Ok(json)
    }

    /// Parses an opened plaintext: at most 512 bytes, one level of JSON,
    /// `v` 1, every field within its caps (unknown fields are ignored).
    pub fn from_json(b: &[u8]) -> Result<Self, RelayError> {
        let bad = |m: &str| RelayError::Malformed(format!("push payload: {m}"));
        if b.len() > MAX_PLAINTEXT || !json_shape_ok(b, 1) {
            return Err(bad("over its caps"));
        }
        let p: PayloadIn = serde_json::from_slice(b).map_err(|_| bad("bad JSON"))?;
        if p.v != 1 {
            return Err(bad("unknown version"));
        }
        let out = Self {
            id: p.id,
            kind: p.kind,
            session: p.session,
            title: p.title,
            at_ms: p.at,
        };
        out.check().map_err(|_| bad("a field breaks its caps"))?;
        Ok(out)
    }
}

/// `0x01 ‖ nonce (12, random) ‖ ChaCha20-Poly1305(K_push, nonce, JSON,
/// aad = push_aad(push_id))` (10.3). `k` is `K_push` ([`k_push`] of the
/// pairing's `K_notify(epoch)`). The caller counts seals per key epoch
/// (at most 2^24, ADR 0113).
pub fn seal_push(k: &[u8; 32], push_id: &[u8; 16], p: &PushPayload) -> Result<Vec<u8>, RelayError> {
    let json = p.to_json()?;
    let sealed = crabitty_crypto::seal(k, &push_aad(push_id), &json);
    if sealed.is_empty() {
        return Err(RelayError::Invalid("sealing failed"));
    }
    Ok(sealed)
}

/// [`seal_push`] with a given nonce, for fixtures only: a nonce must
/// never be used twice with one key.
#[doc(hidden)]
pub fn seal_push_with_nonce(
    k: &[u8; 32],
    nonce: &[u8; 12],
    push_id: &[u8; 16],
    p: &PushPayload,
) -> Result<Vec<u8>, RelayError> {
    let json = p.to_json()?;
    let sealed = crabitty_crypto::seal_with_nonce(k, nonce, &push_aad(push_id), &json);
    if sealed.is_empty() {
        return Err(RelayError::Invalid("sealing failed"));
    }
    Ok(sealed)
}

/// Trial-decrypts `sealed` with each of `keys` (`K_push` values) in
/// order, at most the first [`MAX_TRIAL_KEYS`]; `None` unless one opens
/// it and the plaintext is a valid payload.
#[must_use]
pub fn open_push(keys: &[[u8; 32]], push_id: &[u8; 16], sealed: &[u8]) -> Option<PushPayload> {
    open_push_indexed(keys, push_id, sealed).map(|(_, p)| p)
}

/// [`open_push`], also answering which key opened it (its index in
/// `keys`). A blob outside the sealed framing or over [`MAX_SEALED`]
/// bytes is refused before any attempt.
#[must_use]
pub fn open_push_indexed(
    keys: &[[u8; 32]],
    push_id: &[u8; 16],
    sealed: &[u8],
) -> Option<(usize, PushPayload)> {
    if sealed.len() < crabitty_crypto::SEAL_OVERHEAD
        || sealed.len() > MAX_SEALED
        || sealed[0] != crabitty_crypto::SEAL_VERSION
    {
        return None;
    }
    let aad = push_aad(push_id);
    for (i, k) in keys.iter().take(MAX_TRIAL_KEYS).enumerate() {
        if let Some(mut p) = crabitty_crypto::open(k, &aad, sealed) {
            let out = PushPayload::from_json(&p).ok();
            p.zeroize();
            // A blob that authenticates under one key cannot under
            // another (the tag binds the key), so the search ends here.
            return out.map(|o| (i, o));
        }
    }
    None
}

/// What a push provider delivered to a device, after the transport's
/// base64url is undone: a daemon's sealed payload (10.3), or a relay's
/// dead-man's-switch notice (10.4: `{"v":1,"notice":<sealed>,
/// "handle":<hex>}`, the Phase 5 sealed notice of a watch).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PushDelivery {
    /// A sealed payload (open with [`PushReceiver::receive`]).
    Payload(Vec<u8>),
    /// A relay notice (open with the watch's `K_notify` through
    /// [`crate::open_notice`]).
    Notice {
        /// The watch handle.
        handle: [u8; 16],
        /// The sealed notice.
        sealed: Vec<u8>,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoticePushJson<'a> {
    v: u64,
    #[serde(borrow)]
    notice: std::borrow::Cow<'a, str>,
    #[serde(borrow)]
    handle: std::borrow::Cow<'a, str>,
}

impl PushDelivery {
    /// Classifies a delivered body: the sealed framing (first byte
    /// `0x01`, at most [`MAX_SEALED`] bytes) is a payload; a JSON object of
    /// exactly `v` (1), `notice` (base64url of a sealed notice) and
    /// `handle` (32 lowercase hex) is a notice; anything else is `None`.
    #[must_use]
    pub fn parse(b: &[u8]) -> Option<Self> {
        match b.first() {
            Some(&crabitty_crypto::SEAL_VERSION) => (b.len() >= crabitty_crypto::SEAL_OVERHEAD
                && b.len() <= MAX_SEALED)
                .then(|| Self::Payload(b.to_vec())),
            Some(b'{') => {
                if b.len() > crate::answers::MAX_ANSWER || !json_shape_ok(b, 1) {
                    return None;
                }
                let j: NoticePushJson<'_> = serde_json::from_slice(b).ok()?;
                if j.v != 1 {
                    return None;
                }
                let handle = hex_decode::<16>(&j.handle)?;
                let sealed = b64_decode(&j.notice)?;
                crate::answers::sealed_framing_ok(&sealed)
                    .then_some(Self::Notice { handle, sealed })
            }
            _ => None,
        }
    }
}

struct DaemonKeys {
    daemon: KeyId,
    current: (u32, Zeroizing<[u8; 32]>),
    previous: Option<(u32, Zeroizing<[u8; 32]>)>,
}

/// A payload a [`PushReceiver`] accepted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Received {
    /// The daemon whose key opened it.
    pub daemon: KeyId,
    /// The key epoch that opened it.
    pub epoch: u32,
    /// The payload.
    pub payload: PushPayload,
}

/// The receiving side of push (a device; the scripted test device in
/// Phase 6, the phone in Phase 7): the `K_push` of the current and the
/// previous `K_notify` epoch of each paired daemon (at most
/// [`MAX_DAEMONS`], so at most [`MAX_TRIAL_KEYS`] attempts per payload),
/// and the event ids seen in the last day. Keys are wiped on drop.
#[derive(Default)]
pub struct PushReceiver {
    daemons: Vec<DaemonKeys>,
    seen: HashSet<String>,
    order: VecDeque<(u64, String)>,
}

impl std::fmt::Debug for PushReceiver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PushReceiver")
            .field("daemons", &self.daemons.len())
            .field("seen", &self.seen.len())
            .finish_non_exhaustive()
    }
}

impl PushReceiver {
    /// An empty receiver.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records `daemon`'s `K_notify` of `epoch` (10.2). A newer epoch
    /// makes the current one the previous one; the same epoch replaces
    /// its key; an epoch older than the current one replaces the previous
    /// one unless that is newer still. Refused for a new daemon when
    /// [`MAX_DAEMONS`] are held.
    pub fn set_key(
        &mut self,
        daemon: KeyId,
        epoch: u32,
        k_notify: &[u8; 32],
    ) -> Result<(), RelayError> {
        let k = Zeroizing::new(k_push(k_notify));
        if let Some(d) = self.daemons.iter_mut().find(|d| d.daemon == daemon) {
            match epoch.cmp(&d.current.0) {
                std::cmp::Ordering::Greater => {
                    let old = std::mem::replace(&mut d.current, (epoch, k));
                    d.previous = Some(old);
                }
                std::cmp::Ordering::Equal => d.current = (epoch, k),
                std::cmp::Ordering::Less => {
                    // Only a newer (or the same) previous epoch replaces the
                    // one held; an older one is ignored.
                    if d.previous.as_ref().is_none_or(|(e, _)| epoch >= *e) {
                        d.previous = Some((epoch, k));
                    }
                }
            }
            return Ok(());
        }
        if self.daemons.len() >= MAX_DAEMONS {
            return Err(RelayError::Invalid("push keys (at most 64 daemons)"));
        }
        self.daemons.push(DaemonKeys {
            daemon,
            current: (epoch, k),
            previous: None,
        });
        Ok(())
    }

    /// Forgets a daemon's keys (unpaired).
    pub fn remove(&mut self, daemon: &KeyId) -> bool {
        let n = self.daemons.len();
        self.daemons.retain(|d| d.daemon != *daemon);
        self.daemons.len() != n
    }

    /// How many keys a payload is tried with (at most
    /// [`MAX_TRIAL_KEYS`]).
    #[must_use]
    pub fn key_count(&self) -> usize {
        self.daemons
            .iter()
            .map(|d| 1 + usize::from(d.previous.is_some()))
            .sum()
    }

    /// Opens a sealed payload for this device's `push_id` at `now_ms`:
    /// tries each held key (current, then previous epoch, per daemon) and
    /// accepts the payload unless its event id was seen in the last day,
    /// it is older than [`MAX_AGE_MS`] or dated more than
    /// [`MAX_FUTURE_MS`] ahead. `None` drops it silently.
    pub fn receive(&mut self, push_id: &[u8; 16], sealed: &[u8], now_ms: u64) -> Option<Received> {
        let mut keys: Zeroizing<Vec<[u8; 32]>> =
            Zeroizing::new(Vec::with_capacity(self.key_count()));
        let mut who: Vec<(KeyId, u32)> = Vec::with_capacity(self.key_count());
        for d in &self.daemons {
            keys.push(*d.current.1);
            who.push((d.daemon, d.current.0));
            if let Some((e, k)) = &d.previous {
                keys.push(**k);
                who.push((d.daemon, *e));
            }
        }
        let (i, payload) = open_push_indexed(&keys, push_id, sealed)?;
        self.expire(now_ms);
        if payload.at_ms.saturating_add(MAX_AGE_MS) < now_ms
            || payload.at_ms > now_ms.saturating_add(MAX_FUTURE_MS)
            || self.seen.contains(&payload.id)
        {
            return None;
        }
        if self.order.len() >= MAX_SEEN
            && let Some((_, old)) = self.order.pop_front()
        {
            self.seen.remove(&old);
        }
        self.seen.insert(payload.id.clone());
        self.order.push_back((payload.at_ms, payload.id.clone()));
        let (daemon, epoch) = who[i];
        Some(Received {
            daemon,
            epoch,
            payload,
        })
    }

    /// Forgets event ids whose events are past the age limit (they would
    /// be dropped by age anyway).
    fn expire(&mut self, now_ms: u64) {
        let cutoff = now_ms.saturating_sub(MAX_AGE_MS);
        self.order.retain(|(at, id)| {
            let keep = *at >= cutoff;
            if !keep {
                self.seen.remove(id);
            }
            keep
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "01KAB3CDEFGHJKMNPQRSTVWXYZ";

    fn payload() -> PushPayload {
        PushPayload::new(
            ID,
            "command.finished",
            "build",
            "make finished",
            1_800_000_000_000,
        )
        .unwrap()
    }

    #[test]
    fn k_push_and_k_collapse_are_distinct_functions_of_k_notify() {
        assert_eq!(k_push(&[1; 32]), k_push(&[1; 32]));
        assert_ne!(k_push(&[1; 32]), k_push(&[2; 32]));
        assert_ne!(k_push(&[1; 32]), [1; 32]);
        assert_ne!(k_push(&[1; 32]), k_collapse(&[1; 32]));
        let c = collapse_id(&[1; 32], "s1");
        assert_eq!(c, collapse_id(&[1; 32], "s1"));
        assert_ne!(c, collapse_id(&[1; 32], "s2"));
        assert_ne!(c, collapse_id(&[2; 32], "s1"));
        assert_eq!(
            c[..],
            hmac_sha256(&k_collapse(&[1; 32]), b"s1")[..16],
            "collapse id under K_collapse"
        );
        assert_ne!(c[..], hmac_sha256(&k_push(&[1; 32]), b"s1")[..16]);
    }

    #[test]
    fn caps_are_enforced_by_the_type() {
        let p = PushPayload::new(ID, "bell", &"s".repeat(100), &"é".repeat(100), 0).unwrap();
        assert_eq!(p.session.len(), 64);
        assert_eq!(p.title.len(), 80);
        let p = PushPayload::new(ID, "bell", "a\u{1b}[31m\u{202e}b", "t\n", 0).unwrap();
        assert_eq!((p.session.as_str(), p.title.as_str()), ("a[31mb", "t"));
        for bad_id in [
            "",
            "01KAB3CDEFGHJKMNPQRSTVWXY",
            "81KAB3CDEFGHJKMNPQRSTVWXYZ",
            "01kab3cdefghjkmnpqrstvwxyz",
            "01KAB3CDEFGHJKMNPQRSTVWXYI",
        ] {
            assert!(
                PushPayload::new(bad_id, "bell", "", "", 0).is_err(),
                "{bad_id}"
            );
        }
        for bad_kind in ["", "a b", "a\"b", &"k".repeat(65)] {
            assert!(
                PushPayload::new(ID, bad_kind, "", "", 0).is_err(),
                "{bad_kind}"
            );
        }
        let mut p = payload();
        p.title = "x".repeat(81);
        assert!(seal_push(&[0; 32], &[0; 16], &p).is_err());
        p.title = "a\u{7}".into();
        assert!(seal_push(&[0; 32], &[0; 16], &p).is_err());
        // The largest payload still fits 512 bytes.
        let big = PushPayload::new(
            ID,
            &"k".repeat(64),
            &"\"".repeat(64),
            &"\"".repeat(80),
            u64::MAX,
        )
        .unwrap();
        assert!(big.to_json().unwrap().len() <= MAX_PLAINTEXT);
        assert!(seal_push(&[0; 32], &[0; 16], &big).unwrap().len() <= MAX_SEALED);
    }

    #[test]
    fn seal_and_open_bound_to_key_and_push_id() {
        let k = k_push(&[7; 32]);
        let s = seal_push(&k, &[1; 16], &payload()).unwrap();
        assert_eq!(open_push(&[k], &[1; 16], &s), Some(payload()));
        assert_eq!(open_push(&[k], &[2; 16], &s), None);
        assert_eq!(
            open_push(&[[7; 32]], &[1; 16], &s),
            None,
            "K_notify is not K_push"
        );
        let mut t = s.clone();
        *t.last_mut().unwrap() ^= 1;
        assert_eq!(open_push(&[k], &[1; 16], &t), None);
        assert_eq!(open_push_indexed(&[[0; 32], k], &[1; 16], &s).unwrap().0, 1);
    }

    #[test]
    fn plaintext_layout_and_strict_parse() {
        let j = payload().to_json().unwrap();
        assert_eq!(
            std::str::from_utf8(&j).unwrap(),
            r#"{"v":1,"id":"01KAB3CDEFGHJKMNPQRSTVWXYZ","kind":"command.finished","session":"build","title":"make finished","at":1800000000000}"#
        );
        let later = br#"{"v":1,"id":"01KAB3CDEFGHJKMNPQRSTVWXYZ","kind":"bell","session":"","title":"","at":5,"new":"x"}"#;
        assert!(PushPayload::from_json(later).is_ok());
        for bad in [
            &br#"{"v":2,"id":"01KAB3CDEFGHJKMNPQRSTVWXYZ","kind":"bell","session":"","title":"","at":5}"#[..],
            br#"{"v":1,"id":"01KAB3CDEFGHJKMNPQRSTVWXYZ","kind":"bell","session":"","title":"","at":-5}"#,
            br#"{"v":1,"id":"01KAB3CDEFGHJKMNPQRSTVWXYZ","kind":"bell","session":"","title":"","at":5,"at":6}"#,
            br#"{"v":1,"id":"01KAB3CDEFGHJKMNPQRSTVWXYZ","kind":"bell","session":"","title":{},"at":5}"#,
            br#"{"v":1,"id":"01KAB3CDEFGHJKMNPQRSTVWXYZ","kind":"bell","session":"\u0007","title":"","at":5}"#,
            br#"{"v":1,"id":"01KAB3CDEFGHJKMNPQRSTVWXYZ","kind":"bell","session":"","at":5}"#,
        ] {
            assert!(PushPayload::from_json(bad).is_err(), "{}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn deliveries_are_classified() {
        let s = seal_push(&[3; 32], &[0; 16], &payload()).unwrap();
        assert_eq!(
            PushDelivery::parse(&s),
            Some(PushDelivery::Payload(s.clone()))
        );
        let n = format!(
            r#"{{"v":1,"notice":"{}","handle":"0123456789abcdef0123456789abcdef"}}"#,
            crate::encoding::b64_encode(&[1; 40])
        );
        assert!(matches!(
            PushDelivery::parse(n.as_bytes()),
            Some(PushDelivery::Notice { .. })
        ));
        for bad in [&b""[..], b"\x02abc", br#"{"v":1}"#, b"[1]", &[1; 700]] {
            assert_eq!(PushDelivery::parse(bad), None);
        }
    }
}
