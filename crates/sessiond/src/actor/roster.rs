//! Who is attached to a session (feature `ROSTER`): the daemon tells every
//! client of a session that negotiated the bit, peers from other accounts
//! included, which attachments the session has.
//!
//! When:
//! - once right after `Attached`, to the client that attached;
//! - when somebody attaches, leaves or is closed: the first change goes
//!   out at once, further ones within a second are merged into one;
//! - the focus and typing marks are read on a two-second tick, which runs
//!   only while a session has a client that takes the roster and at least
//!   one other client to tell it about;
//! - never more than one a second to one client, and nothing while what
//!   it would be sent is what it was sent last.
//!
//! What: [`RosterEntry`] and nothing else. A paired device is named by its
//! registry name to an admin receiver and by the owner's account name to
//! every other one. `typing` is one bit read at the ticks: input in the
//! last two ticks. The marks are what the tick read, also in a roster that
//! a change sent between two ticks, so no roster tells more finely when
//! somebody typed. Idle time, the panes a client shows, its window size,
//! its process, account number, address or device key are never sent.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crabitty_session_proto::features;
use crabitty_session_proto::ids::{ClientId, PaneId, SessionId};
use crabitty_session_proto::msg::ControlMsg;
use crabitty_session_proto::sharing::{
    ROSTER_ENTRIES_MAX, ROSTER_LABEL_MAX, RosterEntry, RosterWho,
};
use crabitty_session_proto::text;
use crabitty_session_transport::PeerInfo;

use super::{Actor, wire_pane};
use crate::clients::ClientSlot;
use crate::msg::ConnId;

/// Rosters to one client are at least this far apart.
pub(super) const SEND_EVERY: Duration = Duration::from_secs(1);
/// The focus and typing marks are read this often.
pub(super) const TICK: Duration = Duration::from_secs(2);
/// The owner's label when the daemon cannot tell its account's name.
const OWNER_UNKNOWN: &str = "owner";

/// The daemon's account name for the roster: its passwd entry, else `USER`
/// when that has the form of an account name, else a plain word. Never the
/// account's number.
pub(super) fn owner_label() -> String {
    use crabitty_config::sharing::{AccountRef, Lookup, account_ref, own_uid};
    let name = own_uid()
        .and_then(|uid| Lookup::system().name_of(uid))
        .or_else(|| {
            std::env::var("USER")
                .ok()
                .filter(|u| matches!(account_ref(u), Ok(AccountRef::Name(_))))
        })
        .unwrap_or_else(|| OWNER_UNKNOWN.to_owned());
    text::sanitize(&name, ROSTER_LABEL_MAX)
}

/// What the ticks read of one client.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Sample {
    /// Its connection's input stamp at the last read.
    stamp: u64,
    /// Input came between the last two reads.
    typed_now: bool,
    /// Input came between the two reads before.
    typed_before: bool,
    /// The pane its keys went to at the last read, if its window had
    /// focus.
    focused: Option<PaneId>,
}

impl Sample {
    /// A first read: nothing typed yet.
    pub(super) fn new(stamp: u64, focused: Option<PaneId>) -> Self {
        Self {
            stamp,
            typed_now: false,
            typed_before: false,
            focused,
        }
    }

    /// A read at a tick.
    pub(super) fn tick(&mut self, stamp: u64, focused: Option<PaneId>) {
        self.typed_before = self.typed_now;
        self.typed_now = stamp != self.stamp;
        self.stamp = stamp;
        self.focused = focused;
    }

    /// The one bit that is sent: input in the current or the previous
    /// tick.
    pub(super) fn typing(&self) -> bool {
        self.typed_now || self.typed_before
    }
}

/// One receiving connection: what it was sent last and when, and when a
/// roster is owed to it.
#[derive(Debug)]
pub(super) struct Out {
    session: SessionId,
    last: Option<(Instant, Vec<RosterEntry>)>,
    due: Option<Instant>,
}

impl Out {
    pub(super) fn new(session: SessionId) -> Self {
        Self {
            session,
            last: None,
            due: None,
        }
    }

