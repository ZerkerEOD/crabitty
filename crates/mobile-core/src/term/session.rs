//! One attachment's state (mobile spec 5.5, 7.5, 12): the link wrapper
//! around session-client's `AttachedSession`, the pane mirrors and the
//! layout the daemon sent, the per-attachment pump thread that turns the
//! link's updates into `TerminalEvents` (layout, state, title, bell,
//! cursor, prompts, clipboard writes, ended), and the area and presence
//! reports back to the daemon.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

use crabitty_core::layout::{PaneId as CorePaneId, TabId as CoreTabId};
use crabitty_core::session::{
    ClientAnswer, ConnectionState, Presence, SessionLink, SessionUpdate, ViewMode,
};
use crabitty_core::session_layout::SessionLayout;
use crabitty_core::{Pane, PaneEvent, Waker};
use crabitty_render::GridGeometry;
use crabitty_session_client::{
    AttachKind, AttachRequest, AttachedSession, ClientError, Connection, HelloOptions, Timing,
};
use crabitty_session_proto::ids::SessionId;
use crabitty_session_proto::intent::{Intent, Launch};
use crabitty_session_proto::msg::{
    Area, AttachParams, ClientKind, ConfirmChoice, ControlMsg, ErrorCode, RefuseReason, Role,
    SessionTarget, Subscription,
};
use crabitty_session_proto::{features, text};

use super::dial::{Connector, DialState, HostInfo, MobileDialer, lock, sink};
use crate::agents::ChannelFeed;
use crate::api::ctx::Ctx;
use crate::api::{
    ConnState, CoreError, DeviceRole, LayoutSummary, PaneSummary, PromptInfo, Rect, RenderSurface,
    RoutePref, TabSummary, TerminalEvents, TerminalSession,
};

/// The largest frame accepted over a direct route (7.1).
const MAX_FRAME_DIRECT: u32 = 256 * 1024;
/// The largest frame accepted when the hosted route may be used (7.3).
const MAX_FRAME_HOSTED: u32 = 64 * 1024;
/// Area reports are debounced as on the desktop (13.2: 100 ms).
const AREA_DEBOUNCE: Duration = Duration::from_millis(100);
/// The first attach area before the surface reports one (80 × 24).
const FIRST_AREA: Area = Area { cols: 80, rows: 24 };
/// A cell size used for the input module's geometry before a surface
/// reported one.
const FALLBACK_CELL: (u16, u16) = (8, 16);

/// The link's timers on a phone (our choice, recorded in the package
/// report): the spec's hello, request, keepalive and loss timers; a short
/// first backoff and a 15 s ceiling, since a phone's network comes back
/// fast and reconnects wait without a network anyway (7.5).
pub(crate) fn timing() -> Timing {
    Timing {
        backoff_first: Duration::from_millis(200),
        backoff_max: Duration::from_secs(15),
        ..Timing::default()
    }
}

/// The hello a phone sends (7.1): `Mobile`, every offered feature and
/// channels without an attachment (18.1), but not the control calls: they
/// carry the list of programs that control a session, which a phone does
/// not show.
pub(crate) fn hello(info: &HostInfo) -> HelloOptions {
    let mut h = HelloOptions::new(ClientKind::Mobile, env!("CARGO_PKG_VERSION"));
    h.features = (features::OFFERED | features::CHANNELS_UNATTACHED) & !features::CONTROL;
    h.max_frame = if info.hosted && info.pref != RoutePref::DirectOnly {
        MAX_FRAME_HOSTED
    } else {
        MAX_FRAME_DIRECT
    };
    h
}

/// A session client error as the interface's.
pub(crate) fn client_error(e: &ClientError) -> CoreError {
    match e {
        ClientError::Transport(t) => CoreError::Unreachable {
            detail: t.to_string(),
        },
        ClientError::Refused { message, .. } | ClientError::Daemon { message, .. } => {
            CoreError::Refused {
                detail: message.clone(),
            }
        }
        ClientError::Timeout => CoreError::Unreachable {
            detail: e.to_string(),
        },
        ClientError::Protocol(_) | ClientError::Unsupported(_) => {
            CoreError::internal(e.to_string())
        }
    }
}

/// The role a hello's `(admin, role ceiling)` gives this device.
fn hello_role(server: (bool, Role)) -> DeviceRole {
    crate::conn::hello_role(server.0, server.1)
}

/// Session ids cross the boundary as hex (11.1).
pub(crate) fn session_hex(id: SessionId) -> String {
    format!("{:x}", id.0)
}

/// The hex id back.
pub(crate) fn parse_session(s: &str) -> Result<SessionId, CoreError> {
    if s.is_empty() || s.len() > 16 {
        return Err(CoreError::Invalid {
            detail: "a session id is hex".into(),
        });
    }
    u64::from_str_radix(s, 16)
        .map(SessionId)
        .map_err(|_| CoreError::Invalid {
            detail: "a session id is hex".into(),
        })
}

// ----------------------------------------------------------------- model

