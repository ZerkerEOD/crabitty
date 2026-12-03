//! The screen stream (feature `AUTOMATION`): a connection names panes with
//! `ScreenWatch` and is sent a `ScreenFrame` of each when its screen
//! changed, at most one per interval, until `ScreenGone` (the pane ended or
//! may no longer be read) or `ScreenUnwatch`. `ScreenAck` acknowledges a
//! frame. Sent where `PanePeek` may be; the rate of watches is the
//! previews' (`conn.rs`).
//!
//! - **Never a backlog.** At most [`WATCH_UNACKED_MAX`] frames of a pane
//!   are sent and not acknowledged. A pane that changes while that many
//!   wait is only marked; its next frame is read from the screen when room
//!   is made, so a slow reader gets the newest screen, late, and never the
//!   screens in between. Nothing here waits: a frame is read under the
//!   pane's engine lock as a peek is, and queued on the connection, whose
//!   own writer sends it.
//! - **Idle costs nothing.** A pane is looked at when the pump counted
//!   output on it (`PaneHandle::changes`, which wakes the actor through its
//!   nudge), and once more an interval after each frame, for output the
//!   nudge folded into the one before. A pane that does not change adds no
//!   deadline to the actor.
//! - **Who may.** The connections that may peek: the owner's management
//!   connections, and a peer from another account for the sessions of its
//!   scope (a pane outside it ends `Forbidden`, the same as one that does
//!   not exist). The owner's control settings apply as to a program that
//!   reads through a control attachment: when control is off a watch is
//!   refused, and history needs the right to read it.
//! - **A stream is a control program.** For each session a connection
//!   watches, the access log gets `ControlOpen` and `ControlClose` and the
//!   clients of the session are sent the list of its controlling programs
//!   with the stream in it, once when the first pane of that session is
//!   watched and once when the last one is not; never per frame.
//! - A watch ends with its connection; nothing of it is kept.

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use crabitty_core::layout::WindowId;
use crabitty_session_proto::automation::{
    HISTORY_ROWS_MAX, MouseMode, PART_ROWS_MAX, PART_TEXT_MAX, PaneModes, ScreenEnd, ScreenPart,
    StyledRow, WATCH_INTERVAL_DEFAULT_MS, WATCH_INTERVAL_MS, WATCH_UNACKED_MAX, WatchTarget,
};
use crabitty_session_proto::control::{ControlInfo, ControlTransport, Rights};
use crabitty_session_proto::ids::{PaneId, SessionId};
use crabitty_session_proto::layout::ExitDoc;
use crabitty_session_proto::msg::{ControlMsg, ErrorAbout, ErrorCode};
use crabitty_session_transport::PeerKind;
use crabitty_vt_core::grid::RowRef;
use crabitty_vt_core::input::MouseTracking;
use crabitty_vt_core::{Screen, Terminal};

use super::{Actor, core_pane, now_ms};
use crate::msg::{AccessAction, ConnId, ControlAccess};

/// A watch while the owner turned control by other programs off.
const CONTROL_OFF: &str = "programs may not read panes on this computer: control by other \
                           programs is turned off in its settings";
/// The owner's settings leave reading a pane's screen out.
const NO_SCREEN: &str = "this computer's settings do not let programs read what a pane shows";
/// History asked for without the right to read it.
const NO_HISTORY: &str = "this connection may not read a pane's history; ask without it";
/// An interval out of its range.
const BAD_INTERVAL: &str = "the interval between two frames of a pane is 50 to 60000 milliseconds";
/// Too many history rows asked for.
const BAD_HISTORY: &str = "at most 2000 rows of history can be asked for";
/// A watch that names no pane.
const NO_PANES: &str = "a watch names at least one pane";

