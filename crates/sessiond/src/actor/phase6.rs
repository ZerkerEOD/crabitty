//! The actor's dispatch of the Phase 6 kinds (`docs/specs/supporter-
//! services.md` 6.4, 6.6, 27.2.1) to the ports of `crate::msg`. WP-0
//! (integration owner).
//!
//! The actor enforces what the spec fixes per kind before a port sees a
//! request, so no port can forget it (threat model 9 items 6 and 7):
//! - daemon-to-client kinds sent by a client are protocol errors;
//! - `ServiceSet`, `EnrollNonce`, `EnrollOverSsh`, `Dial`,
//!   `RotateDaemonKey`, `SyncRotate` and `SyncRecovery` never on a `Tls` or
//!   `Broker` connection (6.6; the last three decided at J2);
//!   `DeviceProof`, `Dial` and `PairVia` only from a local peer (7.4, 6.5,
//!   J2);
//! - a `PushTarget` naming a relay other than the one this daemon is
//!   enrolled with is refused (10.3, decided at J2): the daemon can send
//!   pushes only through its own relay;
//! - the admin kinds of 6.4 only from an admin peer with a read-write
//!   ceiling and no read-only attachment (the Phase 5 rule, 4.3, 6.6);
//! - the paired-device kinds ("for itself") only on a connection
//!   authenticated by a device key;
//! - `PairRequest` belongs to the unpaired path before the attach protocol
//!   is registered with the actor (7.3): here it is refused.
//!
//! Requests that a port answers run on request workers (at most
//! [`PHASE6_WORKERS`] at once), never on the actor. A kind whose port is
//! absent answers `Error{Unsupported}`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use crabitty_session_proto::msg::{ControlMsg, ErrorAbout, ErrorCode};
use crabitty_session_transport::{PeerInfo, PeerKind};

use super::{Actor, Shared};
use crate::msg::{ActorMsg, ConnId, KeyId};

/// Phase 6 requests answered at once (each holds a worker thread until its
/// port answers); more are refused as busy.
pub(crate) const PHASE6_WORKERS: usize = 8;

/// How long a revocation waits for the actor to close the device's
/// connections (4.4: within 100 ms in practice).
const REVOKE_WAIT: Duration = Duration::from_secs(2);

/// The actor's Phase 6 state.
#[derive(Debug, Default)]
pub(crate) struct Phase6Glue {
    /// Requests being answered on workers.
    pub workers: Arc<AtomicUsize>,
    /// Connections whose device asked to leave (mobile spec 18.2) while the
    /// registry removes it: the revocation that follows forgets them
    /// without ending their transport, so `Done` is written before they
    /// close.
    pub leaving: Arc<std::sync::Mutex<std::collections::HashSet<ConnId>>>,
}

/// Decrements the worker count however the worker ends.
struct WorkerSlot(Arc<AtomicUsize>);

impl Drop for WorkerSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Which port answers a kind.
enum Route {
    Devices,
    Services,
    Sync,
    Managed,
    Ticket,
    Dial,
    PairVia,
    Rotate,
    NewRoutingId,
    Known,
    OwnKey,
    BrokerStatus,
}

fn route(c: &ControlMsg) -> Option<Route> {
    use ControlMsg as C;
    Some(match c {
        C::InviteCreate { .. }
        | C::InviteCancel { .. }
        | C::JoinDeposit { .. }
        | C::JoinFetch { .. }
        | C::DeviceAdd { .. }
        | C::DeviceProof { .. }
        | C::DevicesList
        | C::DeviceSet { .. }
        | C::DeviceRevoke { .. }
        | C::EnrollNonce
        | C::EnrollOverSsh { .. }
        | C::RotateDeviceKey { .. }
        | C::RotationAck { .. }
        | C::IdentityRequest2 { .. }
        | C::DaemonInfo => Route::Devices,
        C::ServiceSet { .. }
        | C::ServiceClear { .. }
        | C::ServiceStatus { .. }
        | C::GrantDeposit { .. }
        | C::GrantNeeds
        | C::WatchPaired { .. }
        | C::PushTarget { .. } => Route::Services,
        C::SyncStatus
        | C::SyncNow
        | C::SyncRotate
        | C::SyncRecovery
        | C::SyncInvite
        | C::SyncJoin { .. }
        | C::JoinMint { .. } => Route::Sync,
        C::KnownDaemons => Route::Known,
        C::RotateOwnKey { .. } => Route::OwnKey,
        C::BrokerLinkStatus => Route::BrokerStatus,
        C::RotateRoute => Route::NewRoutingId,
        C::ManagedApply { .. } => Route::Managed,
        C::TicketRenew => Route::Ticket,
        C::Dial { .. } => Route::Dial,
        C::PairVia { .. } => Route::PairVia,
        C::RotateDaemonKey { .. } => Route::Rotate,
        _ => return None,
    })
}

