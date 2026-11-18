//! The broker ticket (spec 8.4). Complete (WP-0).
//!
//! `0x01 ‖ flags (bit 0 single-use) ‖ routing id (16) ‖ ticket id (16) ‖
//! expiry Unix ms (u64 BE) ‖ signature (64)`, 106 bytes, the signature by
//! the daemon identity over `PROTOCOL_CONTEXT ‖ " broker ticket v1" ‖ 0x00 ‖
//! the first 42 bytes`. No device identifier.

use hermitty_crypto::{CryptoError, KeySigner, PublicKey, context};

/// The ticket's length.
pub const TICKET_LEN: usize = 106;
/// The ticket format's version byte.
pub const TICKET_VERSION: u8 = 0x01;
/// Flag bit 0: the broker accepts the ticket once.
pub const FLAG_SINGLE_USE: u8 = 0x01;
/// The signed prefix's length.
const SIGNED_LEN: usize = 42;

/// A ticket: a bearer token (whoever holds it reaches the daemon's
/// pre-authentication path through the broker), so its `Debug` shows only
/// the flags and the expiry. Two tickets are the same ticket when their
/// ticket ids are: ECDSA signatures are malleable, so nothing deduplicates
/// by signature bytes.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Ticket {
    /// Flags ([`FLAG_SINGLE_USE`]).
    pub flags: u8,
    /// The daemon's routing id.
    pub routing_id: [u8; 16],
    /// A random id (the deny list's key).
    pub ticket_id: [u8; 16],
    /// Expiry, Unix milliseconds.
    pub exp_ms: u64,
    /// The daemon identity's fixed-form signature.
    pub sig: [u8; 64],
}

impl std::fmt::Debug for Ticket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ticket")
            .field("flags", &self.flags)
            .field("exp_ms", &self.exp_ms)
            .finish_non_exhaustive()
    }
}

impl Ticket {
    /// A new ticket with a random id, signed by the daemon identity `k`.
    pub fn sign(
        k: &dyn KeySigner,
        flags: u8,
        rid: [u8; 16],
        exp_ms: u64,
    ) -> Result<Self, CryptoError> {
        if flags & !FLAG_SINGLE_USE != 0 {
            return Err(CryptoError::Invalid("ticket flags"));
        }
        let mut t = Self {
            flags,
            routing_id: rid,
            ticket_id: hermitty_crypto::random()?,
            exp_ms,
            sig: [0; 64],
        };
        t.sig = k.sign(&t.signed_message())?;
        Ok(t)
    }

    fn head(&self) -> [u8; SIGNED_LEN] {
        let mut h = [0; SIGNED_LEN];
        h[0] = TICKET_VERSION;
        h[1] = self.flags;
        h[2..18].copy_from_slice(&self.routing_id);
        h[18..34].copy_from_slice(&self.ticket_id);
        h[34..42].copy_from_slice(&self.exp_ms.to_be_bytes());
        h
    }

    /// The bytes the daemon signs.
    #[must_use]
    pub fn signed_message(&self) -> Vec<u8> {
        let mut m = context::ctx(context::sig::BROKER_TICKET);
        m.push(0);
        m.extend_from_slice(&self.head());
        m
    }

    /// The 106-byte wire form.
    #[must_use]
    pub fn to_bytes(&self) -> [u8; TICKET_LEN] {
        let mut b = [0; TICKET_LEN];
        b[..SIGNED_LEN].copy_from_slice(&self.head());
        b[SIGNED_LEN..].copy_from_slice(&self.sig);
        b
    }

