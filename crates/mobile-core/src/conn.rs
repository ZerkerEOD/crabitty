//! A phone connection to a host (mobile spec 7.1, 7.3, 18.4): every
//! connection the phone opens to a paired host carries the notice sink, so
//! a `DaemonRotation` or `NotifyEpoch` the daemon sends on it is handled
//! wherever it arrives (the terminal link, the push registration, the
//! agents channel, ticket renewal, the session list, leaving): verified and
//! stored by `DeviceAgent::on_notice` with that connection's exporter,
//! acknowledged (`RotationAck`, `NotifyEpochAck`), and announced on the
//! core's signal bus (`Signal::NotifyEpoch`, `Signal::KeyChanged`; a
//! promoted rotation re-keys the host at the next connection,
//! `Signal::HostRekeyed`).
//!
//! [`open`] is the one constructor of such a connection over a transport
//! the device agent dialled; the terminal link, which reconnects through
//! its own dialler, builds the same [`HostSink`] with [`HostSink::new`].

use std::sync::{Arc, Mutex, PoisonError, Weak};

use hermitty_crypto::KeyId;
use hermitty_device_agent::{Connected, NoticeAction, Route};
use hermitty_session_client::{
    ClientError, Connection, DaemonNotice, HelloOptions, NoticeReply, NoticeSink,
};
use hermitty_session_proto::msg::{ClientKind, Role};

use crate::api::DeviceRole;
use crate::api::ctx::{Ctx, Signal};

/// The role a connection's hello gives this device (supporter-services
/// 7.3): read-only under a read-only ceiling, admin when the daemon calls
/// it an admin peer, otherwise read-write. A host may lower (or raise
/// again) a device's role after the pairing; the hello of each new
/// connection says what holds now.
pub(crate) fn hello_role(admin: bool, ceiling: Role) -> DeviceRole {
    match (ceiling, admin) {
        (Role::ReadOnly, _) => DeviceRole::ReadOnly,
        (Role::ReadWrite, true) => DeviceRole::Admin,
        (Role::ReadWrite, false) => DeviceRole::ReadWrite,
    }
}

fn rank(r: DeviceRole) -> u8 {
    match r {
        DeviceRole::ReadOnly => 0,
        DeviceRole::ReadWrite => 1,
        DeviceRole::Admin => 2,
    }
}

/// The lower of two roles (the effective role: never more than the
/// pairing gave, never more than the host allows now).
pub(crate) fn lower(a: DeviceRole, b: DeviceRole) -> DeviceRole {
    if rank(b) < rank(a) { b } else { a }
}

/// The frame cap over direct TLS (7.1).
pub(crate) const MAX_FRAME_DIRECT: u32 = 256 << 10;
/// The frame cap through the broker (7.3).
pub(crate) const MAX_FRAME_HOSTED: u32 = 64 << 10;

/// Handles one `DaemonRotation` or `NotifyEpoch` of a connection
/// (`DeviceAgent::on_notice` with that connection's exporter, 7.3).
pub(crate) type NoticeFn = dyn Fn(DaemonNotice) -> NoticeAction + Send + Sync;

/// Where a sink reports what a notice changed.
pub(crate) trait NoticeReport: Send + Sync {
    /// `host` moved to a new (or repeated) `K_notify` epoch.
    fn epoch(&self, host: &str, epoch: u32);
    /// A notice was an invalid rotation: the host is marked (6.5).
    fn key_changed(&self, host: &str);
}

/// The product's report: the core's signal bus.
pub(crate) struct Broadcast(pub Weak<Ctx>);

impl NoticeReport for Broadcast {
    fn epoch(&self, host: &str, epoch: u32) {
        if let Some(ctx) = self.0.upgrade() {
            ctx.broadcast(&Signal::NotifyEpoch {
                host: ctx.term.current_id(host),
                epoch,
            });
        }
    }

    fn key_changed(&self, host: &str) {
        if let Some(ctx) = self.0.upgrade() {
            ctx.broadcast(&Signal::KeyChanged {
                host: ctx.term.current_id(host),
            });
        }
    }
}