/// The daemon-to-client kinds of 6.4.
fn daemon_to_client(c: &ControlMsg) -> bool {
    use ControlMsg as C;
    matches!(
        c,
        C::Paired { .. }
            | C::Invitation { .. }
            | C::Proof { .. }
            | C::Devices { .. }
            | C::Nonce { .. }
            | C::DaemonRotation { .. }
            | C::WatchPairedGranted { .. }
            | C::NotifyEpoch { .. }
            | C::TicketIssued { .. }
            | C::Dialed { .. }
            | C::DaemonInfoReply { .. }
            | C::ServiceStatusReply { .. }
            | C::GrantNeedsReply { .. }
            | C::SyncStatusReply(_)
            | C::JoinWrap { .. }
            | C::ManagedApplied { .. }
            | C::PairedVia { .. }
            | C::PairViaCheck { .. }
            | C::DaemonKeyRotation { .. }
            | C::RecoveryCode { .. }
            | C::SyncInviteUri { .. }
            | C::KnownDaemonsReply { .. }
            | C::OwnKeyRotation { .. }
            | C::BrokerLinkStatusReply { .. }
            | C::JoinMinted { .. }
    )
}

/// The admin kinds of 6.4.
fn admin_only(c: &ControlMsg) -> bool {
    use ControlMsg as C;
    matches!(
        c,
        C::InviteCreate { .. }
            | C::InviteCancel { .. }
            | C::JoinDeposit { .. }
            | C::DeviceAdd { .. }
            | C::DeviceProof { .. }
            | C::DeviceSet { .. }
            | C::DeviceRevoke { .. }
            | C::IdentityRequest2 { .. }
            | C::ServiceSet { .. }
            | C::ServiceClear { .. }
            | C::ServiceStatus { .. }
            | C::GrantDeposit { .. }
            | C::GrantNeeds
            | C::SyncStatus
            | C::ManagedApply { .. }
            | C::PairVia { .. }
            | C::RotateDaemonKey { .. }
            | C::SyncNow
            | C::SyncRotate
            | C::SyncRecovery
            | C::SyncInvite
            | C::SyncJoin { .. }
            | C::RotateRoute
            | C::BrokerLinkStatus
            | C::KnownDaemons
            | C::RotateOwnKey { .. }
            | C::JoinMint { .. }
    )
}

/// The kinds a paired device sends for itself.
fn device_only(c: &ControlMsg) -> bool {
    use ControlMsg as C;
    matches!(
        c,
        C::RotateDeviceKey { .. }
            | C::RotationAck { .. }
            | C::NotifyEpochAck { .. }
            | C::WatchPaired { .. }
            | C::PushTarget { .. }
            | C::TicketRenew
            | C::JoinFetch { .. }
    )
}

/// A peer the transport rules of 6.6 hold back: a network peer, or
/// another account on the shared socket.
fn network(p: &PeerInfo) -> bool {
    match p.kind {
        PeerKind::Tls | PeerKind::Broker | PeerKind::Shared => true,
        PeerKind::Local | PeerKind::Ssh => false,
    }
}

/// The refusal of 6.6 and 6.4's transport rules, if any.
fn transport_refusal(c: &ControlMsg, p: &PeerInfo) -> Option<&'static str> {
    use ControlMsg as C;
    match c {
        C::PairRequest { .. } => Some("this connection is already past pairing"),
        C::ServiceSet { .. }
        | C::EnrollNonce
        | C::EnrollOverSsh { .. }
        | C::Dial { .. }
        | C::RotateDaemonKey { .. }
        | C::SyncRotate
        | C::SyncRecovery
        | C::SyncInvite
        | C::SyncJoin { .. }
        | C::RotateRoute
            if network(p) =>
        {
            Some("not over a network connection")
        }
        C::DeviceProof { .. }
        | C::Dial { .. }
        | C::PairVia { .. }
        | C::KnownDaemons
        | C::RotateOwnKey { .. }
        | C::JoinMint { .. }
            if p.kind != PeerKind::Local =>
        {
            Some("only from this machine's own clients")
        }
        _ => None,
    }
}

/// A device reference's key id (32 lowercase hex digits).
pub(crate) fn key_id_of(p: &PeerInfo) -> Option<KeyId> {
    let s = p.device.as_ref()?.key_id.as_bytes();
    if s.len() != 32 {
        return None;
    }
    let digit = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let mut id = [0u8; 16];
    for (i, b) in id.iter_mut().enumerate() {
        *b = digit(s[2 * i])? << 4 | digit(s[2 * i + 1])?;
    }
    Some(KeyId(id))
}

/// `BrokerLinkStatusReply` from the link's accessors (8.6, 9.4), cut to
/// the codec's caps (64 limits; names of at most 64 bytes, texts of at
/// most 256).
fn broker_status(b: &dyn crate::msg::BrokerPort) -> ControlMsg {
    let cut = |s: String, max: usize| -> String {
        let mut out = String::new();
        for ch in s.chars() {
            if out.len() + ch.len_utf8() > max {
                break;
            }
            out.push(ch);
        }
        out
    };
    let mut state = b.state();
    if let crabitty_session_proto::msg::BrokerState::Refused { reason, limit } = &mut state {
        *reason = cut(std::mem::take(reason), 256);
        *limit = limit.take().map(|l| cut(l, 64));
    }
    ControlMsg::BrokerLinkStatusReply {
        state,
        limits: b
            .limits()
            .into_iter()
            .filter(|(n, _)| n.len() <= 64)
            .take(64)
            .map(|(name, value)| crabitty_session_proto::msg::NamedLimit { name, value })
            .collect(),
        last_refusal: b
            .last_refusal()
            .map(|(r, l)| (cut(r, 256), l.map(|l| cut(l, 64)))),
        error: b.last_error().map(|e| cut(e, 256)),
    }
}

