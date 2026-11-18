//! `devices rotate-key` (supporter-services 7.7, 16; `RotateOwnKey`): the
//! device's own key, rotated across every paired daemon by the local
//! daemon, which holds the device identity.
//!
//! # State (so a later run completes an interrupted one)
//! - The next key lives in the key store as [`NEXT_IDENTITY_NAME`] beside
//!   the device identity until the rotation finishes; a run creates it only
//!   when none is pending, so every run moves daemons to the same key.
//! - Each known daemon that answered `RotateDeviceKey` with `Done` records
//!   the next key's id in its `device_key_id` field of `daemons.json`; a
//!   later run skips it (`Already`), and every dial to it from then on
//!   uses the next key ([`super::Inner::signer_for`]). A daemon not reached
//!   keeps the old key, which stays the identity, so dials to it go on
//!   working.
//! - When every daemon moved (or the user says `--finish`), the next key
//!   replaces the identity in the key store and the marks are cleared; a
//!   daemon still on the old key then refuses this device until it pairs
//!   again.
//!
//! Each daemon is dialled in turn with the same routes and pins as a
//! `Dial` (direct endpoints first, then the hosted route with the kept
//! ticket); a daemon whose key changed is not dialled.

use std::sync::Arc;

use hermitty_crypto::{Identity, KeyId, KeySigner, KeyStore};
use hermitty_session_proto::msg::{ClientKind, ControlMsg, ErrorCode, OwnKeyOutcome, OwnKeyResult};
use hermitty_session_proto::{MIN_MAX_FRAME, PROTO_VERSION, features, text};
use hermitty_session_tls::TlsTransport;
use hermitty_session_transport::Transport;

use super::connect::{self, ConnectError, Route};
use super::pair::Reader;
use super::{Inner, lock, ticket_name, wire};

/// The pending next device key's name in the key store (beside
/// `crate::devices::DEVICE_IDENTITY_NAME`).
pub const NEXT_IDENTITY_NAME: &str = "device-identity-next";

fn error(code: ErrorCode, m: &str) -> ControlMsg {
    wire::error(code, m)
}

fn reason(m: &str) -> String {
    text::sanitize(m, 256)
}

impl Inner {
    /// The pending next device key, when one is stored.
    pub(super) fn next_signer(&self) -> Option<Arc<dyn KeySigner>> {
        let store = self.o.key_store.as_ref()?;
        let der = store
            .get(crate::access_log::identity_service(), NEXT_IDENTITY_NAME)
            .ok()??;
        let der = hermitty_crypto::zeroize::Zeroizing::new(der);
        let id = Identity::from_pkcs8(&der).ok()?;
        Some(Arc::new(id))
    }

    /// The device key a dial to the daemon whose key id is `daemon` uses:
    /// the pending next key when that daemon took it (7.7), else the
    /// device identity.
    pub(super) fn signer_for(&self, daemon: &KeyId) -> Result<Arc<dyn KeySigner>, String> {
        let moved = matches!(
            self.known.lookup(daemon),
            Ok(Some(d)) if d.device_key.is_some()
        );
        if moved && let Some(next) = self.next_signer() {
            let want = self
                .known
                .lookup(daemon)
                .ok()
                .flatten()
                .and_then(|d| d.device_key);
            if want == Some(next.public().key_id()) {
                return Ok(next);
            }
        }
        self.signer()
    }
}

/// The routes of a known daemon, as a `Dial` would take them.
fn routes(inner: &Inner, d: &hermitty_pairing::KnownDaemon) -> Vec<Route> {
    let mut out: Vec<Route> = d
        .endpoints
        .iter()
        .filter_map(|e| hermitty_session_transport::parse_endpoint(e).ok())
        .map(Route::Tls)
        .collect();
    if let (Some((url, rid)), Some(store)) = (&d.broker, &inner.o.key_store)
        && let Ok(url) = inner.broker_url(url)
        && let Ok(Some(t)) = store.get(
            &crate::relay::watch_key_service(),
            &ticket_name(&d.key.key_id()),
        )
        && let Ok(ticket) = hermitty_broker_client::Ticket::from_bytes(&t)
    {
        out.push(Route::Broker {
            url,
            routing_id: *rid,
            ticket,
        });
    }
    out
}

