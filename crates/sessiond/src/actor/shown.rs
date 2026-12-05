//! Who shows a session (feature `SHOWN`): the place each client said it is
//! shown in (`ClientPlace`), the list of every view of every session a
//! connection may list (`SessionShown`, sent right after each
//! `SessionTree`), and the request that brings another client's window to
//! the front (`RaiseView`, answered `RaiseDone`; the raised client is sent
//! `RaiseAsked`).
//!
//! - **What a client says is kept with its attachment.** A place is kept
//!   per client id, so a resumed attachment keeps it, and it goes with the
//!   attachment. A connection that is not attached has no place. What a
//!   guest's client says is not kept at all: a guest's view is never sent
//!   with a process, a window or a raise.
//! - **Who reads what.** Every list passes through
//!   `shown::strip_guest_views`; a guest reader's list through
//!   `shown::strip_for_guest` too. A guest is only told about the sessions
//!   of its scope, exactly as its `SessionTree` is.
//! - **A raise goes only within one account.** `RaiseAsked` is sent only
//!   when the asker and the client named are connections of the same
//!   account (`same_account`), neither from another account, the
//!   client named is attached to the session named, and it said
//!   `raise = true`. The activation token is passed on as it came: what it
//!   means is the desktop's business. `RaiseDone { sent }` says whether it
//!   was sent; whether the window came forward is for its desktop to
//!   decide.

use std::collections::HashMap;

use crabitty_session_proto::features;
use crabitty_session_proto::ids::{ClientId, PaneId, SessionId, TabId};
use crabitty_session_proto::msg::ControlMsg;
use crabitty_session_proto::shown::{
    PROCESS_TAG_LEN, SHOWN_SESSIONS_MAX, SHOWN_VIEWS_MAX, SHOWN_VIEWS_TOTAL_MAX, ShownSession,
    ShownView, strip_for_guest, strip_guest_views,
};
use crabitty_session_transport::PeerKind;

use super::Actor;
use crate::msg::ConnId;

/// What one client said about where it is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Place {
    /// The random tag of its process.
    pub(super) process: [u8; PROCESS_TAG_LEN],
    /// Its window's number in that process.
    pub(super) window: u64,
    /// It can bring that window to the front when asked.
    pub(super) raise: bool,
}

/// The actor's state for who shows a session.
#[derive(Debug, Default)]
pub(super) struct Shown {
    /// The place each client said it is shown in, by client id.
    places: HashMap<ClientId, Place>,
}

impl Actor {
    /// `ClientPlace`: kept for the connection's attachment; nothing for a
    /// connection that is not attached or that is a guest's.
    pub(super) fn client_place(
        &mut self,
        conn: ConnId,
        process: [u8; PROCESS_TAG_LEN],
        window: u64,
        raise: bool,
    ) {
        // Places of attachments that went are dropped here, so the map
        // holds at most one entry per live attachment and one new one.
        let clients = &self.clients;
        self.shown.places.retain(|c, _| clients.contains_key(c));
        if self.is_guest(conn) {
            return;
        }
        let Some(id) = self.attached_client(conn) else {
            return;
        };
        if self.clients.get(&id).is_none_or(|s| s.guest) {
            return;
        }
        self.shown.places.insert(
            id,
            Place {
                process,
                window,
                raise,
            },
        );
    }

    /// The place `id` said it is shown in, while it is attached.
    pub(super) fn place_of(&self, id: ClientId) -> Option<Place> {
        self.clients
            .contains_key(&id)
            .then(|| self.shown.places.get(&id).copied())
            .flatten()
    }