/// One pane a connection follows under one watch id.
#[derive(Debug)]
struct Watched {
    /// The pane's session now (a pane can move to another).
    session: SessionId,
    /// The session the pane was in when it was watched: its access-log
    /// entry holds while the pane is followed.
    logged: SessionId,
    styled: bool,
    /// History rows asked for in the first frame.
    history: u16,
    interval: Duration,
    /// The last frame's number (0: none yet).
    seq: u64,
    /// The highest frame number acknowledged.
    acked: u64,
    /// `PaneHandle::changes` when the last frame was read.
    seen: u64,
    /// When the pane was watched: its first frame is due from then.
    since: Instant,
    /// When the last frame was sent.
    last: Option<Instant>,
    /// Look once more an interval after the last frame, whether or not a
    /// change is known: output the pump's nudge folded into an earlier one
    /// is found that way. Cleared by a look that found nothing.
    armed: bool,
    /// The pane's program ended: no frame is sent any more.
    ended: bool,
}

impl Watched {
    /// Frames sent and not acknowledged.
    fn waiting(&self) -> u64 {
        self.seq.saturating_sub(self.acked)
    }

    /// When this pane is to be looked at, given the pane's change counter;
    /// `None` while it needs nothing (nothing changed, it ended, or its
    /// frames wait for acknowledgements).
    fn due(&self, changes: u64) -> Option<Instant> {
        if self.ended || self.waiting() >= WATCH_UNACKED_MAX as u64 {
            return None;
        }
        match self.last {
            None => Some(self.since),
            Some(at) if self.armed || changes != self.seen => Some(at + self.interval),
            Some(_) => None,
        }
    }
}

/// What a stream is, for the access log and the clients' list of
/// controlling programs, for one session it watches.
#[derive(Debug)]
struct Logged {
    /// Its id in the list and the log (from the same counter as a control
    /// attachment's).
    id: u64,
    rights: Rights,
    opened_ms: u64,
    pid: Option<u32>,
    uid: Option<u32>,
    transport: ControlTransport,
    /// Who is behind it, as `Actor::control_who` says.
    who: Option<String>,
}

/// The watches of one connection.
#[derive(Debug, Default)]
struct ConnWatches {
    panes: BTreeMap<(u32, PaneId), Watched>,
    sessions: BTreeMap<SessionId, Logged>,
}

/// The actor's screen watches, by connection.
#[derive(Debug, Default)]
pub(super) struct Watches {
    conns: HashMap<ConnId, ConnWatches>,
}

/// How a peer's connection is shown in the list of controlling programs.
const fn shown(kind: PeerKind) -> ControlTransport {
    match kind {
        PeerKind::Local => ControlTransport::Local,
        PeerKind::Ssh => ControlTransport::Ssh,
        PeerKind::Tls => ControlTransport::Tls,
        PeerKind::Broker => ControlTransport::Broker,
        PeerKind::Shared => ControlTransport::Shared,
    }
}

/// The label a stream shows in the clients' list of controlling programs.
fn label() -> String {
    crate::control::label(&format!("{} stream", crabitty_brand::BINARY_NAME))
}

/// One row: its text with the trailing blanks of an unwrapped row removed,
/// and its colours when asked for.
fn styled_row(r: &RowRef<'_>, styled: bool) -> StyledRow {
    let wrapped = r.wrapped();
    let mut text = r.text();
    if !wrapped {
        text.truncate(text.trim_end_matches(' ').len());
    }
    StyledRow {
        text,
        wrapped,
        ansi: styled.then(|| crabitty_core::restore::styled_row(r)),
    }
}

fn row_bytes(r: &StyledRow) -> usize {
    r.text.len() + r.ansi.as_ref().map_or(0, String::len)
}

