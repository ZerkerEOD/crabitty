//! Sessions, attaching, the link wrapper and its notice sink, layout and
//! state events, prompts, the `FrameSource` implementation, background
//! grace and re-attach, roaming (MTERM; mobile spec 5.4, 5.5, 5.9, 7.5,
//! 12, 13).
//!
//! - [`sessions`] connects through the device agent (the host's route
//!   preference), says hello as a `Mobile` client and lists the sessions.
//! - [`attach`] builds an attachment: a `session_client` connection dialled
//!   through [`dial::MobileDialer`] (every reconnect goes through the
//!   device agent too, the route that worked last first), with the
//!   connection's notice sink wired to `DeviceAgent::on_notice` (7.3), and
//!   a per-attachment pump thread that turns the link's updates into
//!   `TerminalEvents` (12.1).
//! - The attachment is the surface's `FrameSource` (`render`), and
//!   `surface` holds `RenderSurface`'s bodies.
//! - Lifecycle (12.2, 12.3, 7.5): [`on_signal`] starts the background grace
//!   (Android 30 s, iOS 25 s), detaches when it runs out, re-attaches by
//!   itself on the foreground, drops every transport on a network change
//!   (reconnect at once, resume keeps the screen) and holds reconnects
//!   while there is no network.
//!
//! Contract with the shells (coordinator's decisions; each has a test):
//! 1. Re-attach after the background is the core's job: after the grace
//!    ran out, the next `on_foreground` re-attaches every grace-detached
//!    attachment by itself. `attach` is idempotent: an attach for a session
//!    that is already attached or attaching completes with that same
//!    `TerminalSession` (never a second connection; a grace-detached one
//!    starts its re-attach), and after a shell-side `detach()` a new
//!    `attach` works.
//! 2. `on_selection` (start and end points, view coordinates) is the input
//!    module's (MINPUT); `Attached::input` is built with the session's
//!    `TerminalEvents` (`SessionInput::new`), and the surface draws the
//!    input module's selection, scroll position, search highlights and
//!    preedit.
//! 3. Each lifecycle signal arrives once; a repeated network report of the
//!    same kind is tolerated (ignored).
//! 4. Every OSC 52 write goes to `input::clipboard_write`, which fires
//!    `on_clipboard` under the policies Ask and Allow (only the shell can
//!    write the platform clipboard); reads go to
//!    `input::refuse_clipboard_read`.
//!
//! Two seams are fixed for other packages (spec 11.5): [`with_focused`]
//! and [`FocusedPane`] (MINPUT), and [`Attached::input`].
//! `TerminalSession::open_agents` reaches the agents module through
//! `agents::open_over` (MAGENTS's seam) over [`LinkPipe`].

mod dial;
mod render;
mod session;
pub mod surface;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

use crabitty_core::Pane;
use crabitty_core::session::SessionLink;
use crabitty_render::GridGeometry;
use crabitty_session_client::Connection;
use crabitty_session_proto::ids::SessionId;

use self::dial::{AgentConnector, CONNECT_BUDGET, Connector, lock};
use self::session::{Inner, Start, client_error, hello, parse_session, session_hex, timing};
use crate::api::ctx::{Ctx, Signal};
use crate::api::rt::Completion;
use crate::api::{
    AgentsChannel, AgentsEvents, AttachOptions, AttachTarget, ConnState, CoreError, LastView,
    LayoutSummary, MobilePlatform, NetworkKind, RenderSurface, SessionSummary, TerminalEvents,
    TerminalSession,
};

/// The daemon plugin serving the agents channel (9) and its channel.
pub const AGENTS_PLUGIN: &str = "io.zerkersec.agents";
/// The agents channel's name.
pub const AGENTS_CHANNEL: &str = "agents";

/// The background grace on Android (5.9: 30 s after `onStop`).
pub const GRACE_ANDROID: Duration = Duration::from_secs(30);
/// The background grace on iOS (5.9: the background task window, at most
/// 25 s).
pub const GRACE_IOS: Duration = Duration::from_secs(25);
/// A background at least this long drops the transports on the foreground
/// (12.2: iOS suspends within seconds; no socket is assumed alive).
pub const STALE_AFTER: Duration = Duration::from_secs(5);
/// How often the lifecycle timer looks at the clock while a grace runs.
const TIMER_TICK: Duration = Duration::from_millis(50);

