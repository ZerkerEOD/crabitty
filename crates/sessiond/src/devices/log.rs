//! The access-log kinds of the device registry (supporter-services spec
//! 4.2, Phase 5 spec 16.5): `pair`, `revoke`, `role_change`,
//! `device_key_rotate`, `daemon_key_rotate`, `bind_change`,
//! `grant_deposit` and `auth_failure_summary` (the last three are written
//! by the listener and the service agent; the vocabulary lives here so
//! every writer uses the same names), and `device_leave` (mobile spec
//! 18.2: a paired device removed itself with `DeviceLeave`).
//!
//! A record carries key ids, roles, names (sanitised at entry) and
//! counts, never a secret, a proof, a wrap or a key.

use std::sync::Arc;

use hermitty_session_transport::{PeerInfo, PeerKind};

use crate::msg::{AccessAction, AccessRecord, Persist};

/// What a device-registry access-log record is about (4.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DeviceLogKind {
    /// A device paired (invitation, SSH bootstrap, `DeviceAdd`).
    Pair,
    /// A device revoked or expired.
    Revoke,
    /// A device's role, name or expiry changed.
    RoleChange,
    /// A device rotated its key (7.7).
    DeviceKeyRotate,
    /// The daemon key rotation was announced or completed (7.7).
    DaemonKeyRotate,
    /// The TLS listener's address changed (6.1; LISTEN).
    BindChange,
    /// A grant was deposited (9.6; SERVICES).
    GrantDeposit,
    /// Failed authentications and rate-limit hits, summarised (6.3).
    AuthFailureSummary,
    /// A paired device removed itself (`DeviceLeave`, mobile spec 18.2).
    DeviceLeave,
}

impl DeviceLogKind {
    /// The record's name in the log (4.2).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pair => "pair",
            Self::Revoke => "revoke",
            Self::RoleChange => "role_change",
            Self::DeviceKeyRotate => "device_key_rotate",
            Self::DaemonKeyRotate => "daemon_key_rotate",
            Self::BindChange => "bind_change",
            Self::GrantDeposit => "grant_deposit",
            Self::AuthFailureSummary => "auth_failure_summary",
            Self::DeviceLeave => "device_leave",
        }
    }
}

/// One device-registry record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceLogRecord {
    /// Daemon wall clock (Unix ms).
    pub time_ms: u64,
    /// What.
    pub kind: DeviceLogKind,
    /// Who asked (`None`: the daemon itself, an expiry or a summary).
    pub peer: Option<PeerInfo>,
    /// Key ids, roles, names and counts only (at most 256 bytes once
    /// written).
    pub detail: String,
}

/// Where the device registry writes its records.
pub trait DeviceLog: Send + Sync {
    /// Appends a record (never blocks for long).
    fn record(&self, r: DeviceLogRecord);
}

/// The daemon's access log (`crate::persist`) as a [`DeviceLog`]: each
/// kind is its own access-log action (4.2).
pub struct PersistLog(pub Arc<dyn Persist>);

impl std::fmt::Debug for PersistLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PersistLog")
    }
}

impl DeviceLogKind {
    /// The access-log action of this kind.
    #[must_use]
    pub fn action(self) -> AccessAction {
        match self {
            Self::Pair => AccessAction::Pair,
            Self::Revoke => AccessAction::Revoke,
            Self::RoleChange => AccessAction::RoleChange,
            Self::DeviceKeyRotate => AccessAction::DeviceKeyRotate,
            Self::DaemonKeyRotate => AccessAction::DaemonKeyRotate,
            Self::BindChange => AccessAction::BindChange,
            Self::GrantDeposit => AccessAction::GrantDeposit,
            Self::AuthFailureSummary => AccessAction::AuthFailureSummary,
            // The access log has no `device_leave` action yet (its kinds
            // are `crate::msg`'s): written as a revocation whose detail
            // says `(left)` until the integration owner adds it.
            Self::DeviceLeave => AccessAction::Revoke,
        }
    }
}

/// The access record of `r` (see [`PersistLog`]).
#[must_use]
pub fn access_record(r: &DeviceLogRecord) -> AccessRecord {
    let p = r.peer.as_ref();
    AccessRecord {
        time_ms: r.time_ms,
        action: r.kind.action(),
        session: None,
        client_kind: None,
        role: p.map(|p| p.role_ceiling),
        transport: p.map_or(PeerKind::Local, |p| p.kind),
        pid: p.and_then(|p| p.pid),
        uid: p.and_then(|p| p.uid),
        bridge_addr: p.and_then(|p| p.bridge_addr.clone()),
        detail: Some(r.detail.clone()),
    }
}

impl DeviceLog for PersistLog {
    fn record(&self, r: DeviceLogRecord) {
        self.0.access(access_record(&r));
    }
}