/// What the daemon sent: the layout and the pane mirrors.
#[derive(Default)]
pub(crate) struct Model {
    pub layout: Option<SessionLayout>,
    pub name: String,
    pub panes: HashMap<CorePaneId, Pane>,
    pub exited: HashSet<CorePaneId>,
    /// Wire pane ids (stable across re-attach within a daemon life, and
    /// what the shell sees as a pane id, 11.1).
    pub wire: HashMap<CorePaneId, u64>,
    /// Local navigation (an independent or read-only view): tab and pane.
    pub local: Option<(CoreTabId, CorePaneId)>,
    pub size: Option<(u16, u16)>,
    pub geometry: Option<GridGeometry>,
    /// What was last told to the shell.
    pub told_layout: Option<LayoutSummary>,
    pub told_title: Option<String>,
    pub told_cursor: Option<(u32, u32, u32, u32)>,
    /// The wire pane to focus again after a re-attach (12.3).
    pub remembered: Option<u64>,
}

impl Model {
    /// The pane on screen.
    pub fn focused(&self) -> Option<CorePaneId> {
        let l = self.layout.as_ref()?;
        if let Some((_, p)) = self.local
            && l.contains_pane(p)
        {
            return Some(p);
        }
        l.focused_pane()
    }

    fn active_tab(&self) -> Option<CoreTabId> {
        let l = self.layout.as_ref()?;
        if let Some((t, p)) = self.local
            && l.contains_pane(p)
        {
            return Some(t);
        }
        l.active_tab()
    }

    fn summary(&self, role: DeviceRole) -> LayoutSummary {
        let Some(l) = &self.layout else {
            return LayoutSummary {
                session_name: self.name.clone(),
                role,
                tabs: Vec::new(),
            };
        };
        let (cols, rows) = self.size.unwrap_or((FIRST_AREA.cols, FIRST_AREA.rows));
        let sizes: HashMap<CorePaneId, (u16, u16)> = l.pane_sizes(cols, rows).into_iter().collect();
        let focused = self.focused();
        let active = self.active_tab();
        let tabs = l
            .tabs()
            .iter()
            .enumerate()
            .map(|(i, t)| TabSummary {
                index: u32::try_from(i).unwrap_or(u32::MAX),
                title: t.name().map(|n| text::sanitize(n, 256)).unwrap_or_default(),
                active: Some(t.id()) == active,
                panes: t
                    .tree()
                    .panes()
                    .into_iter()
                    .map(|p| {
                        let (c, r) = sizes.get(&p).copied().unwrap_or((0, 0));
                        PaneSummary {
                            id: self.wire.get(&p).copied().unwrap_or(p.0),
                            title: self
                                .panes
                                .get(&p)
                                .map(|pane| text::sanitize(pane.lock().title(), 256))
                                .unwrap_or_default(),
                            cols: c,
                            rows: r,
                            focused: Some(p) == focused,
                            exited: self.exited.contains(&p),
                        }
                    })
                    .collect(),
            })
            .collect();
        LayoutSummary {
            session_name: self.name.clone(),
            role,
            tabs,
        }
    }

    /// The process pane id of a wire pane id.
    pub fn core_of(&self, wire: u64) -> Option<CorePaneId> {
        self.wire
            .iter()
            .find(|(_, w)| **w == wire)
            .map(|(c, _)| *c)
            .or_else(|| {
                // Before the link told us the wire ids.
                let p = CorePaneId(wire);
                self.layout
                    .as_ref()
                    .filter(|l| l.contains_pane(p))
                    .map(|_| p)
            })
    }
}

// ---------------------------------------------------------------- status

/// The attachment's lifecycle (5.5's top bar, 5.9).
#[derive(Debug)]
pub(crate) struct Status {
    pub state: ConnState,
    /// Reconnect attempts since the link was last live.
    pub attempt: u32,
    /// Why the session ended or the link closed (shown once).
    pub end: Option<String>,
    /// The shell detached (idempotent; the attachment is gone).
    pub user_detached: bool,
    /// The background grace ran out (12.2); the core re-attaches on the
    /// foreground.
    pub grace_detached: bool,
    /// A re-attach is running.
    pub reattaching: bool,
    /// When the link last attached (the core's clock).
    pub connected_at: Option<Instant>,
    /// The session ended, or the link closed for good.
    pub ended: bool,
}

/// Columns, rows and the cell size in pixels, as `report_area` takes them.
type AreaReport = (u16, u16, (u16, u16));

#[derive(Default)]
struct PumpFlags {
    wake: bool,
    stop: bool,
}

