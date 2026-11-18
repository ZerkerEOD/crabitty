//! Pairing (mobile spec 5.3; Phase 6 spec 7.2, 7.3, 7.5, 7.6, 7.9), the
//! port of `sessiond::dial::pair` without the local daemon: the phone
//! holds the TLS session and the device signer itself.
//!
//! - By URI: the daemon pinned by the URI's key id, the URI's endpoints
//!   (names resolved, 7.2) and its broker route with the invitation's
//!   ticket; `PairRequest` with the proof bound to this connection's
//!   exporter; `Paired`; with `j` and `join`, `JoinFetch` on the same
//!   connection (10).
//! - By short code: step 1 dials unpinned (`PinnedKeys::Learn`), sends
//!   nothing and returns the key id for the fingerprint comparison; step 2
//!   dials pinned to the confirmed key id and sends the short-form proof.
//!
//! After `Paired`: `K_notify(epoch)` from this connection's exporter and
//! the broker ticket go to the key store, the daemon to `daemons.json`
//! (`Exists` when another key is known at its endpoints or routing id,
//! checked before the proof is sent and again when writing). One pairing
//! at a time (`Limited`). The URI, the code, the proof, the ticket and
//! `K_notify` never reach an error text or `Debug`.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use hermitty_broker_client::{BrokerUrl, Ticket};
use hermitty_crypto::KeyId;
use hermitty_crypto::zeroize::Zeroizing;
use hermitty_pairing::{KnownDaemon, PairUri, Secret};
use hermitty_session_client::phase6::Secret as Fixed;
use hermitty_session_client::{
    ClientError, Connection, HelloOptions, PairArgs, RequestError, Timing,
};
use hermitty_session_proto::msg::{ClientKind, ErrorCode};
use hermitty_session_proto::{MIN_MAX_FRAME, features, text};
use hermitty_session_tls::{PinnedKeys, TlsTransport};
use hermitty_session_transport::{ShutdownHandle, Transport};

use crate::dial::{self, DialError, Hop};
use crate::endpoint::Endpoint;
use crate::{AgentError, DeviceAgent, JoinMaterial, PairOutcome, store};

/// The install id file in `<state>/device` (Phase 6 spec 4.1, 17).
pub(crate) const INSTALL_ID_FILE: &str = "install-id";

/// Releases the one-at-a-time flag.
struct Busy<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn busy(a: &DeviceAgent) -> Result<Busy<'_>, AgentError> {
    a.pairing
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .map_err(|_| AgentError::Limited)?;
    Ok(Busy(&a.pairing))
}

/// How the proof is made (7.3, 7.6).
enum Proof {
    Full {
        inv_id: [u8; 16],
        secret: Secret,
    },
    Short {
        prefix: [u8; 4],
        secret16: Zeroizing<[u8; 16]>,
    },
}

/// What a target parsed into.
struct Plan {
    /// Direct endpoints (resolved when dialled), then the broker.
    endpoints: Vec<Endpoint>,
    broker: Option<(BrokerUrl, Ticket)>,
    pins: PinnedKeys,
    proof: Proof,
    /// The texts and the route recorded in `daemons.json`.
    record_endpoints: Vec<String>,
    record_broker: Option<(String, [u8; 16])>,
    /// The URI's name, used when `Paired` names none.
    uri_name: String,
    /// `j` (10) when the caller asked to join.
    join: Option<Secret>,
}

fn short_code(code: &str) -> Result<([u8; 4], Zeroizing<[u8; 16]>), AgentError> {
    let (prefix, s16) = hermitty_pairing::short_code_decode(code.trim())
        .map_err(|_| AgentError::Invalid("a malformed short code".into()))?;
    Ok((prefix, Zeroizing::new(s16)))
}

fn address(endpoint: &str) -> Result<Endpoint, AgentError> {
    Endpoint::parse(endpoint).map_err(|m| AgentError::Invalid(m.into()))
}

