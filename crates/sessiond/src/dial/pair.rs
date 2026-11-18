//! `PairVia` (supporter-services 7.9; 7.3, 7.6, 13.2): this desktop's
//! local daemon pairs its device identity with a remote daemon. The URI
//! or short code arrives over the local socket only (the actor and
//! [`pair_via`] check the peer) and is never logged; the proof is computed
//! from the exporter of the local daemon's own TLS session; the caller
//! gets `PairedVia` or `PairViaCheck`, never a secret.
//!
//! Errors (7.9 step 5): malformed input, an expired invitation or a key
//! other than the expected one → `Invalid` (nothing sent to the daemon);
//! unreachable → `Failed`; the daemon refused the proof → `Forbidden`; the
//! daemon is already known with another key → `Exists`; no device identity
//! or key store → `Failed`; a second `PairVia` while one runs → `Limited`.

use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hermitty_crypto::zeroize::Zeroizing;
use hermitty_crypto::{KeyId, KeySigner, PublicKey};
use hermitty_pairing::{KnownDaemon, PairUri, Secret};
use hermitty_session_proto::msg::{ClientKind, ControlMsg, ErrorCode, PairTarget, Platform};
use hermitty_session_proto::{
    Decoder, Limits, MAX_MAX_FRAME, MIN_MAX_FRAME, Message, PROTO_VERSION, features, text,
};
use hermitty_session_tls::{PinnedKeys, TlsTransport};
use hermitty_session_transport::{PeerInfo, PeerKind, ShutdownHandle, Transport};

use super::connect::{self, ConnectError, Route};
use super::{DialOutcome, Inner, TargetKind, wire};

/// Messages skipped while waiting for the hello or `Paired`.
const SKIP_MAX: usize = 64;

/// Releases the one-at-a-time flag.
struct Busy<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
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
    routes: Vec<Route>,
    pins: PinnedKeys,
    proof: Proof,
    /// The endpoints and broker route recorded in the known-daemons file.
    endpoints: Vec<String>,
    broker: Option<(String, [u8; 16])>,
    /// The short form without a confirmed key: only learn the key.
    learn_only: bool,
    /// The URI's join secret `j` (11.3): fetch the wrap after `Paired`.
    join: Option<Zeroizing<[u8; 32]>>,
}

/// One failure: the answer's code and text, and the record's outcome.
pub(super) struct Fail(
    pub(super) ErrorCode,
    pub(super) String,
    pub(super) DialOutcome,
);

fn invalid(m: &str) -> Fail {
    Fail(ErrorCode::Invalid, m.into(), DialOutcome::Refused)
}

fn failed(m: &str) -> Fail {
    Fail(ErrorCode::Failed, m.into(), DialOutcome::PairFailed)
}

pub(super) fn pair_via(inner: &Inner, peer: &PeerInfo, c: ControlMsg) -> ControlMsg {
    let ControlMsg::PairVia {
        target,
        name,
        platform,
        expect_key_id,
    } = c
    else {
        return wire::error(ErrorCode::Invalid, "not a PairVia");
    };
    if peer.kind != PeerKind::Local {
        inner.log(peer, None, None, DialOutcome::Refused);
        return wire::error(ErrorCode::Forbidden, "PairVia is for local clients only");
    }
    if inner
        .pairing
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return wire::error(ErrorCode::Limited, "one pairing at a time");
    }
    let _busy = Busy(&inner.pairing);
    let kind = match &target {
        PairTarget::Uri { uri } if uri.contains("&b=") && !uri.contains("&e=") => {
            TargetKind::Broker
        }
        _ => TargetKind::Tls,
    };
    match run(inner, &target, &name, platform, expect_key_id) {
        Ok((answer, key)) => {
            let outcome = match answer {
                ControlMsg::PairedVia { .. } => DialOutcome::Paired,
                _ => DialOutcome::Dialed,
            };
            inner.log(peer, Some(kind), Some(key), outcome);
            answer
        }
        Err((Fail(code, msg, outcome), key)) => {
            inner.log(peer, Some(kind), key, outcome);
            wire::error(code, &msg)
        }
    }
}

type Answer = Result<(ControlMsg, KeyId), (Fail, Option<KeyId>)>;