/// The modes a reader of the screen should know.
fn modes_of(t: &Terminal) -> PaneModes {
    let m = t.input_modes();
    PaneModes {
        app_cursor: m.cursor_keys_application,
        app_keypad: m.keypad_application,
        bracketed_paste: m.bracketed_paste,
        cursor_visible: t.cursor().visible,
        kitty_flags: m.kitty.0,
        modify_other_keys: m.modify_other_keys,
        mouse: match m.mouse_tracking {
            MouseTracking::Off => MouseMode::Off,
            MouseTracking::X10 => MouseMode::X10,
            MouseTracking::Normal => MouseMode::Normal,
            MouseTracking::ButtonEvent => MouseMode::Button,
            MouseTracking::AnyEvent => MouseMode::Any,
        },
        focus_reporting: m.focus_reporting,
    }
}

/// A pane's screen as a frame carries it: the active screen's rows top to
/// bottom, up to `history` rows of the primary screen's scrollback above
/// them (none while the alternate screen is shown), the cursor relative to
/// the screen, the size and the modes. Within the caps of a part
/// ([`PART_ROWS_MAX`] rows, [`PART_TEXT_MAX`] bytes): history goes first,
/// oldest rows first, then the colours, then screen rows from the bottom.
/// The second value is the screen rows kept when not all of them fit
/// (`ScreenFrame.changed`).
pub(super) fn screen_part(
    t: &Terminal,
    styled: bool,
    history: u16,
) -> (ScreenPart, Option<Vec<u16>>) {
    let g = t.grid();
    let size = t.size();
    let mut rows: Vec<StyledRow> = (0..g.size().rows)
        .filter_map(|r| g.active_row(r))
        .map(|r| styled_row(&r, styled))
        .collect();
    let alt_screen = t.active_screen() == Screen::Alternate;
    let mut used: usize = rows.iter().map(row_bytes).sum();
    let mut kept = None;
    if rows.len() > PART_ROWS_MAX || used > PART_TEXT_MAX {
        // A screen over the caps on its own: without colours, then the
        // top rows that fit.
        for r in &mut rows {
            r.ansi = None;
        }
        used = 0;
        let mut n = 0;
        for r in &rows {
            if n == PART_ROWS_MAX || used + r.text.len() > PART_TEXT_MAX {
                break;
            }
            used += r.text.len();
            n += 1;
        }
        rows.truncate(n);
        kept = Some((0..u16::try_from(n).unwrap_or(u16::MAX)).collect());
    }
    let mut hist = Vec::new();
    if history > 0 && !alt_screen && kept.is_none() {
        let p = t.primary_grid();
        let len = p.history_len();
        let want = usize::from(history).min(HISTORY_ROWS_MAX as usize);
        // Newest first, until a cap is met; then put back in order.
        for i in (len.saturating_sub(want)..len).rev() {
            if rows.len() + hist.len() == PART_ROWS_MAX {
                break;
            }
            let Some(r) = p.history_row(i) else { break };
            let r = styled_row(&r, styled);
            if used + row_bytes(&r) > PART_TEXT_MAX {
                break;
            }
            used += row_bytes(&r);
            hist.push(r);
        }
        hist.reverse();
    }
    let c = t.cursor();
    (
        ScreenPart {
            rows,
            history: hist,
            cursor: (c.row, c.col),
            size: (size.cols, size.rows),
            alt_screen,
            modes: modes_of(t),
        },
        kept,
    )
}

impl Actor {
    /// Whether `conn` may read the live session `sid`: every one for the
    /// owner's connections, the ones of its scope for a guest.
    fn watch_sees(&self, conn: ConnId, sid: SessionId) -> bool {
        self.sessions.get(&sid).is_some_and(|s| {
            self.guest_scope(conn)
                .as_ref()
                .is_none_or(|scope| self.in_guest_scope(scope, s))
        })
    }

    /// The session a live pane belongs to now.
    fn watch_session_of(&self, pane: PaneId) -> Option<SessionId> {
        let sid = self.panes.get(&pane)?.session?;
        self.sessions
            .get(&sid)
            .filter(|s| s.layout.contains_pane(core_pane(pane)))
            .map(|_| sid)
    }