fn uri_plan(a: &DeviceAgent, uri: &str, join: bool) -> Result<Plan, AgentError> {
    let u = PairUri::parse(uri.trim())
        .map_err(|_| AgentError::Invalid("a malformed pairing URI".into()))?;
    if u.expires_ms <= a.now_ms() {
        return Err(AgentError::Expired);
    }
    let mut endpoints = Vec::new();
    for e in &u.endpoints {
        endpoints.push(
            Endpoint::parse(e).map_err(|_| {
                AgentError::Invalid("a malformed endpoint in the pairing URI".into())
            })?,
        );
    }
    let mut broker = None;
    let mut record_broker = None;
    if let Some((url, ticket)) = &u.broker {
        let b =
            BrokerUrl::parse(url, a.config.broker_policy.allow_plain_private).map_err(|_| {
                AgentError::Invalid("the pairing URI's broker URL is not allowed".into())
            })?;
        record_broker = Some((url.clone(), ticket.routing_id));
        broker = Some((b, *ticket));
    }
    Ok(Plan {
        record_endpoints: endpoints.iter().map(Endpoint::text).collect(),
        endpoints,
        broker,
        pins: PinnedKeys::KeyId(u.daemon_key_id),
        proof: Proof::Full {
            inv_id: u.inv_id,
            secret: Secret::new(u.secret.as_bytes()),
        },
        record_broker,
        uri_name: text::sanitize(&u.daemon_name, text::HOST_LABEL_MAX),
        join: if join { u.join.clone() } else { None },
    })
}

fn short_plan(endpoint: &str, code: &str, expect: [u8; 16]) -> Result<Plan, AgentError> {
    let (prefix, secret16) = short_code(code)?;
    let e = address(endpoint)?;
    Ok(Plan {
        record_endpoints: vec![e.text()],
        endpoints: vec![e],
        broker: None,
        pins: PinnedKeys::KeyId(KeyId(expect)),
        proof: Proof::Short { prefix, secret16 },
        record_broker: None,
        uri_name: String::new(),
        join: None,
    })
}

/// Dials the plan's routes in order with `pins`; a key other than the
/// pinned one ends the attempt.
fn dial_plan(
    a: &DeviceAgent,
    endpoints: &[Endpoint],
    broker: Option<&(BrokerUrl, Ticket)>,
    pins: &PinnedKeys,
    deadline: Instant,
) -> Result<TlsTransport, AgentError> {
    let mut last = AgentError::Unreachable("no endpoint to dial".into());
    let mut hops: Vec<Result<Hop, String>> = Vec::new();
    for e in endpoints {
        let now = Instant::now();
        let budget = (now + a.config.connect_step)
            .min(deadline)
            .saturating_duration_since(now);
        match e.resolve(budget) {
            Ok(addrs) => hops.extend(addrs.into_iter().map(|x| Ok(Hop::Tcp(x)))),
            Err(m) => hops.push(Err(m)),
        }
    }
    if let Some((url, ticket)) = broker {
        hops.push(Ok(Hop::Broker {
            url: url.clone(),
            routing_id: ticket.routing_id,
            ticket: *ticket,
        }));
    }
    for hop in hops {
        let hop = match hop {
            Ok(h) => h,
            Err(m) => {
                last = AgentError::Unreachable(m);
                continue;
            }
        };
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let step = match hop {
            Hop::Tcp(_) => a.config.connect_step,
            Hop::Broker { .. } => a.config.connect_step.max(crate::connect::BROKER_STEP),
        };
        match dial::connect(
            &hop,
            a.signer.clone(),
            pins.clone(),
            &a.config.broker_policy,
            now + step,
            deadline,
        ) {
            Ok(t) => return Ok(t),
            Err(DialError::KeyChanged { .. }) => return Err(AgentError::KeyChanged),
            Err(DialError::TicketRefused) => {
                last = AgentError::Unreachable("the broker refused the invitation".into());
            }
            Err(DialError::Unreachable(m)) => last = AgentError::Unreachable(m),
        }
    }
    Err(last)
}

/// `pair_check` (5.3 item 3, Phase 6 7.6 step 1).
pub(crate) fn check(
    a: &DeviceAgent,
    endpoint: &str,
    code: &str,
    deadline: Instant,
) -> Result<[u8; 16], AgentError> {
    let _ = short_code(code)?;
    let e = address(endpoint)?;
    let _busy = busy(a)?;
    let tls = dial_plan(a, &[e], None, &PinnedKeys::Learn, deadline)?;
    let id = tls.peer_key().key_id();
    // Nothing is sent on a connection pinned by `Learn`.
    Transport::shutdown(&tls);
    Ok(id.0)
}

/// `pair_uri` (5.3 items 1, 2; 10).
pub(crate) fn by_uri(
    a: &DeviceAgent,
    uri: &str,
    join: bool,
    deadline: Instant,
) -> Result<PairOutcome, AgentError> {
    let plan = uri_plan(a, uri, join)?;
    let _busy = busy(a)?;
    run(a, plan, deadline)
}

/// `pair_short` (5.3 item 3, Phase 6 7.6 step 2).
pub(crate) fn by_short(
    a: &DeviceAgent,
    endpoint: &str,
    code: &str,
    expect: [u8; 16],
    deadline: Instant,
) -> Result<PairOutcome, AgentError> {
    let plan = short_plan(endpoint, code, expect)?;
    let _busy = busy(a)?;
    run(a, plan, deadline)
}

