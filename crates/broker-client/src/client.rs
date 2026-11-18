//! The device side (spec 8.4): the outer connection and the ticketed
//! upgrade to `/v1/r/<routing id>`.

use std::time::{Duration, Instant};

use hermitty_ws::WsStream;

use crate::control::hex;
use crate::dial::{self, data_timeouts};
use crate::{AddressPolicy, BrokerError, BrokerUrl, Ticket};

/// A data socket's write timeout: the broker closes a peer that does not
/// take a message within 30 s (8.6), so waiting longer is pointless.
pub(crate) const DATA_WRITE_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) fn connect(
    url: &BrokerUrl,
    routing_id: [u8; 16],
    ticket: &Ticket,
    policy: &AddressPolicy,
    deadline: Instant,
) -> Result<WsStream, BrokerError> {
    if ticket.routing_id != routing_id {
        // The broker would answer the same 401; say why locally.
        return Err(BrokerError::Malformed(
            "the ticket is for another routing id",
        ));
    }
    let path = format!("/v1/r/{}", hex(&routing_id));
    let token = hermitty_crypto::zeroize::Zeroizing::new(ticket.to_base64());
    let o = dial::open(
        url,
        policy,
        &path,
        Some(("Ticket", token.as_str())),
        deadline,
        None,
    )?;
    data_timeouts(&o.sock, DATA_WRITE_TIMEOUT)?;
    Ok(o.ws)
}