    /// The receiver's newest roster at `now`: `Some` to send now. `None`
    /// when it is what was sent last (and nothing is owed any more), or
    /// when the last one went out less than [`SEND_EVERY`] ago; it is then
    /// owed at the end of that second, when it is made again.
    pub(super) fn offer(
        &mut self,
        entries: Vec<RosterEntry>,
        now: Instant,
    ) -> Option<Vec<RosterEntry>> {
        if self.last.as_ref().is_some_and(|(_, e)| *e == entries) {
            self.due = None;
            return None;
        }
        if let Some(next) = self.last.as_ref().map(|(at, _)| *at + SEND_EVERY)
            && now < next
        {
            self.due = Some(next);
            return None;
        }
        self.due = None;
        self.last = Some((now, entries.clone()));
        Some(entries)
    }

    /// When a roster is owed.
    pub(super) fn due(&self) -> Option<Instant> {
        self.due
    }
}

/// The actor's rosters.
#[derive(Debug, Default)]
pub(crate) struct Rosters {
    /// Per connection that takes the roster.
    out: HashMap<ConnId, Out>,
    /// Per client of a session, what the ticks read.
    samples: HashMap<ClientId, Sample>,
    /// The sessions whose marks the ticks read.
    ticking: BTreeSet<SessionId>,
    /// The next tick, while a session needs one.
    next_tick: Option<Instant>,
}

/// Who an attachment is and its name, for a receiver that is an admin or
/// not. A paired device's own name goes to an admin only.
pub(super) fn who_and_label(
    guest: bool,
    peer: Option<&PeerInfo>,
    admin_receiver: bool,
    owner: &str,
    device_name: impl FnOnce(&PeerInfo) -> Option<String>,
) -> (RosterWho, String) {
    if guest {
        let name = peer.and_then(|p| p.account.clone()).unwrap_or_default();
        return (RosterWho::Account, name);
    }
    match peer {
        Some(p) if p.device.is_some() => {
            let name = if admin_receiver { device_name(p) } else { None };
            (RosterWho::Device, name.unwrap_or_else(|| owner.to_owned()))
        }
        _ => (RosterWho::Owner, owner.to_owned()),
    }
}

impl Actor {
    /// The connection takes the roster: it negotiated the bit and is a
    /// client, not a control connection.
    fn takes_roster(&self, conn: ConnId) -> bool {
        self.h
            .port(conn)
            .is_some_and(|i| i.features & features::ROSTER != 0)
            && !self.on_control_side(conn)
    }

    /// The connected clients of `sid` that take the roster, with their
    /// client ids.
    fn roster_receivers(&self, sid: SessionId) -> Vec<(ConnId, ClientId)> {
        let Some(s) = self.sessions.get(&sid) else {
            return Vec::new();
        };
        s.clients
            .iter()
            .filter_map(|id| self.clients.get(id))
            .filter_map(|c| c.conn.map(|conn| (conn, c.id)))
            .filter(|(conn, _)| self.takes_roster(*conn))
            .collect()
    }

    /// The session's marks are read at the ticks: it has a client that
    /// takes the roster and another one to tell it about.
    fn roster_ticks(&self, sid: SessionId) -> bool {
        let Some(s) = self.sessions.get(&sid) else {
            return false;
        };
        let connected = s
            .clients
            .iter()
            .filter_map(|id| self.clients.get(id))
            .filter(|c| c.connected())
            .count();
        connected >= 2 && !self.roster_receivers(sid).is_empty()
    }

