//! Broker tickets and their renewal (mobile spec 7.4; Phase 6 spec 8.4,
//! owner question 45). The ticket from `Paired` and every `TicketIssued`
//! lives in the key store (`ticket-<daemon key id>`), never in a file or a
//! log. Renewal is due when no usable ticket is stored or less than 6 h
//! are left; it runs over a live connection to that daemon (direct or
//! brokered): `TicketRenew`, then the answer is checked (it parses, is
//! multi-use, is signed by the daemon's key, its expiry is ahead and at
//! most 24 h + 60 s ahead, its broker URL passes the policy) before the
//! ticket and the route (URL, and a new routing id when the daemon took
//! one) are stored.
//!
//! The decision, the bounds and the constants are the ones the desktop
//! dialler uses (`crabitty_broker_client::{renewal_due_within,
//! renewed_ticket_ok}`; `sessiond::dial::splice`).

use crabitty_broker_client::{BrokerUrl, Ticket, renewal_due_within, renewed_ticket_ok};
use crabitty_crypto::KeyId;
use crabitty_session_client::{ClientError, Connection, RequestError};
use crabitty_session_proto::msg::ErrorCode;

use crate::{AgentError, DeviceAgent, store};

pub use crabitty_broker_client::{RENEW_BELOW_MS, TICKET_MAX_AHEAD_MS};

/// The refusal of a renewal the daemon answered `Forbidden`: `TicketRenew`
/// is refused that way only to a key it does not know (not paired, or
/// revoked; its unpaired path, supporter-services 7.3), never to a paired
/// device for its role.
pub const NOT_PAIRED: &str = "this device is not paired with this host";

/// Whether the ticket `stored` is due for renewal at `now_ms`: missing,
/// unreadable, or less than [`RENEW_BELOW_MS`] left (the decision at a
/// connection; the scheduled job passes its own window to
/// [`DeviceAgent::renew_ticket_within`]).
#[must_use]
pub fn renewal_due(stored: Option<&Ticket>, now_ms: u64) -> bool {
    renewal_due_within(stored, now_ms, RENEW_BELOW_MS)
}

pub(crate) fn renew_if_due(
    a: &DeviceAgent,
    daemon: &KeyId,
    conn: &mut Connection,
    now_ms: u64,
    within_ms: u64,
) -> Result<bool, AgentError> {
    let d = a
        .known
        .lookup(daemon)
        .map_err(|e| AgentError::Storage(e.to_string()))?
        .ok_or_else(|| AgentError::Invalid("this host is not paired".into()))?;
    // Only a host with a hosted route has a ticket to keep.
    let Some((_, routing_id)) = d.broker.clone() else {
        return Ok(false);
    };
    let current = d.key.key_id();
    let stored = store::ticket(&*a.keys, &current);
    if !renewal_due_within(stored.as_ref(), now_ms, within_ms) {
        return Ok(false);
    }
    let issued = match conn.ticket_renew() {
        Ok(t) => t,
        // A daemon without a broker registration (any more): nothing to
        // renew now; the stored ticket stays as it is.
        Err(RequestError::Client(ClientError::Daemon {
            code: ErrorCode::Unsupported,
            ..
        })) => return Ok(false),
        Err(RequestError::Unsupported(_)) => {
            return Err(AgentError::Refused(
                "the connection does not offer device requests".into(),
            ));
        }
        Err(RequestError::Client(ClientError::Daemon {
            code: ErrorCode::Forbidden,
            ..
        })) => return Err(AgentError::Refused(NOT_PAIRED.into())),
        Err(RequestError::Client(ClientError::Daemon { .. })) => {
            return Err(AgentError::Refused(
                "the host did not renew the ticket".into(),
            ));
        }
        Err(_) => {
            return Err(AgentError::Unreachable(
                "the ticket renewal did not complete".into(),
            ));
        }
    };
    let bytes = issued.ticket.expose();
    let bad = |m: &str| AgentError::Refused(format!("the host answered {m}"));
    let t = Ticket::from_bytes(bytes).map_err(|_| bad("a malformed ticket"))?;
    let mut keys = vec![&d.key];
    keys.extend(d.next_key.as_ref());
    if !renewed_ticket_ok(&t, &keys, now_ms, stored.map(|s| s.exp_ms)) {
        return Err(bad(
            "a ticket that is single-use, not signed by it, or has an impossible expiry",
        ));
    }
    let url_ok = BrokerUrl::parse(
        &issued.broker_url,
        a.config.broker_policy.allow_plain_private,
    )
    .is_ok();
    if !url_ok {
        return Err(bad("a broker URL that is not allowed"));
    }
    // The route first (a ticket for another routing id is useless without
    // it), then the ticket.
    if t.routing_id != routing_id
        || d.broker
            .as_ref()
            .is_some_and(|(u, _)| *u != issued.broker_url)
    {
        match a
            .known
            .set_broker(&current, &issued.broker_url, t.routing_id)
        {
            Ok(true) => {}
            Ok(false) => return Err(AgentError::Invalid("this host is not paired".into())),
            Err(e) => return Err(AgentError::Storage(e.to_string())),
        }
    }
    store::put_ticket(&*a.keys, &current, bytes).map_err(AgentError::Platform)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(exp_ms: u64) -> Ticket {
        let id = crabitty_crypto::Identity::generate().unwrap();
        Ticket::sign(&id, 0, [1; 16], exp_ms).unwrap()
    }

    #[test]
    fn renewal_is_due_below_six_hours() {
        let now = 1_000_000_000_000;
        assert!(renewal_due(None, now));
        assert!(renewal_due(Some(&t(now)), now), "expired");
        assert!(renewal_due(Some(&t(now + RENEW_BELOW_MS - 1)), now));
        assert!(!renewal_due(Some(&t(now + RENEW_BELOW_MS)), now));
        assert!(!renewal_due(Some(&t(now + 7 * 3_600_000)), now));
        assert!(!renewal_due(Some(&t(u64::MAX)), u64::MAX - 1));
    }
}