fn plan(inner: &Inner, target: &PairTarget, expect: Option<[u8; 16]>) -> Result<Plan, Fail> {
    match target {
        PairTarget::Uri { uri } => {
            let u = PairUri::parse(uri.trim()).map_err(|_| invalid("a malformed pairing URI"))?;
            if u.expires_ms <= inner.now() {
                return Err(invalid("the invitation expired"));
            }
            if expect.is_some_and(|e| e != u.daemon_key_id.0) {
                return Err(invalid("a key other than the expected one"));
            }
            let mut routes = Vec::new();
            for e in &u.endpoints {
                let a = hermitty_session_transport::parse_endpoint(e)
                    .map_err(|_| invalid("a malformed endpoint in the pairing URI"))?;
                routes.push(Route::Tls(a));
            }
            let mut broker = None;
            if let Some((url, ticket)) = &u.broker {
                let b = inner
                    .broker_url(url)
                    .map_err(|_| invalid("the pairing URI's broker URL is not allowed"))?;
                broker = Some((url.clone(), ticket.routing_id));
                routes.push(Route::Broker {
                    url: b,
                    routing_id: ticket.routing_id,
                    ticket: *ticket,
                });
            }
            Ok(Plan {
                routes,
                pins: PinnedKeys::KeyId(u.daemon_key_id),
                proof: Proof::Full {
                    inv_id: u.inv_id,
                    secret: Secret::new(u.secret.as_bytes()),
                },
                endpoints: u.endpoints.clone(),
                broker,
                learn_only: false,
                join: u
                    .join
                    .as_ref()
                    .and_then(|j| <[u8; 32]>::try_from(j.as_bytes()).ok().map(Zeroizing::new)),
            })
        }
        PairTarget::ShortCode {
            endpoint,
            short_code,
        } => {
            let (prefix, s16) = hermitty_pairing::short_code_decode(short_code.trim())
                .map_err(|_| invalid("a malformed short code"))?;
            let a = hermitty_session_transport::parse_endpoint(endpoint.trim())
                .map_err(|_| invalid("a malformed address"))?;
            Ok(Plan {
                routes: vec![Route::Tls(a)],
                pins: expect.map_or(PinnedKeys::Learn, |e| PinnedKeys::KeyId(KeyId(e))),
                proof: Proof::Short {
                    prefix,
                    secret16: Zeroizing::new(s16),
                },
                endpoints: vec![hermitty_session_transport::format_endpoint(a)],
                broker: None,
                learn_only: expect.is_none(),
                join: None,
            })
        }
    }
}