/// One attachment (`term::Attached`'s shared part).
pub(crate) struct Inner {
    pub ctx: Weak<Ctx>,
    pub host: String,
    pub events: Arc<dyn TerminalEvents>,
    pub connector: Arc<dyn Connector>,
    pub info: HostInfo,
    /// Read-only asked for by the caller (pins this attachment).
    pub read_only: bool,
    /// The role the daemon gave this device on the current connection
    /// (`crate::conn::hello_role`; `None` before the first). The host is
    /// authoritative (7.3): it may have lowered or raised the role since
    /// the pairing, and the effective role is this ([`Inner::role`]).
    server_role: Mutex<Option<DeviceRole>>,
    pub follow: AtomicBool,
    pub session: Mutex<Option<SessionId>>,
    pub link: Mutex<Option<Arc<AttachedSession>>>,
    pub model: Mutex<Model>,
    pub dial: Arc<DialState>,
    pub status: Mutex<Status>,
    pub notice_closed: Arc<Mutex<Option<String>>>,
    /// Something to draw (11.5 `FrameSource::dirty`).
    pub dirty: AtomicBool,
    /// Bumped when the pane on screen changes or is replaced (the renderer
    /// recaptures every row then).
    pub view_gen: AtomicU64,
    pub drawn_gen: AtomicU64,
    pump: Mutex<PumpFlags>,
    pump_cv: Condvar,
    /// Prompts shown and not answered (only these are answered, 5.5).
    pub prompts: Mutex<BTreeSet<u64>>,
    /// The session object this attachment belongs to (the input module's
    /// per-session state lives in it: OSC 52 policy, the view to draw).
    pub owner: Mutex<Weak<TerminalSession>>,
    /// A font size the render thread took from the input module, for the
    /// events thread to apply.
    pub font_pending: Mutex<Option<f32>>,
    /// Agents channels over this link, by channel id.
    pub feeds: Mutex<HashMap<u32, ChannelFeed>>,
    /// Channel traffic before its feed exists (messages, a close reason).
    #[allow(clippy::type_complexity)]
    pub early: Mutex<HashMap<u32, (Vec<Vec<u8>>, Option<String>)>>,
    pub surface: Mutex<Option<Arc<RenderSurface>>>,
    /// The area waiting for its debounce: cells and cell size, since when.
    area: Mutex<Option<(AreaReport, Instant)>>,
    reported: Mutex<Option<AreaReport>>,
    presence: Mutex<Option<Presence>>,
}

impl std::fmt::Debug for Inner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Attachment")
            .field("state", &lock(&self.status).state)
            .finish_non_exhaustive()
    }
}

/// The link's waker: marks the surface dirty and wakes the pump.
struct PumpWaker(Weak<Inner>);

impl Waker for PumpWaker {
    fn wake(&self) {
        if let Some(i) = self.0.upgrade() {
            i.dirty.store(true, Ordering::Release);
            i.poke();
        }
    }
}

/// What `attach` asked for, before the session id is known.
pub(crate) struct Start {
    pub host: String,
    pub info: HostInfo,
    pub read_only: bool,
    pub follow: bool,
}

impl Inner {
    /// A new attachment, not yet connected; its pump thread runs.
    pub(crate) fn new(
        ctx: Weak<Ctx>,
        connector: Arc<dyn Connector>,
        events: Arc<dyn TerminalEvents>,
        s: Start,
    ) -> Result<Arc<Self>, CoreError> {
        // Only the caller's request pins an attachment read-only: the
        // known role may be stale (the host changes it without a pairing),
        // so the hello of this attachment's connection decides (`role`).
        let read_only = s.read_only;
        let inner = Arc::new(Self {
            ctx,
            host: s.host,
            events,
            connector,
            info: s.info,
            read_only,
            server_role: Mutex::new(None),
            follow: AtomicBool::new(s.follow),
            session: Mutex::new(None),
            link: Mutex::new(None),
            model: Mutex::new(Model::default()),
            dial: Arc::new(DialState::default()),
            status: Mutex::new(Status {
                state: ConnState::Connecting,
                attempt: 0,
                end: None,
                user_detached: false,
                grace_detached: false,
                reattaching: false,
                connected_at: None,
                ended: false,
            }),
            notice_closed: Arc::new(Mutex::new(None)),
            dirty: AtomicBool::new(true),
            view_gen: AtomicU64::new(1),
            drawn_gen: AtomicU64::new(0),
            pump: Mutex::new(PumpFlags::default()),
            pump_cv: Condvar::new(),
            prompts: Mutex::new(BTreeSet::new()),
            owner: Mutex::new(Weak::new()),
            font_pending: Mutex::new(None),
            feeds: Mutex::new(HashMap::new()),
            early: Mutex::new(HashMap::new()),
            surface: Mutex::new(None),
            area: Mutex::new(None),
            reported: Mutex::new(None),
            presence: Mutex::new(None),
        });
        let worker = Arc::clone(&inner);
        std::thread::Builder::new()
            .name("term-events".into())
            .spawn(move || worker.run_pump())
            .map_err(|e| CoreError::internal(format!("no thread: {e}")))?;
        Ok(inner)
    }

    /// The link, if attached.
    pub(crate) fn link(&self) -> Option<Arc<AttachedSession>> {
        lock(&self.link).clone()
    }

    /// Wakes the pump thread.
    pub(crate) fn poke(&self) {
        lock(&self.pump).wake = true;
        self.pump_cv.notify_all();
    }

    /// Ends the pump thread (the attachment is gone).
    pub(crate) fn stop_pump(&self) {
        lock(&self.pump).stop = true;
        self.pump_cv.notify_all();
    }

    /// The connection state (5.5).
    pub(crate) fn state(&self) -> ConnState {
        lock(&self.status).state.clone()
    }

    /// Sets and announces a state (only on change).
    pub(crate) fn set_state(&self, s: ConnState) {
        {
            let mut st = lock(&self.status);
            if st.state == s {
                return;
            }
            st.state = s.clone();
        }
        self.events.on_state(s);
    }