/// One daemon: hello, `RotateDeviceKey` signed by the next key over this
/// connection's `rotate v1` exporter, the answer.
fn rotate_one(tls: &mut TlsTransport, old: &KeyId, next: &Identity) -> Result<(), OwnKeyOutcome> {
    let refused = |m: &str| OwnKeyOutcome::Refused { reason: reason(m) };
    let lost = |_| OwnKeyOutcome::Unreachable {
        reason: "the connection failed".into(),
    };
    let mut w = tls.split_writer().map_err(lost)?;
    let mut r = Reader::new();
    wire::send(
        &mut *w,
        ControlMsg::ClientHello {
            magic: hermitty_brand::SESSION_PROTO_MAGIC,
            versions: [PROTO_VERSION.0; 2],
            app_version: text::sanitize(env!("CARGO_PKG_VERSION"), text::NAME_MAX),
            client_kind: ClientKind::Ctl,
            features: features::DEVICES,
            conformance_rev: hermitty_vt_core::CONFORMANCE_REV,
            saved_state_versions: vec![hermitty_vt_core::snapshot::SAVED_STATE_VERSION],
            max_frame: MIN_MAX_FRAME,
            resume: false,
        },
    )
    .map_err(lost)?;
    match r.next(tls, &mut *w).map_err(|f| refused(&f.1))? {
        ControlMsg::ServerHello { features: f, .. } if f & features::DEVICES != 0 => {
            r.set_features(f);
        }
        ControlMsg::ServerHello { .. } => return Err(refused("the daemon does not offer DEVICES")),
        _ => return Err(refused("the daemon refused the connection")),
    }
    let exporter = tls
        .exporter(hermitty_crypto::context::exporter::ROTATE, None)
        .map_err(|_| refused("the rotation exporter failed"))?;
    let daemon = tls.peer_key().key_id();
    let new = next.public();
    let m = hermitty_pairing::rotate_device_message(&daemon, old, &new, &exporter);
    wire::send(
        &mut *w,
        ControlMsg::RotateDeviceKey {
            new_public: new.sec1().to_vec(),
            sig_new: next.sign(&m).to_vec(),
        },
    )
    .map_err(lost)?;
    match r.next(tls, &mut *w).map_err(|f| refused(&f.1))? {
        ControlMsg::Done => Ok(()),
        ControlMsg::Error { message, .. } => Err(refused(&message)),
        _ => Err(refused("the daemon did not answer the rotation")),
    }
}

/// `RotateOwnKey { finish }` (7.7).
pub(super) fn rotate(inner: &Inner, finish: bool) -> ControlMsg {
    let Some(store) = inner.o.key_store.clone() else {
        return error(ErrorCode::Unsupported, "this daemon has no key store");
    };
    let current = match inner.signer() {
        Ok(s) => s,
        Err(_) => return error(ErrorCode::Failed, "this daemon has no device identity"),
    };
    let current_id = current.public().key_id();
    let service = crate::access_log::identity_service();
    let next = match Identity::load_or_create(&*store, service, NEXT_IDENTITY_NAME) {
        Ok(n) => n,
        Err(e) => return error(ErrorCode::Failed, &reason(&format!("the next key: {e}"))),
    };
    let next_id = next.key_id();
    let known = match inner.known.load() {
        Ok(k) => k,
        Err(e) => return error(ErrorCode::Failed, &reason(&e.to_string())),
    };
    let refused_mem = lock(&inner.refused).clone();
    let mut results = Vec::with_capacity(known.daemons.len());
    for d in known.daemons.iter().take(256) {
        let id = d.key.key_id();
        let outcome = if d.device_key == Some(next_id) {
            OwnKeyOutcome::Already
        } else if d.key_changed.is_some() || refused_mem.contains(&id) {
            OwnKeyOutcome::Refused {
                reason: "the daemon's key changed: pair with it again".into(),
            }
        } else {
            let pins = inner.known.pins(&d.key);
            match connect::connect_any(
                &routes(inner, d),
                &current,
                &pins,
                &inner.o.broker_policy,
                inner.o.step,
            ) {
                Err(ConnectError::KeyChanged { .. }) => OwnKeyOutcome::Refused {
                    reason: "the daemon presented another key".into(),
                },
                Err(ConnectError::Unreachable(m)) => {
                    OwnKeyOutcome::Unreachable { reason: reason(&m) }
                }
                Ok((mut tls, _)) => {
                    let r = rotate_one(&mut tls, &current_id, &next);
                    Transport::shutdown(&tls);
                    match r {
                        Ok(()) => match inner.known.set_device_key(&id, Some(next_id)) {
                            Ok(_) => OwnKeyOutcome::Rotated,
                            Err(e) => OwnKeyOutcome::Refused {
                                reason: reason(&format!(
                                    "rotated, but the known-daemons file was not written: {e}"
                                )),
                            },
                        },
                        Err(o) => o,
                    }
                }
            }
        };
        results.push(OwnKeyResult {
            daemon_key_id: id.0,
            name: text::sanitize(&d.name, 255),
            outcome,
        });
    }
    let all = results
        .iter()
        .all(|r| matches!(r.outcome, OwnKeyOutcome::Rotated | OwnKeyOutcome::Already));
    let finished = (finish || all) && promote(inner, &*store, &next).is_ok();
    ControlMsg::OwnKeyRotation {
        current_key_id: if finished { next_id.0 } else { current_id.0 },
        next_key_id: (!finished).then_some(next_id.0),
        results,
        finished,
    }
}

/// The next key becomes the device identity: written over the identity's
/// key-store entry, the pending one deleted, the dialler's cached signer
/// replaced and the known daemons' marks cleared.
fn promote(inner: &Inner, store: &dyn KeyStore, next: &Identity) -> Result<(), String> {
    let service = crate::access_log::identity_service();
    let der = store
        .get(service, NEXT_IDENTITY_NAME)
        .map_err(|e| e.to_string())?
        .ok_or("the next key is gone")?;
    let der = hermitty_crypto::zeroize::Zeroizing::new(der);
    store
        .put(service, crate::devices::DEVICE_IDENTITY_NAME, &der)
        .map_err(|e| e.to_string())?;
    let _ = store.delete(service, NEXT_IDENTITY_NAME);
    let id = Identity::from_pkcs8(&der).map_err(|e| e.to_string())?;
    *lock(&inner.device_key) = Some(Arc::new(id));
    inner
        .known
        .device_key_promoted(&next.key_id())
        .map_err(|e| e.to_string())
}
