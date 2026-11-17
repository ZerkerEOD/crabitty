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

/// A ticket.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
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

    /// Whether the signature is the daemon key's (expiry, routing id and
    /// the deny list are the caller's checks).
    #[must_use]
    pub fn verify(&self, daemon: &PublicKey) -> bool {
        hermitty_crypto::verify(daemon, &self.signed_message(), &self.sig)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hermitty_crypto::Identity;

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