    /// `ScreenWatch`.
    pub(super) fn screen_watch(
        &mut self,
        conn: ConnId,
        watch: u32,
        panes: Vec<WatchTarget>,
        styled: bool,
        history: u16,
        interval_ms: u32,
    ) {
        let request = ErrorAbout::Request;
        // 1. What can be said of the message alone.
        let interval_ms = match interval_ms {
            0 => WATCH_INTERVAL_DEFAULT_MS,
            v if WATCH_INTERVAL_MS.contains(&v) => v,
            _ => return self.error(conn, ErrorCode::Invalid, BAD_INTERVAL, request),
        };
        if u32::from(history) > HISTORY_ROWS_MAX {
            return self.error(conn, ErrorCode::Invalid, BAD_HISTORY, request);
        }
        if panes.is_empty() {
            return self.error(conn, ErrorCode::Invalid, NO_PANES, request);
        }
        let Some(info) = self.conn_info(conn) else {
            return;
        };
        // 2. The owner's settings and the connection's ceiling, as for a
        // control attachment that asks for these rights.
        if !self.cfg.control.enabled {
            return self.error(conn, ErrorCode::Forbidden, CONTROL_OFF, request);
        }
        let want = if history > 0 {
            Rights::READS
        } else {
            Rights::READ_SCREEN
        };
        let rights = crate::control::granted(
            crate::control::ceiling(info.peer.role_ceiling),
            self.cfg.control.grant(),
            Rights(want),
        );
        if !rights.has(Rights::READ_SCREEN) {
            return self.error(conn, ErrorCode::Forbidden, NO_SCREEN, request);
        }
        if history > 0 && !rights.has(Rights::READ_HISTORY) {
            return self.error(conn, ErrorCode::Forbidden, NO_HISTORY, request);
        }
        // 3. The panes: each one the connection may read, once. Any other
        // ends at once, with one answer whatever the reason for a guest.
        let guest = info.peer.kind == PeerKind::Shared;
        let mut fresh: Vec<(PaneId, SessionId)> = Vec::new();
        let mut ended: Vec<(WatchTarget, ScreenEnd)> = Vec::new();
        let have = self.sw.conns.get(&conn);
        for t in panes {
            let now_in = self.watch_session_of(t.pane);
            let ok = now_in == Some(t.session) && self.watch_sees(conn, t.session);
            if !ok {
                let why = if guest {
                    ScreenEnd::Forbidden
                } else {
                    ScreenEnd::Closed
                };
                ended.push((t, why));
                continue;
            }
            let known = have.is_some_and(|c| c.panes.contains_key(&(watch, t.pane)));
            if !known && !fresh.iter().any(|(p, _)| *p == t.pane) {
                fresh.push((t.pane, t.session));
            }
        }
        // 4. The limits: all of it or nothing.
        let watching = have.map_or(0, |c| c.panes.len());
        let watchers = self
            .sw
            .conns
            .iter()
            .filter(|(c, w)| **c != conn && !w.panes.is_empty())
            .count();
        if let Err(e) = self
            .cfg
            .limits
            .check_screen_watch(watchers, watching, fresh.len())
        {
            self.access(
                Some(conn),
                AccessAction::Refused,
                fresh.first().map(|(_, s)| *s),
                Some("screen watch limit".into()),
            );
            return self.error(conn, ErrorCode::Limit, &e.to_string(), request);
        }
        for (t, why) in ended {
            self.send(
                conn,
                ControlMsg::ScreenGone {
                    watch,
                    session: t.session,
                    pane: t.pane,
                    reason: why,
                },
            );
        }
        let interval = Duration::from_millis(u64::from(interval_ms));
        let mut opened = Vec::new();
        for (pane, session) in fresh {
            let seen = self.pane_handle(pane).map_or(0, |h| h.changes());
            let w = self.sw.conns.entry(conn).or_default();
            w.panes.insert(
                (watch, pane),
                Watched {
                    session,
                    logged: session,
                    styled,
                    history,
                    interval,
                    seq: 0,
                    acked: 0,
                    seen,
                    since: Instant::now(),
                    last: None,
                    armed: false,
                    ended: false,
                },
            );
            if !w.sessions.contains_key(&session) && !opened.contains(&session) {
                opened.push(session);
            }
        }
        for sid in opened {
            self.watch_log_open(conn, sid, rights);
        }
    }

