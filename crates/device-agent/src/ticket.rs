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
//! The decision and storage are the ones the desktop dialler uses
//! (`sessiond::dial::splice::renewal_due`, DIALREN in wave 2).

use hermitty_broker_client::{BrokerUrl, Ticket};
use hermitty_crypto::KeyId;
use hermitty_session_client::{ClientError, Connection, RequestError};
use hermitty_session_proto::msg::ErrorCode;

use crate::{AgentError, DeviceAgent, store};

/// Renew when less than this is left (Phase 6 spec 8.4: 6 hours).
pub(crate) const RENEW_BELOW_MS: u64 = 6 * 60 * 60 * 1000;
/// The longest a renewed ticket may run (the broker's 24 h + 60 s).
pub(crate) const TICKET_MAX_AHEAD_MS: u64 = 24 * 60 * 60 * 1000 + 60_000;

/// Whether the ticket `stored` is due for renewal at `now_ms`: missing,
/// unreadable, or less than [`RENEW_BELOW_MS`] left.
#[must_use]
pub(crate) fn renewal_due(stored: Option<&Ticket>, now_ms: u64) -> bool {
    match stored {
        Some(t) => t.exp_ms < now_ms.saturating_add(RENEW_BELOW_MS),
        None => true,
    }
}

pub(crate) fn renew_if_due(
    a: &DeviceAgent,
    daemon: &KeyId,
    conn: &mut Connection,
    now_ms: u64,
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
    if !renewal_due(store::ticket(&*a.keys, &current).as_ref(), now_ms) {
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
    if t.single_use() {
        return Err(bad("a single-use ticket"));
    }
    let signed = t.verify(&d.key) || d.next_key.as_ref().is_some_and(|n| t.verify(n));
    if !signed {
        return Err(bad("a ticket it did not sign"));
    }
    if t.exp_ms <= now_ms || t.exp_ms > now_ms.saturating_add(TICKET_MAX_AHEAD_MS) {
        return Err(bad("a ticket with an impossible expiry"));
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
        let id = hermitty_crypto::Identity::generate().unwrap();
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
