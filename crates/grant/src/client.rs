//! The grant service client (9.3): request and deny over the exchange
//! seam, the credential's `Authorization` copy wiped after use. Stub
//! (WP-GRANTC).

use hermitty_crypto::KeyId;
use hermitty_relay_client::Exchange;

use crate::{GrantError, GrantOutcome, ServiceUrl, Subject};

pub(crate) fn request_grants(
    _ex: &dyn Exchange,
    _url: &ServiceUrl,
    _subjects: &[Subject],
) -> Result<Vec<GrantOutcome>, GrantError> {
    Err(GrantError::NotBuilt)
}

pub(crate) fn deny(
    _ex: &dyn Exchange,
    _url: &ServiceUrl,
    _subs: &[KeyId],
) -> Result<(), GrantError> {
    Err(GrantError::NotBuilt)
}