    /// The first pane of `sid` is watched on `conn`: the access log and the
    /// session's clients hear of the stream.
    fn watch_log_open(&mut self, conn: ConnId, sid: SessionId, rights: Rights) {
        let Some(info) = self.conn_info(conn) else {
            return;
        };
        let who = self.control_who(&info.peer);
        let logged = Logged {
            id: WindowId::next().0,
            rights,
            opened_ms: now_ms(),
            pid: info.peer.pid,
            uid: info.peer.uid,
            transport: shown(info.peer.kind),
            who,
        };
        self.access_more(
            Some(conn),
            AccessAction::ControlOpen,
            Some(sid),
            Some(Self::watch_detail(&logged)),
            Some(Box::new(ControlAccess {
                control: logged.id,
                rights: Some(rights.names()),
                ..ControlAccess::default()
            })),
        );
        if let Some(w) = self.sw.conns.get_mut(&conn) {
            w.sessions.insert(sid, logged);
        }
        self.control_notice(sid);
    }

    /// The `detail` of a stream's access-log records: what it is, and who
    /// is behind it as a control attachment's records say.
    fn watch_detail(l: &Logged) -> String {
        match (&l.who, l.transport) {
            (Some(who), ControlTransport::Shared) => format!("{who}: stream"),
            (Some(who), _) => format!("device {who}: stream"),
            (None, _) => "stream".into(),
        }
    }

    /// Ends the log entries of the sessions `conn` no longer watches a pane
    /// of, and forgets a connection that watches nothing.
    fn watch_settle(&mut self, conn: ConnId) {
        let Some(w) = self.sw.conns.get_mut(&conn) else {
            return;
        };
        let gone: Vec<SessionId> = w
            .sessions
            .keys()
            .filter(|sid| !w.panes.values().any(|p| p.logged == **sid))
            .copied()
            .collect();
        let mut closed = Vec::new();
        for sid in gone {
            if let Some(l) = w.sessions.remove(&sid) {
                closed.push((sid, l));
            }
        }
        if w.panes.is_empty() && w.sessions.is_empty() {
            self.sw.conns.remove(&conn);
        }
        for (sid, l) in closed {
            self.access_more(
                Some(conn),
                AccessAction::ControlClose,
                Some(sid),
                Some(Self::watch_detail(&l)),
                Some(Box::new(ControlAccess {
                    control: l.id,
                    ..ControlAccess::default()
                })),
            );
            self.control_notice(sid);
        }
    }

    /// `ScreenAck`: frames up to `seq` of `pane` were handled.
    pub(super) fn screen_ack(&mut self, conn: ConnId, watch: u32, pane: PaneId, seq: u64) {
        if let Some(w) = self
            .sw
            .conns
            .get_mut(&conn)
            .and_then(|c| c.panes.get_mut(&(watch, pane)))
        {
            w.acked = w.acked.max(seq.min(w.seq));
        }
    }

    /// `ScreenUnwatch`: the panes (every pane of the watch for none) are
    /// no longer followed; nothing is sent about them.
    pub(super) fn screen_unwatch(&mut self, conn: ConnId, watch: u32, panes: Vec<PaneId>) {
        let Some(w) = self.sw.conns.get_mut(&conn) else {
            return;
        };
        w.panes
            .retain(|(id, p), _| *id != watch || !(panes.is_empty() || panes.contains(p)));
        self.watch_settle(conn);
    }

