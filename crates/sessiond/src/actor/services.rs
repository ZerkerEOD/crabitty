//! The actor's side of the services joined at integration (I2): the event
//! bus (spec 12 to 14), layout files, dormant sessions and resurrection
//! (5.10, 18), the headless plugin host (16), and the control requests
//! they answer. Kept apart from the actor's own session logic; everything
//! here runs on the actor's thread except the workers it starts for
//! requests that may block (the key store, the access-log check, a test
//! notification), which answer the connection directly.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use std::time::SystemTime;

use crabitty_core::layout::{PaneId as CorePane, TabId as CoreTab, WindowId};
use crabitty_core::plugins::{
    OutputSink, PaneAccess, PaneAccessError, PaneSnapshot, RecordSink, SessionSnapshot,
};
use crabitty_core::session_layout::Effect;
use crabitty_notify::{Event, SessionRef};
use crabitty_session_proto::ids::{PaneId, SessionId};
use crabitty_session_proto::intent::{Intent, Launch};
use crabitty_session_proto::msg::{
    ConfirmChoice, ControlMsg, ErrorAbout, ErrorCode, Message, Notification, Role, SessionInfo,
    SessionTarget,
};
use crabitty_session_proto::text;
use crabitty_session_transport::PeerKind;
use crabitty_vt_core::grid::RowId;

use super::{Actor, core_pane, lock, now_ms, wire_pane};
use crate::clients::ClientSlot;
use crate::events::{
    DetachReason, PaneInfo, PaneSignal, SessionExitReason, TailFilter, client_detached,
    client_reattached, session_created, session_exited,
};
use crate::msg::{ConnId, EventsMsg};
use crate::panes::{LineTap, PaneTable};
use crate::persist::{DormantSession, attach_resurrects, explicit_resurrect_allowed};

/// One pane of [`Actor::build_session`].
pub(super) struct BuildPane {
    /// Its id.
    pub(super) pane: CorePane,
    /// What it runs.
    pub(super) launch: Launch,
    /// Output recorded before its program's own.
    pub(super) prelude: Vec<u8>,
}

/// What [`Actor::build_session`] makes.
pub(super) struct SessionBuild {
    /// The session's id (fresh, or a dormant session's own).
    pub(super) id: SessionId,
    /// Its name (checked by the caller).
    pub(super) name: String,
    /// Tabs, splits, focus, tray, with the panes' ids.
    pub(super) layout: crabitty_core::session_layout::SessionLayout,
    /// Size policy.
    pub(super) policy: crabitty_session_proto::intent::SizePolicy,
    /// Size in cells (clamped to 1..4096).
    pub(super) cols: u16,
    /// Size in cells (clamped to 1..4096).
    pub(super) rows: u16,
    /// When it was created (ms).
    pub(super) created_ms: u64,
    /// Its activity known apart from the panes.
    pub(super) active_ms: Option<u64>,
    /// Every pane to start, in order.
    pub(super) panes: Vec<BuildPane>,
    /// Seed each pane's command records from its screen (a live upgrade's
    /// import).
    pub(super) seed: bool,
    /// The revision its first document carries. A session that comes from a
    /// saved document continues above that document's revision: a live
    /// upgrade keeps the daemon epoch, and a client uses a document only
    /// when its revision is above the last one it used in that epoch
    /// (`RevisionGate`), so starting over would make every attached window
    /// ignore the session's layout from then on.
    pub(super) rev: u64,
    /// What its panes do when their program ends (`None`: the service-wide
    /// setting).
    pub(super) on_exit: Option<crabitty_session_proto::automation::PaneOnExit>,
}

/// The key-store service of channel secrets (`notify secret set`, spec
/// 18.3; the channel's `secret` names an entry of it).
#[must_use]
pub fn channel_secret_service() -> String {
    format!("{}.notify-channels", crabitty_brand::APP_ID)
}

/// Longest channel-secret name, and largest value.
pub const SECRET_NAME_MAX: usize = 255;
/// Largest channel-secret value.
pub const SECRET_VALUE_MAX: usize = 64 << 10;

/// Rows of a saved scrollback written above a resurrected pane's prompt at
/// most (shared with the GUI's kept window text).
pub const RESTORED_ROWS_MAX: usize = crabitty_core::restore::RESTORED_ROWS_MAX;

// ------------------------------------------------------------- PaneAccess

/// The panes and sessions plugins see, as last published, and the sessions
/// that mirror an adopted tmux session.
type View = (
    Arc<Vec<PaneSnapshot>>,
    Arc<Vec<SessionSnapshot>>,
    Arc<std::collections::BTreeSet<u64>>,
);

/// What plugins may know about the daemon's panes (`PaneAccess`, spec
/// 16.1): a view the actor publishes on every layout change, and reads of
/// rows under the pane's engine lock in bounded batches.
#[derive(Default)]
pub struct DaemonPanes {
    table: RwLock<Option<Arc<PaneTable>>>,
    view: RwLock<View>,
    host_label: String,
    /// The reads of plugins that the actor has not written to the access
    /// log yet (session-control 11).
    handed: Arc<crate::control::handed::Handed>,
    /// Wakes the actor after a read, for its access-log record (set at the
    /// actor's start: the plugin host's waker).
    waker: std::sync::OnceLock<Arc<dyn crabitty_core::Waker>>,
}

impl std::fmt::Debug for DaemonPanes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaemonPanes").finish_non_exhaustive()
    }
}

impl DaemonPanes {
    /// Empty, for a daemon whose host label is `host_label`.
    #[must_use]
    pub fn new(host_label: &str) -> Self {
        Self {
            host_label: host_label.to_owned(),
            ..Self::default()
        }
    }

    fn set_table(&self, t: Arc<PaneTable>) {
        *self
            .table
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(t);
    }

    fn publish(
        &self,
        panes: Vec<PaneSnapshot>,
        sessions: Vec<SessionSnapshot>,
        tmux: std::collections::BTreeSet<u64>,
    ) {
        *self
            .view
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            (Arc::new(panes), Arc::new(sessions), Arc::new(tmux));
    }

    /// What plugins were handed and the actor has not taken yet.
    #[must_use]
    pub fn handed_text(&self) -> Arc<crate::control::handed::Handed> {
        Arc::clone(&self.handed)
    }

    fn set_waker(&self, w: Arc<dyn crabitty_core::Waker>) {
        let _ = self.waker.set(w);
    }

    fn handle(&self, pane: CorePane) -> Option<crate::panes::PaneHandle> {
        self.table
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()?
            .get(wire_pane(pane))
    }
}

/// Most rows and bytes of one `read_rows` (as the core's own access).
const READ_ROWS_MAX: u32 = 1000;
const READ_BYTES_MAX: usize = 1 << 20;
/// Rows read per engine-lock hold.
const READ_BATCH: u64 = 64;