    /// The views of `sessions` (in that order) as `conn` may be told them,
    /// within the limits of one `SessionShown`. A session nobody shows is
    /// left out.
    pub(super) fn shown_list(&self, conn: ConnId, sessions: &[SessionId]) -> Vec<ShownSession> {
        let mut out = Vec::new();
        let mut total = 0usize;
        for sid in sessions {
            if out.len() >= SHOWN_SESSIONS_MAX || total >= SHOWN_VIEWS_TOTAL_MAX {
                break;
            }
            let Some(s) = self.sessions.get(sid) else {
                continue;
            };
            if !self.overview_sees(conn, s) {
                continue;
            }
            let room = SHOWN_VIEWS_MAX.min(SHOWN_VIEWS_TOTAL_MAX - total);
            let views: Vec<ShownView> = s
                .clients
                .iter()
                .filter_map(|id| self.clients.get(id))
                .take(room)
                .map(|slot| {
                    let peer = slot.conn.and_then(|c| self.conn_info(c)).map(|i| i.peer);
                    let (who, _) =
                        super::roster::who_and_label(slot.guest, peer.as_ref(), false, "", |_| {
                            None
                        });
                    let place = self.place_of(slot.id);
                    ShownView {
                        client: slot.id,
                        kind: slot.kind,
                        who,
                        role: slot.role,
                        connected: slot.connected(),
                        process: place.map(|p| p.process),
                        window: place.map(|p| p.window),
                        raise: place.is_some_and(|p| p.raise),
                    }
                })
                .collect();
            if views.is_empty() {
                continue;
            }
            total += views.len();
            out.push(ShownSession {
                session: *sid,
                views,
            });
        }
        strip_guest_views(&mut out);
        if self.is_guest(conn) {
            strip_for_guest(&mut out);
        }
        out
    }

    /// `SessionShown` for `sessions`, to a connection that negotiated the
    /// bit (right after its `SessionTree`).
    pub(super) fn send_shown(&self, conn: ConnId, sessions: &[SessionId]) {
        let takes = self
            .conn_info(conn)
            .is_some_and(|i| i.features & features::SHOWN != 0);
        if !takes {
            return;
        }
        let sessions = self.shown_list(conn, sessions);
        self.send(conn, ControlMsg::SessionShown { sessions });
    }

    /// Whether the connections `a` and `b` are of one account: neither is
    /// a peer from another account, and either both are the daemon's own
    /// account on this computer or over SSH (the only other peers it lets
    /// in; no paired device among them), or both name the same account.
    fn same_account(&self, a: ConnId, b: ConnId) -> bool {
        let (Some(a), Some(b)) = (self.conn_info(a), self.conn_info(b)) else {
            return false;
        };
        let (a, b) = (a.peer, b.peer);
        if a.kind == PeerKind::Shared || b.kind == PeerKind::Shared {
            return false;
        }
        let own = |p: &crabitty_session_transport::PeerInfo| {
            p.device.is_none() && matches!(p.kind, PeerKind::Local | PeerKind::Ssh)
        };
        (own(&a) && own(&b)) || (a.account_id.is_some() && a.account_id == b.account_id)
    }

    /// `RaiseView`: `RaiseAsked` to the client named when the rules of this
    /// file allow it; `RaiseDone` to the asker either way.
    pub(super) fn raise_view(
        &mut self,
        conn: ConnId,
        call: u32,
        session: SessionId,
        client: ClientId,
        token: Option<String>,
        focus: Option<(TabId, PaneId)>,
    ) {
        let target = self.raise_target(conn, session, client);
        let sent = match target {
            Some(to) => self.send(
                to,
                ControlMsg::RaiseAsked {
                    session,
                    token,
                    focus,
                },
            ),
            None => false,
        };
        self.send(conn, ControlMsg::RaiseDone { call, sent });
    }

    /// The connection of `client` when it may be asked to raise its window
    /// for `conn`.
    fn raise_target(&self, conn: ConnId, session: SessionId, client: ClientId) -> Option<ConnId> {
        if self.is_guest(conn) {
            return None;
        }
        let slot = self.clients.get(&client)?;
        if slot.guest || slot.session != session {
            return None;
        }
        let to = slot.conn?;
        if !self.place_of(client).is_some_and(|p| p.raise) {
            return None;
        }
        let takes = self
            .conn_info(to)
            .is_some_and(|i| i.features & features::SHOWN != 0);
        (takes && self.same_account(conn, to)).then_some(to)
    }
}

#[cfg(test)]
mod tests;