    /// Parses the wire form: exactly 106 bytes, version 1, no flag but
    /// bit 0. The signature is not checked here ([`Ticket::verify`]).
    pub fn from_bytes(b: &[u8]) -> Result<Self, String> {
        let b: &[u8; TICKET_LEN] = b
            .try_into()
            .map_err(|_| format!("a ticket is {TICKET_LEN} bytes"))?;
        if b[0] != TICKET_VERSION {
            return Err("unknown ticket version".into());
        }
        if b[1] & !FLAG_SINGLE_USE != 0 {
            return Err("unknown ticket flags".into());
        }
        let mut t = Self {
            flags: b[1],
            routing_id: [0; 16],
            ticket_id: [0; 16],
            exp_ms: 0,
            sig: [0; 64],
        };
        t.routing_id.copy_from_slice(&b[2..18]);
        t.ticket_id.copy_from_slice(&b[18..34]);
        let mut exp = [0; 8];
        exp.copy_from_slice(&b[34..42]);
        t.exp_ms = u64::from_be_bytes(exp);
        t.sig.copy_from_slice(&b[SIGNED_LEN..]);
        Ok(t)
    }

    /// The header and URI form: canonical base64url without padding (142
    /// characters).
    #[must_use]
    pub fn to_base64(&self) -> String {
        crate::control::b64(&self.to_bytes())
    }

    /// Parses the header and URI form (canonical base64url without
    /// padding, the length checked before decoding).
    pub fn from_base64(s: &str) -> Result<Self, String> {
        let b: [u8; TICKET_LEN] = crate::control::unb64(s).map_err(str::to_owned)?;
        Self::from_bytes(&b)
    }

    /// Whether single-use (flag bit 0).
    #[must_use]
    pub fn single_use(&self) -> bool {
        self.flags & FLAG_SINGLE_USE != 0
    }

    /// Whether the signature is the daemon key's (expiry, routing id and
    /// the deny list are the caller's checks).
    #[must_use]
    pub fn verify(&self, daemon: &PublicKey) -> bool {
        hermitty_crypto::verify(daemon, &self.signed_message(), &self.sig)
    }
}

/// Renewal is due when less than this is left (spec 8.4: 6 hours; mobile
/// spec 7.4). The one definition the desktop dialler and the device agent
/// share.
pub const RENEW_BELOW_MS: u64 = 6 * 60 * 60 * 1000;
/// The longest a renewed ticket may run ahead (the broker's 24 h + 60 s).
pub const TICKET_MAX_AHEAD_MS: u64 = 24 * 60 * 60 * 1000 + 60_000;

/// Whether the ticket `stored` is due for renewal at `now_ms` when tickets
/// expiring within `within_ms` are renewed: missing, or less than
/// `within_ms` left ([`RENEW_BELOW_MS`] at a connection; the phone's
/// scheduled job uses a wider window, mobile spec 7.4).
#[must_use]
pub fn renewal_due_within(stored: Option<&Ticket>, now_ms: u64, within_ms: u64) -> bool {
    match stored {
        Some(t) => t.exp_ms < now_ms.saturating_add(within_ms),
        None => true,
    }
}

