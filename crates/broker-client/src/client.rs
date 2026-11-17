//! The device side (spec 8.4): the outer connection and the ticketed
//! upgrade to `/v1/r/<routing id>`. Stub (WP-BROKERC).

use std::time::Instant;

use hermitty_ws::WsStream;

use crate::{AddressPolicy, BrokerError, BrokerUrl, Ticket};

pub(crate) fn connect(
    _url: &BrokerUrl,
    _routing_id: [u8; 16],
    _ticket: &Ticket,
    _policy: &AddressPolicy,
    _deadline: Instant,
) -> Result<WsStream, BrokerError> {
    Err(BrokerError::NotBuilt)
}
