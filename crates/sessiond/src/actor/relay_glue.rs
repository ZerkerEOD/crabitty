//! The actor's side of the relay agent and watchers (spec 15): the seven
//! relay control requests, answered on a worker by the relay service, and
//! the watchers' diagnostic shown on the next attach (15.4).

use crabitty_session_proto::ids::SessionId;
use crabitty_session_proto::msg::{
    ClientKind, ControlMsg, ErrorAbout, ErrorCode, Notification, Role,
};
use crabitty_session_proto::text;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::{Actor, now_ms};
use crate::msg::{AccessAction, ConnId, RelayMsg};

/// The banner's title.
const DIAGNOSTIC_TITLE: &str = "Relay unreachable";
/// Longest diagnostic body kept (the `Notification` body cap).
const DIAGNOSTIC_MAX: usize = 1024;
/// Admin relay requests answered at once (each holds a worker thread
/// until the relay agent answers, at most `relay::REPLY_WAIT`); more are
/// refused as busy.
pub(crate) const RELAY_WORKERS: usize = 8;

/// The actor's relay state.
#[derive(Debug, Default)]
pub(crate) struct RelayGlue {
    /// A relay watcher's diagnostic (15.4), shown on the next attach.
    pub diagnostic: Option<String>,
    /// Admin requests being answered on workers.
    pub workers: Arc<AtomicUsize>,
    /// Admin requests (relay, `tmux adopt`) refused to peers that may not
    /// make them, in all.
    pub refused: u64,
    /// The peer of the current run of refusals (logged once, at its
    /// first refusal) and how many the run has.
    pub run: Option<(String, u64)>,
}

impl RelayGlue {
    /// Counts one refusal of `who`'s admin request `what` (`relay`, `tmux
    /// adopt`); returns the lines to log: the first refusal of a run (a
    /// new peer starts a new run, closing the last).
    pub(crate) fn refuse(&mut self, who: String, what: &str) -> Vec<String> {
        self.refused += 1;
        if let Some((p, n)) = &mut self.run
            && *p == who
        {
            *n += 1;
            return Vec::new();
        }
        let mut out: Vec<String> = self.end_run().into_iter().collect();
        out.push(format!(
            "an admin {what} request of {who} was refused (not an admin with a read-write ceiling)"
        ));
        self.run = Some((who, 1));
        out
    }

    /// Ends the run of refusals; its count when it had more than one.
    pub(crate) fn end_run(&mut self) -> Option<String> {
        match self.run.take() {
            Some((p, n)) if n > 1 => Some(format!("{n} admin requests of {p} were refused")),
            _ => None,
        }
    }
}

/// Decrements the worker count however the worker ends.
struct WorkerSlot(Arc<AtomicUsize>);