fn run(a: &DeviceAgent, plan: Plan, deadline: Instant) -> Result<PairOutcome, AgentError> {
    let tls = dial_plan(
        a,
        &plan.endpoints,
        plan.broker.as_ref(),
        &plan.pins,
        deadline,
    )?;
    let daemon = tls.peer_key();
    let id = daemon.key_id();
    let sd = tls.shutdown_handle();
    let close = |e: AgentError| {
        sd.shutdown();
        e
    };
    // Known under another key: nothing is sent (7.9 step 5).
    match a.known.conflicts(
        &daemon,
        &plan.record_endpoints,
        plan.record_broker.as_ref().map(|b| b.1),
    ) {
        Ok(false) => {}
        Ok(true) => return Err(close(AgentError::Exists)),
        Err(e) => return Err(close(AgentError::Storage(e.to_string()))),
    }
    let install_id = hermitty_grant::install_id(&a.device_dir().join(INSTALL_ID_FILE))
        .map_err(|e| close(install_id_error(&e)))?;
    let exporter = tls.exporter_handle();
    let pair_x = Zeroizing::new(
        tls.exporter(hermitty_crypto::context::exporter::PAIR, None)
            .map_err(|_| close(AgentError::Platform("the pairing exporter failed".into())))?,
    );
    let public = a.signer.public();
    let (inv_id, proof) = match &plan.proof {
        Proof::Full { inv_id, secret } => (
            *inv_id,
            hermitty_pairing::pair_proof(secret.as_bytes(), inv_id, &public, &pair_x),
        ),
        Proof::Short { prefix, secret16 } => (
            hermitty_pairing::short_inv_id(*prefix),
            hermitty_pairing::pair_proof_short(secret16, *prefix, &public, &pair_x),
        ),
    };
    let args = PairArgs {
        inv_id,
        name: text::sanitize(&a.config.device_name, text::NAME_MAX),
        platform: a.config.platform,
        install_id,
        proof: Fixed(proof),
    };
    let mut hello = HelloOptions::new(ClientKind::Mobile, env!("CARGO_PKG_VERSION"));
    hello.features = features::DEVICES
        | if plan.join.is_some() {
            features::SYNC
        } else {
            0
        };
    hello.max_frame = MIN_MAX_FRAME;
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(close(AgentError::Unreachable(
            "the pairing timed out".into(),
        )));
    }
    let timing = Timing {
        hello: left,
        request: left,
        ..Timing::default()
    };
    let watchdog = Watchdog::start(sd.clone(), left);
    let r = Connection::pair_over(Box::new(tls), hello, timing, &args);
    let (mut conn, paired) = match r {
        Ok(p) => p,
        Err(e) => {
            let fired = watchdog.finish();
            sd.shutdown();
            return Err(if fired {
                AgentError::Unreachable("the host did not answer in time".into())
            } else {
                pair_error(&e)
            });
        }
    };
    // `K_notify` (10.2) from this connection's own exporter, then the
    // ticket (7.4): both before anything else can fail.
    let k = Zeroizing::new(
        exporter
            .exporter(
                hermitty_crypto::context::exporter::NOTIFY,
                Some(&paired.notify_epoch.to_be_bytes()),
            )
            .map_err(|_| {
                close(AgentError::Platform(
                    "the notify key could not be derived".into(),
                ))
            })?,
    );
    store::put_k_notify(&*a.keys, &id, paired.notify_epoch, &k)
        .map_err(|m| close(AgentError::Platform(m)))?;
    if let Some(t) = &paired.ticket
        && Ticket::from_bytes(t.expose()).is_ok_and(|x| !x.single_use())
    {
        let _ = store::put_ticket(&*a.keys, &id, t.expose());
    }
    // 10: the wrap the showing device deposited; pairing stands whatever
    // happens to it.
    let join = match (&plan.join, &plan.proof) {
        (Some(j), Proof::Full { inv_id, .. }) => {
            conn.join_fetch(*inv_id).ok().map(|wrap| JoinMaterial {
                j: j.clone(),
                inv_id: *inv_id,
                wrap,
            })
        }
        _ => None,
    };
    watchdog.finish();
    drop(conn);
    sd.shutdown();
    let name = if paired.daemon_name.is_empty() {
        plan.uri_name.clone()
    } else {
        paired.daemon_name.clone()
    };
    let entry = KnownDaemon {
        key: daemon,
        next_key: None,
        name,
        endpoints: plan.record_endpoints,
        broker: plan.record_broker,
        role: paired.role,
        notify_epoch: paired.notify_epoch,
        key_changed: None,
        device_key: None,
    };
    match a.known.add(entry.clone()) {
        Ok(Ok(())) => {}
        Ok(Err(_)) => return Err(AgentError::Exists),
        Err(e) => {
            return Err(AgentError::Storage(format!(
                "paired, but the known-daemons file could not be written: {e}"
            )));
        }
    }
    a.forget_route(&id);
    Ok(PairOutcome {
        role: entry.role,
        daemon: entry,
        join,
    })
}