    /// Connects and attaches to `target` (`None`: a new session named
    /// `name`), replacing any earlier link (a re-attach keeps the mirrors'
    /// screen until the new snapshot arrives, 12.3).
    pub(crate) fn connect(
        self: &Arc<Self>,
        target: Option<SessionId>,
        name: Option<String>,
        detach_others: bool,
    ) -> Result<(), CoreError> {
        self.dial.set_cancelled(false);
        let dialer = Arc::new(MobileDialer {
            host: self.host.clone(),
            pref: self.info.pref,
            connector: Arc::clone(&self.connector),
            state: Arc::clone(&self.dial),
        });
        let mut conn = Connection::dial(dialer, hello(&self.info), timing())
            .map_err(|e| self.dial.take_error().unwrap_or_else(|| client_error(&e)))?;
        // 18.4: the sink first, so a notice during the renewal is handled.
        conn.set_notice_sink(sink(
            self.host.clone(),
            Arc::clone(&self.dial),
            Arc::clone(&self.connector),
            Arc::clone(&self.notice_closed),
        ));
        // 7.4: the ticket is renewed after each connection when due (a
        // request before the attach, on the same connection). Refused
        // `Forbidden`: the host does not know this device's key.
        if self.connector.renew_ticket(&self.host, &mut conn) {
            return Err(self.revoked());
        }
        // 7.3: what the host allows this device now (it may have lowered
        // the role since the pairing; a fresh attachment starts from it).
        let server = conn.server();
        self.server_role_seen((server.admin, server.role_ceiling), false);
        let (area, cell) = {
            let r = lock(&self.reported);
            r.map_or((FIRST_AREA, (0, 0)), |(c, r, cell)| {
                (Area { cols: c, rows: r }, cell)
            })
        };
        let id = match target {
            Some(id) => id,
            None => {
                if self.is_read_only() {
                    // A host that does not know this device's key also
                    // says read-only in its hello: `ListSessions`, which
                    // every paired device may send, tells the two apart.
                    if !self.read_only
                        && let Err(ClientError::Daemon {
                            code: ErrorCode::Forbidden,
                            ..
                        }) = conn.list(false)
                    {
                        return Err(self.revoked());
                    }
                    return Err(CoreError::ReadOnly);
                }
                match conn.control(ControlMsg::NewSession {
                    name,
                    launch: Launch::default(),
                    size: Some(area),
                    attach: None,
                }) {
                    Ok(ControlMsg::Created { session, .. }) => session,
                    Ok(_) => return Err(CoreError::internal("an unexpected answer")),
                    Err(e) => return Err(client_error(&e)),
                }
            }
        };
        let follow = self.follow.load(Ordering::Acquire);
        let independent = !follow && conn.server().features & features::INDEPENDENT_VIEW != 0;
        let params = AttachParams {
            role: if self.is_read_only() {
                Role::ReadOnly
            } else {
                Role::ReadWrite
            },
            view: if independent {
                ViewMode::Independent
            } else {
                ViewMode::Follow
            },
            area,
            cell_px: cell,
            // 12.3: only what the phone shows is streamed.
            subscribe: Subscription::Visible,
            presence: crabitty_session_proto::msg::Presence {
                focused: true,
                ..Default::default()
            },
            resume_token: [0; 16],
            resume: None,
        };
        let waker: Arc<dyn Waker> = Arc::new(PumpWaker(Arc::downgrade(self)));
        let link = conn
            .attach(
                AttachRequest {
                    kind: AttachKind::Existing(SessionTarget::Id(id)),
                    params,
                    detach_others,
                },
                waker,
            )
            .map_err(|e| match e {
                // A paired device is never refused an attach for its role
                // (a read-only one attaches read-only); `Forbidden` is the
                // daemon's answer to a key it does not know.
                ClientError::Daemon {
                    code: ErrorCode::Forbidden,
                    ..
                } => self.revoked(),
                e => client_error(&e),
            })?;
        self.connector
            .role_reported(&self.host, hello_role(link.server_role()));
        *lock(&self.session) = Some(id);
        *lock(&self.presence) = None;
        let old = lock(&self.link).replace(Arc::new(link));
        drop(old);
        {
            let mut st = lock(&self.status);
            st.grace_detached = false;
            st.connected_at = self.ctx.upgrade().map(|c| c.clock.now());
            st.attempt = 0;
            st.end = None;
            st.ended = false;
        }
        self.view_gen.fetch_add(1, Ordering::AcqRel);
        self.connector.connected(&self.host);
        self.set_state(ConnState::Live {
            route: self.dial.kind(),
        });
        self.poke();
        Ok(())
    }

