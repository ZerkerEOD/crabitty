//! The constants of spec 5.1 and 6.3. Complete (WP-0). These are technical
//! bounds of the protocol, equal for every instance, not supporter caps
//! (principle 4).

use std::time::Duration;

use rustls::{CipherSuite, NamedGroup, SignatureScheme};

/// The TLS profile of spec 5.1.
#[derive(Clone, Copy, Debug)]
pub struct TlsProfile;

impl TlsProfile {
    /// The cipher suites, in preference order (aws-lc-rs provider).
    pub const CIPHER_SUITES: [CipherSuite; 2] = [
        CipherSuite::TLS13_AES_256_GCM_SHA384,
        CipherSuite::TLS13_CHACHA20_POLY1305_SHA256,
    ];
    /// The only key exchange group (code point 0x11EC): both ends are ours,
    /// so there is no classical fallback to downgrade to.
    pub const GROUP: NamedGroup = NamedGroup::X25519MLKEM768;
    /// The only signature scheme.
    pub const SIGNATURE_SCHEME: SignatureScheme = SignatureScheme::ECDSA_NISTP256_SHA256;
    /// ALPN ([`hermitty_brand::TLS_ALPN`]).
    pub const ALPN: &'static str = hermitty_brand::TLS_ALPN;
    /// SNI, a constant ([`hermitty_brand::TLS_SNI`]).
    pub const SNI: &'static str = hermitty_brand::TLS_SNI;
    /// `max_early_data_size` (0-RTT off).
    pub const MAX_EARLY_DATA: u32 = 0;
    /// `send_tls13_tickets` (no tickets, no resumption).
    pub const TICKETS: usize = 0;
    /// The handshake deadline (5.1, 6.3).
    pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
    /// Rekey after this many bytes per direction (ADR 0113 6.4).
    pub const REKEY_BYTES: u64 = 1 << 30;
    /// Rekey after this long per direction.
    pub const REKEY_AFTER: Duration = Duration::from_secs(60 * 60);
    /// A connection closes after this long (the client reconnects and
    /// resumes).
    pub const MAX_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);
    /// Every exporter output is 32 bytes.
    pub const EXPORTER_LEN: usize = 32;
    /// A ClientHello over this closes before the handshake (6.3; an
    /// X25519MLKEM768 key share is about 1.2 KB).
    pub const CLIENT_HELLO_MAX: usize = 8 << 10;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_group_is_the_hybrid_code_point() {
        assert_eq!(u16::from(TlsProfile::GROUP), 0x11EC);
        assert_eq!(u16::from(TlsProfile::SIGNATURE_SCHEME), 0x0403);
    }
}