// ------------------------------------------------------------------ state

type AttachResult = Result<Arc<TerminalSession>, CoreError>;

/// An attach in progress: later attaches of the same session wait for it.
#[derive(Default)]
struct Pending {
    result: Mutex<Option<AttachResult>>,
    done: Condvar,
}

impl Pending {
    fn complete(&self, r: AttachResult) {
        *lock(&self.result) = Some(r);
        self.done.notify_all();
    }

    fn wait(&self, max: Duration) -> AttachResult {
        let deadline = Instant::now() + max;
        let mut g = lock(&self.result);
        loop {
            if let Some(r) = g.as_ref() {
                return r.clone();
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(CoreError::Unreachable {
                    detail: "the attach did not finish in time".into(),
                });
            }
            g = self
                .done
                .wait_timeout(g, deadline - now)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }
}

enum Slot {
    Pending(Arc<Pending>),
    Ready(Arc<TerminalSession>),
}

struct Entry {
    host: String,
    session: Option<SessionId>,
    slot: Slot,
}

#[derive(Default)]
struct Life {
    /// When the app went to the background (the core's clock).
    background_at: Option<Instant>,
    /// When the grace runs out.
    grace_until: Option<Instant>,
    /// The last network kind reported.
    network: Option<NetworkKind>,
    timer: bool,
    shutdown: bool,
}

/// The module's state in [`Ctx`] (MTERM's own type).
#[derive(Default)]
pub struct State {
    reg: Mutex<Vec<Entry>>,
    life: Mutex<Life>,
    life_cv: Condvar,
    /// Hosts whose id changed after a promoted rotation (old → new, 7.3):
    /// attachments made under the old id reconnect under the new one.
    rekeyed: Mutex<HashMap<String, String>>,
    /// The view last reported to the hosts module (`Signal::ViewChanged`).
    told_view: Mutex<Option<Option<LastView>>>,
    /// Host tests connect to a test daemon instead of through the device
    /// agent.
    #[cfg(test)]
    pub(crate) connector: Mutex<Option<Arc<dyn Connector>>>,
}

impl std::fmt::Debug for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("State")
            .field("attachments", &lock(&self.reg).len())
            .finish_non_exhaustive()
    }
}

impl State {
    fn live(&self) -> Vec<Arc<TerminalSession>> {
        lock(&self.reg)
            .iter()
            .filter_map(|e| match &e.slot {
                Slot::Ready(t) => Some(Arc::clone(t)),
                Slot::Pending(_) => None,
            })
            .collect()
    }

    fn remove(&self, inner: &Arc<Inner>) {
        lock(&self.reg).retain(|e| match &e.slot {
            Slot::Ready(t) => !Arc::ptr_eq(&t.inner.inner, inner),
            Slot::Pending(_) => true,
        });
    }

    /// Where the user is (5.9; the hosts module writes `last-view.json`
    /// from it): the most recent attachment that is not over, with the
    /// pane on screen as a wire pane id.
    #[must_use]
    pub fn current_view(&self) -> Option<LastView> {
        let live = self.live();
        let t = live.iter().rev().find(|t| {
            let st = lock(&t.inner.inner.status);
            !st.user_detached && !st.ended
        })?;
        let i = &t.inner.inner;
        let session = (*lock(&i.session))?;
        let m = lock(&i.model);
        let pane = m
            .focused()
            .and_then(|p| m.wire.get(&p).copied())
            .or(m.remembered);
        Some(LastView {
            host: i.host.clone(),
            session: session_hex(session),
            pane,
        })
    }
}

impl State {
    /// The current id of `host` (itself unless a rotation re-keyed it).
    pub(crate) fn current_id(&self, host: &str) -> String {
        lock(&self.rekeyed)
            .get(host)
            .cloned()
            .unwrap_or_else(|| host.to_owned())
    }
}

/// Tells the hosts module what is on screen when it changed
/// (`Signal::ViewChanged`: `last-view.json` and the host's last session and
/// pane, 5.9, 6.3). Called with no lock of this module held.
pub(crate) fn report_view(ctx: &Arc<Ctx>) {
    let view = ctx.term.current_view();
    {
        let mut told = lock(&ctx.term.told_view);
        if told.as_ref() == Some(&view) {
            return;
        }
        *told = Some(view.clone());
    }
    ctx.broadcast(&Signal::ViewChanged { view, scroll: None });
}