    /// Detaches the link (the session lives on). `grace`: the background
    /// grace ran out and the core re-attaches later (12.2); otherwise the
    /// shell detached and the attachment is over.
    pub(crate) fn detach(&self, grace: bool) {
        {
            let mut st = lock(&self.status);
            if st.user_detached || (grace && (st.grace_detached || st.ended)) {
                return;
            }
            if grace {
                st.grace_detached = true;
            } else {
                st.user_detached = true;
            }
        }
        {
            let mut m = lock(&self.model);
            let f = m.focused().and_then(|p| m.wire.get(&p).copied());
            if f.is_some() {
                m.remembered = f;
            }
        }
        // A reconnect waiting for a network gives up, so the link sees the
        // detach at once (7.5).
        self.dial.set_cancelled(true);
        if let Some(l) = lock(&self.link).take() {
            l.detach();
        }
        for (_, f) in lock(&self.feeds).drain() {
            f.closed("the session was detached");
        }
        lock(&self.prompts).clear();
        self.set_state(ConnState::Detached);
        if !grace {
            self.stop_pump();
        }
    }

    // ------------------------------------------------------------ pump

    fn run_pump(self: Arc<Self>) {
        loop {
            let wait = if lock(&self.area).is_some() {
                AREA_DEBOUNCE
            } else {
                Duration::from_secs(1)
            };
            {
                let mut g = lock(&self.pump);
                if !g.wake && !g.stop {
                    g = self
                        .pump_cv
                        .wait_timeout(g, wait)
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .0;
                }
                if g.stop {
                    return;
                }
                g.wake = false;
            }
            self.pump_once();
        }
    }

    /// Applies what the link sent and tells the shell (12.1: the link
    /// worker's wakes post layout and state changes to `TerminalEvents`).
    pub(crate) fn pump_once(&self) {
        let link = self.link();
        let mut layout_changed = false;
        if let Some(l) = &link {
            for u in l.take_updates() {
                layout_changed |= self.update(l, u);
            }
        }
        self.pane_events();
        if layout_changed {
            self.tell_layout();
            self.send_presence();
        }
        self.report_area();
        self.apply_font();
    }

    /// The session object, while the shell holds it.
    pub(crate) fn owner(&self) -> Option<Arc<TerminalSession>> {
        lock(&self.owner).upgrade()
    }

    /// A font size the input module recorded (pinch) goes to the surface
    /// on screen (13.2).
    pub(crate) fn apply_font(&self) {
        let taken = self.owner().and_then(|t| t.inner.input.take_font_size());
        let pending = lock(&self.font_pending).take();
        if let Some(pt) = taken.or(pending)
            && let Some(s) = lock(&self.surface).as_ref()
        {
            s.inner.set_font_size(pt);
            self.dirty.store(true, Ordering::Release);
        }
    }

