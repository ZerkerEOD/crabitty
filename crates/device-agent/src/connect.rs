//! `DeviceAgent::connect` (mobile spec 7.1 to 7.3): the routes of a
//! paired daemon in the order of the route preference, each step within
//! its budget, the pins of the known-daemons file, a "daemon key changed"
//! failure kept in the file (6.5), and a handshake that presented the
//! announced next key making it the only pin.
//!
//! Order (our choice, 7.3): the preferred route (the caller's, else the
//! one that worked last in this process) first, then the direct endpoints
//! in the order of the file, then the broker. Under `Auto` with a usable
//! hosted route, the direct endpoints' TCP connects share a 2 s budget;
//! otherwise each endpoint has `connect_step`. The broker's connect step
//! (DNS, TCP, outer TLS, upgrade) has at least [`BROKER_STEP`].

use std::time::{Duration, Instant};

use crabitty_broker_client::{BrokerUrl, Ticket};
use crabitty_crypto::{KeyId, PublicKey};
use crabitty_pairing::KnownDaemon;
use crabitty_session_tls::PinnedKeys;

use crate::dial::{self, DialError, Hop};
use crate::endpoint::{self, Endpoint};
use crate::known::KnownStore;
use crate::{AgentError, Connected, DeviceAgent, Route, RoutePref, store};

/// The shared budget of the direct TCP connects before the broker is
/// tried under `Auto` (7.3).
pub(crate) const AUTO_DIRECT_BUDGET: Duration = Duration::from_secs(2);
/// The broker's connect step at least (the desktop dialler's step).
pub(crate) const BROKER_STEP: Duration = Duration::from_secs(10);

/// One planned attempt.
enum Step {
    /// A direct endpoint, resolved when it is its turn.
    Direct(Endpoint),
    /// A remembered direct address.
    Addr(std::net::SocketAddr),
    /// The broker.
    Broker {
        url: BrokerUrl,
        routing_id: [u8; 16],
        ticket: Ticket,
    },
}

/// The hosted route of `d`: `Ok(Some(..))` usable, `Ok(None)` absent,
/// `Err(())` present but without a usable ticket (missing, expired, or for
/// another routing id).
fn hosted(
    a: &DeviceAgent,
    d: &KnownDaemon,
    now_ms: u64,
) -> Result<Option<(BrokerUrl, [u8; 16], Ticket)>, ()> {
    let Some((url, rid)) = &d.broker else {
        return Ok(None);
    };
    let Ok(url) = BrokerUrl::parse(url, a.config.broker_policy.allow_plain_private) else {
        return Ok(None);
    };
    match store::ticket(&*a.keys, &d.key.key_id()) {
        Some(t) if t.exp_ms > now_ms && t.routing_id == *rid && !t.single_use() => {
            Ok(Some((url, *rid, t)))
        }
        _ => Err(()),
    }
}