/// The bounds a renewed ticket must meet before it replaces the stored one
/// (spec 8.4, mobile spec 7.4): multi-use, signed by one of `keys` (the
/// pinned daemon key, and during a rotation its announced next key), an
/// expiry after `now_ms` and at most [`TICKET_MAX_AHEAD_MS`] ahead, and
/// later than the stored ticket's (`stored_exp_ms`). Routing id and broker
/// URL are the caller's checks.
#[must_use]
pub fn renewed_ticket_ok(
    t: &Ticket,
    keys: &[&PublicKey],
    now_ms: u64,
    stored_exp_ms: Option<u64>,
) -> bool {
    !t.single_use()
        && keys.iter().any(|k| t.verify(k))
        && t.exp_ms > now_ms
        && t.exp_ms <= now_ms.saturating_add(TICKET_MAX_AHEAD_MS)
        && stored_exp_ms.is_none_or(|s| t.exp_ms > s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hermitty_crypto::Identity;

    #[test]
    fn renewal_window_and_renewed_bounds() {
        let now = 1_000_000_000_000;
        let id = Identity::generate().unwrap();
        let t = |flags: u8, exp: u64| Ticket::sign(&id, flags, [1; 16], exp).unwrap();
        assert!(renewal_due_within(None, now, RENEW_BELOW_MS));
        assert!(renewal_due_within(
            Some(&t(0, now + RENEW_BELOW_MS - 1)),
            now,
            RENEW_BELOW_MS
        ));
        assert!(!renewal_due_within(
            Some(&t(0, now + RENEW_BELOW_MS)),
            now,
            RENEW_BELOW_MS
        ));
        let twelve = 12 * 60 * 60 * 1000;
        assert!(renewal_due_within(
            Some(&t(0, now + twelve - 1)),
            now,
            twelve
        ));
        assert!(!renewal_due_within(
            Some(&t(0, u64::MAX)),
            u64::MAX - 1,
            twelve
        ));
        let k = id.public();
        let other = Identity::generate().unwrap().public();
        let good = t(0, now + 24 * 60 * 60 * 1000);
        assert!(renewed_ticket_ok(&good, &[&k], now, None));
        assert!(renewed_ticket_ok(&good, &[&other, &k], now, Some(now + 1)));
        assert!(!renewed_ticket_ok(&good, &[&other], now, None), "unsigned");
        assert!(!renewed_ticket_ok(
            &t(FLAG_SINGLE_USE, now + 1000),
            &[&k],
            now,
            None
        ));
        assert!(
            !renewed_ticket_ok(&t(0, now), &[&k], now, None),
            "not ahead"
        );
        assert!(!renewed_ticket_ok(
            &t(0, now + TICKET_MAX_AHEAD_MS + 1),
            &[&k],
            now,
            None
        ));
        assert!(renewed_ticket_ok(
            &t(0, now + TICKET_MAX_AHEAD_MS),
            &[&k],
            now,
            None
        ));
        assert!(
            !renewed_ticket_ok(&good, &[&k], now, Some(good.exp_ms)),
            "not later than the stored one"
        );
    }

    #[test]
    fn sign_round_trip_verify_and_tamper() {
        let id = Identity::generate().unwrap();
        let t = Ticket::sign(&id, FLAG_SINGLE_USE, [7; 16], 1_763_300_000_000).unwrap();
        let b = t.to_bytes();
        assert_eq!(b.len(), TICKET_LEN);
        assert_eq!(b[0], 1);
        assert_eq!(b[1], 1);
        assert_eq!(&b[2..18], &[7; 16]);
        assert_eq!(&b[34..42], &1_763_300_000_000u64.to_be_bytes());
        let back = Ticket::from_bytes(&b).unwrap();
        assert_eq!(back, t);
        assert!(back.verify(&id.public()));
        let other = Identity::generate().unwrap();
        assert!(!back.verify(&other.public()));
        for i in 0..TICKET_LEN {
            let mut m = b;
            m[i] ^= 1;
            match Ticket::from_bytes(&m) {
                Ok(t) => assert!(!t.verify(&id.public()), "byte {i}"),
                Err(_) => assert!(i < 2, "byte {i}"),
            }
        }
        assert!(Ticket::from_bytes(&b[..105]).is_err());
        assert!(Ticket::sign(&id, 2, [0; 16], 0).is_err());
    }

    #[test]
    fn base64_form_and_redacted_debug() {
        let id = Identity::generate().unwrap();
        let t = Ticket::sign(&id, 0, [7; 16], 5).unwrap();
        let s = t.to_base64();
        assert_eq!(s.len(), 142);
        assert_eq!(Ticket::from_base64(&s), Ok(t));
        assert!(Ticket::from_base64(&format!("{s}A")).is_err());
        assert!(Ticket::from_base64(&s[..141]).is_err());
        let d = format!("{t:?}");
        assert!(!d.contains("sig") && !d.contains("ticket_id"), "{d}");
        assert!(!t.single_use());
    }

    #[test]
    fn the_signed_message_has_the_context_prefix() {
        let t = Ticket {
            flags: 0,
            routing_id: [1; 16],
            ticket_id: [2; 16],
            exp_ms: 3,
            sig: [0; 64],
        };
        let m = t.signed_message();
        let ctx = context::ctx(context::sig::BROKER_TICKET);
        assert_eq!(&m[..ctx.len()], ctx.as_slice());
        assert_eq!(m[ctx.len()], 0);
        assert_eq!(m.len(), ctx.len() + 1 + 42);
    }
}