    #[allow(clippy::too_many_lines)] // one arm per update kind
    fn update(&self, link: &AttachedSession, u: SessionUpdate) -> bool {
        match u {
            SessionUpdate::Layout(view) => {
                let mut m = lock(&self.model);
                let ids = view.layout.pane_ids();
                m.panes.retain(|p, _| ids.contains(p));
                m.wire = ids
                    .iter()
                    .filter_map(|p| link.wire_pane(*p).map(|w| (*p, w.0)))
                    .collect();
                m.exited = view
                    .facts
                    .iter()
                    .filter(|(_, f)| f.exited.is_some())
                    .map(|(p, _)| *p)
                    .collect();
                m.name = text::sanitize(&view.name, text::NAME_MAX);
                let before = m.focused();
                m.layout = Some(view.layout);
                // After a re-attach: the remembered pane again (12.3).
                if let Some(w) = m.remembered.take() {
                    match m.core_of(w) {
                        Some(p) if self.local_nav() => {
                            let tab = m.layout.as_ref().and_then(|l| l.tab_of(p));
                            if let Some(t) = tab {
                                m.local = Some((t, p));
                            }
                        }
                        _ => {}
                    }
                }
                if m.focused() != before {
                    self.view_gen.fetch_add(1, Ordering::AcqRel);
                }
                true
            }
            SessionUpdate::PaneAdded { pane, handle } => {
                let mut m = lock(&self.model);
                if m.focused() == Some(pane) {
                    self.view_gen.fetch_add(1, Ordering::AcqRel);
                }
                if let Some(w) = link.wire_pane(pane) {
                    m.wire.insert(pane, w.0);
                }
                m.panes.insert(pane, *handle);
                self.dirty.store(true, Ordering::Release);
                true
            }
            SessionUpdate::PaneGone { pane, .. } => {
                let mut m = lock(&self.model);
                if m.panes.remove(&pane).is_some() && m.focused() == Some(pane) {
                    self.view_gen.fetch_add(1, Ordering::AcqRel);
                }
                true
            }
            SessionUpdate::Size { cols, rows, .. } => {
                lock(&self.model).size = Some((cols, rows));
                true
            }
            SessionUpdate::ClipboardWrite { data, .. } => {
                // The policy is the input module's: `on_clipboard` fires
                // under Ask and Allow (only the shell can write the
                // platform clipboard; contract item 4), never under Never.
                if let Some(t) = self.owner() {
                    let _ = crate::input::clipboard_write(&t.inner, &data);
                }
                false
            }
            SessionUpdate::ClipboardRead { id, .. } => {
                // Reads are never answered with content (15.2 P4).
                crate::input::refuse_clipboard_read(link, id);
                false
            }
            SessionUpdate::Confirm(p) => {
                // Shown only on an admin device (5.5); others decline.
                if self.is_admin() {
                    lock(&self.prompts).insert(p.id);
                    self.events.on_prompt(PromptInfo {
                        id: p.id,
                        title: text::sanitize(&p.title, 256),
                        detail: text::sanitize(&p.detail, text::MESSAGE_MAX),
                        accept: text::sanitize(&p.accept, text::NAME_MAX),
                    });
                } else {
                    link.answer(ClientAnswer::Confirm {
                        id: p.id,
                        choice: ConfirmChoice::Decline,
                    });
                }
                false
            }
            SessionUpdate::Connection(c) => {
                // A reconnect's hello says what the host allows now (7.3;
                // a lowered role closes the device's connections).
                let changed = matches!(c, ConnectionState::Connected { .. })
                    && self.server_role_seen(link.server_role(), true);
                if matches!(c, ConnectionState::Connected { .. }) {
                    self.connector
                        .role_reported(&self.host, hello_role(link.server_role()));
                }
                self.connection(c);
                changed
            }
            SessionUpdate::Ended { .. } => {
                lock(&self.status).end = Some("the session ended".into());
                false
            }
            SessionUpdate::Detached { by_other } => {
                if by_other {
                    lock(&self.status).end = Some("detached by another client".into());
                }
                false
            }
            SessionUpdate::ChannelData { chan, bytes } => {
                let feeds = lock(&self.feeds);
                if let Some(f) = feeds.get(&chan.0) {
                    f.message(&bytes);
                } else if let Some(e) = lock(&self.early).get_mut(&chan.0) {
                    e.0.push(bytes);
                }
                false
            }
            SessionUpdate::ChannelClosed { chan, reason, .. } => {
                let reason = text::sanitize(&reason, text::MESSAGE_MAX);
                let mut feeds = lock(&self.feeds);
                if let Some(f) = feeds.remove(&chan.0) {
                    f.closed(&reason);
                } else if let Some(e) = lock(&self.early).get_mut(&chan.0) {
                    e.1 = Some(reason);
                }
                false
            }
            SessionUpdate::Meta { .. }
            | SessionUpdate::TrayPreview { .. }
            | SessionUpdate::IntentResult { .. }
            | SessionUpdate::Notify(_)
            | SessionUpdate::Event(_)
            | SessionUpdate::Sessions(_)
            | SessionUpdate::Roster(_)
            // A phone does not offer the control calls: no list comes.
            | SessionUpdate::Controls(_)
            | SessionUpdate::ControlKicked { .. }
            // A phone never asks for a tab to leave its session.
            | SessionUpdate::TabBroken { .. }
            // Nor for a move, a raise or the machine's figures; a session
            // brought into another ends with its own `Ended`.
            | SessionUpdate::MovedIn { .. }
            | SessionUpdate::Merged { .. }
            | SessionUpdate::RaiseAsked { .. }
            | SessionUpdate::HostStats(_)
            | SessionUpdate::ChannelOpened(_) => false,
        }
    }

    /// Whether navigation is local (an independent or read-only view).
    pub(crate) fn local_nav(&self) -> bool {
        self.is_read_only() || !self.follow.load(Ordering::Acquire)
    }

    fn connection(&self, c: ConnectionState) {
        let s = match c {
            ConnectionState::Connecting | ConnectionState::Prompting => ConnState::Connecting,
            ConnectionState::Connected { .. } => {
                lock(&self.status).attempt = 0;
                ConnState::Live {
                    route: self.dial.kind(),
                }
            }
            ConnectionState::Reconnecting {
                next_attempt_ms, ..
            } => {
                if self.dial.paused() {
                    ConnState::Paused
                } else {
                    let mut st = lock(&self.status);
                    st.attempt = st.attempt.saturating_add(1);
                    ConnState::Reconnecting {
                        attempt: st.attempt,
                        next_in_ms: next_attempt_ms,
                    }
                }
            }
            ConnectionState::Closed(why) => {
                // A reconnect refused `Forbidden`: the host no longer knows
                // this device's key (revoked or expired; supporter-services
                // 7.3). Final for the host, not only for this link.
                let revoked = lock(&self.link)
                    .as_ref()
                    .is_some_and(|l| l.refused() == Some(RefuseReason::Forbidden));
                let mut st = lock(&self.status);
                if st.user_detached || st.grace_detached {
                    // Our own detach: already `Detached`.
                    return;
                }
                let reason = if revoked {
                    super::dial::REVOKED.to_owned()
                } else {
                    lock(&self.notice_closed)
                        .take()
                        .or_else(|| st.end.take())
                        .unwrap_or_else(|| text::sanitize(&why, text::MESSAGE_MAX))
                };
                st.ended = true;
                drop(st);
                lock(&self.link).take();
                if revoked {
                    self.connector.revoked(&self.host);
                }
                for (_, f) in lock(&self.feeds).drain() {
                    f.closed("the session link closed");
                }
                self.set_state(ConnState::Ended {
                    reason: reason.clone(),
                });
                self.events.on_ended(reason);
                self.stop_pump();
                return;
            }
        };
        self.set_state(s);
    }

