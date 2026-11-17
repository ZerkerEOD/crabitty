//! The short code (spec 7.6) and the sync recovery code (11.3), both in
//! Crockford Base32 with a mod-37 check symbol (`base32`).
//!
//! - Short code: `inv_id[0..4] ‖ secret (16)`, 20 bytes = 160 bits = 32
//!   symbols, plus the check symbol: 33 symbols, written
//!   `XXXXX-XXXXX-XXXXX-XXXXX-XXXXX-XXXXX-XXX`.
//! - Recovery code: `ns (16) ‖ epoch (u32 BE) ‖ K_sync (32)`, 52 bytes =
//!   416 bits = 84 symbols (4 zero pad bits), plus the check symbol: 85
//!   symbols in 17 groups of five.

use hermitty_crypto::zeroize::Zeroizing;

use crate::PairError;
use crate::base32;

/// `(ns, epoch, K_sync)` as the recovery code carries them (11.3).
pub type SyncKeyParts = ([u8; 16], u32, Zeroizing<[u8; 32]>);

/// Symbols in a short code, check symbol included (7.6).
pub const SHORT_CODE_SYMBOLS: usize = base32::symbols_for(20) + 1;
/// Symbols in a recovery code, check symbol included (11.3).
pub const RECOVERY_SYMBOLS: usize = base32::symbols_for(52) + 1;

/// Longest typed short code accepted (33 symbols with generous hyphens).
const SHORT_INPUT_MAX: usize = 80;
/// Longest typed recovery code accepted.
const RECOVERY_INPUT_MAX: usize = 200;

/// The short code of `inv_prefix` and `secret16` (7.6). It carries the
/// secret: shown or typed only, never logged.
#[must_use]
pub fn short_code_encode(inv_prefix: [u8; 4], secret16: &[u8; 16]) -> String {
    let mut b = Zeroizing::new([0u8; 20]);
    b[..4].copy_from_slice(&inv_prefix);
    b[4..].copy_from_slice(secret16);
    // The interface returns a plain `String`; the caller owns its wiping.
    base32::encode(&*b).as_str().to_owned()
}

/// Decodes a typed short code: case-insensitive, `I`/`L` read as `1`, `O`
/// as `0`, hyphens ignored, exactly 33 symbols, the check symbol verified.
/// Returns `inv_id`'s first 4 bytes and the 16-byte secret.
pub fn short_code_decode(s: &str) -> Result<([u8; 4], [u8; 16]), PairError> {
    let b = base32::decode(s, 20, SHORT_INPUT_MAX)?;
    let mut inv = [0; 4];
    inv.copy_from_slice(&b[..4]);
    let mut secret = [0; 16];
    secret.copy_from_slice(&b[4..]);
    Ok((inv, secret))
}

/// The recovery code of 11.3 (`ns`, epoch, `K_sync`). It carries
/// `K_sync`: printed once, never logged.
#[must_use]
pub fn recovery_code_encode(ns: &[u8; 16], epoch: u32, k_sync: &[u8; 32]) -> Zeroizing<String> {
    let mut b = Zeroizing::new([0u8; 52]);
    b[..16].copy_from_slice(ns);
    b[16..20].copy_from_slice(&epoch.to_be_bytes());
    b[20..].copy_from_slice(k_sync);
    base32::encode(&*b)
}

/// Decodes a typed recovery code (the rules of [`short_code_decode`],
/// 85 symbols): `(ns, epoch, K_sync)`.
pub fn recovery_code_decode(s: &str) -> Result<SyncKeyParts, PairError> {
    let b = base32::decode(s, 52, RECOVERY_INPUT_MAX)?;
    let mut ns = [0; 16];
    ns.copy_from_slice(&b[..16]);
    let epoch = u32::from_be_bytes([b[16], b[17], b[18], b[19]]);
    let mut k = Zeroizing::new([0u8; 32]);
    k.copy_from_slice(&b[20..]);
    Ok((ns, epoch, k))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_code_shape() {
        assert_eq!(SHORT_CODE_SYMBOLS, 33);
        let c = short_code_encode([0xde, 0xad, 0xbe, 0xef], &[0x5a; 16]);
        assert_eq!(c.len(), 33 + 6);
        let groups: Vec<&str> = c.split('-').collect();
        assert_eq!(
            groups.iter().map(|g| g.len()).collect::<Vec<_>>(),
            [5, 5, 5, 5, 5, 5, 3]
        );
        assert_eq!(
            short_code_decode(&c).unwrap(),
            ([0xde, 0xad, 0xbe, 0xef], [0x5a; 16])
        );
        // Lower case, no hyphens, confusable letters.
        let typed = c.replace('-', "").to_ascii_lowercase();
        assert!(short_code_decode(&typed).is_ok());
        let o = c.replace('0', "o").replace('1', "l");
        assert!(short_code_decode(&o).is_ok());
    }

    #[test]
    fn short_code_refusals() {
        let c = short_code_encode([1, 2, 3, 4], &[9; 16]);
        assert!(short_code_decode("").is_err());
        assert!(short_code_decode(&c[..c.len() - 1]).is_err());
        assert!(short_code_decode(&format!("{c}0")).is_err());
        assert!(short_code_decode(&format!(" {c}")).is_err());
        assert!(short_code_decode(&"-".repeat(81)).is_err());
        // Every single-symbol substitution is caught by the check symbol
        // (mod 37 is prime and larger than the alphabet).
        let flat = c.replace('-', "");
        for i in 0..flat.len() - 1 {
            for sub in b"0123456789ABCDEFGHJKMNPQRSTVWXYZ" {
                let mut b = flat.clone().into_bytes();
                if b[i] == *sub {
                    continue;
                }
                b[i] = *sub;
                let s = String::from_utf8(b).unwrap();
                assert!(short_code_decode(&s).is_err(), "{i} {sub}");
            }
        }
        // Adjacent transpositions of different symbols too.
        for i in 0..flat.len() - 2 {
            let mut b = flat.clone().into_bytes();
            if b[i] == b[i + 1] {
                continue;
            }
            b.swap(i, i + 1);
            let s = String::from_utf8(b).unwrap();
            assert!(short_code_decode(&s).is_err(), "swap {i}");
        }
    }

    #[test]
    fn recovery_code_round_trip() {
        assert_eq!(RECOVERY_SYMBOLS, 85);
        let c = recovery_code_encode(&[7; 16], 3, &[0xa5; 32]);
        assert_eq!(c.split('-').count(), 17);
        let (ns, epoch, k) = recovery_code_decode(&c).unwrap();
        assert_eq!((ns, epoch, *k), ([7; 16], 3, [0xa5; 32]));
        assert!(recovery_code_decode(&c[..c.len() - 2]).is_err());
        let sc = short_code_encode([1; 4], &[2; 16]);
        assert!(recovery_code_decode(&sc).is_err());
        assert!(short_code_decode(&c).is_err());
    }
}