    /// The input stamp of a connection (the readers keep it).
    fn input_stamp(&self, conn: Option<ConnId>) -> u64 {
        let Some(conn) = conn else { return 0 };
        self.h
            .0
            .routes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&conn)
            .map_or(0, |r| r.last_input.load(Ordering::Relaxed))
    }

    /// The pane a client's keys go to while its window has focus: the
    /// session's focused pane when it follows, its own when it does not.
    fn roster_focus(&self, c: &ClientSlot) -> Option<PaneId> {
        if !c.presence.focused {
            return None;
        }
        let session = || {
            self.sessions
                .get(&c.session)?
                .layout
                .focused_pane()
                .map(wire_pane)
        };
        if c.following() {
            session()
        } else {
            c.independent.map(|(_, p)| p).or_else(session)
        }
    }

    fn roster_entry(&self, c: &ClientSlot, me: ClientId, admin: bool) -> RosterEntry {
        let peer = c.conn.and_then(|conn| self.conn_info(conn)).map(|i| i.peer);
        let (who, label) = who_and_label(c.guest, peer.as_ref(), admin, &self.cfg.owner, |p| {
            let key = crate::devices::peer_key_id(p)?;
            self.ports.devices.as_ref()?.device_name(&key)
        });
        let sample = self.roster.samples.get(&c.id);
        RosterEntry {
            client: c.id,
            me: c.id == me,
            who,
            label: text::sanitize(&label, ROSTER_LABEL_MAX),
            kind: c.kind,
            role: c.role,
            focused: sample.and_then(|s| s.focused),
            typing: c.read_write() && sample.is_some_and(Sample::typing),
        }
    }

    /// The roster of `sid` for the client `me`: its connected clients in
    /// the order of their ids, the receiver always among them.
    fn roster_for(&self, sid: SessionId, me: ClientId, admin: bool) -> Vec<RosterEntry> {
        let Some(s) = self.sessions.get(&sid) else {
            return Vec::new();
        };
        let all: Vec<&ClientSlot> = s
            .clients
            .iter()
            .filter_map(|id| self.clients.get(id))
            .filter(|c| c.connected())
            .collect();
        let mut room =
            ROSTER_ENTRIES_MAX.saturating_sub(usize::from(all.iter().any(|c| c.id == me)));
        let kept = all.into_iter().filter(|c| {
            if c.id == me {
                true
            } else if room > 0 {
                room -= 1;
                true
            } else {
                false
            }
        });
        kept.map(|c| self.roster_entry(c, me, admin)).collect()
    }

    /// Makes the roster of `sid` for each of its receivers and sends it
    /// to those it is owed to now (`due_only`: those whose merged roster
    /// fell due). A connection that no longer takes this session's
    /// roster is forgotten first, so it is never sent one.
    ///
    /// The tick is armed before a roster is made: a session that starts
    /// to need it has its marks read afresh first, so the roster that
    /// goes out now holds no focus or typing from the last time somebody
    /// was there to tell, and input that follows this roster is counted.
    fn roster_offer(&mut self, sid: SessionId, now: Instant, due_only: bool) {
        self.roster_arm(now);
        let receivers = self.roster_receivers(sid);
        self.roster
            .out
            .retain(|c, o| o.session != sid || receivers.iter().any(|(r, _)| r == c));
        for (conn, me) in receivers {
            let fresh = match self.roster.out.get(&conn) {
                Some(o) if o.session == sid => {
                    if due_only && o.due.is_none_or(|d| d > now) {
                        continue;
                    }
                    false
                }
                _ => true,
            };
            if fresh {
                self.roster.out.insert(conn, Out::new(sid));
            }
            let entries = self.roster_for(sid, me, self.peer_is_admin(conn));
            let Some(o) = self.roster.out.get_mut(&conn) else {
                continue;
            };
            if let Some(entries) = o.offer(entries, now) {
                self.send(
                    conn,
                    ControlMsg::Roster {
                        session: sid,
                        entries,
                    },
                );
            }
        }
    }

    /// The sessions that need the tick, and the tick itself. A session that
    /// starts to need it reads its clients' stamps afresh, so input from
    /// before nobody was there to see it is never reported.
    fn roster_arm(&mut self, now: Instant) {
        let ticking: BTreeSet<SessionId> = self
            .sessions
            .keys()
            .copied()
            .filter(|s| self.roster_ticks(*s))
            .collect();
        for sid in ticking
            .difference(&self.roster.ticking)
            .copied()
            .collect::<Vec<_>>()
        {
            self.roster_rebase(sid);
        }
        if ticking.is_empty() {
            self.roster.next_tick = None;
        } else if self.roster.next_tick.is_none() {
            self.roster.next_tick = Some(now + TICK);
        }
        self.roster.ticking = ticking;
    }

    /// Reads the stamps of `sid`'s clients again without counting what
    /// came before as typing.
    fn roster_rebase(&mut self, sid: SessionId) {
        let reads = self.roster_reads(sid);
        for (id, stamp, focused) in reads {
            self.roster.samples.insert(id, Sample::new(stamp, focused));
        }
    }

    /// The stamp and focus of each connected client of `sid`, now.
    fn roster_reads(&self, sid: SessionId) -> Vec<(ClientId, u64, Option<PaneId>)> {
        let Some(s) = self.sessions.get(&sid) else {
            return Vec::new();
        };
        s.clients
            .iter()
            .filter_map(|id| self.clients.get(id))
            .filter(|c| c.connected())
            .map(|c| (c.id, self.input_stamp(c.conn), self.roster_focus(c)))
            .collect()
    }

    /// Something changed in who is attached to `sid`.
    pub(super) fn roster_touch(&mut self, sid: SessionId) {
        self.roster_offer(sid, Instant::now(), false);
    }

    /// `conn` attached to `sid` as the client `id`: the first read of its
    /// marks, and the roster to it (right after `Attached`) and to the
    /// others.
    pub(super) fn roster_attached(&mut self, conn: ConnId, id: ClientId, sid: SessionId) {
        let focused = self.clients.get(&id).and_then(|c| self.roster_focus(c));
        let stamp = self.input_stamp(Some(conn));
        self.roster.samples.insert(id, Sample::new(stamp, focused));
        if self.takes_roster(conn) {
            self.roster.out.insert(conn, Out::new(sid));
        }
        self.roster_touch(sid);
    }

    /// The client `id` of `sid` is gone.
    pub(super) fn roster_client_gone(&mut self, id: ClientId, sid: SessionId) {
        self.roster.samples.remove(&id);
        self.roster_touch(sid);
    }

    /// A connection closed: it is never sent a roster again.
    pub(super) fn roster_conn_closed(&mut self, conn: ConnId) {
        self.roster.out.remove(&conn);
    }

    /// The session ended: its clients were told; nothing more about it.
    pub(super) fn roster_session_ended(&mut self, sid: SessionId, clients: &BTreeSet<ClientId>) {
        self.roster.out.retain(|_, o| o.session != sid);
        for id in clients {
            self.roster.samples.remove(id);
        }
        self.roster.ticking.remove(&sid);
        if self.roster.ticking.is_empty() {
            self.roster.next_tick = None;
        }
    }

    /// The tick (the marks of every session that needs it), then the
    /// merged rosters that fell due.
    pub(super) fn roster_timers(&mut self, now: Instant) {
        if self.roster.next_tick.is_some_and(|t| t <= now) {
            self.roster.next_tick = None;
            let sids: Vec<SessionId> = self.roster.ticking.iter().copied().collect();
            for sid in sids {
                for (id, stamp, focused) in self.roster_reads(sid) {
                    self.roster
                        .samples
                        .entry(id)
                        .or_insert_with(|| Sample::new(stamp, focused))
                        .tick(stamp, focused);
                }
                self.roster_offer(sid, now, false);
            }
            self.roster_arm(now);
        }
        let due: BTreeSet<SessionId> = self
            .roster
            .out
            .values()
            .filter(|o| o.due().is_some_and(|d| d <= now))
            .map(|o| o.session)
            .collect();
        for sid in due {
            self.roster_offer(sid, now, true);
        }
    }

    /// When [`Self::roster_timers`] next has something to do.
    pub(super) fn roster_deadline(&self) -> Option<Instant> {
        self.roster
            .out
            .values()
            .filter_map(Out::due)
            .chain(self.roster.next_tick)
            .min()
    }
}

#[cfg(test)]
mod unit_tests;

#[cfg(all(test, target_os = "linux"))]
mod tests;