fn clip(s: &str, max: usize) -> String {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

impl PaneAccess for DaemonPanes {
    fn panes(&self) -> Vec<PaneSnapshot> {
        let v = self
            .view
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0
            .clone();
        v.as_ref().clone()
    }

    fn read_rows(
        &self,
        pane: CorePane,
        start: u32,
        count: u32,
        max_bytes: usize,
    ) -> Result<Vec<String>, PaneAccessError> {
        if count > READ_ROWS_MAX {
            return Err(PaneAccessError::TooLarge);
        }
        let h = self.handle(pane).ok_or(PaneAccessError::Gone)?;
        let terminal = Arc::clone(h.pane().terminal());
        let max_bytes = max_bytes.min(READ_BYTES_MAX);
        let (first, last, epoch) = {
            let t = lock(&terminal);
            let g = t.grid();
            let bottom = g.active_row_id(t.size().rows.saturating_sub(1)).0;
            let last = bottom.saturating_sub(u64::from(start));
            let first = (last + 1)
                .saturating_sub(u64::from(count))
                .max(g.oldest_row_id().0);
            (first, last, g.geometry_epoch())
        };
        let mut out = Vec::new();
        if count == 0 || last < first {
            return Ok(out);
        }
        let (mut row, mut bytes, mut line) = (first, 0usize, String::new());
        'batches: while row <= last {
            let t = lock(&terminal);
            let g = t.grid();
            if g.geometry_epoch() != epoch {
                break;
            }
            let end = (row + READ_BATCH - 1).min(last);
            while row <= end {
                let Some(r) = g.row_by_id(RowId(row)) else {
                    break 'batches;
                };
                line.push_str(&r.text());
                row += 1;
                if r.wrapped() && row <= last {
                    continue;
                }
                let text = line.trim_end_matches(' ');
                let clipped = clip(text, max_bytes.saturating_sub(bytes));
                bytes += clipped.len();
                let full = clipped.len() < text.len();
                out.push(clipped);
                line.clear();
                if full || bytes >= max_bytes {
                    break 'batches;
                }
            }
        }
        Ok(out)
    }

    fn sessions(&self) -> Vec<SessionSnapshot> {
        let v = self
            .view
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .1
            .clone();
        v.as_ref().clone()
    }

    fn pane_pid(&self, pane: CorePane) -> Option<u32> {
        self.handle(pane)?.pid()
    }

    /// Every pane of the service is a session pane, in the service's own
    /// ids (the ids plugins here already use), on this service.
    fn pane_place(&self, pane: CorePane) -> Option<crabitty_core::plugins::PanePlace> {
        use crabitty_core::plugins::{PanePlace, ServiceLink, ServicePane};
        let v = self
            .view
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let s = v.1.iter().find(|s| s.panes.contains(&pane))?;
        Some(PanePlace::Session(ServicePane {
            session: s.id,
            pane: pane.0,
            link: ServiceLink::ThisService,
            read_only: false,
            tmux: v.2.contains(&s.id),
        }))
    }

    fn host_label(&self) -> Option<String> {
        Some(self.host_label.clone())
    }

    fn subscribe_output(&self, pane: CorePane, sink: Option<Arc<dyn OutputSink>>) -> bool {
        match self.handle(pane) {
            Some(h) => {
                h.set_lines(LineTap::Plugins, sink);
                true
            }
            None => false,
        }
    }

    /// Rows a plugin read (`read-rows`), summed for its access-log record
    /// and its limits; the read wakes the actor for the record. Never
    /// waits for the actor.
    fn rows_read(&self, plugin: &str, pane: CorePane, rows: &[String]) {
        self.handed.note_rows(plugin, wire_pane(pane), rows);
        if let Some(w) = self.waker.get() {
            w.wake();
        }
    }

    fn record_output(&self, pane: CorePane, sink: Option<Arc<dyn RecordSink>>) -> bool {
        match self.handle(pane) {
            Some(h) => {
                h.set_record(sink);
                true
            }
            None => false,
        }
    }

    fn capture_output(
        &self,
        pane: CorePane,
        hub: Option<&Arc<crabitty_core::capture::CaptureHub>>,
    ) -> Option<Arc<crabitty_core::capture::PaneCapture>> {
        self.handle(pane)?.pane().set_capture_output(pane, hub)
    }
}

// ------------------------------------------------------------- the plugin host's clients

/// The actor as the plugin host's [`crate::plugins::DaemonClients`]:
/// borrowed mutably for one `serve` (calls are sequential, never nested).
struct Clients<'a>(RefCell<&'a mut Actor>);

impl crate::plugins::DaemonClients for Clients<'_> {
    /// Supporter-services 13.3: only an admin peer (local, SSH, an admin
    /// device) attached read-write is asked; a paired read-write device
    /// that is not an admin never is.
    fn prompt_target(&self) -> Option<ConnId> {
        let a = self.0.borrow();
        a.clients
            .values()
            .filter(|c| c.connected() && c.read_write())
            .filter(|c| c.conn.is_some_and(|conn| a.peer_is_admin(conn)))
            .max_by_key(|c| c.last_active)
            .and_then(|c| c.conn)
    }

    fn send(&self, conn: ConnId, m: Message) {
        self.0.borrow_mut().send_msg(conn, m);
    }

    fn notify(&self, plugin: &str, title: &str, body: &str, urgency: u8) {
        let delivery = Notification {
            event_id: crabitty_notify::new_ulid(now_ms()),
            title: text::sanitize(title, text::TITLE_MAX),
            body: text::sanitize(body, text::MESSAGE_MAX),
            urgency,
            session: None,
            pane: None,
            plugin: Some(plugin.to_owned()),
        };
        if !self.0.borrow_mut().desktop(None, delivery) {
            self.log(&format!(
                "a notification of plugin {plugin} was not shown: no client is connected"
            ));
        }
    }

    fn open_pane(
        &self,
        session: Option<u64>,
        profile: Option<String>,
        argv: Option<Vec<String>>,
        cwd: Option<String>,
    ) -> Result<u64, String> {
        let mut a = self.0.borrow_mut();
        let sid = match session {
            Some(s) => SessionId(s),
            None => a
                .sessions
                .values()
                .max_by_key(|s| s.recent)
                .map(|s| s.id)
                .ok_or("no session to open a tab in")?,
        };
        if !a.sessions.contains_key(&sid) {
            return Err("no such session".into());
        }
        let intent = Intent::NewTab(Launch { profile, cwd, argv });
        a.check_pane_limit(sid, &intent)?;
        let fx = a.apply_layout(sid, &intent).map_err(|e| format!("{e:?}"))?;
        let new = a.carry_out(sid, fx);
        a.after_change(sid, &new);
        new.first()
            .map(|p| p.0)
            .ok_or_else(|| "the tab could not be opened".into())
    }

    fn open_ssh(
        &self,
        session: Option<u64>,
        launch: crabitty_core::remote_launch::RemoteLaunch,
    ) -> Result<u64, String> {
        // The pane this open starts makes the connection (`spawn_with`).
        let argv = launch.plain_argv();
        self.0.borrow_mut().spawn_remote = Some(Box::new(launch));
        let r = self.open_pane(session, None, Some(argv), None);
        self.0.borrow_mut().spawn_remote = None;
        r
    }

    /// A plugin's write goes the way of every outside write: the replay
    /// guard, a person when it holds the write, the access log, then the
    /// pane (`actor/control/plugin.rs`).
    fn send_text(&self, w: crate::plugins::PluginSend) {
        self.0.borrow_mut().plugin_write_arrived(w);
    }

    fn raise(&self, e: Event) {
        self.0.borrow().raise(e);
    }

    fn log(&self, line: &str) {
        eprintln!("{}: {line}", crabitty_brand::SESSION_BINARY_NAME);
    }
}

// ------------------------------------------------------------- the actor

impl Actor {
    /// Wires what the services need at start: the pane table for plugins,
    /// dormant sessions, ids above every dormant one (a reused id would
    /// overwrite a dormant session's files, spec 5.10).
    pub(super) fn start_services(&mut self) {
        if let Some(v) = &self.ports.panes_view {
            v.set_table(Arc::clone(self.h.panes()));
            if let Some(p) = &self.ports.host {
                v.set_waker(p.waker());
            }
        }
        let dormant = std::mem::take(&mut self.ports.dormant);
        let mut max = 0u64;
        for d in dormant {
            let doc = &d.saved.doc;
            max = max.max(doc.session.0);
            max = doc.tabs.iter().map(|t| t.id.0).fold(max, u64::max);
            max = doc.panes.iter().map(|p| p.pane.0).fold(max, u64::max);
            self.dormant.insert(d.id(), d);
        }
        // Spec 3.4, 5.10: new sessions, tabs and panes never reuse a
        // dormant session's ids. Ids far above the counter (a file this
        // daemon's counter did not write) are not chased.
        let _ = crabitty_core::layout::reserve_ids_above(max);
    }