/// The `device.left` event (mobile spec 18.3: `key_id`, `name`; the name
/// is marked untrusted by the kind's schema).
pub(crate) fn device_left_event(
    host: &crabitty_notify::HostRef,
    key_id: &KeyId,
    name: &str,
    now_ms: u64,
) -> crabitty_notify::Event {
    let mut data = serde_json::Map::new();
    data.insert("key_id".into(), key_id.hex().into());
    data.insert("name".into(), name.into());
    crate::events::host_event(host, crabitty_notify::EventKind::DeviceLeft, data, now_ms)
}

fn unsupported(what: &str) -> ControlMsg {
    ControlMsg::Error {
        code: ErrorCode::Unsupported,
        message: format!("this daemon has no {what}"),
        about: ErrorAbout::Request,
    }
}

impl Actor {
    /// Registers the revocation callback with the device registry (4.4).
    /// The callback holds the actor's queue weakly, so it never keeps a
    /// stopped actor alive.
    pub(super) fn wire_phase6(&self) {
        let Some(devices) = &self.ports.devices else {
            return;
        };
        let weak: Weak<Shared> = Arc::downgrade(&self.h.0);
        devices.on_revoke(Box::new(move |key_id| {
            let Some(shared) = weak.upgrade() else {
                return;
            };
            let (done, rx) = std::sync::mpsc::sync_channel(1);
            if shared
                .tx
                .send(ActorMsg::DeviceRevoked { key_id, done })
                .is_ok()
            {
                let _ = rx.recv_timeout(REVOKE_WAIT);
            }
        }));
    }

    /// `DeviceLeave` (mobile spec 18.2): only a paired device (a TLS or
    /// broker peer with a registry entry), for itself. On a request worker
    /// the registry removes the device as a revocation of the sender by
    /// itself; its revocation listeners close the device's other
    /// connections before the registry answers, and this connection is
    /// forgotten by the actor then (nothing it sends afterwards reaches a
    /// session or a pane) but not ended: `Done` is written to it, then it
    /// closes, then `device.left` is raised.
    fn device_leave(&mut self, conn: ConnId, info: crate::msg::ConnInfo) {
        let peer = info.peer.clone();
        if !network(&peer) || key_id_of(&peer).is_none() {
            self.error(
                conn,
                ErrorCode::Invalid,
                "not a paired device",
                ErrorAbout::Request,
            );
            return;
        }
        let Some(d) = self.ports.devices.clone() else {
            self.send(conn, unsupported("device registry"));
            return;
        };
        let workers = Arc::clone(&self.phase6.workers);
        if workers.fetch_add(1, Ordering::AcqRel) >= PHASE6_WORKERS {
            workers.fetch_sub(1, Ordering::AcqRel);
            self.error(
                conn,
                ErrorCode::Limited,
                "too many requests at once; try again",
                ErrorAbout::Request,
            );
            return;
        }
        let slot = WorkerSlot(workers);
        super::lock(&self.phase6.leaving).insert(conn);
        let leaving = Arc::clone(&self.phase6.leaving);
        let bus = self.ports.events.clone();
        let spawned = std::thread::Builder::new()
            .name("sessiond-device-leave".into())
            .spawn(move || {
                let _slot = slot;
                let tls = info.exporter.clone();
                let answer = d.answer(&peer, conn, ControlMsg::DeviceLeave, tls.as_deref());
                let left = match answer {
                    ControlMsg::Devices { devices } => devices.into_iter().next(),
                    ControlMsg::Done => None,
                    refusal => {
                        super::lock(&leaving).remove(&conn);
                        info.port
                            .send(crabitty_session_proto::Message::Control(refusal));
                        return;
                    }
                };
                // `Done` is queued before the close, which flushes it.
                info.port
                    .send(crabitty_session_proto::Message::Control(ControlMsg::Done));
                info.port.close();
                super::lock(&leaving).remove(&conn);
                if let (Some(bus), Some(e)) = (bus, left) {
                    crate::msg::Bus::raise(
                        &*bus,
                        device_left_event(bus.host(), &KeyId(e.key_id), &e.name, super::now_ms()),
                    );
                }
            });
        if spawned.is_err() {
            super::lock(&self.phase6.leaving).remove(&conn);
            self.error(
                conn,
                ErrorCode::Failed,
                "no thread for the request",
                ErrorAbout::Request,
            );
        }
    }

    /// `ActorMsg::DeviceRevoked`: closes every connection authenticated by
    /// that device key, then answers.
    pub(super) fn device_revoked(&mut self, key_id: KeyId, done: &std::sync::mpsc::SyncSender<()>) {
        let conns: Vec<ConnId> = self
            .accepted
            .iter()
            .copied()
            .filter(|c| {
                self.h
                    .port(*c)
                    .is_some_and(|i| key_id_of(&i.peer) == Some(key_id))
            })
            .collect();
        let leaving = super::lock(&self.phase6.leaving).clone();
        for c in conns {
            // The connection that asked to leave (mobile spec 18.2): it is
            // forgotten like the others, but its transport stays up until
            // its `Done` is written (the leave's worker closes it).
            if leaving.contains(&c) {
                self.conn_closed(c, &crate::msg::CloseReason::Closed);
                continue;
            }
            // Best effort: the shutdown below may overtake it.
            self.error(
                c,
                ErrorCode::Forbidden,
                "this device was revoked",
                ErrorAbout::Request,
            );
            // Shut down here, not through the connection's scheduler (a
            // queued close may run after the answer): the transport is
            // closed before `Done` (4.4).
            if let Some(i) = self.h.port(c) {
                i.port.shutdown_now();
            }
            // Forget the connection now, not when its reader ends: until
            // then the reader may still deliver messages it decoded, and
            // its input route would stay open (23.2: nothing from the
            // device after the revoke's `Done`). The reader's own
            // `ConnClosed` later finds nothing left to do.
            self.conn_closed(c, &crate::msg::CloseReason::Closed);
        }
        let _ = done.send(());
    }