fn connector(ctx: &Arc<Ctx>) -> Arc<dyn Connector> {
    #[cfg(test)]
    if let Some(c) = lock(&ctx.term.connector).clone() {
        return c;
    }
    Arc::new(AgentConnector {
        ctx: Arc::downgrade(ctx),
    })
}

// --------------------------------------------------------------- attached

/// One attachment (`TerminalSession`'s inner value). `Send + Sync`.
#[derive(Debug)]
pub struct Attached {
    /// The input module's per-session state (MINPUT's type; MTERM keeps
    /// this field).
    pub input: crate::input::SessionInput,
    inner: Arc<Inner>,
}

#[allow(dead_code)] // seams for the input module (MINPUT)
impl Attached {
    /// The attachment as the surface's frame source (`testing::draw_soft`).
    #[cfg(feature = "testing")]
    pub(crate) fn frame_source(&self) -> Arc<dyn crabitty_mobile_surface::FrameSource> {
        self.inner.clone()
    }

    /// The session's events (the input module's `on_selection`,
    /// `on_cursor`; contract item 2).
    pub(crate) fn events(&self) -> &Arc<dyn TerminalEvents> {
        &self.inner.events
    }

    /// Draw again (selection, search or scroll changed).
    pub(crate) fn mark_dirty(&self) {
        self.inner.dirty.store(true, Ordering::Release);
    }

    /// The attachment is read-only (5.5).
    pub(crate) fn read_only(&self) -> bool {
        self.inner.is_read_only()
    }
}

/// What the input module may use of the focused pane (11.5). The pane's
/// terminal is not locked while the input module runs: it locks through
/// `pane.lock()` itself.
pub struct FocusedPane<'a> {
    /// The pane (engine, selection, search).
    pub pane: &'a Pane,
    /// Its id in this process (for `SessionLink::want_history`).
    #[allow(dead_code)] // the input module's history follow-up reads it
    pub pane_id: crabitty_core::layout::PaneId,
    /// The surface's grid geometry (points to cells).
    pub geometry: GridGeometry,
    /// The attachment is read-only (input refused locally, 5.5).
    pub read_only: bool,
    /// The session link (input, intents, paste to the daemon).
    #[allow(dead_code)] // the input module writes through the pane today
    pub link: &'a dyn SessionLink,
}