pub(crate) fn connect(
    a: &DeviceAgent,
    daemon: &KeyId,
    pref: RoutePref,
    prefer: Option<&Route>,
    deadline: Instant,
) -> Result<Connected, AgentError> {
    let d = a
        .known
        .lookup(daemon)
        .map_err(|e| AgentError::Storage(e.to_string()))?
        .ok_or_else(|| AgentError::Invalid("this host is not paired".into()))?;
    let current = d.key.key_id();
    // 6.5: refused until the user forgets and pairs again.
    if d.key_changed.is_some() {
        return Err(AgentError::KeyChanged);
    }
    // A phone never rotates its own key (1.3); an entry recording another
    // device key (a file from elsewhere) cannot be served by this signer.
    if d.device_key.is_some_and(|k| k != a.signer.key_id()) {
        return Err(AgentError::Refused(
            "the host knows this device by another key".into(),
        ));
    }
    let pins = KnownStore::pins_of(&d);
    let now_ms = a.now_ms();
    let hosted = hosted(a, &d, now_ms);
    let want_direct = pref != RoutePref::HostedOnly;
    let want_hosted = pref != RoutePref::DirectOnly;
    let directs: Vec<Endpoint> = if want_direct {
        d.endpoints
            .iter()
            .filter_map(|e| Endpoint::parse(e).ok())
            .collect()
    } else {
        Vec::new()
    };
    let broker = match (&hosted, want_hosted) {
        (Ok(Some(h)), true) => Some(h.clone()),
        _ => None,
    };
    // A hosted route without a usable ticket and nothing else to try.
    if broker.is_none() && directs.is_empty() {
        return Err(if want_hosted && hosted.is_err() {
            AgentError::Expired
        } else {
            AgentError::Unreachable("no route to this host under the route preference".into())
        });
    }

    let remembered = a.last_route(&current);
    let preferred = prefer.cloned().or(remembered);
    let mut steps: Vec<Step> = Vec::new();
    let mut broker_first = false;
    match &preferred {
        Some(Route::Broker { routing_id, .. })
            if broker.as_ref().is_some_and(|b| b.1 == *routing_id) =>
        {
            broker_first = true;
        }
        Some(Route::Direct(addr)) if !directs.is_empty() && endpoint::unicast(addr.ip()) => {
            steps.push(Step::Addr(*addr));
        }
        _ => {}
    }
    let take_broker = |steps: &mut Vec<Step>| {
        if let Some((url, routing_id, ticket)) = broker.clone() {
            steps.push(Step::Broker {
                url,
                routing_id,
                ticket,
            });
        }
    };
    if broker_first {
        take_broker(&mut steps);
    }
    for e in directs {
        // The remembered address is not dialled twice.
        if let (Endpoint::Addr(x), Some(Step::Addr(y))) = (&e, steps.first())
            && x == y
        {
            continue;
        }
        steps.push(Step::Direct(e));
    }
    if !broker_first {
        take_broker(&mut steps);
    }
    // Under `Auto` with a broker after the direct endpoints, their TCP
    // connects share the 2 s budget.
    let shared_budget = pref == RoutePref::Auto && !broker_first && broker.is_some();

    let mut last: Option<AgentError> = None;
    let mut direct_end: Option<Instant> = None;
    for step in steps {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let hops: Vec<Hop> = match step {
            Step::Broker {
                url,
                routing_id,
                ticket,
            } => vec![Hop::Broker {
                url,
                routing_id,
                ticket,
            }],
            Step::Addr(addr) => vec![Hop::Tcp(addr)],
            Step::Direct(e) => {
                let budget = direct_budget(a, shared_budget, &mut direct_end, now, deadline);
                match e.resolve(budget) {
                    Ok(addrs) => addrs.into_iter().map(Hop::Tcp).collect(),
                    Err(m) => {
                        last = Some(AgentError::Unreachable(m));
                        continue;
                    }
                }
            }
        };
        for hop in hops {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let step_end = match &hop {
                Hop::Broker { .. } => now + a.config.connect_step.max(BROKER_STEP),
                Hop::Tcp(_) => {
                    let b = direct_budget(a, shared_budget, &mut direct_end, now, deadline);
                    if b.is_zero() {
                        last.get_or_insert(AgentError::Unreachable(
                            "the direct endpoints did not answer in time".into(),
                        ));
                        continue;
                    }
                    now + b
                }
            };
            let device = a.signer.clone();
            match dial::connect(
                &hop,
                device,
                pins.clone(),
                &a.config.broker_policy,
                step_end,
                deadline,
            ) {
                Ok(tls) => return Ok(connected(a, &pins, tls, &hop)),
                Err(DialError::KeyChanged { presented }) => {
                    // Kept in the file: every later connect fails the same
                    // way until the user pairs again (6.5).
                    let _ = a.known.mark_key_changed(&current, Some(presented), now_ms);
                    return Err(AgentError::KeyChanged);
                }
                Err(DialError::TicketRefused) => {
                    last = Some(AgentError::Unreachable(
                        "the broker refused this device's ticket".into(),
                    ));
                }
                Err(DialError::Unreachable(m)) => last = Some(AgentError::Unreachable(m)),
            }
        }
    }
    Err(last.unwrap_or_else(|| AgentError::Unreachable("the connection timed out".into())))
}

/// The TCP budget of the next direct attempt: `connect_step`, within the
/// shared 2 s of `Auto` when it applies, within the deadline.
fn direct_budget(
    a: &DeviceAgent,
    shared: bool,
    direct_end: &mut Option<Instant>,
    now: Instant,
    deadline: Instant,
) -> Duration {
    let mut end = (now + a.config.connect_step).min(deadline);
    if shared {
        end = end.min(*direct_end.get_or_insert(now + AUTO_DIRECT_BUDGET));
    }
    end.saturating_duration_since(now)
}

/// The handshake worked: a presented next key becomes the only pin (its
/// ticket and `K_notify` move with it), the route is remembered.
fn connected(
    a: &DeviceAgent,
    pins: &PinnedKeys,
    tls: crabitty_session_tls::TlsTransport,
    hop: &Hop,
) -> Connected {
    let presented: PublicKey = tls.peer_key();
    if let PinnedKeys::Rotating { next, .. } = pins
        && *next == presented
        && let Ok(Some((old, epoch))) = a.known.promote(&presented)
    {
        store::rename(&*a.keys, &old, &presented.key_id(), epoch);
        a.forget_route(&old);
    }
    let route = match hop {
        Hop::Tcp(addr) => Route::Direct(*addr),
        Hop::Broker {
            url, routing_id, ..
        } => Route::Broker {
            url: url.clone(),
            routing_id: *routing_id,
        },
    };
    a.remember_route(presented.key_id(), route.clone());
    Connected {
        exporter: tls.exporter_handle(),
        daemon_key: presented,
        route,
        transport: Box::new(tls),
    }
}