    /// Bells and title changes of the pane on screen; the cursor's
    /// rectangle for the IME (5.5, 14).
    fn pane_events(&self) {
        let mut bell = false;
        let mut title = None;
        let mut cursor = None;
        {
            let mut m = lock(&self.model);
            let focused = m.focused();
            for (id, p) in &m.panes {
                while let Some(e) = p.try_event() {
                    if Some(*id) == focused
                        && let PaneEvent::Engine(crabitty_vt_core::Event::Bell) = e
                    {
                        bell = true;
                    }
                }
            }
            if let Some(p) = focused.and_then(|f| m.panes.get(&f)) {
                let t = p.lock();
                let tt = text::sanitize(t.title(), 256);
                let c = t.cursor();
                drop(t);
                let g = m.geometry;
                if m.told_title.as_ref() != Some(&tt) {
                    m.told_title = Some(tt.clone());
                    title = Some(tt);
                }
                if let Some(g) = g {
                    let [x, y, w, h] = g.cell_rect(c.col, c.row);
                    if m.told_cursor != Some((x, y, w, h)) {
                        m.told_cursor = Some((x, y, w, h));
                        #[allow(clippy::cast_precision_loss)] // pixels
                        let r = Rect {
                            x: x as f32,
                            y: y as f32,
                            w: w as f32,
                            h: h as f32,
                        };
                        cursor = Some(r);
                    }
                }
            }
        }
        if bell {
            self.events.on_bell();
        }
        if let Some(t) = title {
            self.events.on_title(t);
            self.tell_layout();
        }
        if let Some(c) = cursor {
            self.events.on_cursor(c);
        }
    }

    /// Tells the shell the layout when it changed.
    pub(crate) fn tell_layout(&self) {
        let s = {
            let mut m = lock(&self.model);
            let s = m.summary(self.role());
            if m.told_layout.as_ref() == Some(&s) {
                return;
            }
            m.told_layout = Some(s.clone());
            s
        };
        self.dirty.store(true, Ordering::Release);
        self.events.on_layout(s);
        // The pane on screen may have changed (5.9).
        if let Some(c) = self.ctx.upgrade() {
            super::report_view(&c);
        }
    }

    /// The effective role (5.5, 7.3): read-only when asked for, else what
    /// the daemon gave this device on the current connection (the host is
    /// authoritative: it may have raised or lowered the role since the
    /// pairing), and before any hello the role the host last reported
    /// (`HostInfo::role`).
    pub(crate) fn role(&self) -> DeviceRole {
        if self.read_only {
            return DeviceRole::ReadOnly;
        }
        lock(&self.server_role).unwrap_or(self.info.role)
    }

    /// Input, intents and channel writes are refused locally.
    pub(crate) fn is_read_only(&self) -> bool {
        self.role() == DeviceRole::ReadOnly
    }

    /// Prompts and agent approvals are this device's to answer.
    pub(crate) fn is_admin(&self) -> bool {
        self.role() == DeviceRole::Admin
    }

    /// A connection's hello gave this device `admin` and `ceiling`.
    /// `resumed`: the link reconnected and resumed this attachment, which
    /// the daemon keeps at the lower of its old role and the new ceiling
    /// (a resume never raises a role), so read-only stays until a fresh
    /// attach; otherwise the hello holds (the admin flag is the
    /// connection's, so a resumed read-write attachment follows it).
    /// Before the device is proven paired on a connection, a hello can
    /// only lower what is shown here (a host that does not know the key
    /// says read-only) and nothing is recorded. Returns whether the effective role changed (the layout
    /// says so; agents channels over the link follow).
    pub(crate) fn server_role_seen(&self, server: (bool, Role), resumed: bool) -> bool {
        let now = hello_role(server);
        let before = self.role();
        {
            let mut r = lock(&self.server_role);
            *r = Some(match *r {
                Some(DeviceRole::ReadOnly) if resumed => DeviceRole::ReadOnly,
                _ => now,
            });
        }
        let after = self.role();
        if after == before {
            return false;
        }
        if after != DeviceRole::Admin {
            // Prompts shown are no longer this device's to answer.
            lock(&self.prompts).clear();
        }
        for f in lock(&self.feeds).values() {
            f.set_admin(after == DeviceRole::Admin);
        }
        true
    }

    /// The host refused this device as not paired: reported once, and
    /// the error the shell shows.
    fn revoked(&self) -> CoreError {
        self.connector.revoked(&self.host);
        super::dial::revoked_error()
    }

    /// The layout as the shell sees it.
    pub(crate) fn summary(&self) -> LayoutSummary {
        lock(&self.model).summary(self.role())
    }

    /// The panes this phone shows (12.3: `Visible` streams only those).
    pub(crate) fn send_presence(&self) {
        let Some(link) = self.link() else { return };
        let visible: Vec<CorePaneId> = lock(&self.model).focused().into_iter().collect();
        let p = Presence {
            focused: true,
            idle_ms: 0,
            visible_panes: visible,
            tray_expanded: false,
        };
        let mut last = lock(&self.presence);
        if last.as_ref() != Some(&p) {
            link.presence(p.clone());
            *last = Some(p);
        }
    }

