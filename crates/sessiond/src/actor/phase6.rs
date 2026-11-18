//! The actor's dispatch of the Phase 6 kinds (`docs/specs/supporter-
//! services.md` 6.4, 6.6, 27.2.1) to the ports of `crate::msg`. WP-0
//! (integration owner).
//!
//! The actor enforces what the spec fixes per kind before a port sees a
//! request, so no port can forget it (threat model 9 items 6 and 7):
//! - daemon-to-client kinds sent by a client are protocol errors;
//! - `ServiceSet`, `EnrollNonce`, `EnrollOverSsh` and `Dial` never on a
//!   `Tls` or `Broker` connection (6.6); `DeviceProof` and `Dial` only from
//!   a local peer (7.4, 6.5);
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

use hermitty_session_proto::msg::{ControlMsg, ErrorAbout, ErrorCode};
use hermitty_session_transport::{PeerInfo, PeerKind};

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
        C::SyncStatus => Route::Sync,
        C::ManagedApply { .. } => Route::Managed,
        C::TicketRenew => Route::Ticket,
        C::Dial { .. } => Route::Dial,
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
    )
}

/// The kinds a paired device sends for itself.
fn device_only(c: &ControlMsg) -> bool {
    use ControlMsg as C;
    matches!(
        c,
        C::RotateDeviceKey { .. }
            | C::RotationAck { .. }
            | C::WatchPaired { .. }
            | C::PushTarget { .. }
            | C::TicketRenew
            | C::JoinFetch { .. }
    )
}

fn network(p: &PeerInfo) -> bool {
    matches!(p.kind, PeerKind::Tls | PeerKind::Broker)
}

/// The refusal of 6.6 and 6.4's transport rules, if any.
fn transport_refusal(c: &ControlMsg, p: &PeerInfo) -> Option<&'static str> {
    use ControlMsg as C;
    match c {
        C::PairRequest { .. } => Some("this connection is already past pairing"),
        C::ServiceSet { .. } | C::EnrollNonce | C::EnrollOverSsh { .. } | C::Dial { .. }
            if network(p) =>
        {
            Some("not over a network connection")
        }
        C::DeviceProof { .. } | C::Dial { .. } if p.kind != PeerKind::Local => {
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
        for c in conns {
            self.error(
                c,
                ErrorCode::Forbidden,
                "this device was revoked",
                ErrorAbout::Request,
            );
            self.close_conn(c);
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
        let Some(r) = route(&c) else {
            return;
        };
        match r {
            Route::Devices => match self.ports.devices.clone() {
                Some(d) => {
                    let tls = info.exporter.clone();
                    self.on_worker(conn, move || d.answer(&peer, conn, c, tls.as_deref()));
                }
                None => {
                    self.send(conn, unsupported("device registry (not built yet)"));
                }
            },
            Route::Services => match self.ports.services.clone() {
                Some(s) => self.on_worker(conn, move || s.answer(&peer, c)),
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
            Route::Dial => {
                self.send(conn, unsupported("dialler (not built yet)"));
            }
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use hermitty_session_proto::msg::{DeviceRole, DialTarget, InviteVia, Role, ServiceKind};
    use hermitty_session_transport::DeviceRef;

    fn peer(kind: PeerKind, device: Option<&str>) -> PeerInfo {
        PeerInfo {
            kind,
            admin: true,
            pid: None,
            uid: None,
            bridge_addr: None,
            device: device.map(|k| DeviceRef { key_id: k.into() }),
            role_ceiling: Role::ReadWrite,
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
        use hermitty_session_proto::msg::{IdentityWhich, ServiceKind as S};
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

    #[test]
    fn device_key_ids_parse_from_the_peer() {
        let p = peer(PeerKind::Tls, Some(&"0f".repeat(16)));
        assert_eq!(key_id_of(&p), Some(KeyId([0x0f; 16])));
        assert_eq!(key_id_of(&peer(PeerKind::Tls, Some("0F"))), None);
        assert_eq!(key_id_of(&peer(PeerKind::Local, None)), None);
    }
}