    /// The nearest time a watched pane needs the actor.
    pub(super) fn screen_watch_deadline(&self) -> Option<Instant> {
        self.sw
            .conns
            .values()
            .flat_map(|c| c.panes.iter())
            .filter_map(|((_, pane), w)| {
                let changes = self.pane_handle(*pane).map_or(w.seen, |h| h.changes());
                w.due(changes)
            })
            .min()
    }

    /// Sends the frames that are due at `now`.
    pub(super) fn screen_watch_due(&mut self, now: Instant) {
        if self.sw.conns.is_empty() {
            return;
        }
        let mut due = Vec::new();
        for (conn, c) in &self.sw.conns {
            for ((watch, pane), w) in &c.panes {
                let changes = self.pane_handle(*pane).map_or(w.seen, |h| h.changes());
                if w.due(changes).is_some_and(|at| at <= now) {
                    due.push((*conn, *watch, *pane, changes != w.seen || w.last.is_none()));
                }
            }
        }
        for (conn, watch, pane, changed) in due {
            if changed {
                self.watch_frame(conn, watch, pane, now);
            } else if let Some(w) = self.watched(conn, watch, pane) {
                // The look after the interval found nothing new.
                w.armed = false;
            }
        }
    }

    fn watched(&mut self, conn: ConnId, watch: u32, pane: PaneId) -> Option<&mut Watched> {
        self.sw.conns.get_mut(&conn)?.panes.get_mut(&(watch, pane))
    }

    /// Reads and sends one frame of `pane`, or ends it when the connection
    /// may no longer read it.
    fn watch_frame(&mut self, conn: ConnId, watch: u32, pane: PaneId, now: Instant) {
        let Some(sid) = self.watch_session_of(pane) else {
            self.watch_end(conn, watch, pane, ScreenEnd::Closed);
            return;
        };
        if !self.cfg.control.enabled || !self.watch_sees(conn, sid) {
            self.watch_end(conn, watch, pane, ScreenEnd::Forbidden);
            return;
        }
        let Some(h) = self.pane_handle(pane) else {
            self.watch_end(conn, watch, pane, ScreenEnd::Closed);
            return;
        };
        let Some((styled, history)) = self
            .watched(conn, watch, pane)
            .map(|w| (w.styled, if w.seq == 0 { w.history } else { 0 }))
        else {
            return;
        };
        // The counter before the read: output after it is a change the
        // next look finds.
        let changes = h.changes();
        let (part, changed) = {
            let p = h.pane();
            let t = p.lock();
            screen_part(&t, styled, history)
        };
        let Some(w) = self.watched(conn, watch, pane) else {
            return;
        };
        w.seq += 1;
        w.seen = changes;
        w.last = Some(now);
        w.armed = true;
        w.session = sid;
        let seq = w.seq;
        self.send(
            conn,
            ControlMsg::ScreenFrame {
                watch,
                session: sid,
                pane,
                instance: h.instance(),
                seq,
                changed,
                part,
            },
        );
    }

    /// Ends one watched pane: `ScreenGone` with `why`, and it is followed
    /// no more.
    fn watch_end(&mut self, conn: ConnId, watch: u32, pane: PaneId, why: ScreenEnd) {
        let Some(w) = self
            .sw
            .conns
            .get_mut(&conn)
            .and_then(|c| c.panes.remove(&(watch, pane)))
        else {
            return;
        };
        self.send(
            conn,
            ControlMsg::ScreenGone {
                watch,
                session: w.session,
                pane,
                reason: why,
            },
        );
        self.watch_settle(conn);
    }

    /// Every watch of `pane`, with the connection and the watch id.
    fn watches_of(&self, pane: PaneId) -> Vec<(ConnId, u32)> {
        self.sw
            .conns
            .iter()
            .flat_map(|(conn, c)| {
                c.panes
                    .keys()
                    .filter(move |(_, p)| *p == pane)
                    .map(move |(watch, _)| (*conn, *watch))
            })
            .collect()
    }

