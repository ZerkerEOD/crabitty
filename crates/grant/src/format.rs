//! The grant token of 9.2 (`crates/grant/WIRE.md`, shared fixtures in
//! `tests/fixtures/`): parsing for clients, signature verification for
//! fixtures and self-tests only. Stub (WP-GRANTC).

use crate::{Grant, GrantError};

/// The largest grant token (9.2).
pub(crate) const MAX_GRANT: usize = 2048;

pub(crate) fn parse(s: &str) -> Result<Grant, GrantError> {
    if s.len() > MAX_GRANT {
        return Err(GrantError::Invalid("grant (over 2 048 bytes)"));
    }
    Err(GrantError::NotBuilt)
}
