//! The actor's side of the relay agent and watchers (spec 15): the seven
//! relay control requests, answered on a worker by the relay service, and
//! the watchers' diagnostic shown on the next attach (15.4).

use hermitty_session_proto::ids::SessionId;
use hermitty_session_proto::msg::{
    ClientKind, ControlMsg, ErrorAbout, ErrorCode, Notification, Role,
};
use hermitty_session_proto::text;

use super::{Actor, now_ms};
use crate::msg::{AccessAction, ConnId, RelayMsg};

/// The banner's title.
const DIAGNOSTIC_TITLE: &str = "Relay unreachable";
/// Longest diagnostic body kept (the `Notification` body cap).
const DIAGNOSTIC_MAX: usize = 1024;

impl Actor {
    /// Whether `conn` may make an admin request (6.4): an admin peer with
    /// a read-write ceiling and no read-only attachment on it.
    pub(super) fn relay_admin(&self, conn: ConnId) -> bool {
        self.h
            .port(conn)
            .is_some_and(|i| i.peer.admin && i.peer.role_ceiling == Role::ReadWrite)
            && self.attachment_role(conn) != Some(Role::ReadOnly)
    }

    /// The relay requests (15.2): every one but `RelayStatus` is an admin
    /// request (6.4), answered on a worker by the relay service.
    /// Enrolment and watch changes are recorded in the access log (16.5)
    /// whatever their outcome.
    pub(super) fn relay_request(&self, conn: ConnId, m: ControlMsg) {
        let Some(relay) = self.ports.relay.clone() else {
            self.error(
                conn,
                ErrorCode::Unsupported,
                "this daemon runs no relay agent",
                ErrorAbout::Request,
            );
            return;
        };
        // The status is a snapshot that never blocks, and a refusal needs
        // nothing: both are answered here, so only an admin's requests
        // start a worker.
        if matches!(m, ControlMsg::RelayStatus) {
            self.send(conn, ControlMsg::RelayStatusReply(relay.status()));
            return;
        }
        if !self.relay_admin(conn) {
            self.error(
                conn,
                ErrorCode::Forbidden,
                "an admin request",
                ErrorAbout::Request,
            );
            return;
        }
        let action = match &m {
            ControlMsg::RelayEnroll { .. } => Some(AccessAction::Enroll),
            ControlMsg::IdentityRequest => None,
            _ => Some(AccessAction::Watch),
        };
        if let Some(a) = action {
            self.access(Some(conn), a, None, None);
        }
        self.answer_later(conn, "relay", move || relay.answer(true, m));
    }

    /// A message from the relay threads.
    pub(super) fn relay_msg(&mut self, m: RelayMsg) {
        match m {
            RelayMsg::Diagnostic(d) => {
                self.relay_diagnostic = Some(text::sanitize(&d, DIAGNOSTIC_MAX));
            }
            // `relay status` reads the service's own snapshot; the bus
            // already carried the watched host's event.
            RelayMsg::Heartbeat(_) | RelayMsg::Watch { .. } => {}
        }
    }

    /// Shows a pending relay diagnostic to a person's client that just
    /// attached (GUI or in-terminal, an admin peer: the relay is this
    /// user's), once.
    pub(super) fn relay_banner(&mut self, conn: ConnId, sid: SessionId) {
        if self.relay_diagnostic.is_none() {
            return;
        }
        let shown_here = self.h.port(conn).is_some_and(|i| {
            i.peer.admin && matches!(i.kind, ClientKind::Gui | ClientKind::Tui | ClientKind::Mobile)
        });
        if !shown_here {
            return;
        }
        let Some(body) = self.relay_diagnostic.take() else {
            return;
        };
        let delivery = Notification {
            event_id: hermitty_notify::new_ulid(now_ms()),
            title: DIAGNOSTIC_TITLE.into(),
            body,
            urgency: 1,
            session: Some(sid),
            pane: None,
            plugin: None,
        };
        let body = delivery.body.clone();
        if !self.send(conn, ControlMsg::Notify { delivery }) {
            // Not delivered: keep it for the next attach.
            self.relay_diagnostic = Some(body);
        }
    }
}
