//! The short code (spec 7.6): `inv_id`'s first 4 bytes and a 128-bit
//! secret in Crockford Base32 with a mod-37 check symbol, implemented from
//! Crockford's published description. Stub (WP-PAIRF).
//!
//! Note for WP-PAIRF: 4 + 16 bytes are 160 bits, 32 Base32 symbols, plus
//! the check symbol: 33 symbols, not the 28 that spec 7.6's pattern
//! `XXXXX-XXXXX-XXXXX-XXXXX-XXXXX-XXX` shows (27 data symbols carry 135
//! bits). The orchestrator settles the grouping before this is built.

use crate::PairError;

/// The short code of `inv_prefix` and `secret16`. Stub: empty until
/// WP-PAIRF builds it (an empty code never decodes).
#[must_use]
pub fn short_code_encode(inv_prefix: [u8; 4], secret16: &[u8; 16]) -> String {
    let _ = (inv_prefix, secret16);
    String::new()
}

/// Decodes a typed short code (case-insensitive, `I`/`L` read as `1`, `O`
/// as `0`, hyphens ignored, the check symbol verified). Stub.
pub fn short_code_decode(s: &str) -> Result<([u8; 4], [u8; 16]), PairError> {
    let _ = s;
    Err(PairError::NotBuilt)
}