    /// The daemon stops: the Phase 6 services stop with it.
    pub(super) fn stop_phase6(&self) {
        // Dialled connections first (6.5): their local ends are the
        // daemon's endpoint (on Windows an open pipe instance keeps the
        // pipe's name from the next daemon) and their remote ends are TLS
        // connections; `Running::join` then waits for the rest.
        if let Some(d) = &self.ports.dial
            && !d.stop(std::time::Instant::now() + crate::dial::DIAL_STOP_WAIT)
        {
            eprintln!(
                "{}: dialled connections still open {} s after the stop",
                crabitty_brand::SESSION_BINARY_NAME,
                crate::dial::DIAL_STOP_WAIT.as_secs()
            );
        }
        if let Some(s) = &self.ports.services {
            s.stop();
        }
        if let Some(s) = &self.ports.sync {
            s.stop();
        }
        if let Some(b) = &self.ports.broker {
            b.stop();
        }
    }

    /// A Phase 6 control request (any kind whose `phase6_feature` is set).
    pub(super) fn phase6_request(&mut self, conn: ConnId, c: ControlMsg) {
        let Some(info) = self.h.port(conn) else {
            return;
        };
        let peer = info.peer.clone();
        if daemon_to_client(&c) {
            self.error(
                conn,
                ErrorCode::Protocol,
                "a daemon-to-client message from a client",
                ErrorAbout::Request,
            );
            self.close_conn(conn);
            return;
        }
        if let Some(why) = transport_refusal(&c, &peer) {
            self.error(conn, ErrorCode::Forbidden, why, ErrorAbout::Request);
            return;
        }
        if admin_only(&c) && !self.relay_admin(conn) {
            self.admin_refused(conn, "device or service");
            return;
        }
        if device_only(&c) && key_id_of(&peer).is_none() {
            self.error(
                conn,
                ErrorCode::Forbidden,
                "only a paired device, for itself",
                ErrorAbout::Request,
            );
            return;
        }
        // Phase 7 (mobile spec 18.2): the device removes itself.
        if matches!(c, ControlMsg::DeviceLeave) {
            self.device_leave(conn, info);
            return;
        }
        // Phase 7 (supporter-services 10.2 as amended): no answer; only
        // on a connection granted `EPOCH_ACK`, checked off the actor
        // against this connection's exporter.
        if let ControlMsg::NotifyEpochAck { epoch } = c {
            if let (Some(s), Some(tls)) = (self.ports.services.clone(), info.exporter.clone())
                && info.features & crabitty_session_proto::features::EPOCH_ACK != 0
            {
                let _ = std::thread::Builder::new()
                    .name("epoch-ack".into())
                    .spawn(move || s.notify_epoch_ack(&peer, epoch, &*tls));
            }
            return;
        }
        let Some(r) = route(&c) else {
            return;
        };
        match r {
            Route::Devices => match self.ports.devices.clone() {
                Some(d) if matches!(c, ControlMsg::RotationAck { .. }) => {
                    // 6.4, 7.7: `RotationAck` has no answer (the registry
                    // records it; a refusal is not sent either).
                    let tls = info.exporter.clone();
                    let _ = std::thread::Builder::new()
                        .name("rotation-ack".into())
                        .spawn(move || {
                            let _ = d.answer(&peer, conn, c, tls.as_deref());
                        });
                }
                Some(d) => {
                    let tls = info.exporter.clone();
                    self.on_worker(conn, move || d.answer(&peer, conn, c, tls.as_deref()));
                }
                None => {
                    self.send(conn, unsupported("device registry (not built yet)"));
                }
            },
            Route::Services => match self.ports.services.clone() {
                Some(s) => {
                    let relay = self.ports.relay.clone();
                    self.on_worker(conn, move || {
                        if let ControlMsg::PushTarget { relay_url, .. } = &c
                            && let Some(refusal) = push_relay_refusal(relay.as_deref(), relay_url)
                        {
                            return refusal;
                        }
                        s.answer(&peer, c)
                    });
                }
                None => {
                    self.send(conn, unsupported("service agent (not built yet)"));
                }
            },
            Route::Sync => match self.ports.sync.clone() {
                Some(s) => self.on_worker(conn, move || s.answer(&peer, c)),
                None => {
                    self.send(conn, unsupported("sync agent"));
                }
            },
            Route::Managed => match (self.ports.managed.clone(), c) {
                (Some(m), ControlMsg::ManagedApply { doc }) => {
                    self.on_worker(conn, move || match m.apply(&doc) {
                        Ok(missing_secrets) => ControlMsg::ManagedApplied { missing_secrets },
                        Err(diags) => ControlMsg::Error {
                            code: ErrorCode::Invalid,
                            message: diags
                                .iter()
                                .map(|d| match &d.item {
                                    Some(i) => format!("{i}: {}", d.message),
                                    None => d.message.clone(),
                                })
                                .collect::<Vec<_>>()
                                .join("\n"),
                            about: ErrorAbout::Request,
                        },
                    });
                }
                _ => {
                    self.send(conn, unsupported("managed rules (not built yet)"));
                }
            },
            Route::Ticket => {
                let ticket = match (&self.ports.broker, key_id_of(&peer)) {
                    (Some(b), Some(k)) => b.ticket(&k),
                    _ => None,
                };
                let answer = match ticket {
                    Some((t, broker_url)) => ControlMsg::TicketIssued {
                        ticket: t.to_bytes().to_vec(),
                        broker_url,
                    },
                    None => unsupported("broker registration"),
                };
                self.send(conn, answer);
            }
            // `DialPort::dial` takes the local connection over, which the
            // connection layer holds, not the actor: the Dial path is wired
            // there by WP-DIAL at the J3 integration pass.
            // A local client's `Dial` is taken over by the connection
            // layer (6.5); one that reaches the actor found no dialler.
            Route::Dial => {
                self.send(conn, unsupported("dialler"));
            }
            Route::NewRoutingId => match self.ports.broker.clone() {
                Some(b) => self.on_worker(conn, move || match b.rotate_route() {
                    Ok(()) => ControlMsg::Done,
                    Err(m) => ControlMsg::Error {
                        code: ErrorCode::Unsupported,
                        message: m,
                        about: ErrorAbout::Request,
                    },
                }),
                None => {
                    self.send(conn, unsupported("broker link"));
                }
            },
            Route::PairVia => match self.ports.dial.clone() {
                Some(d) => self.on_worker(conn, move || d.pair_via(&peer, c)),
                None => {
                    self.send(conn, unsupported("dialler (not built yet)"));
                }
            },
            // The desktop's own paired daemons and its own key (a local
            // peer only, checked above): the dialler holds both.
            Route::Known => match self.ports.dial.clone() {
                Some(d) => self.on_worker(conn, move || d.known_daemons()),
                None => {
                    self.send(conn, unsupported("dialler"));
                }
            },
            Route::OwnKey => match (self.ports.dial.clone(), c) {
                (Some(d), ControlMsg::RotateOwnKey { finish }) => {
                    self.on_worker(conn, move || d.rotate_own_key(finish));
                }
                _ => {
                    self.send(conn, unsupported("dialler"));
                }
            },
            Route::BrokerStatus => {
                let answer = match &self.ports.broker {
                    Some(b) => broker_status(&**b),
                    None => ControlMsg::BrokerLinkStatusReply {
                        state: crabitty_session_proto::msg::BrokerState::Off,
                        limits: Vec::new(),
                        last_refusal: None,
                        error: None,
                    },
                };
                self.send(conn, answer);
            }
            Route::Rotate => match (self.ports.devices.clone(), c) {
                (Some(d), ControlMsg::RotateDaemonKey { step }) => {
                    let h = self.h.clone();
                    self.on_worker(conn, move || {
                        let answer = d.rotate_daemon(step);
                        // 7.7: the devices connected now learn the next key
                        // at once; those connecting later get it from the
                        // registry as they connect.
                        if step == crabitty_session_proto::msg::RotationStep::Begin
                            && matches!(answer, ControlMsg::DaemonKeyRotation { .. })
                            && let Some(m) = d.daemon_rotation()
                        {
                            h.post(ActorMsg::DaemonRotationAnnounce(m));
                        }
                        answer
                    });
                }
                _ => {
                    self.send(conn, unsupported("device registry"));
                }
            },
        }
    }