/// The install id could not be read or stored on this device: a local
/// storage failure, nothing the host said; the cause is kept.
fn install_id_error(e: &std::io::Error) -> AgentError {
    AgentError::Storage(format!(
        "this device could not keep its install id: {e}"
    ))
}

/// This crate's own text for a failed exchange (never the daemon's).
fn pair_error(e: &RequestError) -> AgentError {
    match e {
        RequestError::Client(ClientError::Daemon {
            code: ErrorCode::Forbidden,
            ..
        }) => AgentError::Refused("the host refused the pairing".into()),
        RequestError::Client(ClientError::Daemon {
            code: ErrorCode::Limited,
            ..
        }) => AgentError::Limited,
        RequestError::Client(ClientError::Daemon { .. }) => {
            AgentError::Refused("the host did not pair this device".into())
        }
        RequestError::Client(ClientError::Refused { .. }) => {
            AgentError::Refused("the host refused the connection".into())
        }
        RequestError::Client(ClientError::Timeout) => {
            AgentError::Unreachable("the host did not answer in time".into())
        }
        RequestError::Unsupported(_) => {
            AgentError::Refused("the host does not offer pairing".into())
        }
        _ => AgentError::Unreachable("the pairing connection failed".into()),
    }
}

/// Shuts the pairing connection down when the deadline passes.
struct Watchdog {
    cancel: mpsc::Sender<()>,
    fired: Arc<Mutex<bool>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Watchdog {
    fn start(sd: ShutdownHandle, limit: Duration) -> Self {
        let (cancel, rx) = mpsc::channel::<()>();
        let fired = Arc::new(Mutex::new(false));
        let f = Arc::clone(&fired);
        let thread = std::thread::Builder::new()
            .name("agent-pair-deadline".into())
            .spawn(move || {
                if let Err(mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(limit) {
                    *f.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = true;
                    sd.shutdown();
                }
            })
            .ok();
        Self {
            cancel,
            fired,
            thread,
        }
    }

    fn finish(mut self) -> bool {
        let _ = self.cancel.send(());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        *self
            .fired
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exchange_errors_are_our_own_words() {
        let daemon = |code| {
            RequestError::Client(ClientError::Daemon {
                code,
                message: "DAEMON TEXT".into(),
            })
        };
        for (e, want) in [
            (
                daemon(ErrorCode::Forbidden),
                AgentError::Refused("the host refused the pairing".into()),
            ),
            (daemon(ErrorCode::Limited), AgentError::Limited),
            (
                daemon(ErrorCode::Invalid),
                AgentError::Refused("the host did not pair this device".into()),
            ),
            (
                RequestError::Client(ClientError::Timeout),
                AgentError::Unreachable("the host did not answer in time".into()),
            ),
        ] {
            let got = pair_error(&e);
            assert_eq!(got, want);
            assert!(!got.to_string().contains("DAEMON"));
        }
    }

    #[test]
    fn an_install_id_failure_is_local_and_keeps_its_cause() {
        let e = std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "install id /data/x/install-id: Permission denied (os error 13)",
        );
        let got = install_id_error(&e);
        let AgentError::Storage(m) = &got else {
            panic!("not a storage error: {got:?}");
        };
        assert!(m.contains("this device"), "{m}");
        assert!(m.contains("Permission denied (os error 13)"), "{m}");
        assert!(!got.to_string().contains("refused"), "{got}");
    }

    #[test]
    fn short_codes_and_addresses_are_checked_before_dialling() {
        assert!(matches!(
            short_code("not a code"),
            Err(AgentError::Invalid(_))
        ));
        let code = hermitty_pairing::short_code_encode([1, 2, 3, 4], &[9; 16]);
        let (p, s) = short_code(&format!("  {code} ")).unwrap();
        assert_eq!((p, *s), ([1, 2, 3, 4], [9; 16]));
        assert!(matches!(address("nope"), Err(AgentError::Invalid(_))));
        let plan = short_plan("Box.lan:7443", &code, [5; 16]).unwrap();
        assert_eq!(plan.record_endpoints, vec!["box.lan:7443".to_owned()]);
        assert_eq!(plan.pins, PinnedKeys::KeyId(KeyId([5; 16])));
    }
}