    pub(super) fn session_ref(&self, sid: SessionId) -> Option<SessionRef> {
        let s = self.sessions.get(&sid)?;
        Some(SessionRef {
            id: sid.0,
            name: s.name.clone(),
        })
    }

    /// Raises an event on the bus (rate-limited there).
    pub(super) fn raise(&self, e: Event) {
        if let Some(b) = &self.ports.bus {
            b.raise(e);
        }
    }

    fn host(&self) -> Option<crabitty_notify::HostRef> {
        self.ports.events.as_ref().map(|e| e.host().clone())
    }

    pub(super) fn raise_session_created(&self, sid: SessionId, resurrected: bool) {
        if let (Some(h), Some(s)) = (self.host(), self.session_ref(sid)) {
            self.raise(session_created(&h, &s, resurrected, now_ms()));
        }
        if let Some(p) = &self.ports.host {
            p.session_activity(sid.0);
        }
    }

    pub(super) fn raise_session_exited(&self, sid: SessionId, why: SessionExitReason) {
        if let (Some(h), Some(s)) = (self.host(), self.session_ref(sid)) {
            self.raise(session_exited(&h, &s, why, now_ms()));
        }
    }

    pub(super) fn raise_reattached(&self, sid: SessionId, slot: &ClientSlot) {
        let via = slot
            .conn
            .and_then(|c| self.h.port(c))
            .map_or(crabitty_session_transport::PeerKind::Local, |i| i.peer.kind);
        if let (Some(h), Some(s)) = (self.host(), self.session_ref(sid)) {
            self.raise(client_reattached(
                &h,
                &s,
                slot.kind,
                slot.role,
                via,
                now_ms(),
            ));
        }
        if let Some(p) = &self.ports.host {
            p.session_activity(sid.0);
        }
    }

    pub(super) fn raise_detached(&self, sid: SessionId, slot: &ClientSlot, why: DetachReason) {
        if let (Some(h), Some(s)) = (self.host(), self.session_ref(sid)) {
            self.raise(client_detached(&h, &s, slot.kind, why, now_ms()));
        }
    }

    /// Tells the bus what it knows about a pane (title, directory, tab,
    /// parked).
    pub(crate) fn bus_pane(&self, p: PaneId) {
        let Some(events) = &self.ports.events else {
            return;
        };
        let Some(st) = self.panes.get(&p) else { return };
        let Some(sid) = st.session else { return };
        let Some(s) = self.sessions.get(&sid) else {
            return;
        };
        let cp = core_pane(p);
        let (monitor_activity, monitor_silence_s) = s
            .layout
            .pane_record(cp)
            .map_or((false, 0), |r| (r.monitor_activity, r.monitor_silence_s));
        let tab = s.layout.tab_of(cp).and_then(|t| {
            let tab = s.layout.tab(t)?;
            Some((
                crabitty_session_proto::ids::TabId(t.0),
                tab.name().unwrap_or_default().to_owned(),
            ))
        });
        events.set_pane(PaneInfo {
            pane: p,
            session: sid,
            session_name: s.name.clone(),
            tab,
            title: st.title.clone(),
            cwd: st.cwd.as_ref().map(|c| c.to_string_lossy().into_owned()),
            parked: s.layout.tray_card(cp).is_some(),
            monitor_activity,
            monitor_silence_s,
        });
    }

    /// The view plugins read (`PaneAccess::panes`, `sessions`).
    pub(super) fn publish_view(&self) {
        let Some(v) = &self.ports.panes_view else {
            return;
        };
        let mut panes = Vec::new();
        let mut sessions = Vec::new();
        for s in self.sessions.values() {
            let focused = s.layout.focused_pane();
            for t in s.layout.tabs() {
                for p in t.tree().panes() {
                    let w = wire_pane(p);
                    let st = self.panes.get(&w);
                    let size = self.h.panes().get(w).map_or((0, 0), |h| h.size());
                    panes.push(PaneSnapshot {
                        pane: p,
                        tab: t.id(),
                        window: WindowId(s.id.0),
                        title: st.map(|s| s.title.clone()).unwrap_or_default(),
                        cwd: st
                            .and_then(|s| s.cwd.as_ref())
                            .map(|c| c.to_string_lossy().into_owned()),
                        foreground: None,
                        profile: st.and_then(|s| s.launch.profile.clone()),
                        rows: size.1,
                        cols: size.0,
                        focused: focused == Some(p),
                        integrated: st.is_some_and(|s| s.integrated),
                    });
                }
            }
            sessions.push(SessionSnapshot {
                id: s.id.0,
                name: s.name.clone(),
                host: self.cfg.info.host_label.clone(),
                created_ms: s.created_ms,
                panes: s.layout.pane_ids(),
                clients: u32::try_from(self.connected_clients(s.id)).unwrap_or(u32::MAX),
            });
        }
        let tmux = self.tmux.keys().map(|s| s.0).collect();
        v.publish(panes, sessions, tmux);
    }

    /// A pane started: the bus learns it and its output clock is touched
    /// by the event pump on output (spec 12.2's monitors).
    pub(super) fn pane_started(&self, p: PaneId) {
        if let (Some(events), Some(h)) = (&self.ports.events, self.h.panes().get(p)) {
            let clock = events.output_clock(p);
            h.set_on_output(Box::new(move || clock.touch()));
        }
        self.bus_pane(p);
        self.sync_line_tap(p);
    }

    /// Subscribes the bus to a pane's completed lines when a trigger
    /// applies to its session, and unsubscribes it otherwise (spec 13.3;
    /// at start, after a rename and after a `[notify]` reload).
    pub(super) fn sync_line_tap(&self, p: PaneId) {
        let Some(events) = &self.ports.events else {
            return;
        };
        let Some(h) = self.h.panes().get(p) else {
            return;
        };
        let wants = self
            .panes
            .get(&p)
            .and_then(|st| st.session)
            .and_then(|sid| self.sessions.get(&sid))
            .is_some_and(|s| events.wants_lines(&s.name));
        h.set_lines(LineTap::Events, wants.then(|| events.line_sink()));
    }

    /// The configuration was reloaded (the bus has its new `[notify]`),
    /// in one turn: new panes and the profiles follow it (the factory),
    /// the actor's own settings that may change while it runs
    /// (`ActorConfig::reloadable_from`; the idle count starts again, a
    /// newly named tmux session is adopted), the layout files' scrollback
    /// and the age of dormant sessions, what a new connection is given,
    /// and the colours running panes tell their programs. Every pane's
    /// trigger tap is checked again (spec 13.3), and a problem with the
    /// file is over. Nothing here comes from a client: the daemon read its
    /// own file.
    pub(super) fn config_reloaded(&mut self, config: &crabitty_config::Config) {
        self.factory.reconfigure(config);
        let changed = self.cfg.reloadable_from(config);
        if changed.output_ring {
            self.h.set_output_ring(self.cfg.limits.output_ring);
        }
        if changed.idle {
            // Counted from the change: a daemon idle for an hour with a new
            // limit of a minute gets its minute.
            self.idle_since = None;
            self.idle(std::time::Instant::now());
        }
        if changed.adopt {
            self.adopt_configured();
        }
        if let Some(f) = &self.ports.files {
            f.set_persist_scrollback(config.sessiond.persist_scrollback);
        }
        self.dormant_days = config.sessiond.dormant_days;
        self.expire_dormant(std::time::Instant::now());
        self.server.config_reloaded(config);
        self.recolour_panes();
        let panes: Vec<PaneId> = self.panes.keys().copied().collect();
        for p in panes {
            self.sync_line_tap(p);
        }
        self.set_config_problem(None);
    }

    /// The default colours of every running pane follow the configuration
    /// in force (its profile's), so a program that asks (OSC 4, 10, 11,
    /// 12) is told the new ones. Only the defaults: a colour a program set
    /// itself stays. The windows draw with their own colours; nothing is
    /// recorded in the panes' streams.
    fn recolour_panes(&self) {
        for (p, st) in &self.panes {
            let Some(h) = self.h.panes().get(*p) else {
                continue;
            };
            let colors = self
                .factory
                .engine(st.launch.profile.as_deref(), h.size())
                .colors;
            h.pane().lock().set_default_colors(colors);
        }
    }