/// Runs `f` with the focused pane; `None` when there is none (detached,
/// ended, no pane yet). `f` runs under the attachment's model lock (not
/// the pane's terminal lock): it must not call back into this
/// attachment's term functions. The surface draws again afterwards (a
/// selection, scroll or search may have changed the view).
pub fn with_focused<R>(s: &Attached, f: impl FnOnce(&FocusedPane<'_>) -> R) -> Option<R> {
    let link = s.inner.link()?;
    let r = {
        let m = lock(&s.inner.model);
        let pane_id = m.focused()?;
        let pane = m.panes.get(&pane_id)?;
        let fp = FocusedPane {
            pane,
            pane_id,
            geometry: s.inner.geometry_for(&m, pane),
            read_only: s.inner.is_read_only(),
            link: &*link,
        };
        f(&fp)
    };
    s.inner.dirty.store(true, Ordering::Release);
    Some(r)
}

// -------------------------------------------------------------- lifecycle

/// Every [`Signal`] (12.2: grace and detach in the background, 7.5:
/// reconnect on a network change, `HostForgotten`: close its links).
pub fn on_signal(ctx: &Arc<Ctx>, s: &Signal) {
    match s {
        Signal::Background => background(ctx),
        Signal::Foreground => foreground(ctx),
        Signal::NetworkChanged(kind) => network(ctx, kind),
        Signal::Shutdown => {
            {
                let mut l = lock(&ctx.term.life);
                l.shutdown = true;
                l.grace_until = None;
            }
            ctx.term.life_cv.notify_all();
            let all: Vec<_> = std::mem::take(&mut *lock(&ctx.term.reg));
            for e in all {
                match e.slot {
                    Slot::Ready(t) => t.inner.inner.detach(false),
                    Slot::Pending(p) => {
                        p.complete(Err(CoreError::internal("the core is shutting down")))
                    }
                }
            }
        }
        Signal::HostForgotten { host } => {
            let id = host.clone();
            end_where(ctx, |i| ctx.term.current_id(&i.host) == id);
        }
        Signal::EverythingForgotten => end_where(ctx, |_| true),
        Signal::HostRekeyed { old, new } => {
            let mut r = lock(&ctx.term.rekeyed);
            for v in r.values_mut() {
                if v == old {
                    v.clone_from(new);
                }
            }
            r.insert(old.clone(), new.clone());
        }
        Signal::MemoryWarning
        | Signal::HostPaired { .. }
        | Signal::NotifyEpoch { .. }
        | Signal::HostConnected { .. }
        | Signal::ViewChanged { .. }
        | Signal::KeyChanged { .. }
        // Each attachment of the host ends by itself on its refusal.
        | Signal::HostRevoked { .. }
        | Signal::SettingsChanged => {}
    }
}

/// Ends the attachments `pred` picks (a forgotten host: its links close).
fn end_where(ctx: &Arc<Ctx>, pred: impl Fn(&Inner) -> bool) {
    for t in ctx.term.live() {
        let i = &t.inner.inner;
        if pred(i) {
            i.detach(false);
            ctx.term.remove(i);
            i.events.on_ended("the host was forgotten".into());
        }
    }
}

fn grace(ctx: &Ctx) -> Duration {
    match ctx.config.platform {
        MobilePlatform::Android => GRACE_ANDROID,
        MobilePlatform::Ios => GRACE_IOS,
    }
}

fn background(ctx: &Arc<Ctx>) {
    let now = ctx.clock.now();
    let start = {
        let mut l = lock(&ctx.term.life);
        l.background_at = Some(now);
        l.grace_until = Some(now + grace(ctx));
        !std::mem::replace(&mut l.timer, true)
    };
    ctx.term.life_cv.notify_all();
    if start {
        let weak = Arc::downgrade(ctx);
        let spawned = std::thread::Builder::new()
            .name("term-grace".into())
            .spawn(move || grace_timer(&weak));
        if spawned.is_err() {
            lock(&ctx.term.life).timer = false;
        }
    }
}

/// Waits for the grace to run out (by the core's clock, so tests can move
/// it), then detaches every attachment (12.2).
fn grace_timer(weak: &Weak<Ctx>) {
    loop {
        let Some(ctx) = weak.upgrade() else { return };
        let due = {
            let l = lock(&ctx.term.life);
            if l.shutdown {
                return;
            }
            let until = l.grace_until;
            match until {
                Some(t) if ctx.clock.now() >= t => true,
                Some(_) => {
                    let _ = ctx
                        .term
                        .life_cv
                        .wait_timeout(l, TIMER_TICK)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    false
                }
                None => {
                    let _ = ctx
                        .term
                        .life_cv
                        .wait_timeout(l, Duration::from_secs(1))
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    false
                }
            }
        };
        if due {
            lock(&ctx.term.life).grace_until = None;
            for t in ctx.term.live() {
                t.inner.inner.detach(true);
            }
        }
    }
}

fn foreground(ctx: &Arc<Ctx>) {
    let since = {
        let mut l = lock(&ctx.term.life);
        l.grace_until = None;
        l.background_at.take()
    };
    let away = since.map(|t| ctx.clock.now().saturating_duration_since(t));
    ctx.term.life_cv.notify_all();
    for t in ctx.term.live() {
        let i = &t.inner.inner;
        let (grace_detached, connected_at) = {
            let st = lock(&i.status);
            (st.grace_detached, st.connected_at)
        };
        if grace_detached {
            reattach(ctx, i);
        } else if away.is_some_and(|d| d >= STALE_AFTER)
            // A link attached during the background is fresh.
            && connected_at.zip(since).is_none_or(|(c, b)| c <= b)
        {
            // 12.2: no socket is assumed alive; a dropped transport
            // reconnects at once and resumes.
            i.dial.kick();
        }
    }
}

/// Re-attaches a grace-detached attachment on the pool (12.3).
fn reattach(ctx: &Arc<Ctx>, i: &Arc<Inner>) {
    let session = {
        let mut st = lock(&i.status);
        if !st.grace_detached || st.reattaching || st.user_detached {
            return;
        }
        st.reattaching = true;
        *lock(&i.session)
    };
    let Some(session) = session else {
        lock(&i.status).reattaching = false;
        return;
    };
    i.set_state(ConnState::Connecting);
    let i2 = Arc::clone(i);
    let spawned = ctx.pool.spawn(move || {
        let r = i2.connect(Some(session), None, false);
        lock(&i2.status).reattaching = false;
        if r.is_err() {
            // Stays grace-detached: the next foreground or `attach` tries
            // again.
            i2.set_state(ConnState::Detached);
        }
    });
    if spawned.is_err() {
        lock(&i.status).reattaching = false;
    }
}

fn network(ctx: &Arc<Ctx>, kind: &NetworkKind) {
    let (was, same) = {
        let mut l = lock(&ctx.term.life);
        let was = l.network.replace(*kind);
        let same = was.as_ref() == Some(kind);
        (was, same)
    };
    // A repeated report of the same kind changes nothing (contract 3).
    if same {
        return;
    }
    let none = *kind == NetworkKind::None;
    for t in ctx.term.live() {
        let i = &t.inner.inner;
        i.dial.set_paused(none);
        if none {
            if matches!(
                i.state(),
                ConnState::Live { .. } | ConnState::Reconnecting { .. }
            ) {
                i.set_state(ConnState::Paused);
            }
        } else if was == Some(NetworkKind::None) && i.state() == ConnState::Paused {
            // The waiting reconnect runs now.
            i.set_state(ConnState::Connecting);
        }
        // The old socket is bound to the previous interface (7.5).
        i.dial.kick();
    }
}

// ------------------------------------------------------------ the module

/// See `MobileCore::sessions`.
pub fn sessions(ctx: &Arc<Ctx>, host: String) -> Completion<Vec<SessionSummary>> {
    let c = connector(ctx);
    ctx.pool.run(move || {
        let info = c.host_info(&host)?;
        let d = c.connect(&host, info.pref, None, Instant::now() + CONNECT_BUDGET)?;
        let mut conn = Connection::open_with(d.transport, hello(&info), timing())
            .map_err(|e| client_error(&e))?;
        // 18.4: this connection's notices too (an epoch or a rotation the
        // daemon announces on it is handled and acknowledged here).
        let notice = d.notice;
        conn.set_notice_sink(crate::conn::HostSink::new(
            host.clone(),
            Box::new(move || notice.clone()),
            dial::report(Arc::clone(&c)),
            None,
        ));
        let list = match conn.list(true) {
            Ok(l) => l,
            // No paired device is refused `ListSessions`: this one is not
            // (or no longer) paired with the host.
            Err(crabitty_session_client::ClientError::Daemon {
                code: crabitty_session_proto::msg::ErrorCode::Forbidden,
                ..
            }) => {
                c.revoked(&host);
                return Err(dial::revoked_error());
            }
            Err(e) => return Err(client_error(&e)),
        };
        // 7.3: what the host allows this device now (a paired device: it
        // answered `ListSessions`).
        let server = conn.server();
        c.role_reported(
            &host,
            crate::conn::hello_role(server.admin, server.role_ceiling),
        );
        // 7.4: the ticket is renewed after each connection when due.
        if c.renew_ticket(&host, &mut conn) {
            c.revoked(&host);
            return Err(dial::revoked_error());
        }
        c.connected(&host);
        Ok(list
            .into_iter()
            .map(|s| SessionSummary {
                id: session_hex(s.id),
                name: s.name,
                tabs: s.tabs,
                panes: s.panes,
                cols: s.cols,
                rows: s.rows,
                clients: s.clients,
                created_ms: s.created_ms,
                last_attached_ms: s.last_attached_ms,
                dormant: s.dormant,
                tmux: s.tmux,
            })
            .collect())
    })
}

/// See `MobileCore::attach`. Idempotent per session (contract item 1).
pub fn attach(
    ctx: &Arc<Ctx>,
    host: String,
    options: AttachOptions,
    events: Arc<dyn TerminalEvents>,
) -> Completion<Arc<TerminalSession>> {
    let target = match &options.target {
        AttachTarget::Existing { id } => match parse_session(id) {
            Ok(id) => Some(id),
            Err(e) => return Completion::err(e),
        },
        AttachTarget::New { .. } => None,
    };
    if let Err(e) = dial::key_id(&host) {
        return Completion::err(e);
    }
    let ctx2 = Arc::clone(ctx);
    ctx.pool
        .run(move || attach_now(&ctx2, host, target, &options, events))
}

/// How long a second attach of the same session waits for the first.
const ATTACH_WAIT: Duration = Duration::from_secs(90);

fn attach_now(
    ctx: &Arc<Ctx>,
    host: String,
    target: Option<SessionId>,
    options: &AttachOptions,
    events: Arc<dyn TerminalEvents>,
) -> AttachResult {
    let pending = Arc::new(Pending::default());
    if let Some(id) = target {
        let mut reg = lock(&ctx.term.reg);
        reg.retain(|e| match &e.slot {
            Slot::Ready(t) => {
                let st = lock(&t.inner.inner.status);
                !st.user_detached && !st.ended
            }
            Slot::Pending(_) => true,
        });
        let found = reg
            .iter()
            .find(|e| e.host == host && e.session == Some(id))
            .map(|e| match &e.slot {
                Slot::Ready(t) => Ok(Arc::clone(t)),
                Slot::Pending(p) => Err(Arc::clone(p)),
            });
        match found {
            Some(Ok(t)) => {
                drop(reg);
                reattach(ctx, &t.inner.inner);
                return Ok(t);
            }
            Some(Err(p)) => {
                drop(reg);
                return p.wait(ATTACH_WAIT);
            }
            None => reg.push(Entry {
                host: host.clone(),
                session: Some(id),
                slot: Slot::Pending(Arc::clone(&pending)),
            }),
        }
    }
    let r = attach_new(ctx, &host, target, options, events);
    {
        let mut reg = lock(&ctx.term.reg);
        reg.retain(|e| !matches!(&e.slot, Slot::Pending(p) if Arc::ptr_eq(p, &pending)));
        if let Ok(t) = &r {
            reg.push(Entry {
                host: host.clone(),
                session: *lock(&t.inner.inner.session),
                slot: Slot::Ready(Arc::clone(t)),
            });
        }
    }
    pending.complete(r.clone());
    if r.is_ok() {
        report_view(ctx);
    }
    r
}

fn attach_new(
    ctx: &Arc<Ctx>,
    host: &str,
    target: Option<SessionId>,
    options: &AttachOptions,
    events: Arc<dyn TerminalEvents>,
) -> AttachResult {
    let c = connector(ctx);
    let info = c.host_info(host)?;
    let inner = Inner::new(
        Arc::downgrade(ctx),
        c,
        events,
        Start {
            host: host.to_owned(),
            info,
            read_only: options.read_only,
            follow: options.follow,
        },
    )?;
    if lock(&ctx.term.life).network == Some(NetworkKind::None) {
        inner.dial.set_paused(true);
    }
    let name = match &options.target {
        AttachTarget::New { name } => name.clone(),
        AttachTarget::Existing { .. } => None,
    };
    if let Err(e) = inner.connect(target, name, options.detach_others) {
        inner.stop_pump();
        return Err(e);
    }
    // The input module's state with the session's callbacks and the
    // settings' OSC 52 policy.
    let input = crate::input::SessionInput::new(ctx, Arc::clone(&inner.events));
    let t = TerminalSession::new(Attached {
        input,
        inner: Arc::clone(&inner),
    });
    *lock(&inner.owner) = Arc::downgrade(&t);
    // Updates that arrived before the owner existed (an OSC 52 write).
    inner.poke();
    Ok(t)
}

/// See `TerminalSession::layout`.
pub fn layout(s: &Attached) -> LayoutSummary {
    s.inner.summary()
}

/// See `TerminalSession::state`.
pub fn state(s: &Attached) -> ConnState {
    s.inner.state()
}

/// See `TerminalSession::attach_surface`: the session draws on `surface`
/// (the renderer is created now, with the fonts of `CoreConfig`).
pub fn attach_surface(s: &Attached, surface: Arc<RenderSurface>) -> Result<(), CoreError> {
    let ctx = s
        .inner
        .ctx
        .upgrade()
        .ok_or_else(|| CoreError::internal("the core is shutting down"))?;
    let source: Arc<dyn crabitty_mobile_surface::FrameSource> = s.inner.clone();
    surface.inner.attach(source, &ctx.config.fonts_dir)?;
    s.inner.view_gen.fetch_add(1, Ordering::AcqRel);
    let old = lock(&s.inner.surface).replace(surface);
    if let Some(old) = old
        && let Some(new) = lock(&s.inner.surface).as_ref()
        && !Arc::ptr_eq(&old, new)
    {
        old.inner.clear_source();
    }
    Ok(())
}

/// See `TerminalSession::detach_surface`.
pub fn detach_surface(s: &Attached) {
    if let Some(old) = lock(&s.inner.surface).take() {
        old.inner.clear_source();
    }
}

/// See `TerminalSession::focus_pane` (a wire pane id, as in the layout).
pub fn focus_pane(s: &Attached, pane: u64) {
    s.inner.focus(pane);
}

/// See `TerminalSession::next_pane`.
pub fn next_pane(s: &Attached, forward: bool) {
    s.inner.next_pane(forward);
}

/// See `TerminalSession::select_tab`.
pub fn select_tab(s: &Attached, index: u32) {
    s.inner.select_tab(index);
}

/// See `TerminalSession::set_follow`.
pub fn set_follow(s: &Attached, follow: bool) {
    s.inner.set_follow(follow);
}

/// See `TerminalSession::answer_prompt`.
pub fn answer_prompt(s: &Attached, id: u64, accept: bool) {
    s.inner.answer_prompt(id, accept);
}

/// The agents channel over an attached session's link (MAGENTS's
/// `ChannelPipe`).
pub struct LinkPipe {
    inner: Weak<Inner>,
    chan: crabitty_core::session::ChannelId,
}

impl crate::agents::ChannelPipe for LinkPipe {
    fn send(&self, message: Vec<u8>) -> Result<(), CoreError> {
        let i = self.inner.upgrade().ok_or(CoreError::Unreachable {
            detail: "the session is gone".into(),
        })?;
        if i.is_read_only() {
            return Err(CoreError::ReadOnly);
        }
        let l = i.link().ok_or(CoreError::Unreachable {
            detail: "the session is not attached".into(),
        })?;
        l.channel_send(self.chan, message);
        Ok(())
    }

    fn close(&self) {
        if let Some(i) = self.inner.upgrade() {
            lock(&i.feeds).remove(&self.chan.0);
            if let Some(l) = i.link() {
                l.close_channel(self.chan);
            }
        }
    }
}

/// See `TerminalSession::open_agents`.
pub fn open_agents(
    s: &Attached,
    events: Arc<dyn AgentsEvents>,
) -> Result<Arc<AgentsChannel>, CoreError> {
    let i = &s.inner;
    let link = i.link().ok_or(CoreError::Unreachable {
        detail: "the session is not attached".into(),
    })?;
    let chan = link
        .open_channel(AGENTS_PLUGIN, AGENTS_CHANNEL)
        .map_err(|m| CoreError::Refused { detail: m })?;
    // Messages that arrive before the feed exists wait for it.
    lock(&i.early).insert(chan.0, (Vec::new(), None));
    let pipe = Arc::new(LinkPipe {
        inner: Arc::downgrade(i),
        chan,
    });
    match crate::agents::open_over(pipe, i.is_admin(), events) {
        Ok((ch, feed)) => {
            let mut feeds = lock(&i.feeds);
            let early = lock(&i.early).remove(&chan.0);
            if let Some((msgs, closed)) = early {
                for m in msgs {
                    feed.message(&m);
                }
                if let Some(r) = closed {
                    feed.closed(&r);
                    return Ok(ch);
                }
            }
            feeds.insert(chan.0, feed);
            Ok(ch)
        }
        Err(e) => {
            lock(&i.early).remove(&chan.0);
            link.close_channel(chan);
            Err(e)
        }
    }
}

/// See `TerminalSession::detach` (idempotent; a new `attach` of the same
/// session afterwards makes a new attachment).
pub fn detach(s: &Attached) {
    s.inner.detach(false);
    if let Some(ctx) = s.inner.ctx.upgrade() {
        ctx.term.remove(&s.inner);
        report_view(&ctx);
    }
}

#[allow(dead_code)] // the registry's view for tests
pub(crate) fn attachments(ctx: &Ctx) -> usize {
    lock(&ctx.term.reg).len()
}