/// The notice sink of every phone connection to a host (18.4, 7.3).
pub(crate) struct HostSink {
    host: String,
    /// The current connection's handler (the terminal link's changes with
    /// each reconnect); `None`: nothing to verify against yet.
    handler: Box<dyn Fn() -> Option<Arc<NoticeFn>> + Send + Sync>,
    report: Arc<dyn NoticeReport>,
    /// Set to the reason shown when a notice closed the connection.
    closed: Option<Arc<Mutex<Option<String>>>>,
}

impl HostSink {
    pub(crate) fn new(
        host: String,
        handler: Box<dyn Fn() -> Option<Arc<NoticeFn>> + Send + Sync>,
        report: Arc<dyn NoticeReport>,
        closed: Option<Arc<Mutex<Option<String>>>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            host,
            handler,
            report,
            closed,
        })
    }
}

impl NoticeSink for HostSink {
    fn notice(&self, n: DaemonNotice) -> NoticeReply {
        let action = (self.handler)().map_or(NoticeAction::Forward, |f| f(n));
        match action {
            NoticeAction::Forward => NoticeReply::Continue,
            NoticeAction::AckEpoch { epoch } => {
                self.report.epoch(&self.host, epoch);
                NoticeReply::AckEpoch { epoch }
            }
            NoticeAction::Ack { next_key_id } => NoticeReply::Ack { next_key_id },
            NoticeAction::Close { key_changed } => {
                if key_changed {
                    self.report.key_changed(&self.host);
                }
                if let Some(c) = &self.closed {
                    *c.lock().unwrap_or_else(PoisonError::into_inner) = Some(if key_changed {
                        "the host's key changed: pair again".into()
                    } else {
                        "the host sent an invalid notice".into()
                    });
                }
                NoticeReply::Close
            }
        }
    }
}

/// A phone connection to `asked` over a transport the device agent dialled
/// (7.1, 7.3, 18.4): a promoted rotation re-keys the host first (every
/// module before this connection is used), the hello is `Mobile` with
/// every feature this build offers and the route's frame cap, and the
/// notice sink is set before any request.
pub(crate) fn open(ctx: &Arc<Ctx>, asked: &KeyId, c: Connected) -> Result<Connection, ClientError> {
    ctx.key_seen(asked, &c.daemon_key);
    ctx.flush_rekeys();
    let key = c.daemon_key.key_id();
    let mut hello = HelloOptions::new(ClientKind::Mobile, &ctx.config.app_version);
    hello.max_frame = match c.route {
        Route::Direct(_) => MAX_FRAME_DIRECT,
        Route::Broker { .. } => MAX_FRAME_HOSTED,
    };
    let mut conn = Connection::open(c.transport, hello)?;
    let weak = Arc::downgrade(ctx);
    let (w, exporter) = (weak.clone(), c.exporter);
    let handler: Arc<NoticeFn> = Arc::new(move |n| {
        w.upgrade()
            .and_then(|ctx| ctx.agent().ok().map(|a| a.on_notice(&key, &exporter, n)))
            .unwrap_or(NoticeAction::Forward)
    });
    conn.set_notice_sink(HostSink::new(
        key.hex(),
        Box::new(move || Some(Arc::clone(&handler))),
        Arc::new(Broadcast(weak)),
        None,
    ));
    Ok(conn)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hello_gives_a_role_and_the_lower_one_holds() {
        use DeviceRole::{Admin, ReadOnly, ReadWrite};
        assert_eq!(hello_role(true, Role::ReadOnly), ReadOnly);
        assert_eq!(hello_role(false, Role::ReadOnly), ReadOnly);
        assert_eq!(hello_role(false, Role::ReadWrite), ReadWrite);
        assert_eq!(hello_role(true, Role::ReadWrite), Admin);
        for (a, b, want) in [
            (Admin, ReadOnly, ReadOnly),
            (ReadOnly, Admin, ReadOnly),
            (Admin, ReadWrite, ReadWrite),
            (ReadWrite, Admin, ReadWrite),
            (Admin, Admin, Admin),
            (ReadWrite, ReadOnly, ReadOnly),
        ] {
            assert_eq!(lower(a, b), want, "{a:?} {b:?}");
        }
    }
}