    /// Sets why the configuration in force is not the file's (`None`: it
    /// is) and tells every connection that asked, when it changed.
    pub(super) fn set_config_problem(&mut self, problem: Option<String>) {
        if self.config_problem == problem {
            return;
        }
        if let Some(p) = &problem {
            eprintln!("{}: {p}", crabitty_brand::SESSION_BINARY_NAME);
        }
        self.config_problem = problem;
        for conn in self.config_watch.clone() {
            let problem = self.config_problem.clone();
            self.send(conn, ControlMsg::ConfigState { problem });
        }
    }

    /// Forgets the dormant sessions older than `sessiond.dormant_days`
    /// (their files go), once a day and at every reload.
    pub(super) fn expire_dormant(&mut self, now: std::time::Instant) {
        self.last_expiry = now;
        let at = now_ms();
        let days = self.dormant_days;
        let gone: Vec<SessionId> = self
            .dormant
            .values()
            .filter(|d| d.expired(at, days))
            .map(DormantSession::id)
            .collect();
        for id in gone {
            self.dormant.remove(&id);
            if let Some(p) = &self.ports.persist {
                p.session_ended(id);
            }
        }
    }

    /// When the dormant sessions are next looked at for their age (none
    /// without any).
    pub(super) fn expiry_deadline(&self) -> Option<std::time::Instant> {
        (!self.dormant.is_empty()).then(|| self.last_expiry + super::DORMANT_EXPIRY_INTERVAL)
    }

    /// A session's facts the services keep changed (its name): the bus
    /// learns each pane again and the trigger taps are checked.
    pub(crate) fn session_services_changed(&self, sid: SessionId) {
        let Some(s) = self.sessions.get(&sid) else {
            return;
        };
        for p in s.layout.pane_ids() {
            let w = wire_pane(p);
            self.bus_pane(w);
            self.sync_line_tap(w);
        }
    }

    pub(super) fn pane_gone_from_bus(&self, p: PaneId) {
        if let Some(e) = &self.ports.events {
            e.pane_gone(p);
        }
    }

    /// A pane event for the bus; OSC 133 `C` carries the command line read
    /// here (for rules with `include_command`) and goes to the plugins.
    pub(super) fn pane_event_to_services(&mut self, p: PaneId, ev: &crabitty_core::PaneEvent) {
        use crabitty_vt_core::Event as V;
        use crabitty_vt_core::grid::PromptKind;
        if let crabitty_core::PaneEvent::Engine(V::PromptMark {
            kind: PromptKind::OutputStart,
            row,
            exit_code,
            ..
        }) = ev
        {
            let command = self.command_text(p, *row);
            if let Some(e) = &self.ports.events {
                e.signal(
                    p,
                    PaneSignal::PromptMark {
                        kind: PromptKind::OutputStart,
                        exit_code: *exit_code,
                        command: command.clone(),
                    },
                );
            }
            self.command_started(p, command);
            return;
        }
        if let crabitty_core::PaneEvent::Engine(V::PromptMark {
            kind: PromptKind::CommandStart,
            row,
            ..
        }) = ev
            && let Some(st) = self.panes.get_mut(&p)
        {
            st.cmd_start = Some(*row);
        }
        if let Some(e) = &self.ports.events {
            e.pane_event(p, ev);
        }
    }

    /// The command line between the `B` mark and the `C` mark
    /// (`core::pane_access::command_line`: at most 64 rows and the core's
    /// command-line cap), sanitised: untrusted text.
    fn command_text(&self, p: PaneId, c_row: RowId) -> Option<String> {
        let b_row = self.panes.get(&p)?.cmd_start?;
        let h = self.h.panes().get(p)?;
        let pane = h.pane();
        let t = pane.lock();
        let line = crabitty_core::pane_access::command_line(&t, b_row, c_row)?;
        (!line.is_empty()).then(|| text::sanitize(&line, crabitty_core::instance::MAX_COMMAND_LINE))
    }

    fn command_started(&self, p: PaneId, command: Option<String>) {
        let Some(host) = &self.ports.host else { return };
        let Some(sid) = self.panes.get(&p).and_then(|s| s.session) else {
            return;
        };
        let Some(tab) = self
            .sessions
            .get(&sid)
            .and_then(|s| s.layout.tab_of(core_pane(p)))
        else {
            return;
        };
        // The host notes the command line and the folder for the replay
        // guard when it hands them to a plugin (`handed`), not here.
        host.command_started(crabitty_core::plugins::CommandStart {
            window: WindowId(sid.0),
            tab: CoreTab(tab.0),
            pane: core_pane(p),
            command_line: command,
            cwd: self
                .panes
                .get(&p)
                .and_then(|s| s.cwd.as_ref())
                .map(|c| c.to_string_lossy().into_owned()),
            started_at: SystemTime::now(),
            facts: crabitty_core::events::CommandFacts::default(),
        });
    }

    // --------------------------------------------------------- bus messages

    pub(super) fn events_msg(&mut self, m: EventsMsg) {
        match m {
            EventsMsg::Desktop {
                session,
                delivery,
                taken,
            } => {
                let ok = self.desktop(session, delivery);
                taken.answer(ok);
            }
            EventsMsg::Notice {
                session,
                kind,
                json,
            } => {
                // A quiet type goes only to a connection that negotiated
                // the command records and named the type.
                let quiet = crabitty_notify::EventKind::is_quiet_type(&kind);
                let to: Vec<ConnId> = self
                    .event_subs
                    .iter()
                    .filter(|(c, f)| {
                        // A program that controls a session gets what
                        // happens in the panes of that session, and only
                        // what its rights let it read.
                        if self.control_takes_event(**c, session, &kind) == Some(false) {
                            return false;
                        }
                        if quiet {
                            f.matches(&kind)
                                && self.h.port(**c).is_some_and(|i| {
                                    i.features & crabitty_session_proto::features::COMMANDS != 0
                                })
                        } else {
                            // No pattern: every event (`events tail`
                            // without a filter).
                            f.is_empty() || f.matches(&kind)
                        }
                    })
                    .map(|(c, _)| *c)
                    .collect();
                for c in to {
                    self.send(c, ControlMsg::EventNotice { json: json.clone() });
                }
            }
        }
    }