    /// `ActorMsg::DaemonRotationAnnounce`: the next daemon key to every
    /// connected device that negotiated `DEVICES` (7.7).
    pub(super) fn announce_rotation(&self, m: &ControlMsg) {
        for c in &self.accepted {
            if let Some(i) = self.h.port(*c)
                && key_id_of(&i.peer).is_some()
                && i.features & crabitty_session_proto::features::DEVICES != 0
            {
                self.send(*c, m.clone());
            }
        }
    }

    /// A device connection was accepted: while a daemon key rotation runs,
    /// it gets the `DaemonRotation` (7.7; built off the actor, since it
    /// reads the key store).
    pub(super) fn rotation_on_connect(&self, conn: ConnId) {
        let (Some(d), Some(info)) = (self.ports.devices.clone(), self.h.port(conn)) else {
            return;
        };
        if key_id_of(&info.peer).is_none()
            || info.features & crabitty_session_proto::features::DEVICES == 0
        {
            return;
        }
        let services = self.ports.services.clone();
        let _ = std::thread::Builder::new()
            .name("sessiond-rotation".into())
            .spawn(move || {
                if let Some(m) = d.daemon_rotation() {
                    info.port.send(crabitty_session_proto::Message::Control(m));
                }
                // 10.2 (J3): a new `K_notify` epoch on the first attach
                // more than 30 days after the current one began.
                // Phase 7: again until a device granted `EPOCH_ACK`
                // acknowledges it.
                let acks = info.features & crabitty_session_proto::features::EPOCH_ACK != 0;
                if let (Some(s), Some(tls)) = (services, info.exporter.as_ref())
                    && let Some(m) = s.notify_epoch_on_attach(&info.peer, tls, acks)
                {
                    info.port.send(crabitty_session_proto::Message::Control(m));
                }
            });
    }