    /// The surface's grid changed: report it after the debounce.
    pub(crate) fn set_geometry(&self, g: GridGeometry) {
        lock(&self.model).geometry = Some(g);
        let want = (g.grid.cols, g.grid.rows, (g.cell_width, g.cell_height));
        *lock(&self.area) = Some((want, Instant::now()));
        self.poke();
    }

    fn report_area(&self) {
        let due = {
            let mut a = lock(&self.area);
            match *a {
                Some((want, since)) if since.elapsed() >= AREA_DEBOUNCE => {
                    *a = None;
                    Some(want)
                }
                _ => None,
            }
        };
        let Some(want) = due else { return };
        let mut r = lock(&self.reported);
        if *r == Some(want) {
            return;
        }
        *r = Some(want);
        drop(r);
        if let Some(l) = self.link() {
            l.report_area(want.0, want.1, want.2);
        }
    }

    /// The input module's geometry: the surface's, or a stand-in with the
    /// pane's size before a surface reported one.
    pub(crate) fn geometry_for(&self, m: &Model, pane: &Pane) -> GridGeometry {
        if let Some(g) = m.geometry {
            return g;
        }
        let size = pane.lock().size();
        let (cw, ch) = FALLBACK_CELL;
        GridGeometry {
            grid: size,
            cell_width: cw,
            cell_height: ch,
            origin: (0, 0),
            first: (0, 0),
            surface: crabitty_render::SurfaceSize {
                width: u32::from(size.cols) * u32::from(cw),
                height: u32::from(size.rows) * u32::from(ch),
                scale: crabitty_text::Scale(1.0),
            },
        }
    }

    // ------------------------------------------------------- navigation

    /// Focuses `wire` (a pane id as the shell sees it).
    pub(crate) fn focus(&self, wire: u64) {
        let (core, tab) = {
            let m = lock(&self.model);
            let Some(p) = m.core_of(wire) else { return };
            (p, m.layout.as_ref().and_then(|l| l.tab_of(p)))
        };
        if self.local_nav() {
            if let Some(t) = tab {
                self.navigate_local(t, core);
            }
        } else if let Some(l) = self.link() {
            l.send_intent(Intent::FocusPane {
                pane: crabitty_session_proto::ids::PaneId(core.0),
            });
        }
    }

    fn navigate_local(&self, tab: CoreTabId, pane: CorePaneId) {
        {
            let mut m = lock(&self.model);
            if m.local == Some((tab, pane)) {
                return;
            }
            m.local = Some((tab, pane));
        }
        self.view_gen.fetch_add(1, Ordering::AcqRel);
        if !self.is_read_only()
            && let Some(l) = self.link()
        {
            l.independent_focus(tab, pane);
        }
        self.tell_layout();
        self.send_presence();
    }

    /// The next or previous pane of the tab on screen.
    pub(crate) fn next_pane(&self, forward: bool) {
        if self.local_nav() {
            let target = {
                let m = lock(&self.model);
                let (Some(l), Some(f)) = (m.layout.as_ref(), m.focused()) else {
                    return;
                };
                let Some(tab) = l.tab_of(f) else { return };
                let Some(panes) = l.tab(tab).map(|t| t.tree().panes()) else {
                    return;
                };
                let n = panes.len();
                let i = panes.iter().position(|p| *p == f).unwrap_or(0);
                let j = if forward {
                    (i + 1) % n
                } else {
                    (i + n - 1) % n
                };
                (tab, panes[j])
            };
            self.navigate_local(target.0, target.1);
        } else if let Some(l) = self.link() {
            l.send_intent(Intent::CyclePane { forward });
        }
    }

    /// Selects tab `index`.
    pub(crate) fn select_tab(&self, index: u32) {
        let target = {
            let m = lock(&self.model);
            let Some(l) = m.layout.as_ref() else { return };
            let Some(t) = l.tabs().get(index as usize) else {
                return;
            };
            (t.id(), t.tree().focused())
        };
        if self.local_nav() {
            self.navigate_local(target.0, target.1);
        } else if let Some(l) = self.link() {
            l.send_intent(Intent::GotoTab {
                tab: crabitty_session_proto::ids::TabId(target.0.0),
            });
        }
    }

    /// Follow the session's tab and focus, or navigate on its own (5.5).
    pub(crate) fn set_follow(&self, follow: bool) {
        if self.follow.swap(follow, Ordering::AcqRel) == follow {
            return;
        }
        if follow {
            lock(&self.model).local = None;
            self.view_gen.fetch_add(1, Ordering::AcqRel);
        }
        if let Some(l) = self.link() {
            l.set_view(if follow {
                ViewMode::Follow
            } else {
                ViewMode::Independent
            });
        }
        self.tell_layout();
        self.send_presence();
    }

    /// Answers a prompt shown with `on_prompt` (others are ignored).
    pub(crate) fn answer_prompt(&self, id: u64, accept: bool) {
        if !lock(&self.prompts).remove(&id) {
            return;
        }
        if let Some(l) = self.link() {
            l.answer(ClientAnswer::Confirm {
                id,
                choice: if accept {
                    ConfirmChoice::Accept
                } else {
                    ConfirmChoice::Decline
                },
            });
        }
    }
}