    /// Shows a desktop notification (spec 14.4): on the session's most
    /// recently active GUI client, else any GUI connected, and on every
    /// in-terminal client attached to the session. `false` when nobody
    /// showed it.
    pub(super) fn desktop(&mut self, session: Option<SessionId>, delivery: Notification) -> bool {
        // A peer from another account is never shown the owner's
        // notifications: not as the session's window, not as the fallback
        // (which may be about a session outside its scope), not in its
        // status line.
        let gui = |a: &Self, c: ConnId| {
            a.h.port(c).is_some_and(|i| {
                i.kind == crabitty_session_proto::msg::ClientKind::Gui
                    && i.peer.kind != PeerKind::Shared
            })
        };
        let in_session = session.and_then(|sid| {
            let s = self.sessions.get(&sid)?;
            s.clients
                .iter()
                .filter_map(|c| self.clients.get(c))
                .filter(|c| c.conn.is_some_and(|conn| gui(self, conn)))
                .max_by_key(|c| c.last_active)
                .and_then(|c| c.conn)
        });
        let target = in_session.or_else(|| {
            self.accepted
                .iter()
                .copied()
                .filter(|c| gui(self, *c))
                .max_by_key(|c| {
                    self.attached
                        .get(c)
                        .and_then(|id| self.clients.get(id))
                        .map_or(0, |s| s.last_active)
                })
        });
        // In-terminal clients of the session show it in their status line
        // (and as an OSC notification when configured), each of them.
        let kind_of = |a: &Self, c: ConnId| {
            a.h.port(c)
                .filter(|i| i.peer.kind != PeerKind::Shared)
                .map(|i| i.kind)
        };
        let terminals: Vec<ConnId> = session
            .and_then(|sid| self.sessions.get(&sid))
            .map(|s| {
                s.clients
                    .iter()
                    .filter_map(|c| self.clients.get(c)?.conn)
                    .filter(|c| {
                        kind_of(self, *c) == Some(crabitty_session_proto::msg::ClientKind::Tui)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut shown = false;
        for c in terminals {
            shown |= self.send(
                c,
                ControlMsg::Notify {
                    delivery: delivery.clone(),
                },
            );
        }
        match target {
            Some(conn) => self.send(conn, ControlMsg::Notify { delivery }) || shown,
            None => shown,
        }
    }

    pub(super) fn events_subscribe(&mut self, conn: ConnId, filter: &[String]) {
        if self.ports.events.is_none() {
            self.error(
                conn,
                ErrorCode::Unsupported,
                "this daemon runs no event bus",
                ErrorAbout::Request,
            );
            return;
        }
        match self.control_may_subscribe(conn) {
            // A program that controls a session: by its rights.
            Some(true) => {}
            Some(false) => {
                self.error(
                    conn,
                    ErrorCode::Forbidden,
                    "this connection may not follow the events of a session",
                    ErrorAbout::Request,
                );
                return;
            }
            None if self.may_write(conn) => {}
            None => {
                self.forbidden(conn);
                return;
            }
        }
        match TailFilter::new(filter) {
            Ok(f) => {
                self.event_subs.insert(conn, f);
                self.send(conn, ControlMsg::Done);
            }
            Err(e) => self.error(conn, ErrorCode::Invalid, &e, ErrorAbout::Request),
        }
    }

    // --------------------------------------------------------- workers

    /// Runs `f` on a worker thread and sends its answer to `conn` (requests
    /// that may block: the key store, the access log, a channel).
    pub(super) fn answer_later(
        &self,
        conn: ConnId,
        name: &str,
        f: impl FnOnce() -> ControlMsg + Send + 'static,
    ) {
        let Some(info) = self.h.port(conn) else {
            return;
        };
        let spawned = std::thread::Builder::new()
            .name(format!("sessiond-{name}"))
            .spawn(move || {
                let m = f();
                info.port.send(Message::Control(m));
            });
        if spawned.is_err() {
            self.error(
                conn,
                ErrorCode::Failed,
                "no thread for the request",
                ErrorAbout::Request,
            );
        }
    }

    fn failed(m: impl Into<String>) -> ControlMsg {
        ControlMsg::Error {
            code: ErrorCode::Failed,
            message: text::sanitize(&m.into(), text::MESSAGE_MAX),
            about: ErrorAbout::Request,
        }
    }

    pub(super) fn verify_log_request(&self, conn: ConnId) {
        let Some(files) = self.ports.files.clone() else {
            self.error(
                conn,
                ErrorCode::Unsupported,
                "this daemon keeps no access log",
                ErrorAbout::Request,
            );
            return;
        };
        let store = self.ports.key_store.clone();
        self.answer_later(conn, "verify-log", move || {
            let dir = files.access_log_dir().to_path_buf();
            let v = match store {
                Some(s) => crate::access_log::verify_log_with_store(&dir, s.as_ref()),
                None => crate::access_log::verify_log(&dir, None),
            };
            ControlMsg::LogVerdict(v)
        });
    }

    pub(super) fn notify_test(&self, conn: ConnId, channel: String) {
        if !self.may_write(conn) {
            self.forbidden(conn);
            return;
        }
        let Some(events) = self.ports.events.clone() else {
            self.error(
                conn,
                ErrorCode::Unsupported,
                "this daemon runs no event bus",
                ErrorAbout::Request,
            );
            return;
        };
        self.answer_later(conn, "notify-test", move || {
            match events.test_channel(&channel) {
                Ok(()) => ControlMsg::Done,
                Err(e) => Self::failed(e),
            }
        });
    }

    /// `notify secret set|delete` (spec 18.3): an admin operation; the
    /// value is never logged.
    pub(super) fn secret(&self, conn: ConnId, name: String, value: Option<Vec<u8>>) {
        let admin = self
            .h
            .port(conn)
            .is_some_and(|i| i.peer.admin && i.peer.role_ceiling == Role::ReadWrite);
        if !admin || self.attachment_role(conn) == Some(Role::ReadOnly) {
            self.forbidden(conn);
            return;
        }
        let ok_name = !name.is_empty()
            && name.len() <= SECRET_NAME_MAX
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b));
        if !ok_name {
            self.error(
                conn,
                ErrorCode::Invalid,
                "a secret name is 1 to 255 letters, digits, '-', '_' or '.'",
                ErrorAbout::Request,
            );
            return;
        }
        if value.as_ref().is_some_and(|v| v.len() > SECRET_VALUE_MAX) {
            self.error(
                conn,
                ErrorCode::Invalid,
                "a secret is at most 64 KiB",
                ErrorAbout::Request,
            );
            return;
        }
        let Some(store) = self.ports.key_store.clone() else {
            self.error(
                conn,
                ErrorCode::Unsupported,
                "this daemon has no key store",
                ErrorAbout::Request,
            );
            return;
        };
        self.answer_later(conn, "secret", move || {
            let service = channel_secret_service();
            let r = match value {
                Some(v) => {
                    let v = crabitty_crypto::zeroize::Zeroizing::new(v);
                    store.put(&service, &name, &v)
                }
                None => store.delete(&service, &name),
            };
            match r {
                Ok(()) => ControlMsg::Done,
                Err(e) => Self::failed(format!("the key store refused: {e}")),
            }
        });
    }

    // --------------------------------------------------------- dormant sessions

    pub(super) fn dormant_infos(&self) -> Vec<SessionInfo> {
        self.dormant.values().map(DormantSession::info).collect()
    }

    /// A dormant session named by `target` (only when no live one is).
    pub(super) fn dormant_target(&self, target: &SessionTarget) -> Option<SessionId> {
        match target {
            SessionTarget::Id(id) => self.dormant.contains_key(id).then_some(*id),
            SessionTarget::Name(n) => self
                .dormant
                .values()
                .find(|d| d.saved.doc.name == *n)
                .or_else(|| {
                    let mut m = self
                        .dormant
                        .values()
                        .filter(|d| d.saved.doc.name.starts_with(n.as_str()));
                    let first = m.next()?;
                    m.next().is_none().then_some(first)
                })
                .map(DormantSession::id),
            SessionTarget::MostRecent => self
                .dormant
                .values()
                .max_by_key(|d| d.saved.saved_ms)
                .map(DormantSession::id),
        }
    }

    /// `attach` to a dormant session: resurrected first with
    /// `resurrect = "shells"`, else the error says how (spec 5.10).
    pub(super) fn attach_dormant(
        &mut self,
        conn: ConnId,
        target: &SessionTarget,
    ) -> Option<SessionId> {
        let id = self.dormant_target(target)?;
        if !attach_resurrects(self.cfg.resurrect) {
            self.error(
                conn,
                ErrorCode::NotFound,
                "the session is dormant: resurrect it first (resurrect -t NAME)",
                ErrorAbout::Session(id),
            );
            return None;
        }
        if !self.may_write(conn) {
            self.forbidden(conn);
            return None;
        }
        match self.resurrect(id) {
            Ok(sid) => Some(sid),
            Err(m) => {
                self.error(conn, ErrorCode::Failed, &m, ErrorAbout::Session(id));
                None
            }
        }
    }

    pub(super) fn resurrect_request(&mut self, conn: ConnId, target: &SessionTarget) {
        if !self.may_write(conn) {
            self.forbidden(conn);
            return;
        }
        if !explicit_resurrect_allowed(self.cfg.resurrect) {
            self.error(
                conn,
                ErrorCode::Forbidden,
                "resurrection is off (sessiond.resurrect = \"never\")",
                ErrorAbout::Request,
            );
            return;
        }
        let Some(id) = self.dormant_target(target) else {
            self.error(
                conn,
                ErrorCode::NotFound,
                "no such dormant session",
                ErrorAbout::Request,
            );
            return;
        };
        match self.resurrect(id) {
            Ok(sid) => {
                let name = self
                    .sessions
                    .get(&sid)
                    .map(|s| s.name.clone())
                    .unwrap_or_default();
                self.access(
                    Some(conn),
                    crate::msg::AccessAction::New,
                    Some(sid),
                    Some("resurrect".into()),
                );
                self.send(conn, ControlMsg::Created { session: sid, name });
            }
            Err(m) => self.error(conn, ErrorCode::Failed, &m, ErrorAbout::Session(id)),
        }
    }

    /// Resurrects a dormant session (spec 5.10): its saved layout, a fresh
    /// shell of each pane's profile in its directory, "was running" banners
    /// and the saved scrollback above the new prompt with a separator.
    /// Commands are never re-run. The session keeps its ids (the daemon's
    /// counter is above them).
    pub(super) fn resurrect(&mut self, id: SessionId) -> Result<SessionId, String> {
        self.resurrect_as(id, true)
    }

    /// [`Actor::resurrect`]; `announce` false for a live upgrade's import
    /// (the session never ended: no `session.created`).
    pub(super) fn resurrect_as(
        &mut self,
        id: SessionId,
        announce: bool,
    ) -> Result<SessionId, String> {
        let d = self
            .dormant
            .get(&id)
            .cloned()
            .ok_or("no such dormant session")?;
        if self.sessions.contains_key(&id) {
            return Err("a session with this id is running".into());
        }
        let name = d.saved.doc.name.clone();
        if self.name_in_use(&name) {
            return Err(format!(
                "a running session is named {name:?}: rename it first"
            ));
        }
        self.cfg
            .limits
            .check_new_session(self.session_count(), self.pane_count())
            .map_err(|e| e.to_string())?;
        let plan = crate::persist::plan_resurrection(&d, &crate::persist::default_is_shell)
            .map_err(|e| format!("the saved session cannot be used: {e}"))?;
        let n = plan.panes.len();
        self.cfg
            .limits
            .check_new_panes(0, self.pane_count(), n)
            .map_err(|e| e.to_string())?;
        let doc = &d.saved.doc;
        // New shells are activity; a live upgrade's session keeps the time
        // the daemon before it reported (remote-sessions spec 27.1).
        let active_ms = if announce {
            Some(now_ms())
        } else {
            d.saved.last_active_ms
        };
        let store = self.ports.files.clone();
        let panes = plan
            .panes
            .iter()
            .map(|rp| {
                let cwd = rp
                    .cwd
                    .as_ref()
                    .filter(|c| c.is_absolute() && c.is_dir())
                    .map(|c| c.to_string_lossy().into_owned());
                let saved = rp.scrollback.then(|| {
                    store
                        .as_ref()
                        .and_then(|f| f.store().load_scrollback(id, rp.pane).ok().flatten())
                });
                BuildPane {
                    pane: core_pane(rp.pane),
                    launch: Launch {
                        profile: rp.profile.clone(),
                        cwd,
                        argv: None,
                    },
                    // Parsed and recorded before the new shell's first
                    // output, so it stays above the prompt and every mirror
                    // (and a client attaching later) shows the same rows
                    // (spec 5.10, 6.5).
                    prelude: restored_prefix(
                        saved.flatten().as_ref(),
                        rp.banner.as_deref(),
                        now_ms(),
                    ),
                }
            })
            .collect();
        self.dormant.remove(&id);
        self.build_session(SessionBuild {
            id,
            name,
            layout: plan.layout,
            policy: doc.policy,
            cols: doc.cols,
            rows: doc.rows,
            created_ms: d.saved.created_ms,
            active_ms,
            panes,
            // Taken over from the daemon before this one, with its screen
            // (session-control spec 2.8).
            seed: !announce,
            on_exit: d.saved.on_exit,
            rev: doc.rev.saturating_add(1),
        });
        if !announce && let Some(s) = self.sessions.get_mut(&id) {
            // The panes' clocks started at the take-over.
            s.pane_floor_ms = crate::panes::mono_ms();
        }
        if let Some(f) = &self.ports.files {
            f.set_created(id, d.saved.created_ms);
            f.set_on_exit(id, d.saved.on_exit);
        }
        self.persist_layout(id);
        self.publish_view();
        if announce {
            self.raise_session_created(id, true);
        }
        Ok(id)
    }

    /// Builds a running session from a layout: inserts it, sizes every
    /// pane and starts each with its launch and prelude. The one way a
    /// session is made from a document: a dormant session coming back
    /// ([`Actor::resurrect_as`]) and a window's whole layout
    /// (`NewSessionLayout`). A pane that cannot start shows why (held), as
    /// at any spawn. The caller checked the limits and the name, and
    /// persists and announces the session.
    pub(super) fn build_session(&mut self, b: SessionBuild) {
        let mut layout = b.layout;
        layout.set_rules(self.cfg.limits.layout_rules(self.cfg.rules));
        let mut size = crate::sizing::DEFAULT_SIZE;
        size.cols = b.cols.clamp(1, 4096);
        size.rows = b.rows.clamp(1, 4096);
        let sizes: BTreeMap<CorePane, (u16, u16)> = layout
            .resize_all(size.cols, size.rows)
            .into_iter()
            .filter_map(|fx| match fx {
                Effect::Resize { pane, cols, rows } => Some((pane, (cols, rows))),
                _ => None,
            })
            .collect();
        self.recent += 1;
        self.sessions.insert(
            b.id,
            crate::sessions::Session {
                id: b.id,
                name: b.name,
                created_ms: b.created_ms,
                last_attached_ms: None,
                active_ms: b.active_ms,
                pane_floor_ms: 0,
                recent: self.recent,
                layout,
                policy: b.policy,
                size,
                rev: b.rev.max(1),
                clients: std::collections::BTreeSet::new(),
                on_exit: b.on_exit,
            },
        );
        self.idle_since = None;
        for p in b.panes {
            let at = sizes
                .get(&p.pane)
                .copied()
                .unwrap_or((size.cols, size.rows));
            let _ = self.spawn_with(b.id, p.pane, &p.launch, None, at, true, p.prelude);
            if b.seed {
                self.record_seed(b.id, wire_pane(p.pane));
            }
        }
    }

    /// `ActorMsg::AdoptReserve` (window-handover 4): checks the name
    /// against running and saved sessions and the limits against what
    /// runs, then holds the name and fresh ids from the daemon's counters.
    /// While held they count as taken everywhere a name or a limit is
    /// checked. With `free_name` a taken name is replaced here by the
    /// first free one after it, as a new window's session is named, so
    /// that two windows handed over at once never ask for the same name.
    pub(super) fn adopt_reserve(
        &mut self,
        name: &str,
        tabs: u32,
        panes: u32,
        parked: u32,
        free_name: bool,
    ) -> Result<crate::msg::AdoptHold, crate::msg::AdoptRefusal> {
        use crate::msg::AdoptRefusal as No;
        if self.stop.is_some() || self.h.stopping() {
            return Err(No::Other("the daemon is stopping".into()));
        }
        if self.adopt_hold.is_some() {
            return Err(No::Busy("another window is being handed over".into()));
        }
        crate::sessions::validate_name(name).map_err(No::Other)?;
        let chosen;
        let name = if free_name {
            chosen = self
                .choose_name(Some(name.to_owned()), true)
                .map_err(|(_, m)| No::NameTaken(m))?;
            chosen.as_str()
        } else {
            name
        };
        if self.name_in_use(name) || self.dormant.values().any(|d| d.saved.doc.name == name) {
            return Err(No::NameTaken(format!("a session named {name:?} exists")));
        }
        let total = (panes as usize).saturating_add(parked as usize);
        let limits = &self.cfg.limits;
        limits
            .check_new_session(
                self.session_count() + self.tmux_waiting.len(),
                self.pane_count(),
            )
            .and_then(|()| limits.check_new_panes(0, self.pane_count(), total))
            .and_then(|()| limits.check_new_tab((tabs as usize).saturating_sub(1)))
            .map_err(|e| No::Limits(e.to_string()))?;
        if tabs == 0 || (panes as usize) < tabs as usize {
            return Err(No::Other("a window has a pane in every tab".into()));
        }
        // From the one counter every id of this process comes from: never
        // an id in use, never one given out again.
        let session = loop {
            let id = SessionId(WindowId::next().0);
            if !self.sessions.contains_key(&id) && !self.dormant.contains_key(&id) {
                break id;
            }
        };
        let hold = crate::msg::AdoptHold {
            session,
            name: name.to_owned(),
            tabs: (0..tabs).map(|_| CoreTab::next().0).collect(),
            panes: (0..total).map(|_| wire_pane(CorePane::next())).collect(),
        };
        self.adopt_hold = Some(super::AdoptHeld {
            hold: hold.clone(),
            name: name.to_owned(),
        });
        Ok(hold)
    }

    /// `ActorMsg::Adopt` (window-handover 4): the held window becomes a
    /// running session whose panes are the ones the factory took over, by
    /// the path of a live upgrade's import ([`Actor::resurrect_as`]). It is
    /// a new session: created now, announced with `session.created`,
    /// without a banner, and recorded once (`Promote`). Everything that can
    /// refuse is checked before the first pane starts; the hold ends either
    /// way. Returns the panes that could not be started (each shows why,
    /// held, as at any spawn).
    pub(super) fn adopt(
        &mut self,
        saved: crate::persist::SavedSession,
        pid: Option<u32>,
        uid: u32,
    ) -> Result<Vec<PaneId>, String> {
        let held = self
            .adopt_hold
            .take()
            .ok_or("nothing is held for this window")?;
        let doc = &saved.doc;
        let id = doc.session;
        if held.hold.session != id || held.name != doc.name {
            return Err("the layout is not the one that was held".into());
        }
        if doc.tabs.iter().any(|t| !held.hold.tabs.contains(&t.id.0))
            || doc.panes.iter().any(|f| !held.hold.panes.contains(&f.pane))
        {
            return Err("the layout uses ids that were not held".into());
        }
        if self.stop.is_some() || self.h.stopping() {
            return Err("the daemon is stopping".into());
        }
        if self.sessions.contains_key(&id) || self.dormant.contains_key(&id) {
            return Err("a session with this id exists".into());
        }
        let name = doc.name.clone();
        if self.name_in_use(&name) || self.dormant.values().any(|d| d.saved.doc.name == name) {
            return Err(format!("a session named {name:?} exists"));
        }
        let n = doc.panes.len();
        let limits = &self.cfg.limits;
        limits
            .check_new_session(
                self.session_count() + self.tmux_waiting.len(),
                self.pane_count(),
            )
            .and_then(|()| limits.check_new_panes(0, self.pane_count(), n))
            .and_then(|()| limits.check_new_tab(doc.tabs.len().saturating_sub(1)))
            .map_err(|e| e.to_string())?;
        let mut layout = saved
            .validate()
            .map_err(|e| format!("the layout cannot be used: {e}"))?;
        layout.set_rules(self.cfg.limits.layout_rules(self.cfg.rules));
        let mut size = crate::sizing::DEFAULT_SIZE;
        size.cols = doc.cols.clamp(1, 4096);
        size.rows = doc.rows.clamp(1, 4096);
        let sizes: BTreeMap<CorePane, (u16, u16)> = layout
            .resize_all(size.cols, size.rows)
            .into_iter()
            .filter_map(|fx| match fx {
                Effect::Resize { pane, cols, rows } => Some((pane, (cols, rows))),
                _ => None,
            })
            .collect();
        let created_ms = now_ms();
        self.recent += 1;
        self.sessions.insert(
            id,
            crate::sessions::Session {
                id,
                name,
                created_ms,
                last_attached_ms: None,
                active_ms: Some(created_ms),
                pane_floor_ms: 0,
                recent: self.recent,
                layout,
                policy: doc.policy,
                size,
                rev: 1,
                clients: std::collections::BTreeSet::new(),
                on_exit: None,
            },
        );
        self.idle_since = None;
        let mut not_started = Vec::new();
        for f in &doc.panes {
            let cp = core_pane(f.pane);
            let fact = saved.launch.iter().find(|l| l.pane == f.pane);
            let launch = Launch {
                profile: f.profile.clone(),
                cwd: fact.and_then(|l| l.cwd.clone()),
                argv: fact.map(|l| l.argv.clone()).filter(|a| !a.is_empty()),
            };
            let at = sizes.get(&cp).copied().unwrap_or((size.cols, size.rows));
            // Nothing is written before the program's own output: no
            // banner, no saved rows (the pane's engine came with it).
            let _ = self.spawn_with(id, cp, &launch, None, at, true, Vec::new());
            match self.panes.get_mut(&f.pane) {
                Some(st) if st.hold.is_none() => {
                    if let Some(l) = fact {
                        st.title.clone_from(&l.title);
                    }
                    // Its shell sends no mark before its next command:
                    // the screen says where it is (session-control spec
                    // 2.8).
                    self.record_seed(id, f.pane);
                }
                _ => {
                    not_started.push(f.pane);
                    continue;
                }
            }
            // The size a pane came with is the window's word: one that is
            // not its place's size in this layout is brought to it (engine
            // and PTY), as the daemon's own records say it is.
            if let Some(h) = self.h.panes().get(f.pane) {
                let pane = h.pane();
                let now = pane.lock().size();
                if (now.cols, now.rows) != at {
                    pane.resize_recorded(crabitty_pty::WinSize {
                        cols: at.0,
                        rows: at.1,
                        pixel_width: at.0.saturating_mul(size.cell_px.0),
                        pixel_height: at.1.saturating_mul(size.cell_px.1),
                    });
                }
            }
        }
        if let Some(f) = &self.ports.files {
            f.set_created(id, created_ms);
        }
        self.persist_layout(id);
        self.publish_view();
        self.raise_session_created(id, false);
        if let Some(p) = &self.ports.persist {
            p.access(crate::msg::AccessRecord {
                time_ms: now_ms(),
                action: crate::msg::AccessAction::Promote,
                session: Some(id),
                client_kind: None,
                role: None,
                transport: crabitty_session_transport::PeerKind::Local,
                pid,
                uid: Some(uid),
                bridge_addr: None,
                detail: Some(format!("panes={n} not_started={}", not_started.len())),
                control: None,
            });
        }
        Ok(not_started)
    }

    /// Saves every pane's state for `persist_scrollback` (every 60 s and at
    /// a clean exit).
    pub(super) fn save_scrollback(&self) {
        let Some(f) = &self.ports.files else { return };
        if !f.persists_scrollback() {
            return;
        }
        for (p, st) in &self.panes {
            let Some(sid) = st.session else { continue };
            // An unchanged pane's saved state is still right.
            if let Some(h) = self.h.panes().get(*p).filter(|h| h.take_unsaved()) {
                // Only the newest rows a resurrected pane can show are
                // copied: scrollback may be unlimited, and the copy is
                // made under the pane's lock.
                let (state, params, _) = h.snapshot(&crabitty_vt_core::snapshot::SaveOptions {
                    history_rows: Some(RESTORED_ROWS_MAX),
                });
                f.save_scrollback(sid, *p, state, params);
            }
        }
    }

    /// Tray previews (spec 5.7): for sessions where a client has its tray
    /// band expanded, each parked pane with new output gets its preview
    /// lines (computed under the pane's lock, at most every 250 ms) sent
    /// to those clients.
    pub(super) fn tray_previews(&self) {
        let rows = usize::from(crabitty_core::park::PREVIEW_ROWS_RANGE.1);
        for s in self.sessions.values() {
            if s.layout.tray().is_empty() {
                continue;
            }
            let to: Vec<ConnId> = s
                .clients
                .iter()
                .filter_map(|c| self.clients.get(c))
                .filter(|c| c.presence.tray_expanded)
                .filter_map(|c| c.conn)
                .collect();
            if to.is_empty() {
                continue;
            }
            for card in s.layout.tray() {
                let p = wire_pane(card.pane());
                let Some(h) = self.h.panes().get(p) else {
                    continue;
                };
                if !h.take_preview() {
                    continue;
                }
                let lines = {
                    let pane = h.pane();
                    let t = pane.lock();
                    crabitty_core::park::preview_lines(&t, rows)
                };
                for c in &to {
                    self.send(
                        *c,
                        ControlMsg::TrayPreview {
                            pane: p,
                            lines: lines.clone(),
                        },
                    );
                }
            }
        }
    }

    /// The current preview lines of every parked pane of session `sid`,
    /// to one client whose tray just expanded.
    pub(super) fn tray_previews_for(&self, sid: SessionId, conn: ConnId) {
        let rows = usize::from(crabitty_core::park::PREVIEW_ROWS_RANGE.1);
        let Some(s) = self.sessions.get(&sid) else {
            return;
        };
        for card in s.layout.tray() {
            let p = wire_pane(card.pane());
            let Some(h) = self.h.panes().get(p) else {
                continue;
            };
            let lines = {
                let pane = h.pane();
                let t = pane.lock();
                crabitty_core::park::preview_lines(&t, rows)
            };
            self.send(conn, ControlMsg::TrayPreview { pane: p, lines });
        }
    }

    // --------------------------------------------------------- plugins

    pub(super) fn plugin_requests(&mut self) {
        // What plugins read off this thread goes into the access log first.
        self.plugin_handed_take();
        let Some(host) = self.ports.host.clone() else {
            return;
        };
        let clients = Clients(RefCell::new(self));
        host.serve(&clients);
    }

    pub(super) fn confirm_answer(&mut self, conn: ConnId, id: u64, choice: ConfirmChoice) {
        let Some(host) = &self.ports.host else { return };
        let role = self
            .attachment_role(conn)
            .or_else(|| self.h.port(conn).map(|i| i.peer.role_ceiling))
            .unwrap_or(Role::ReadOnly);
        host.confirm_answer(conn, role, self.peer_is_admin(conn), id, choice);
    }

    /// Whether the connection's peer is an admin of this daemon (every
    /// local and SSH peer; a device paired as admin, 4.3).
    pub(super) fn peer_is_admin(&self, conn: ConnId) -> bool {
        self.h
            .port(conn)
            .is_some_and(|i| i.peer.admin && i.peer.kind != PeerKind::Shared)
    }

    pub(super) fn conn_gone_from_services(&mut self, conn: ConnId) {
        self.event_subs.remove(&conn);
        if let Some(host) = &self.ports.host {
            host.conn_closed(conn);
        }
    }
}

/// The output written above a resurrected pane's prompt: the saved
/// scrollback's rows with their colours and attributes (oldest first, at
/// most [`RESTORED_ROWS_MAX`]), a dim separator line, and the "was running"
/// banner (`core::restore::restored_prefix`, which the GUI's kept window
/// text shares). Control characters never pass (the rows are untrusted):
/// only text and SGR.
fn restored_prefix(
    saved: Option<&crate::persist::SavedScrollback>,
    banner: Option<&str>,
    now_ms: u64,
) -> Vec<u8> {
    crabitty_core::restore::restored_prefix(
        saved.map(|s| (&s.snapshot.state, s.saved_ms)),
        banner,
        now_ms,
    )
}

// ------------------------------------------------------------- glue objects

/// Posts `ActorMsg::Plugin(RequestsReady)` (the plugin host's waker).
pub struct PluginWaker(pub Arc<std::sync::OnceLock<super::ActorHandle>>);

impl crabitty_core::Waker for PluginWaker {
    fn wake(&self) {
        if let Some(h) = self.0.get() {
            h.post(crate::msg::ActorMsg::Plugin(
                crate::msg::PluginMsg::RequestsReady,
            ));
        }
    }
}

/// What a plugin channel kind's `deliver` gets for one attempt of `d`
/// (spec 14.1, 14.3): the channel's options, its secret, the text and
/// envelope, the attempt number (1 for the first; `Delivery::attempt`
/// counts the attempts so far), and the channel's own endpoint: its
/// `allow_private` host and the grant for exactly that endpoint during
/// this call (owner question 32).
pub(crate) fn notify_delivery(
    d: &crabitty_notify::Delivery,
    spec: &crabitty_notify::ChannelSpec,
    secret: Option<String>,
) -> crabitty_core::plugins::NotifyDelivery {
    let options_json = serde_json::to_string(&spec.options).unwrap_or_else(|_| "{}".into());
    let endpoint = crate::events::endpoint::DeliveryEndpoint::for_channel(
        &d.kind,
        &options_json,
        spec.allow_private,
    );
    crabitty_core::plugins::NotifyDelivery {
        event_id: d.event.id.clone(),
        channel: d.channel.clone(),
        kind: d.kind.clone(),
        options_json,
        secret,
        text: d.render(),
        envelope_json: d.envelope(),
        attempt: d.attempt + 1,
        allow_private_host: endpoint.allow_private_host,
        endpoint_grant: endpoint.grant.as_ref().map(|e| e.capability()),
    }
}

/// The bus's sink for plugin channel kinds (spec 14.1): the channel's
/// options and secret resolved here, the delivery made by the plugin that
/// declared the kind (the host starts for it, spec 16.1).
pub struct PluginChannels {
    /// The plugin host.
    pub plugins: Arc<crate::plugins::DaemonPlugins>,
    /// The bus (weak: the bus holds this sink).
    pub events: std::sync::Weak<crate::events::Events>,
    /// Channel secrets.
    pub key_store: Option<Arc<dyn crabitty_crypto::KeyStore>>,
}

impl crabitty_notify::ChannelSink for PluginChannels {
    fn deliver(&self, d: &crabitty_notify::Delivery) -> Result<(), crabitty_notify::DeliveryError> {
        let fail =
            |retryable, message: String| crabitty_notify::DeliveryError { retryable, message };
        let Some(kinds) = self.plugins.notify_kinds() else {
            return Err(fail(
                false,
                format!("no plugin provides the channel kind `{}`", d.kind),
            ));
        };
        let spec = self
            .events
            .upgrade()
            .and_then(|e| e.channel(&d.channel))
            .ok_or_else(|| fail(false, format!("the channel `{}` is gone", d.channel)))?;
        let secret = match (&spec.secret, &self.key_store) {
            (Some(name), Some(store)) => match store.get(&channel_secret_service(), name) {
                Ok(Some(v)) => Some(
                    String::from_utf8(v)
                        .map_err(|_| fail(false, format!("the secret `{name}` is not text")))?,
                ),
                Ok(None) => {
                    return Err(fail(
                        false,
                        format!("no secret named `{name}` (notify secret set)"),
                    ));
                }
                Err(e) => return Err(fail(true, format!("the key store failed: {e}"))),
            },
            (Some(_), None) => {
                return Err(fail(false, "no key store for the channel's secret".into()));
            }
            (None, _) => None,
        };
        let redact_secret = secret.clone();
        let r = kinds.deliver(notify_delivery(d, &spec, secret));
        match r {
            Ok(_) => Ok(()),
            // The plugin's message reaches the event log and `notify
            // test`: no URL path or query (tokens), never the secret.
            Err(f) => Err(fail(
                f.retryable,
                crate::events::endpoint::redact_message(&f.message, redact_secret.as_deref()),
            )),
        }
    }
}