fn run(
    inner: &Inner,
    target: &PairTarget,
    name: &str,
    platform: Platform,
    expect: Option<[u8; 16]>,
) -> Answer {
    let plan = plan(inner, target, expect).map_err(|f| (f, None))?;
    let Some(store) = inner.o.key_store.clone() else {
        return Err((failed("this daemon has no key store"), None));
    };
    let device = inner
        .signer()
        .map_err(|_| (failed("this daemon has no device identity"), None))?;
    let (mut tls, _route) = connect::connect_any(
        &plan.routes,
        &device,
        &plan.pins,
        &inner.o.broker_policy,
        inner.o.step,
    )
    .map_err(|e| match e {
        ConnectError::KeyChanged { presented, .. } => (
            Fail(
                ErrorCode::Invalid,
                "a key other than the expected one".into(),
                DialOutcome::KeyChanged,
            ),
            Some(presented),
        ),
        ConnectError::Unreachable(m) => (
            Fail(
                ErrorCode::Failed,
                format!("the daemon is unreachable: {m}"),
                DialOutcome::Unreachable,
            ),
            None,
        ),
    })?;
    let daemon = tls.peer_key();
    let id = daemon.key_id();
    if plan.learn_only {
        // 7.9 step 2: nothing is sent on a connection pinned by `Learn`.
        Transport::shutdown(&tls);
        return Ok((
            ControlMsg::PairViaCheck {
                daemon_key_id: id.0,
            },
            id,
        ));
    }
    let sd = tls.shutdown_handle();
    let close = |f: Fail| {
        sd.shutdown();
        (f, Some(id))
    };
    match inner
        .known
        .conflicts(&daemon, &plan.endpoints, plan.broker.as_ref().map(|b| b.1))
    {
        Ok(false) => {}
        Ok(true) => {
            return Err(close(Fail(
                ErrorCode::Exists,
                "this daemon is already paired with another key: forget it first".into(),
                DialOutcome::PairFailed,
            )));
        }
        Err(_) => return Err(close(failed("the known-daemons file was refused"))),
    }
    let install_id = hermitty_grant::install_id(&inner.o.device_dir.join(super::INSTALL_ID_FILE))
        .map_err(|_| close(failed("the device's install id was refused")))?;
    let join_inv = match (&plan.join, &plan.proof) {
        (Some(_), Proof::Full { inv_id, .. }) => Some(*inv_id),
        _ => None,
    };
    let (paired, wrap) = {
        let watchdog = Watchdog::start(tls.shutdown_handle(), super::PAIR_VIA_DEADLINE);
        let r = exchange(
            &mut tls,
            &device,
            &plan.proof,
            name,
            platform,
            install_id,
            join_inv,
        );
        let fired = watchdog.finish();
        match r {
            Ok(p) => p,
            Err(_) if fired => return Err(close(failed("the daemon did not answer in time"))),
            Err(f) => return Err(close(f)),
        }
    };
    let ControlMsg::Paired {
        role,
        daemon_name,
        notify_epoch,
        ticket,
    } = paired
    else {
        return Err(close(failed("the daemon answered something else")));
    };
    // `K_notify` epoch 1 (or the daemon's epoch) from this connection's
    // own exporter (10.2), then the pin (7.9 step 3).
    let k = tls
        .exporter("notify v1", Some(&notify_epoch.to_be_bytes()))
        .map_err(|_| close(failed("the notify key could not be derived")))?;
    let k = Zeroizing::new(k);
    store
        .put(
            &crate::relay::watch_key_service(),
            &super::notify_name(&id, notify_epoch),
            &*k,
        )
        .map_err(|_| close(failed("the key store refused the notify key")))?;
    // The broker ticket for the hosted path (17, J3): a well-formed one is
    // kept in the key store; a dial through the broker uses it.
    if let Some(t) = ticket.filter(|t| hermitty_broker_client::Ticket::from_bytes(t).is_ok()) {
        let _ = store.put(
            &crate::relay::watch_key_service(),
            &super::ticket_name(&id),
            &t,
        );
    }
    let daemon_name = text::sanitize(&daemon_name, text::HOST_LABEL_MAX);
    Transport::shutdown(&tls);
    // 11.3: the sync key the showing device deposited; pairing stands
    // whatever happens to it (the daemon log says why it did not join).
    if let (Some(j), Some(inv_id), Some(wrap)) = (&plan.join, join_inv, wrap) {
        let r = match inner.join.get() {
            Some(f) => f(j, &inv_id, &wrap),
            None => Err("no sync agent in this daemon".into()),
        };
        if let Err(e) = r {
            eprintln!(
                "{}: paired with {}; settings sync was not joined: {}",
                hermitty_brand::SESSION_BINARY_NAME,
                id.hex(),
                text::sanitize(&e, 256)
            );
        }
    }
    let entry = KnownDaemon {
        key: daemon.clone(),
        next_key: None,
        name: daemon_name.clone(),
        endpoints: plan.endpoints,
        broker: plan.broker,
        role,
        notify_epoch,
        key_changed: None,
        device_key: None,
    };
    match inner.known.add(entry) {
        Ok(Ok(())) => Ok((
            {
                // Paired again: a "daemon key changed" mark held in memory
                // for this key ends with it (the file's entry was replaced).
                super::lock(&inner.refused).remove(&id);
                ControlMsg::PairedVia {
                    daemon_key_id: id.0,
                    daemon_name,
                    role,
                }
            },
            id,
        )),
        Ok(Err(_)) => Err((
            Fail(
                ErrorCode::Exists,
                "this daemon is already paired with another key: forget it first".into(),
                DialOutcome::PairFailed,
            ),
            Some(id),
        )),
        Err(_) => Err((
            failed("paired, but the known-daemons file could not be written"),
            Some(id),
        )),
    }
}