    /// The program of `pane` ended (`exit` when it is known): its last
    /// screen goes out when it changed and there is room for it, then
    /// `ScreenGone` with how it ended. The pane stays followed for its
    /// close; it sends no frame any more.
    pub(super) fn screen_watch_pane_exited(&mut self, pane: PaneId, exit: Option<ExitDoc>) {
        let now = Instant::now();
        for (conn, watch) in self.watches_of(pane) {
            let changes = self.pane_handle(pane).map(|h| h.changes());
            let last = self.watched(conn, watch, pane).is_some_and(|w| {
                !w.ended
                    && w.waiting() < WATCH_UNACKED_MAX as u64
                    && (w.last.is_none() || changes.is_some_and(|c| c != w.seen))
            });
            if last {
                self.watch_frame(conn, watch, pane, now);
            }
            let Some(w) = self.watched(conn, watch, pane) else {
                continue;
            };
            if w.ended {
                continue;
            }
            w.ended = true;
            let session = w.session;
            self.send(
                conn,
                ControlMsg::ScreenGone {
                    watch,
                    session,
                    pane,
                    reason: ScreenEnd::Exited { exit },
                },
            );
        }
    }

    /// `pane` was closed (or its tab): `ScreenGone` with `Closed`.
    pub(super) fn screen_watch_pane_gone(&mut self, pane: PaneId) {
        for (conn, watch) in self.watches_of(pane) {
            self.watch_end(conn, watch, pane, ScreenEnd::Closed);
        }
    }

    /// The session `sid` ended: each of its watched panes ends with
    /// `SessionEnded`, before the panes are dropped.
    pub(super) fn screen_watch_session_ended(&mut self, sid: SessionId) {
        let hit: Vec<(ConnId, u32, PaneId)> = self
            .sw
            .conns
            .iter()
            .flat_map(|(conn, c)| {
                c.panes
                    .iter()
                    .filter(|(_, w)| w.session == sid)
                    .map(move |((watch, pane), _)| (*conn, *watch, *pane))
            })
            .collect();
        for (conn, watch, pane) in hit {
            self.watch_end(conn, watch, pane, ScreenEnd::SessionEnded);
        }
    }

    /// Control by other programs was turned off: every watched pane ends
    /// with `Forbidden`.
    pub(super) fn screen_watch_forbid_all(&mut self) {
        let all: Vec<(ConnId, u32, PaneId)> = self
            .sw
            .conns
            .iter()
            .flat_map(|(conn, c)| c.panes.keys().map(move |(w, p)| (*conn, *w, *p)))
            .collect();
        for (conn, watch, pane) in all {
            self.watch_end(conn, watch, pane, ScreenEnd::Forbidden);
        }
    }

    /// The connection is gone: its watches go with it, and the sessions it
    /// watched are told.
    pub(super) fn screen_watch_conn_closed(&mut self, conn: ConnId) {
        if let Some(w) = self.sw.conns.get_mut(&conn) {
            w.panes.clear();
            self.watch_settle(conn);
        }
    }

    /// The streams watching `sid`, as its clients' list of controlling
    /// programs shows them (`admin`: the receiver is an admin, who also
    /// sees a paired device's own name).
    pub(super) fn screen_watch_controls(&self, sid: SessionId, admin: bool) -> Vec<ControlInfo> {
        self.sw
            .conns
            .values()
            .filter_map(|c| c.sessions.get(&sid))
            .map(|l| ControlInfo {
                control: l.id,
                label: label(),
                pid: l.pid,
                uid: l.uid,
                transport: l.transport,
                rights: l.rights,
                token: None,
                opened_ms: l.opened_ms,
                writes: 0,
                last_write_ms: None,
                who: match l.transport {
                    ControlTransport::Shared => l.who.clone(),
                    ControlTransport::Tls | ControlTransport::Broker if admin => l.who.clone(),
                    _ => None,
                },
            })
            .collect()
    }
}

#[cfg(test)]
mod tests;
