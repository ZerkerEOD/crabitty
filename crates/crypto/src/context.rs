//! Context strings of Phase 6 (`docs/specs/supporter-services.md` 3.4,
//! 27.2.2): every signature, exporter, MAC, KDF and sealing context is
//! [`crabitty_brand::PROTOCOL_CONTEXT`], a space and a fixed suffix.
//! Complete (WP-0). The full list is compared with
//! `tests/fixtures/contexts.txt` (use and suffix per line; the prefix is
//! each repository's own brand constant, compared by the brand fixture),
//! which the Go services' `internal/brand` test reads too, so both
//! repositories agree byte for byte.

/// `PROTOCOL_CONTEXT ‖ " " ‖ suffix`.
#[must_use]
pub fn ctx(suffix: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(crabitty_brand::PROTOCOL_CONTEXT.len() + 1 + suffix.len());
    v.extend_from_slice(crabitty_brand::PROTOCOL_CONTEXT.as_bytes());
    v.push(b' ');
    v.extend_from_slice(suffix.as_bytes());
    v
}

/// TLS exporter labels (RFC 8446 7.5; spec 5.1).
pub mod exporter {
    /// The pairing proof (7.3).
    pub const PAIR: &str = "pair v1";
    /// `K_notify` per epoch (10.2).
    pub const NOTIFY: &str = "notify v1";
    /// The sync join request (11.3).
    pub const JOIN: &str = "join v1";
    /// Key rotation statements (7.7).
    pub const ROTATE: &str = "rotate v1";
}

/// Signature contexts.
pub mod sig {
    /// SSH bootstrap of the first device (7.4).
    pub const ENROLL_SSH: &str = "enroll ssh v1";
    /// Device key rotation (7.7).
    pub const ROTATE_DEVICE: &str = "rotate-device v1";
    /// Daemon key rotation (7.7).
    pub const ROTATE_DAEMON: &str = "rotate-daemon v1";
    /// Broker registration (8.3).
    pub const BROKER_REGISTER: &str = "broker register v1";
    /// Broker tickets (8.4).
    pub const BROKER_TICKET: &str = "broker ticket v1";
    /// Grants (Ed25519, services; 9.2). Equals
    /// [`crabitty_brand::GRANT_CONTEXT`] once prefixed.
    pub const GRANT: &str = "grant v1";
    /// Phase 5 signed relay requests (reused for sync requests, 11.4).
    pub const RELAY_REQUEST: &str = "relay request v1";
    /// Phase 5 relay enrolment (reused for grant enrolment, 10.1).
    pub const RELAY_ENROLL: &str = "relay enroll v1";
}

/// HMAC contexts.
pub mod mac {
    /// The pairing proof's prefix (7.3).
    pub const PAIR: &str = "pair v1";
    /// Sync blob names (11.1).
    pub const SYNC_NAME: &str = "sync name v1";
}

/// HKDF info strings.
pub mod kdf {
    /// Sync blob keys (11.1).
    pub const SYNC_BLOB: &str = "sync blob v1";
    /// The join wrap key (11.3).
    pub const SYNC_JOIN: &str = "sync join v1";
    /// `K_push` (10.3).
    pub const PUSH_KEY: &str = "push key v1";
    /// `K_collapse`, the key of push collapse ids (10.3).
    pub const PUSH_COLLAPSE: &str = "push collapse v1";
}

/// AEAD associated-data prefixes.
pub mod aad {
    /// Phase 5 sealed notices.
    pub const NOTICE: &str = "notice v1";
    /// Push payloads (10.3).
    pub const PUSH: &str = "push v1";
    /// Sync blobs (11.1).
    pub const SYNC: &str = "sync v1";
    /// The join wrap (11.3).
    pub const SYNC_JOIN: &str = "sync join v1";
}