/// The hello offering `DEVICES` and `SYNC`, the proof, `Paired` (7.9 step
/// 3), and with `join` the `JoinFetch` right after it on the same
/// connection (11.3; `None` when the daemon has no wrap). Pings are
/// answered; other unprompted messages are skipped.
fn exchange(
    tls: &mut TlsTransport,
    device: &Arc<dyn KeySigner>,
    proof: &Proof,
    name: &str,
    platform: Platform,
    install_id: [u8; 16],
    join: Option<[u8; 16]>,
) -> Result<(ControlMsg, Option<Vec<u8>>), Fail> {
    let io = |_| failed("the pairing connection failed");
    let mut w = tls.split_writer().map_err(io)?;
    let mut r = Reader::new();
    wire::send(
        &mut *w,
        ControlMsg::ClientHello {
            magic: hermitty_brand::SESSION_PROTO_MAGIC,
            versions: [PROTO_VERSION.0; 2],
            app_version: text::sanitize(env!("CARGO_PKG_VERSION"), text::NAME_MAX),
            client_kind: ClientKind::Ctl,
            features: features::DEVICES | features::SYNC,
            conformance_rev: hermitty_vt_core::CONFORMANCE_REV,
            saved_state_versions: vec![hermitty_vt_core::snapshot::SAVED_STATE_VERSION],
            max_frame: MIN_MAX_FRAME,
            resume: false,
        },
    )
    .map_err(io)?;
    match r.next(tls, &mut *w)? {
        ControlMsg::ServerHello {
            features: f,
            max_frame,
            ..
        } => {
            if f & features::DEVICES == 0 {
                return Err(failed("the daemon does not offer pairing"));
            }
            r.dec.set_features(f);
            r.dec.set_max_frame(max_frame);
        }
        ControlMsg::Refused { .. } => return Err(failed("the daemon refused the connection")),
        _ => return Err(failed("the daemon did not answer the hello")),
    }
    let exporter = tls
        .exporter("pair v1", None)
        .map_err(|_| failed("the pairing exporter failed"))?;
    let public: PublicKey = device.public();
    let (inv_id, proof) = match proof {
        Proof::Full { inv_id, secret } => (
            *inv_id,
            hermitty_pairing::pair_proof(secret.as_bytes(), inv_id, &public, &exporter),
        ),
        Proof::Short { prefix, secret16 } => (
            hermitty_pairing::short_inv_id(*prefix),
            hermitty_pairing::pair_proof_short(secret16, *prefix, &public, &exporter),
        ),
    };
    wire::send(
        &mut *w,
        ControlMsg::PairRequest {
            inv_id,
            name: text::sanitize(name, text::NAME_MAX),
            platform,
            install_id,
            proof,
        },
    )
    .map_err(io)?;
    let paired = match r.next(tls, &mut *w)? {
        m @ ControlMsg::Paired { .. } => m,
        ControlMsg::Error {
            code: ErrorCode::Forbidden,
            ..
        } => {
            return Err(Fail(
                ErrorCode::Forbidden,
                "the daemon refused the pairing".into(),
                DialOutcome::PairFailed,
            ));
        }
        _ => return Err(failed("the daemon did not pair this device")),
    };
    let Some(inv_id) = join else {
        return Ok((paired, None));
    };
    if wire::send(&mut *w, ControlMsg::JoinFetch { inv_id }).is_err() {
        return Ok((paired, None));
    }
    match r.next(tls, &mut *w) {
        Ok(ControlMsg::JoinWrap { wrap }) => Ok((paired, Some(wrap))),
        _ => Ok((paired, None)),
    }
}

/// Whole messages from the pairing connection.
pub(super) struct Reader {
    dec: Decoder,
}

impl Reader {
    pub(super) fn new() -> Self {
        Self {
            dec: Decoder::new(Limits::default()),
        }
    }

    /// The features the daemon granted (its hello).
    pub(super) fn set_features(&mut self, f: u64) {
        self.dec.set_features(f);
    }

    /// The next control message that is not a ping (answered) or an
    /// unprompted notice (skipped).
    pub(super) fn next(
        &mut self,
        tls: &mut TlsTransport,
        w: &mut dyn std::io::Write,
    ) -> Result<ControlMsg, Fail> {
        let mut skipped = 0;
        loop {
            let m = loop {
                if let Some(m) = self
                    .dec
                    .next()
                    .map_err(|_| failed("the daemon sent a malformed message"))?
                {
                    break m;
                }
                match wire::read_frame(tls, MAX_MAX_FRAME) {
                    Ok(Some(f)) => self
                        .dec
                        .push(&f.bytes)
                        .map_err(|_| failed("the daemon sent a malformed message"))?,
                    _ => return Err(failed("the daemon closed the pairing connection")),
                }
            };
            match m {
                Message::Control(ControlMsg::Ping { nonce }) => {
                    let _ = wire::send(w, ControlMsg::Pong { nonce });
                }
                Message::Control(
                    c @ (ControlMsg::ServerHello { .. }
                    | ControlMsg::Refused { .. }
                    | ControlMsg::Paired { .. }
                    | ControlMsg::JoinWrap { .. }
                    | ControlMsg::Done
                    | ControlMsg::Error { .. }),
                ) => return Ok(c),
                _ => {}
            }
            skipped += 1;
            if skipped > SKIP_MAX {
                return Err(failed("the daemon did not answer"));
            }
        }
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
            .name("pair-via-deadline".into())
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