    /// Answers `f()` on a request worker, at most [`PHASE6_WORKERS`] at
    /// once.
    fn on_worker(&self, conn: ConnId, f: impl FnOnce() -> ControlMsg + Send + 'static) {
        let workers = Arc::clone(&self.phase6.workers);
        if workers.fetch_add(1, Ordering::AcqRel) >= PHASE6_WORKERS {
            workers.fetch_sub(1, Ordering::AcqRel);
            self.error(
                conn,
                ErrorCode::Limited,
                "too many requests at once; try again",
                ErrorAbout::Request,
            );
            return;
        }
        let slot = WorkerSlot(workers);
        self.answer_later(conn, "phase6", move || {
            let _slot = slot;
            f()
        });
    }
}

/// 10.3 (decided at J2): a daemon sends pushes only through the relay it
/// is enrolled with (`POST /v1/push/{id}/send` is signed by the daemon key
/// the relay knows), so a `PushTarget` naming another relay could never be
/// served and is refused with a clear error. Origins and paths compare
/// after the service-URL parse (scheme and host case, default port).
fn push_relay_refusal(
    relay: Option<&dyn crate::msg::RelayPort>,
    asked: &str,
) -> Option<ControlMsg> {
    let refuse = |m: &str| {
        Some(ControlMsg::Error {
            code: ErrorCode::Invalid,
            message: m.into(),
            about: ErrorAbout::Request,
        })
    };
    let Ok(asked) = crabitty_grant::ServiceUrl::parse(asked, crabitty_grant::Service::Relay) else {
        return refuse("the push target's relay URL is not a service URL");
    };
    let enrolled = relay.and_then(|r| r.status().enrollment.map(|e| e.url));
    let Some(enrolled) = enrolled else {
        return refuse(
            "this daemon is not enrolled with a relay, so it cannot send pushes; enrol it with the \
             relay the device registered with",
        );
    };
    // Scheme and host case and the default port do not tell relays apart.
    let norm = |u: &crabitty_grant::ServiceUrl| {
        let (base, origin) = (u.base(), u.origin());
        let path = base[origin.len()..].to_owned();
        let mut o = origin.to_ascii_lowercase();
        for (scheme, port) in [("https://", ":443"), ("http://", ":80")] {
            if o.starts_with(scheme) && o.ends_with(port) {
                o.truncate(o.len() - port.len());
            }
        }
        o + &path
    };
    match crabitty_grant::ServiceUrl::parse(&enrolled, crabitty_grant::Service::Relay) {
        Ok(e) if norm(&e) == norm(&asked) => None,
        _ => refuse(
            "the push target names a relay other than the one this daemon is enrolled with; a \
             daemon sends pushes only through its own relay",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_session_proto::msg::{DeviceRole, DialTarget, InviteVia, Role, ServiceKind};
    use crabitty_session_transport::DeviceRef;

    fn peer(kind: PeerKind, device: Option<&str>) -> PeerInfo {
        PeerInfo {
            kind,
            admin: true,
            pid: None,
            uid: None,
            bridge_addr: None,
            device: device.map(|k| DeviceRef { key_id: k.into() }),
            role_ceiling: Role::ReadWrite,
            scope: crabitty_session_transport::Scope::All,
            account: None,
            account_id: None,
            integrity: None,
        }
    }

    #[test]
    fn network_peers_never_set_services_enrol_or_dial() {
        let tls = peer(PeerKind::Tls, Some(&"ab".repeat(16)));
        let broker = peer(PeerKind::Broker, Some(&"ab".repeat(16)));
        let ssh = peer(PeerKind::Ssh, None);
        let local = peer(PeerKind::Local, None);
        let set = ControlMsg::ServiceSet {
            service: ServiceKind::Relay,
            url: "https://r.example".into(),
        };
        let dial = ControlMsg::Dial {
            target: DialTarget::Tls {
                addr: "127.0.0.1:1".into(),
                daemon_key: vec![4; 65],
            },
        };
        for p in [&tls, &broker] {
            for c in [&set, &ControlMsg::EnrollNonce, &dial] {
                assert!(transport_refusal(c, p).is_some(), "{c:?} over {:?}", p.kind);
            }
        }
        assert!(transport_refusal(&set, &ssh).is_none());
        assert!(transport_refusal(&ControlMsg::EnrollNonce, &ssh).is_none());
        assert!(transport_refusal(&dial, &ssh).is_some());
        assert!(transport_refusal(&dial, &local).is_none());
        let invite = ControlMsg::InviteCreate {
            role: DeviceRole::ReadWrite,
            ttl_s: 120,
            via: InviteVia::default(),
            join: false,
        };
        assert!(transport_refusal(&invite, &tls).is_none());
        assert!(admin_only(&invite));
        assert!(!admin_only(&ControlMsg::DevicesList));
        assert!(device_only(&ControlMsg::TicketRenew));
    }

    #[test]
    fn every_phase6_kind_is_routed_or_daemon_to_client() {
        use crabitty_session_proto::msg::{IdentityWhich, ServiceKind as S};
        let requests = [
            ControlMsg::DevicesList,
            ControlMsg::DaemonInfo,
            ControlMsg::EnrollNonce,
            ControlMsg::GrantNeeds,
            ControlMsg::SyncStatus,
            ControlMsg::TicketRenew,
            ControlMsg::IdentityRequest2 {
                which: IdentityWhich::Device,
            },
            ControlMsg::ServiceClear { service: S::Sync },
            ControlMsg::ManagedApply { doc: String::new() },
        ];
        for c in &requests {
            assert!(route(c).is_some() && !daemon_to_client(c), "{c:?}");
        }
        assert!(route(&ControlMsg::Nonce { nonce: [0; 32] }).is_none());
        assert!(daemon_to_client(&ControlMsg::Nonce { nonce: [0; 32] }));
    }

    /// J2: `PairVia` only from a local peer; `RotateDaemonKey`,
    /// `SyncRotate` and `SyncRecovery` never over a network connection;
    /// `SyncNow` from any admin.
    #[test]
    fn the_j2_kinds_follow_their_transport_rules() {
        use crabitty_session_proto::msg::{PairTarget, Platform, RotationStep};
        let tls = peer(PeerKind::Tls, Some(&"ab".repeat(16)));
        let broker = peer(PeerKind::Broker, Some(&"ab".repeat(16)));
        let ssh = peer(PeerKind::Ssh, None);
        let local = peer(PeerKind::Local, None);
        let via = ControlMsg::PairVia {
            target: PairTarget::Uri { uri: "x".into() },
            name: "desk".into(),
            platform: Platform::Linux,
            expect_key_id: None,
        };
        for p in [&tls, &broker, &ssh] {
            assert!(transport_refusal(&via, p).is_some(), "{:?}", p.kind);
        }
        assert!(transport_refusal(&via, &local).is_none());
        let rotate = ControlMsg::RotateDaemonKey {
            step: RotationStep::Begin,
        };
        // J3: `SyncInvite`, `SyncJoin` and `RotateRoute` likewise.
        let join = ControlMsg::SyncJoin { uri: "x".into() };
        for c in [
            &rotate,
            &ControlMsg::SyncRotate,
            &ControlMsg::SyncRecovery,
            &ControlMsg::SyncInvite,
            &join,
            &ControlMsg::RotateRoute,
        ] {
            for p in [&tls, &broker] {
                assert!(transport_refusal(c, p).is_some(), "{c:?} {:?}", p.kind);
            }
            for p in [&ssh, &local] {
                assert!(transport_refusal(c, p).is_none(), "{c:?} {:?}", p.kind);
            }
            assert!(admin_only(c));
            assert!(route(c).is_some());
        }
        assert!(transport_refusal(&ControlMsg::SyncNow, &tls).is_none());
        assert!(admin_only(&ControlMsg::SyncNow) && admin_only(&via));
        for c in [
            ControlMsg::PairViaCheck {
                daemon_key_id: [0; 16],
            },
            ControlMsg::RecoveryCode {
                recovery_code: String::new(),
            },
        ] {
            assert!(daemon_to_client(&c) && route(&c).is_none());
        }
    }

    /// After Phase 6: `KnownDaemons`, `RotateOwnKey` and `JoinMint` only
    /// from a local peer (the desktop's own paired daemons, device key and
    /// sync key); `BrokerLinkStatus` from any admin; the answers are
    /// daemon-to-client.
    #[test]
    fn the_post6_kinds_follow_their_transport_rules() {
        let tls = peer(PeerKind::Tls, Some(&"ab".repeat(16)));
        let broker = peer(PeerKind::Broker, Some(&"ab".repeat(16)));
        let ssh = peer(PeerKind::Ssh, None);
        let local = peer(PeerKind::Local, None);
        for c in [
            ControlMsg::KnownDaemons,
            ControlMsg::RotateOwnKey { finish: false },
            ControlMsg::JoinMint { inv_id: [1; 16] },
        ] {
            for p in [&tls, &broker, &ssh] {
                assert!(transport_refusal(&c, p).is_some(), "{c:?} {:?}", p.kind);
            }
            assert!(transport_refusal(&c, &local).is_none(), "{c:?}");
            assert!(admin_only(&c) && route(&c).is_some() && !daemon_to_client(&c));
        }
        let status = ControlMsg::BrokerLinkStatus;
        for p in [&tls, &broker, &ssh, &local] {
            assert!(transport_refusal(&status, p).is_none());
        }
        assert!(admin_only(&status) && route(&status).is_some());
        for c in [
            ControlMsg::KnownDaemonsReply {
                daemons: Vec::new(),
            },
            ControlMsg::OwnKeyRotation {
                current_key_id: [0; 16],
                next_key_id: None,
                results: Vec::new(),
                finished: false,
            },
            ControlMsg::BrokerLinkStatusReply {
                state: crabitty_session_proto::msg::BrokerState::Off,
                limits: Vec::new(),
                last_refusal: None,
                error: None,
            },
            ControlMsg::JoinMinted {
                secret: Vec::new(),
                wrap: Vec::new(),
            },
        ] {
            assert!(daemon_to_client(&c) && route(&c).is_none(), "{c:?}");
        }
    }

    /// `BrokerLinkStatusReply` is cut to the codec's caps whatever the
    /// link reports.
    #[test]
    fn broker_status_is_cut_to_the_caps() {
        struct B;
        impl crate::msg::BrokerPort for B {
            fn state(&self) -> crabitty_session_proto::msg::BrokerState {
                crabitty_session_proto::msg::BrokerState::Refused {
                    reason: "r".repeat(300),
                    limit: Some("l".repeat(100)),
                }
            }
            fn ticket(&self, _: &KeyId) -> Option<(crabitty_broker_client::Ticket, String)> {
                None
            }
            fn deny(&self, _: Vec<[u8; 16]>) {}
            fn limits(&self) -> std::collections::BTreeMap<String, u64> {
                (0..100).map(|i| (format!("limit_{i:03}"), i)).collect()
            }
            fn last_refusal(&self) -> Option<(String, Option<String>)> {
                Some(("x".repeat(500), None))
            }
            fn last_error(&self) -> Option<String> {
                Some("e".repeat(400))
            }
            fn reconfigure(&self, _: &crabitty_config::Config) {}
            fn stop(&self) {}
        }
        let m = broker_status(&B);
        let mut wire = Vec::new();
        crabitty_session_proto::Encoder::new(crabitty_session_proto::MAX_MAX_FRAME, false)
            .encode(
                &crabitty_session_proto::Message::Control(m.clone()),
                &mut wire,
            )
            .expect("within the caps");
        let ControlMsg::BrokerLinkStatusReply { limits, .. } = m else {
            panic!()
        };
        assert_eq!(limits.len(), 64);
    }

    /// 10.3 (J2): a push target must name the relay the daemon is enrolled
    /// with.
    #[test]
    fn a_push_target_on_another_relay_is_refused() {
        use crabitty_session_proto::msg::{
            HeartbeatResult, RelayEnrollment, RelayStatusReply, WatchGranted, WatchRequest,
        };
        struct Relay(Option<&'static str>);
        impl crate::msg::RelayPort for Relay {
            fn watch_request(&self, _r: WatchRequest) -> Result<WatchGranted, String> {
                Err(String::new())
            }
            fn install(&self, _g: WatchGranted) -> Result<(), String> {
                Ok(())
            }
            fn enroll(&self, _u: &str, _t: &str) -> Result<(), String> {
                Ok(())
            }
            fn status(&self) -> RelayStatusReply {
                RelayStatusReply {
                    enrollment: self.0.map(|u| RelayEnrollment {
                        url: u.into(),
                        key_id: String::new(),
                        interval_s: 60,
                        deadline_s: 180,
                        last: HeartbeatResult::Never,
                        watchers: 0,
                    }),
                    watching: Vec::new(),
                }
            }
        }
        let ours = Relay(Some("https://relay.example/base"));
        assert!(push_relay_refusal(Some(&ours), "https://relay.example/base").is_none());
        assert!(push_relay_refusal(Some(&ours), "HTTPS://RELAY.example:443/base").is_none());
        for other in [
            "https://other.example/base",
            "https://relay.example/other",
            "https://relay.example:8443/base",
            "not a url",
        ] {
            let r = push_relay_refusal(Some(&ours), other);
            assert!(
                matches!(
                    r,
                    Some(ControlMsg::Error {
                        code: ErrorCode::Invalid,
                        ..
                    })
                ),
                "{other}: {r:?}"
            );
        }
        assert!(push_relay_refusal(Some(&Relay(None)), "https://relay.example/base").is_some());
        assert!(push_relay_refusal(None, "https://relay.example/base").is_some());
    }

    /// Mobile spec 18.3: `device.left { key_id, name }`, the name marked
    /// untrusted and cleaned on the way out.
    #[test]
    fn device_left_carries_its_schema_and_untrusted_name() {
        let host = crabitty_notify::HostRef {
            id: "3f9c0a1e5b7d2c48".into(),
            label: "prod1".into(),
            tags: Vec::new(),
        };
        let e = device_left_event(&host, &KeyId([0xab; 16]), "phone\u{1b}[31m", 1);
        assert_eq!(e.kind, crabitty_notify::EventKind::DeviceLeft);
        assert_eq!(e.kind.as_type(), "device.left");
        assert_eq!(e.data["key_id"], "ab".repeat(16));
        assert_eq!(e.data.len(), 2);
        assert_eq!(e.untrusted, vec!["data.name".to_owned()]);
        let back = crabitty_notify::Event::from_json(
            &e.to_json(),
            &crabitty_notify::EventLimits::default(),
        )
        .unwrap();
        assert!(!back.data["name"].as_str().unwrap().contains('\u{1b}'));
    }

    /// `DeviceLeave` is a paired device's own request: no admin rule, no
    /// transport refusal before the leave's own check (local and SSH peers
    /// get `Invalid`, not `Forbidden`), never daemon-to-client.
    #[test]
    fn device_leave_is_checked_by_its_own_rule() {
        let c = ControlMsg::DeviceLeave;
        assert!(!admin_only(&c) && !device_only(&c) && !daemon_to_client(&c));
        for kind in [
            PeerKind::Local,
            PeerKind::Ssh,
            PeerKind::Tls,
            PeerKind::Broker,
        ] {
            assert!(transport_refusal(&c, &peer(kind, Some(&"ab".repeat(16)))).is_none());
        }
    }

    #[test]
    fn device_key_ids_parse_from_the_peer() {
        let p = peer(PeerKind::Tls, Some(&"0f".repeat(16)));
        assert_eq!(key_id_of(&p), Some(KeyId([0x0f; 16])));
        assert_eq!(key_id_of(&peer(PeerKind::Tls, Some("0F"))), None);
        assert_eq!(key_id_of(&peer(PeerKind::Local, None)), None);
    }
}