/// Every context as `(use, suffix)`, in the order of spec 27.2.2.
pub const ALL: &[(&str, &str)] = &[
    ("exporter", exporter::PAIR),
    ("exporter", exporter::NOTIFY),
    ("exporter", exporter::JOIN),
    ("exporter", exporter::ROTATE),
    ("signature", sig::ENROLL_SSH),
    ("signature", sig::ROTATE_DEVICE),
    ("signature", sig::ROTATE_DAEMON),
    ("signature", sig::BROKER_REGISTER),
    ("signature", sig::BROKER_TICKET),
    ("signature", sig::GRANT),
    ("signature", sig::RELAY_REQUEST),
    ("signature", sig::RELAY_ENROLL),
    ("hmac", mac::PAIR),
    ("hmac", mac::SYNC_NAME),
    ("hkdf", kdf::SYNC_BLOB),
    ("hkdf", kdf::SYNC_JOIN),
    ("hkdf", kdf::PUSH_KEY),
    ("hkdf", kdf::PUSH_COLLAPSE),
    ("aad", aad::NOTICE),
    ("aad", aad::PUSH),
    ("aad", aad::SYNC),
    ("aad", aad::SYNC_JOIN),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_equals_the_shared_fixture() {
        let fixture = include_str!("../tests/fixtures/contexts.txt");
        let want: Vec<String> = fixture
            .lines()
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(str::to_owned)
            .collect();
        let got: Vec<String> = ALL.iter().map(|(use_, s)| format!("{use_}\t{s}")).collect();
        assert_eq!(got, want);
        for (_, s) in ALL {
            let c = ctx(s);
            assert_eq!(
                &c[..crabitty_brand::PROTOCOL_CONTEXT.len() + 1],
                format!("{} ", crabitty_brand::PROTOCOL_CONTEXT).as_bytes()
            );
        }
    }

    /// Domain separation (spec 3.4): within one use every suffix is
    /// distinct, and no suffix contains NUL, so `ctx(a) ‖ 0x00` is a
    /// prefix of `ctx(b) ‖ 0x00 ‖ …` only when `a == b`: every signed,
    /// MACed or sealed message names exactly one context. The same suffix
    /// in two uses is harmless only because the keys differ (the exporter
    /// label `pair v1` goes into TLS's exporter, the HMAC prefix `pair v1`
    /// is keyed by the invitation secret; HKDF info `sync join v1` keys
    /// the AEAD whose AAD starts with `sync join v1`); the list of such
    /// pairs is pinned so a new one is a deliberate decision.
    #[test]
    fn contexts_are_distinct_within_a_use_and_nul_free() {
        let mut seen = std::collections::BTreeSet::new();
        for (use_, s) in ALL {
            assert!(!s.is_empty() && s.is_ascii(), "{s:?}");
            assert!(!s.bytes().any(|b| b == 0 || b.is_ascii_control()), "{s:?}");
            assert!(seen.insert((*use_, *s)), "{use_} {s} twice");
        }
        let mut shared: Vec<(&str, &str, &str)> = Vec::new();
        for (i, (u1, s1)) in ALL.iter().enumerate() {
            for (u2, s2) in &ALL[i + 1..] {
                if s1 == s2 {
                    shared.push((s1, u1, u2));
                }
            }
        }
        assert_eq!(
            shared,
            [
                ("pair v1", "exporter", "hmac"),
                ("sync join v1", "hkdf", "aad"),
            ]
        );
    }

    /// Every message signed with an identity key starts with
    /// `PROTOCOL_CONTEXT`; a TLS 1.3 CertificateVerify input (RFC 8446
    /// 4.4.3), which the same key signs through `KeySigner` on the network
    /// paths, starts with 64 spaces. A context that does not start with a
    /// space can never make an application signature valid as a handshake
    /// signature or the reverse.
    #[test]
    fn signatures_cannot_collide_with_tls_certificate_verify() {
        let p = crabitty_brand::PROTOCOL_CONTEXT.as_bytes();
        assert!(!p.is_empty());
        assert_ne!(p[0], b' ');
        assert!(!p.contains(&0));
        for (_, s) in ALL {
            assert_ne!(ctx(s)[0], b' ');
        }
    }

    #[test]
    fn grant_context_is_the_brand_constant() {
        assert_eq!(ctx(sig::GRANT), crabitty_brand::GRANT_CONTEXT.as_bytes());
    }
}