impl Drop for WorkerSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// A short, log-safe identity of a peer.
fn peer_text(i: &crate::msg::ConnInfo) -> String {
    format!(
        "{:?} peer uid {} pid {} ({:?} client)",
        i.peer.kind,
        i.peer.uid.map_or_else(|| "?".into(), |u| u.to_string()),
        i.peer.pid.map_or_else(|| "?".into(), |p| p.to_string()),
        i.kind
    )
}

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
    /// Enrolment and watch changes of admins are recorded in the access
    /// log (16.5) whatever their outcome; refusals are counted, and the
    /// first of a run of refusals of one peer is logged with its identity.
    /// At most [`RELAY_WORKERS`] admin requests are answered at once.
    pub(super) fn relay_request(&mut self, conn: ConnId, m: ControlMsg) {
        // A root service reports to no relay (remote-sessions spec 34.5):
        // only the status, which changes nothing, is answered.
        if self.cfg.root && !matches!(m, ControlMsg::RelayStatus) {
            self.error(
                conn,
                ErrorCode::Unsupported,
                crate::root::RELAY_RUNTIME,
                ErrorAbout::Request,
            );
            return;
        }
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
            // Supporter-services 13.1 (found missing by exit test 4 at J2):
            // answered for every local and SSH peer, and for a network peer
            // only when its device is an admin.
            let network_non_admin = self.h.port(conn).is_some_and(|i| {
                matches!(
                    i.peer.kind,
                    crabitty_session_transport::PeerKind::Tls
                        | crabitty_session_transport::PeerKind::Broker
                        | crabitty_session_transport::PeerKind::Shared
                ) && !i.peer.admin
            });
            if network_non_admin {
                self.admin_refused(conn, "relay");
                return;
            }
            self.send(conn, ControlMsg::RelayStatusReply(relay.status()));
            return;
        }
        if !self.relay_admin(conn) {
            self.admin_refused(conn, "relay");
            return;
        }
        if let Some(line) = self.relay.end_run() {
            eprintln!("{}: relay: {line}", crabitty_brand::SESSION_BINARY_NAME);
        }
        let workers = Arc::clone(&self.relay.workers);
        if workers.fetch_add(1, Ordering::AcqRel) >= RELAY_WORKERS {
            workers.fetch_sub(1, Ordering::AcqRel);
            self.error(
                conn,
                ErrorCode::Limited,
                "too many relay requests at once; try again",
                ErrorAbout::Request,
            );
            return;
        }
        let slot = WorkerSlot(workers);
        let action = match &m {
            ControlMsg::RelayEnroll { .. } => Some(AccessAction::Enroll),
            ControlMsg::IdentityRequest => None,
            _ => Some(AccessAction::Watch),
        };
        if let Some(a) = action {
            self.access(Some(conn), a, None, None);
        }
        // The slot moves into the worker; a worker that never starts
        // drops it here.
        self.answer_later(conn, "relay", move || {
            let _slot = slot;
            relay.answer(true, m)
        });
    }

    /// Refuses an admin request `what` (6.4) of a peer that may not make
    /// it: answers `Forbidden`, counts it and logs what
    /// [`RelayGlue::refuse`] says.
    pub(super) fn admin_refused(&mut self, conn: ConnId, what: &str) {
        let who = self
            .h
            .port(conn)
            .map_or_else(|| "an unknown peer".to_string(), |i| peer_text(&i));
        for line in self.relay.refuse(who, what) {
            eprintln!("{}: {what}: {line}", crabitty_brand::SESSION_BINARY_NAME);
        }
        self.error(
            conn,
            ErrorCode::Forbidden,
            "an admin request (an admin peer with a read-write ceiling, not attached read-only)",
            ErrorAbout::Request,
        );
    }

    /// A message from the relay threads.
    pub(super) fn relay_msg(&mut self, m: RelayMsg) {
        match m {
            RelayMsg::Diagnostic(d) => {
                self.relay.diagnostic = Some(text::sanitize(&d, DIAGNOSTIC_MAX));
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
        if self.relay.diagnostic.is_none() {
            return;
        }
        let shown_here = self.h.port(conn).is_some_and(|i| {
            i.peer.admin
                && matches!(
                    i.kind,
                    ClientKind::Gui | ClientKind::Tui | ClientKind::Mobile
                )
        });
        if !shown_here {
            return;
        }
        let Some(body) = self.relay.diagnostic.take() else {
            return;
        };
        let delivery = Notification {
            event_id: crabitty_notify::new_ulid(now_ms()),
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
            self.relay.diagnostic = Some(body);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::RelayGlue;

    #[test]
    fn the_first_refusal_of_a_run_is_logged_and_the_run_is_counted() {
        let mut g = RelayGlue::default();
        let first = g.refuse("peer a".into(), "relay");
        assert_eq!(first.len(), 1);
        assert!(first[0].contains("peer a"), "{first:?}");
        assert!(first[0].contains("admin relay request"), "{first:?}");
        assert!(g.refuse("peer a".into(), "relay").is_empty());
        // A refused `tmux adopt` belongs to the same run (one peer).
        assert!(g.refuse("peer a".into(), "tmux adopt").is_empty());
        // Another peer closes the run (its count) and starts its own.
        let other = g.refuse("peer b".into(), "tmux adopt");
        assert_eq!(other.len(), 2, "{other:?}");
        assert!(other[0].contains("3 admin requests of peer a"), "{other:?}");
        assert!(other[1].contains("peer b"), "{other:?}");
        assert!(other[1].contains("admin tmux adopt request"), "{other:?}");
        assert_eq!(g.refused, 4);
        // An admin request ends the run; a single refusal needs no count.
        assert_eq!(g.end_run(), None);
        assert_eq!(g.refuse("peer b".into(), "relay").len(), 1);
    }
}
