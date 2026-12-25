//! Session windows against a scripted link (`docs/specs/remote-sessions.md`
//! 5.3 to 5.6, 10; WP-GUIB): the daemon's layout replaces the model, panes
//! arrive as mirrors, actions become intents, geometry is in cells with a
//! letterbox, closing detaches, and the connection shows as chip and
//! banners. Local windows are untouched (their own tests).

use std::sync::{Arc, Mutex};
use std::time::Instant;

use crabitty_config::{ActionRef, Config};
use crabitty_pty::ExitStatus;
use crabitty_render::{Renderer, SurfaceSize};
use crabitty_session_proto::intent::{Axis, Intent, IntentOutcome, Launch, SizePolicy};
use crabitty_text::{FontConfig, FontSystem, Hinting, Scale};

use super::TerminalWindow;
use crate::layout::{PaneId, TabId};
use crate::session::{
    ChannelId, ClientAnswer, ConnectionState, IntentId, LayoutView, Presence, Role,
    SessionInfoView, SessionLink, SessionUpdate, ViewMode,
};
use crate::session_layout::{Effect, IntentCtx, SessionLayout};
use crate::{
    ClipboardKind, ClipboardToken, ConfirmRequest, Host, Pane, PointerShape, PromptId, Waker,
};

pub(super) struct NoWake;

impl Waker for NoWake {
    fn wake(&self) {}
}

/// What the window did to its link.
#[derive(Default)]
pub(super) struct Script {
    updates: Vec<SessionUpdate>,
    pub(super) intents: Vec<(IntentId, Intent)>,
    areas: Vec<(u16, u16, (u16, u16))>,
    presence: Vec<Presence>,
    answers: Vec<ClientAnswer>,
    views: Vec<ViewMode>,
    pub(super) independent: Vec<(TabId, PaneId)>,
    history: Vec<(PaneId, u64)>,
    detached: bool,
    pub(super) info: Option<SessionInfoView>,
    /// The daemon said this connection is no admin.
    pub(super) no_admin: bool,
    /// Another account's session: that account's name.
    pub(super) guest_of: Option<String>,
    /// The programs the window asked the daemon to disconnect.
    pub(super) kicks: Vec<u64>,
    /// The tabs the window asked to leave the session (`BreakTab`).
    pub(super) breaks: Vec<TabId>,
    /// The name stem each of those asked for.
    pub(super) break_stems: Vec<String>,
    /// The session's id and time of making, as the link says them.
    pub(super) made: Option<crate::window_registry::SessionStamp>,
    /// The link cannot ask for a tab to leave (an older daemon).
    pub(super) no_break: bool,
    /// The folder the service tells for each pane (`folder_probe`).
    pub(super) folders: std::collections::BTreeMap<PaneId, String>,
    /// The process id the service tells for each pane (`pid_probe`).
    pub(super) pids: std::collections::BTreeMap<PaneId, u32>,
    /// How often each pane's process id was read.
    pub(super) pid_reads: std::collections::BTreeMap<PaneId, usize>,
    /// The command line the window had a pane started with.
    pub(super) started: std::collections::BTreeMap<PaneId, Vec<String>>,
    /// The panes the window asked to leave the session (`BreakPane`):
    /// the pane, the name and whether a taken name moves on.
    pub(super) pane_breaks: Vec<(PaneId, Option<String>, bool)>,
    /// The feature bits the daemon granted (`features`).
    pub(super) features: u64,
    /// The moves into another session the window asked for (`move_to`):
    /// into, what, select, confirmed.
    pub(super) moves_to: Vec<(
        crabitty_session_proto::ids::SessionId,
        crabitty_session_proto::move_in::MoveWhat,
        bool,
        bool,
    )>,
    /// `move_to` refuses so.
    pub(super) move_refused: Option<crate::session::CallRefused>,
    /// The daemon's id of the attached session (`daemon_session`).
    pub(super) daemon_session: Option<crabitty_session_proto::ids::SessionId>,
    /// The panes asked for as connections (`IntentSsh`), with their
    /// facts; their ids count with `intents`.
    pub(super) ssh: Vec<(
        IntentId,
        Intent,
        crabitty_session_proto::remote::RemoteSpawn,
    )>,
}

/// What the fake link adds to this process's ids to make the daemon's.
pub(super) const FAKE_WIRE: u64 = 1_000_000;

/// The fake link numbers its `move_to` calls from here (apart from the
/// other calls' numbers).
pub(super) const FAKE_MOVE_CALLS: u32 = 500;

#[derive(Clone, Default)]
pub(super) struct FakeLink(Arc<Mutex<Script>>);

impl FakeLink {
    pub(super) fn with<R>(&self, f: impl FnOnce(&mut Script) -> R) -> R {
        f(&mut self.0.lock().unwrap())
    }
    pub(super) fn push(&self, u: SessionUpdate) {
        self.with(|s| s.updates.push(u));
    }
    pub(super) fn intents(&self) -> Vec<Intent> {
        self.with(|s| s.intents.iter().map(|(_, i)| i.clone()).collect())
    }
    pub(super) fn last_id(&self) -> IntentId {
        self.with(|s| s.intents.last().unwrap().0)
    }
    pub(super) fn detached(&self) -> bool {
        self.with(|s| s.detached)
    }
}

pub(super) fn info(role: Role, view: ViewMode, state: ConnectionState) -> SessionInfoView {
    SessionInfoView {
        name: "work".into(),
        host: "box".into(),
        alias: None,
        role,
        view,
        state,
        tmux: false,
    }
}

impl SessionLink for FakeLink {
    fn info(&self) -> SessionInfoView {
        self.with(|s| s.info.clone()).unwrap_or_else(|| {
            info(
                Role::ReadWrite,
                ViewMode::Follow,
                ConnectionState::Connected { screen_mode: false },
            )
        })
    }
    fn send_intent(&self, i: Intent) -> IntentId {
        self.with(|s| {
            let id = IntentId(s.intents.len() as u64 + 1);
            s.intents.push((id, i));
            id
        })
    }
    fn take_updates(&self) -> Vec<SessionUpdate> {
        self.with(|s| std::mem::take(&mut s.updates))
    }
    fn report_area(&self, cols: u16, rows: u16, cell_px: (u16, u16)) {
        self.with(|s| s.areas.push((cols, rows, cell_px)));
    }
    fn presence(&self, p: Presence) {
        self.with(|s| s.presence.push(p));
    }
    fn answer(&self, a: ClientAnswer) {
        self.with(|s| s.answers.push(a));
    }
    fn set_view(&self, v: ViewMode) {
        self.with(|s| s.views.push(v));
    }
    fn open_channel(&self, _: &str, _: &str) -> Result<ChannelId, String> {
        Err("no channels".into())
    }
    fn channel_send(&self, _: ChannelId, _: Vec<u8>) {}
    fn detach(&self) {
        self.with(|s| s.detached = true);
    }
    fn want_history(&self, pane: PaneId, view_top_row: u64) {
        self.with(|s| s.history.push((pane, view_top_row)));
    }
    fn independent_focus(&self, tab: TabId, pane: PaneId) {
        self.with(|s| s.independent.push((tab, pane)));
    }
    fn admin(&self) -> bool {
        !self.with(|s| s.no_admin)
    }
    fn guest_of(&self) -> Option<String> {
        self.with(|s| s.guest_of.clone())
    }
    fn control_kick(&self, control: u64) -> bool {
        self.with(|s| s.kicks.push(control));
        true
    }
    fn break_tab(&self, tab: TabId, stem: &str) -> bool {
        self.with(|s| {
            if !s.no_break {
                s.breaks.push(tab);
                s.break_stems.push(stem.to_owned());
            }
            !s.no_break
        })
    }
    fn break_pane(
        &self,
        pane: PaneId,
        name: Option<&str>,
        free_name: bool,
    ) -> Result<u32, crate::session::CallRefused> {
        self.with(|s| {
            if s.no_break {
                return Err(crate::session::CallRefused::Unsupported);
            }
            s.pane_breaks
                .push((pane, name.map(str::to_owned), free_name));
            Ok(u32::try_from(s.pane_breaks.len()).unwrap_or(u32::MAX))
        })
    }
    fn made(&self) -> Option<crate::window_registry::SessionStamp> {
        self.with(|s| s.made)
    }
    fn folder_probe(&self, pane: PaneId) -> crate::window_registry::FolderProbe {
        let script = Arc::clone(&self.0);
        crate::window_registry::FolderProbe::new(move || {
            script
                .lock()
                .unwrap()
                .folders
                .get(&pane)
                .map(std::path::PathBuf::from)
        })
    }
    fn pid_probe(&self, pane: PaneId) -> crate::session::PidProbe {
        let script = Arc::clone(&self.0);
        crate::session::PidProbe::new(move || {
            let mut s = script.lock().unwrap();
            *s.pid_reads.entry(pane).or_default() += 1;
            s.pids.get(&pane).copied()
        })
    }
    fn started_with(&self, pane: PaneId) -> Option<Vec<String>> {
        self.with(|s| s.started.get(&pane).cloned())
    }
    fn features(&self) -> u64 {
        self.with(|s| s.features)
    }
    fn pane_moves(&self) -> bool {
        self.with(|s| s.features & crabitty_session_proto::features::PANE_MOVES != 0)
    }
    fn move_to(
        &self,
        into: crabitty_session_proto::ids::SessionId,
        what: crabitty_session_proto::move_in::MoveWhat,
        select: bool,
        confirmed: bool,
    ) -> Result<u32, crate::session::CallRefused> {
        self.with(|s| {
            if let Some(r) = s.move_refused {
                return Err(r);
            }
            s.moves_to.push((into, what, select, confirmed));
            Ok(FAKE_MOVE_CALLS + u32::try_from(s.moves_to.len()).unwrap_or(0))
        })
    }
    fn daemon_session(&self) -> Option<crabitty_session_proto::ids::SessionId> {
        self.with(|s| s.daemon_session)
    }
    /// The daemon's ids are this process's plus [`FAKE_WIRE`], so a test
    /// sees that the window asked for them.
    fn daemon_tab(&self, tab: TabId) -> Option<crabitty_session_proto::ids::TabId> {
        Some(crabitty_session_proto::ids::TabId(tab.0 + FAKE_WIRE))
    }
    fn daemon_pane(&self, pane: PaneId) -> Option<crabitty_session_proto::ids::PaneId> {
        Some(crabitty_session_proto::ids::PaneId(pane.0 + FAKE_WIRE))
    }
    fn send_intent_ssh(
        &self,
        i: Intent,
        remote: crabitty_session_proto::remote::RemoteSpawn,
    ) -> Option<IntentId> {
        self.with(|s| {
            if s.features & crabitty_session_proto::features::REMOTE_MARKS == 0 {
                return None;
            }
            let id = IntentId(s.intents.len() as u64 + 1);
            s.intents.push((id, i.clone()));
            s.ssh.push((id, i, remote));
            Some(id)
        })
    }
}

/// A host that records what the window asked of it.
#[derive(Default)]
pub(super) struct TestHost {
    pub(super) closed: bool,
    pub(super) confirms: Vec<(PromptId, ConfirmRequest)>,
    /// The shell has the three-way close question (`Host::ask_close`).
    /// Off by default: the window then closes as it did before the
    /// question existed.
    pub(super) close_dialog: bool,
    pub(super) asked: Vec<(PromptId, crate::ClosePrompt)>,
    /// The shell can close every window (`Host::quit`).
    pub(super) can_quit: bool,
    pub(super) quits: u32,
    pub(super) clipboard: Vec<(ClipboardKind, String)>,
    pub(super) reads: Vec<(ClipboardKind, ClipboardToken)>,
    pub(super) windows: Vec<crate::instance::WindowRequest>,
    /// The activation tokens the window was brought to the front with.
    pub(super) presented: Vec<Option<String>>,
    /// Times the window asked for the windows from last time.
    pub(super) restores: u32,
    /// The menus the window showed.
    pub(super) menus: Vec<Vec<crate::MenuItem>>,
    /// Desktop notifications shown.
    pub(super) notified: u32,
    /// Links opened, and files revealed.
    pub(super) opened: Vec<String>,
    pub(super) revealed: Vec<std::path::PathBuf>,
    /// The open close questions the window changed, in order.
    pub(super) close_updates: Vec<(PromptId, crate::ClosePrompt)>,
    /// The shell's dialogs cannot change while open: the window waits a
    /// moment for a list before it asks.
    pub(super) fixed_dialogs: bool,
    /// The wakes the window asked for, in order.
    pub(super) wakes: Vec<Instant>,
    /// The shell has the confirmation of Close all.
    pub(super) all_dialog: bool,
    pub(super) all_asked: Vec<(PromptId, crate::CloseAllPrompt)>,
    pub(super) all_updates: Vec<(PromptId, crate::CloseAllPrompt)>,
    /// The shell can close every window (`Host::close_all_windows`).
    pub(super) can_close_all: bool,
    pub(super) closed_all: u32,
}

impl TestHost {
    /// A shell that has the three-way close question.
    pub(super) fn asking() -> Self {
        Self {
            close_dialog: true,
            ..Self::default()
        }
    }
}

impl Host for TestHost {
    fn request_redraw(&mut self) {}
    fn schedule_wake(&mut self, at: Instant) {
        self.wakes.push(at);
    }
    fn set_title(&mut self, _: &str) {}
    fn bell(&mut self) {}
    fn set_clipboard(&mut self, k: ClipboardKind, t: String) {
        self.clipboard.push((k, t));
    }
    fn read_clipboard(&mut self, k: ClipboardKind, t: ClipboardToken) {
        self.reads.push((k, t));
    }
    fn ask_clipboard_read(&mut self, _: PromptId) {}
    fn set_pointer(&mut self, _: PointerShape) {}
    fn set_ime_cursor_area(&mut self, _: [u32; 4]) {}
    fn request_surface_size(&mut self, _: u32, _: u32) {}
    fn set_decorations(&mut self, _: bool) {}
    fn close(&mut self, _: Option<ExitStatus>) {
        self.closed = true;
    }
    fn confirm(&mut self, id: PromptId, r: &ConfirmRequest) -> bool {
        self.confirms.push((id, r.clone()));
        true
    }
    fn request_window(&mut self, r: crate::instance::WindowRequest) {
        self.windows.push(r);
    }
    fn present_window(&mut self, token: Option<&str>) {
        self.presented.push(token.map(str::to_owned));
    }
    fn restore_windows(&mut self) {
        self.restores += 1;
    }
    fn ask_close(&mut self, id: PromptId, p: &crate::ClosePrompt) -> bool {
        if self.close_dialog {
            self.asked.push((id, p.clone()));
        }
        self.close_dialog
    }
    fn update_close(&mut self, id: PromptId, p: &crate::ClosePrompt) {
        self.close_updates.push((id, p.clone()));
    }
    fn updates_open_dialogs(&self) -> bool {
        !self.fixed_dialogs
    }
    fn ask_close_all(&mut self, id: PromptId, p: &crate::CloseAllPrompt) -> bool {
        if self.all_dialog {
            self.all_asked.push((id, p.clone()));
        }
        self.all_dialog
    }
    fn update_close_all(&mut self, id: PromptId, p: &crate::CloseAllPrompt) {
        self.all_updates.push((id, p.clone()));
    }
    fn close_all_windows(&mut self) -> bool {
        if self.can_close_all {
            self.closed_all += 1;
        }
        self.can_close_all
    }
    fn quit(&mut self) -> bool {
        if self.can_quit {
            self.quits += 1;
        }
        self.can_quit
    }
    fn show_menu(&mut self, items: &[crate::MenuItem], _: f64, _: f64) {
        self.menus.push(items.to_vec());
    }
    fn notify(&mut self, _: &str, _: &str) {
        self.notified += 1;
    }
    fn open_uri(&mut self, uri: &str) {
        self.opened.push(uri.to_owned());
    }
    fn reveal_path(&mut self, path: &std::path::Path) {
        self.revealed.push(path.to_path_buf());
    }
}

const SURFACE: (u32, u32) = (1000, 700);

pub(super) fn window_with(config: Config, link: &FakeLink) -> (TerminalWindow, TestHost) {
    let fc = FontConfig {
        families: vec!["TestMono".into()],
        size_pt: 12.0,
        hinting: Hinting::None,
        ..FontConfig::default()
    };
    let fonts = FontSystem::new(
        &fc,
        Scale(1.0),
        Some(&crabitty_text::test_fonts::mono_record()),
    )
    .expect("test font loads");
    let surface = SurfaceSize {
        width: SURFACE.0,
        height: SURFACE.1,
        scale: Scale(1.0),
    };
    let pane = TerminalWindow::session_placeholder(&config, "Connecting", Arc::new(NoWake));
    let renderer = Renderer::new(fonts, crate::apply::render_options(&config), surface);
    let mut w = TerminalWindow::new(config, pane, renderer);
    w.disable_discovery();
    let mut host = TestHost::default();
    w.attach_session(&mut host, Box::new(link.clone()));
    (w, host)
}

/// A session window whose status pills show their words
/// (`tabs.status_pills = "words"`): the tests of this file read the pills'
/// words; the icon form has its own tests (`calm_tests`).
fn window(link: &FakeLink) -> (TerminalWindow, TestHost) {
    let mut c = Config::default();
    c.window.padding = 0;
    c.tabs.status_pills = crabitty_config::model::StatusPills::Words;
    window_with(c, link)
}

pub(super) fn ctx_apply(l: &mut SessionLayout, i: &Intent) -> Vec<Effect> {
    let running = |_: PaneId| None;
    let jobs = |_: PaneId| None;
    let ctx = IntentCtx {
        cols: 80,
        rows: 24,
        now_ms: 0,
        program_running: &running,
        jobs: &jobs,
    };
    l.apply(i, &ctx).expect("intent applies")
}

/// A session of one tab split in two (left `a`, right `b`, `b` focused).
pub(super) fn split_layout() -> (SessionLayout, PaneId, PaneId) {
    let (mut l, fx) = SessionLayout::start(
        Launch {
            profile: None,
            cwd: None,
            argv: None,
        },
        80,
        24,
    );
    let Effect::Spawn { pane: a, .. } = fx else {
        panic!("a spawn")
    };
    let fx = ctx_apply(
        &mut l,
        &Intent::Split {
            pane: crabitty_session_proto::ids::PaneId(a.0),
            axis: Axis::Horizontal,
            launch: Launch {
                profile: None,
                cwd: None,
                argv: None,
            },
        },
    );
    let b = fx
        .iter()
        .find_map(|e| match e {
            Effect::Spawn { pane, .. } => Some(*pane),
            _ => None,
        })
        .unwrap();
    (l, a, b)
}

pub(super) fn layout_update(l: SessionLayout, rev: u64) -> SessionUpdate {
    SessionUpdate::Layout(Box::new(LayoutView {
        name: "work".into(),
        layout: l,
        rev,
        facts: Vec::new(),
        daemon_now_ms: 0,
        received: Instant::now(),
    }))
}

fn mirror(text: &str) -> Pane {
    TerminalWindow::session_placeholder(&Config::default(), text, Arc::new(NoWake))
}

/// A window showing the split session at 80 × 24.
pub(super) fn attached() -> (TerminalWindow, TestHost, FakeLink, PaneId, PaneId) {
    let link = FakeLink::default();
    let (mut w, mut host) = window(&link);
    let (l, a, b) = split_layout();
    link.push(layout_update(l, 1));
    link.push(SessionUpdate::Size {
        cols: 80,
        rows: 24,
        policy: SizePolicy::Smallest,
    });
    w.on_wake(&mut host, Instant::now());
    (w, host, link, a, b)
}

fn run(w: &mut TerminalWindow, host: &mut TestHost, a: &str) {
    w.perform(host, &ActionRef::parse(a).unwrap()).unwrap();
}

#[test]
fn the_daemons_layout_replaces_the_model() {
    let (w, _, _, a, b) = attached();
    assert!(w.is_session());
    assert_eq!(w.tab_panes(w.active_tab()), vec![a, b]);
    assert_eq!(w.focused_pane(), b);
    // Every pane of the layout has a state (a placeholder until its
    // mirror arrives).
    assert!(w.pane_by_id(a).is_some() && w.pane_by_id(b).is_some());
    assert_eq!(w.session_size(), Some((80, 24)));
}

/// A forged mapping: the daemon's ids land in the window's own range (the
/// range its view tabs take ids from) for panes, tabs or both.
struct Forged {
    panes: u64,
    tabs: u64,
}

impl crate::session_layout::WireIds for Forged {
    fn pane(&mut self, w: u64) -> PaneId {
        PaneId(self.panes | w)
    }
    fn tab(&mut self, w: u64) -> TabId {
        TabId(self.tabs | w)
    }
    fn wire_pane(&self, p: PaneId) -> u64 {
        p.0 & !self.panes
    }
    fn wire_tab(&self, t: TabId) -> u64 {
        t.0 & !self.tabs
    }
}

/// A layout document of the split session whose ids are forged.
fn forged_update(panes: u64, tabs: u64, rev: u64) -> SessionUpdate {
    use crate::session_layout::IdentityIds;
    let (l, _, _) = split_layout();
    let facts = |p: PaneId| crabitty_session_proto::layout::PaneFacts {
        pane: crabitty_session_proto::ids::PaneId(p.0),
        instance: crabitty_session_proto::ids::Instance(0),
        profile: None,
        program: "forged".into(),
        integrated: false,
        exited: None,
        command_since_ms: None,
        program_running: None,
        monitor_activity: false,
        monitor_silence_s: 0,
    };
    let mut doc = l.to_doc(&IdentityIds, &facts);
    doc.name = "work".into();
    doc.cols = 80;
    doc.rows = 24;
    let mut ids = Forged { panes, tabs };
    let layout = SessionLayout::from_doc(&doc, &mut ids).expect("a valid document");
    let facts = doc
        .panes
        .iter()
        .map(|f| (PaneId(panes | f.pane.0), f.clone()))
        .collect();
    SessionUpdate::Layout(Box::new(LayoutView {
        name: "work".into(),
        layout,
        rev,
        facts,
        daemon_now_ms: 0,
        received: Instant::now(),
    }))
}

/// A session service cannot name a pane or a tab in the range the window
/// keeps for its own view tabs: such a layout is not applied, and the
/// window says so once.
#[test]
fn a_layout_naming_the_windows_own_ids_is_refused_once() {
    let (mut w, mut host, link, a, b) = attached();
    let high = crate::layout::RESERVE_IDS_MAX;
    let tab = w.active_tab();
    link.push(forged_update(high, 0, 2));
    w.on_wake(&mut host, Instant::now());
    assert_eq!(w.tab_panes(w.active_tab()), vec![a, b], "the layout stays");
    assert_eq!(w.active_tab(), tab);
    assert!(w.pane_ids().iter().all(|p| p.0 < high));
    assert!(w.panes.keys().all(|p| p.0 < high), "no pane state was made");
    assert_eq!(
        w.banner(),
        Some("This session sent a layout this window cannot show.")
    );
    // Once per link: a later forged document is refused quietly.
    w.banner = None;
    link.push(forged_update(0, high | (1 << 61), 3));
    w.on_wake(&mut host, Instant::now());
    assert_eq!(w.active_tab(), tab, "a forged tab id is refused too");
    assert_eq!(w.tab_panes(tab), vec![a, b]);
    assert_eq!(w.banner(), None);
    // A good document still applies.
    let (l, c, d) = split_layout();
    link.push(layout_update(l, 4));
    w.on_wake(&mut host, Instant::now());
    assert_eq!(w.tab_panes(w.active_tab()), vec![c, d]);
}

#[test]
fn panes_lay_out_in_cells_and_the_rest_is_letterboxed() {
    let (w, _, _, a, b) = attached();
    let g = w.renderer().geometry();
    let (cw, ch) = (u32::from(g.cell_width), u32::from(g.cell_height));
    let content = w.content_bounds();
    let l = w.layout();
    let ra = l.rect_of(a).unwrap();
    let rb = l.rect_of(b).unwrap();
    // Cell rectangles of the daemon's layout (5.3): a one-cell divider.
    assert_eq!(ra[0], content[0]);
    assert_eq!(ra[1], content[1]);
    assert_eq!(ra[2] % cw, 0);
    assert_eq!(ra[3], 24 * ch);
    assert_eq!(rb[0], ra[0] + ra[2] + cw, "one cell between the panes");
    assert_eq!(ra[2] / cw + 1 + rb[2] / cw, 80);
    // Each pane's grid is exactly its cell rectangle.
    let ga = w.pane_geometry(a).unwrap();
    assert_eq!(u32::from(ga.grid.cols) * cw, ra[2]);
    assert_eq!(u32::from(ga.grid.rows), 24);
    // The window is larger than 80 × 24 cells: right and bottom letterbox.
    let lb = w.session_letterbox();
    assert!(!lb.is_empty());
    let right = lb[0];
    assert_eq!(right[0], content[0] + 80 * cw);
    assert_eq!(right[0] + right[2], content[0] + content[2]);
    // The divider is drawn centred in its gap.
    assert_eq!(l.dividers.len(), 1);
    let d = l.dividers[0].1;
    assert!(d[0] >= ra[0] + ra[2] && d[0] + d[2] <= rb[0]);
}

#[test]
fn the_area_is_reported_in_cells_once_per_change() {
    let (mut w, _, link, _, _) = attached();
    w.sync_grid();
    w.sync_grid();
    let areas = link.with(|s| s.areas.clone());
    assert_eq!(areas.len(), 1, "{areas:?}");
    let g = w.renderer().geometry();
    let content = w.content_bounds();
    let (cols, rows, px) = areas[0];
    assert_eq!(u32::from(cols), content[2] / u32::from(g.cell_width));
    assert_eq!(u32::from(rows), content[3] / u32::from(g.cell_height));
    assert_eq!(px, (g.cell_width, g.cell_height));
    // The window never resizes a session pane's engine.
    let (cols0, rows0) = {
        let t = w.pane_by_id(w.focused_pane()).unwrap().lock();
        (t.size().cols, t.size().rows)
    };
    w.sync_grid();
    let t = w.pane_by_id(w.focused_pane()).unwrap().lock();
    assert_eq!((t.size().cols, t.size().rows), (cols0, rows0));
}

#[test]
fn a_mirror_replaces_the_placeholder() {
    let (mut w, mut host, link, _, b) = attached();
    link.push(SessionUpdate::PaneAdded {
        pane: b,
        handle: Box::new(mirror("from the daemon")),
    });
    w.on_wake(&mut host, Instant::now());
    let t = w.pane_by_id(b).unwrap().lock();
    let row = t.grid().active_row(0).map(|r| r.text()).unwrap_or_default();
    assert!(row.contains("from the daemon"), "{row:?}");
}

#[test]
fn layout_actions_become_intents_and_change_nothing_locally() {
    let (mut w, mut host, link, a, b) = attached();
    let tab = w.active_tab();
    run(&mut w, &mut host, "split_down");
    run(&mut w, &mut host, "toggle_zoom");
    run(&mut w, &mut host, "new_tab");
    run(&mut w, &mut host, "focus_pane:left");
    run(&mut w, &mut host, "resize_pane:right");
    run(&mut w, &mut host, "park_pane");
    let got = link.intents();
    let wp = |p: PaneId| crabitty_session_proto::ids::PaneId(p.0);
    let wt = crabitty_session_proto::ids::TabId(tab.0);
    assert!(matches!(&got[0], Intent::Split { pane, axis: Axis::Vertical, .. } if *pane == wp(b)));
    assert_eq!(got[1], Intent::ToggleZoom { tab: wt });
    assert!(matches!(&got[2], Intent::NewTab(_)));
    assert!(matches!(got[3], Intent::FocusDirection { .. }));
    assert!(matches!(got[4], Intent::ResizePane { .. }));
    assert!(matches!(got[5], Intent::Park { pane, .. } if pane == wp(b)));
    // Nothing changed until the daemon's next document.
    assert_eq!(w.tabs().len(), 1);
    assert_eq!(w.tab_panes(tab), vec![a, b]);
}

#[test]
fn a_close_the_daemon_wants_confirmed_is_asked_then_resent() {
    let (mut w, mut host, link, _, b) = attached();
    run(&mut w, &mut host, "close_pane");
    let wb = crabitty_session_proto::ids::PaneId(b.0);
    assert_eq!(
        link.intents(),
        vec![Intent::ClosePane {
            pane: wb,
            confirmed: false
        }]
    );
    link.push(SessionUpdate::IntentResult {
        id: link.last_id(),
        outcome: IntentOutcome::NeedsConfirm("vim is running".into()),
    });
    w.on_wake(&mut host, Instant::now());
    let (pid, req) = host.confirms.pop().expect("asked");
    assert!(req.detail.contains("vim is running"));
    w.answer_prompt(&mut host, pid, true);
    assert_eq!(
        link.intents().last(),
        Some(&Intent::ClosePane {
            pane: wb,
            confirmed: true
        })
    );
}

#[test]
fn closing_the_window_detaches_without_a_question() {
    let (mut w, mut host, link, _, _) = attached();
    assert!(w.close_requested(&mut host));
    assert!(link.with(|s| s.detached));
    assert!(host.confirms.is_empty());
    let link2 = FakeLink::default();
    let (mut w2, mut host2) = window(&link2);
    run(&mut w2, &mut host2, "close_window");
    assert!(host2.closed && link2.with(|s| s.detached));
}

/// A tab of a session window now leaves as a session of its own
/// (`auto_tests`); the only tab of a window does not move, as in an
/// ordinary window.
#[test]
fn the_only_tab_of_a_session_window_does_not_move_out() {
    let (mut w, mut host, link, _, _) = attached();
    let e = w
        .perform(
            &mut host,
            &ActionRef::parse("move_tab_to_new_window").unwrap(),
        )
        .unwrap_err();
    assert!(e.to_string().contains("the window has one tab"), "{e}");
    assert!(link.with(|s| s.breaks.is_empty()));
}

#[test]
fn read_only_windows_refuse_layout_actions() {
    let link = FakeLink::default();
    link.with(|s| {
        s.info = Some(info(
            Role::ReadOnly,
            ViewMode::Follow,
            ConnectionState::Connected { screen_mode: false },
        ));
    });
    let (mut w, mut host) = window(&link);
    let (l, _, _) = split_layout();
    link.push(layout_update(l, 1));
    w.on_wake(&mut host, Instant::now());
    assert!(
        w.perform(&mut host, &ActionRef::parse("split_right").unwrap())
            .is_err()
    );
    assert!(link.intents().is_empty());
    let chip = &w.chrome_model().status[0].text;
    assert!(chip.contains("read-only"), "{chip}");
}

#[test]
fn an_independent_view_navigates_locally() {
    let link = FakeLink::default();
    link.with(|s| {
        s.info = Some(info(
            Role::ReadWrite,
            ViewMode::Independent,
            ConnectionState::Connected { screen_mode: false },
        ));
    });
    let (mut w, mut host) = window(&link);
    let (l, a, b) = split_layout();
    link.push(layout_update(l.clone(), 1));
    w.on_wake(&mut host, Instant::now());
    run(&mut w, &mut host, "next_pane");
    assert!(link.intents().is_empty(), "navigation stays local");
    assert_eq!(w.focused_pane(), a);
    assert_eq!(
        link.with(|s| s.independent.clone()),
        vec![(w.active_tab(), a)]
    );
    // A later document (focus on `b` for the following clients) keeps the
    // window's own focus.
    link.push(layout_update(l, 2));
    w.on_wake(&mut host, Instant::now());
    assert_eq!(w.focused_pane(), a);
    let _ = b;
}

#[test]
fn the_chip_and_banners_follow_the_connection() {
    let (mut w, mut host, link, _, _) = attached();
    let chip = || w_chip(&w);
    fn w_chip(w: &TerminalWindow) -> String {
        w.chrome_model().status[0].text.clone()
    }
    assert!(chip().contains("work @ box"), "{}", chip());
    assert!(chip().contains("connected"));
    assert_eq!(w.banner(), None);
    let state = ConnectionState::Reconnecting {
        next_attempt_ms: 2500,
        unacked_input: 0,
    };
    link.with(|s| {
        s.info = Some(info(Role::ReadWrite, ViewMode::Follow, state.clone()));
    });
    link.push(SessionUpdate::Connection(state));
    w.on_wake(&mut host, Instant::now());
    assert!(w_chip(&w).contains("reconnecting 3 s"), "{}", w_chip(&w));
    assert!(w.banner().unwrap().contains("reconnecting"));
    let up = ConnectionState::Connected { screen_mode: false };
    link.with(|s| s.info = Some(info(Role::ReadWrite, ViewMode::Follow, up.clone())));
    link.push(SessionUpdate::Connection(up));
    w.on_wake(&mut host, Instant::now());
    assert_eq!(w.banner(), None, "the state banner goes when connected");
    link.push(SessionUpdate::Detached { by_other: true });
    w.on_wake(&mut host, Instant::now());
    assert!(w.banner().unwrap().contains("Detached by another client"));
    assert!(w_chip(&w).contains("detached"));
    // Once ended, layout actions send nothing.
    run(&mut w, &mut host, "toggle_zoom");
    assert!(link.intents().is_empty());
}

#[test]
fn a_session_that_ends_says_so() {
    let (mut w, mut host, link, _, _) = attached();
    link.push(SessionUpdate::Ended { code: Some(3) });
    w.on_wake(&mut host, Instant::now());
    assert!(w.banner().unwrap().contains("exit code 3"));
}

#[test]
fn clipboard_reads_are_always_asked_and_writes_follow_the_policy() {
    let (mut w, mut host, link, _, b) = attached();
    link.push(SessionUpdate::ClipboardRead {
        id: 7,
        pane: b,
        kind: crabitty_session_proto::msg::ClipboardKind::Clipboard,
    });
    w.on_wake(&mut host, Instant::now());
    let (pid, _) = host.confirms.pop().expect("a read is asked");
    w.answer_prompt(&mut host, pid, true);
    w.on_wake(&mut host, Instant::now());
    let (_, token) = host.reads.pop().expect("the clipboard is read");
    w.clipboard_text(token, Some("secret".into()));
    assert_eq!(
        link.with(|s| s.answers.clone()),
        vec![ClientAnswer::Clipboard {
            id: 7,
            data: Some(b"secret".to_vec())
        }]
    );
    // Refused: answered empty.
    link.push(SessionUpdate::ClipboardRead {
        id: 8,
        pane: b,
        kind: crabitty_session_proto::msg::ClipboardKind::Clipboard,
    });
    w.on_wake(&mut host, Instant::now());
    let (pid, _) = host.confirms.pop().unwrap();
    w.answer_prompt(&mut host, pid, false);
    assert_eq!(
        link.with(|s| s.answers.last().cloned()),
        Some(ClientAnswer::Clipboard { id: 8, data: None })
    );
    link.push(SessionUpdate::ClipboardWrite {
        pane: b,
        kind: crabitty_session_proto::msg::ClipboardKind::Clipboard,
        data: b"copied".to_vec(),
    });
    w.on_wake(&mut host, Instant::now());
    assert_eq!(
        host.clipboard,
        vec![(ClipboardKind::Clipboard, "copied".into())]
    );
    // The window says so: nobody at this keyboard asked for that copy.
    assert_eq!(w.toast(), Some("A program copied to the clipboard"));
}

/// `clipboard.osc52_write = "deny"` (threat model check 7): a session
/// pane's OSC 52 writes, which the daemon routes to this client, never
/// reach the clipboard, either selection; reads are still asked.
#[test]
fn osc52_write_deny_drops_session_pane_writes() {
    let link = FakeLink::default();
    let mut c = Config::default();
    c.window.padding = 0;
    c.clipboard.osc52_write = crabitty_config::model::Osc52Write::Deny;
    let (mut w, mut host) = window_with(c, &link);
    let (l, _, b) = split_layout();
    link.push(layout_update(l, 1));
    w.on_wake(&mut host, Instant::now());
    for kind in [
        crabitty_session_proto::msg::ClipboardKind::Clipboard,
        crabitty_session_proto::msg::ClipboardKind::Primary,
    ] {
        link.push(SessionUpdate::ClipboardWrite {
            pane: b,
            kind,
            data: b"planted".to_vec(),
        });
    }
    w.on_wake(&mut host, Instant::now());
    assert!(host.clipboard.is_empty(), "{:?}", host.clipboard);
    assert_eq!(w.toast(), None, "nothing was copied, nothing is said");
    link.push(SessionUpdate::ClipboardRead {
        id: 9,
        pane: b,
        kind: crabitty_session_proto::msg::ClipboardKind::Clipboard,
    });
    w.on_wake(&mut host, Instant::now());
    assert_eq!(host.confirms.len(), 1, "reads are still asked");
}

#[test]
fn a_pane_gone_from_the_layout_is_dropped() {
    let (mut w, mut host, link, a, b) = attached();
    let (l, c) = {
        let (mut l, fx) = SessionLayout::start(
            Launch {
                profile: None,
                cwd: None,
                argv: None,
            },
            80,
            24,
        );
        let tab = crabitty_session_proto::ids::TabId(l.tabs()[0].id().0);
        let _ = ctx_apply(&mut l, &Intent::Equalize { tab });
        let Effect::Spawn { pane, .. } = fx else {
            panic!()
        };
        (l, pane)
    };
    link.push(layout_update(l, 2));
    w.on_wake(&mut host, Instant::now());
    assert!(w.pane_by_id(a).is_none() && w.pane_by_id(b).is_none());
    assert!(w.pane_by_id(c).is_some());
    assert_eq!(w.focused_pane(), c);
}

#[test]
fn persistent_profiles_open_session_windows() {
    use crate::instance::{Birth, window_birth};
    let new_window = |c: &Config, profile| window_birth(c, &Birth::NewWindow { profile });
    let mut c = Config::default();
    c.sessiond.default_persistent = false;
    assert_eq!(new_window(&c, None), None);
    let p = crabitty_config::model::Profile {
        persistent: true,
        ..Default::default()
    };
    c.profile.insert("dev box".into(), p);
    let w = new_window(&c, Some("dev box")).unwrap();
    assert!(w.new && w.host.is_none() && !w.auto);
    assert_eq!(w.session.as_deref(), Some("dev-box-"));
    c.sessiond.default_persistent = true;
    let w = new_window(&c, None).unwrap();
    assert!(w.new && w.auto);
    assert_eq!(w.session.as_deref(), Some("session-"));
    // The person's profile wins over the default: not `auto`.
    assert!(!new_window(&c, Some("dev box")).unwrap().auto);
}

#[test]
fn a_tab_of_a_persistent_profile_opens_a_session_window() {
    use crate::Pane;
    let mut c = Config::default();
    let p = crabitty_config::model::Profile {
        persistent: true,
        ..Default::default()
    };
    c.profile.insert("keep".into(), p);
    let fc = FontConfig {
        families: vec!["TestMono".into()],
        size_pt: 12.0,
        hinting: Hinting::None,
        ..FontConfig::default()
    };
    let fonts = FontSystem::new(
        &fc,
        Scale(1.0),
        Some(&crabitty_text::test_fonts::mono_record()),
    )
    .unwrap();
    let surface = SurfaceSize {
        width: 800,
        height: 600,
        scale: Scale(1.0),
    };
    let pane = Pane::message(
        "",
        "test",
        crate::apply::engine_config(&c, crabitty_vt_core::Size::new(80, 24)),
        Arc::new(NoWake),
    );
    let renderer = Renderer::new(fonts, crate::apply::render_options(&c), surface);
    let mut w = TerminalWindow::new(c, pane, renderer);
    w.disable_discovery();
    let mut host = TestHost::default();
    run(&mut w, &mut host, "new_tab:keep");
    assert_eq!(w.tabs().len(), 1, "no local tab");
    let r = host.windows.pop().expect("a window is requested");
    assert_eq!(r.profile.as_deref(), Some("keep"));
    assert!(r.session.unwrap().new);
}

/// Records `command_started` (the GUI's call site in `events.rs`).
#[derive(Clone, Default)]
struct StartLog(Arc<Mutex<Vec<crate::plugins::CommandStart>>>);

impl crate::plugins::PluginBridge for StartLog {
    fn start(&mut self, _: crate::plugins::BridgeStart) -> Result<(), crate::plugins::BridgeError> {
        Ok(())
    }
    fn contributions(&self) -> Arc<crate::plugins::Contributions> {
        Arc::new(crate::plugins::Contributions::default())
    }
    fn run_action(
        &mut self,
        _: &ActionRef,
        _: crate::plugins::Invocation,
    ) -> Result<(), crate::action::ActionError> {
        Ok(())
    }
    fn ui_event(&mut self, _: &str, _: crate::plugins::UiEvent) {}
    fn core_event(&mut self, _: crate::plugins::CoreEvent) {}
    fn set_enabled(&mut self, _: &str, _: bool) {}
    fn take_requests(&mut self) -> Vec<crate::plugins::PluginRequest> {
        Vec::new()
    }
    fn shutdown(&mut self) {}
    fn command_started(&mut self, start: crate::plugins::CommandStart) {
        self.0.lock().unwrap().push(start);
    }
}

#[test]
fn an_output_start_mark_tells_the_plugins_a_command_started() {
    #[derive(Debug)]
    struct Sink;
    impl crate::PaneSource for Sink {
        fn write(&self, _: Vec<u8>) {}
        fn resize(&self, _: crate::WinSize) {}
        fn terminate(&self) {}
        fn engine_role(&self) -> crabitty_vt_core::config::EngineRole {
            crabitty_vt_core::config::EngineRole::Owner
        }
    }
    let c = Config::default();
    let engine = crate::apply::engine_config(&c, crabitty_vt_core::Size::new(80, 24));
    let (pane, mut input) = Pane::from_source(
        crabitty_vt_core::Terminal::new(engine),
        Arc::new(Sink),
        Arc::new(NoWake),
    );
    let fc = FontConfig {
        families: vec!["TestMono".into()],
        size_pt: 12.0,
        hinting: Hinting::None,
        ..FontConfig::default()
    };
    let fonts = FontSystem::new(
        &fc,
        Scale(1.0),
        Some(&crabitty_text::test_fonts::mono_record()),
    )
    .unwrap();
    let surface = SurfaceSize {
        width: 800,
        height: 600,
        scale: Scale(1.0),
    };
    let renderer = Renderer::new(fonts, crate::apply::render_options(&c), surface);
    let mut w = TerminalWindow::new(c, pane, renderer);
    w.disable_discovery();
    let log = StartLog::default();
    w.process_state().set_plugin_bridge(Box::new(log.clone()));
    let mut host = TestHost::default();
    input.feed(b"\x1b]133;A\x07$ \x1b]133;B\x07make test\x1b]133;C\x07\r\n");
    w.on_wake(&mut host, Instant::now());
    let got = log.0.lock().unwrap().clone();
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].pane, w.focused_pane());
    assert_eq!(got[0].tab, w.active_tab());
    assert_eq!(got[0].command_line.as_deref(), Some("make test"));
}

#[test]
fn a_parked_session_panes_preview_is_the_daemons() {
    let link = FakeLink::default();
    let (mut w, mut host) = window(&link);
    let (mut l, _a, b) = split_layout();
    ctx_apply(
        &mut l,
        &Intent::Park {
            pane: crabitty_session_proto::ids::PaneId(b.0),
            reason: crabitty_session_proto::intent::ParkReason::User,
        },
    );
    link.push(layout_update(l, 2));
    link.push(SessionUpdate::Size {
        cols: 80,
        rows: 24,
        policy: SizePolicy::Smallest,
    });
    // Untrusted lines: control characters go, blank lines go, at most the
    // tray's preview rows are kept (the last ones).
    let mut lines: Vec<String> = (0..40).map(|i| format!("tick {i}")).collect();
    lines.push("\x1b[31mred\x07".into());
    lines.push("   ".into());
    link.push(SessionUpdate::TrayPreview { pane: b, lines });
    w.on_wake(&mut host, Instant::now());
    let task = w
        .tray()
        .tasks()
        .iter()
        .find(|t| t.pane == b)
        .expect("b is parked")
        .clone();
    assert!(!task.preview.is_empty());
    assert_eq!(task.preview.last().map(String::as_str), Some("[31mred"));
    assert!(task.preview.len() <= 8, "{:?}", task.preview);
    assert!(
        task.preview
            .iter()
            .all(|l| !l.chars().any(char::is_control))
    );
    // A newer preview replaces it on the next wake.
    link.push(SessionUpdate::TrayPreview {
        pane: b,
        lines: vec!["done".into()],
    });
    w.on_wake(&mut host, Instant::now());
    let task = w
        .tray()
        .tasks()
        .iter()
        .find(|t| t.pane == b)
        .unwrap()
        .clone();
    assert_eq!(task.preview, vec!["done".to_owned()]);
}

#[test]
fn plugins_see_the_session_while_attached_and_not_after() {
    let (mut w, mut host, link, _, _) = attached();
    let s = w.plugin_session().cloned().expect("listed for plugins");
    assert_eq!((s.name.as_str(), s.host.as_str()), ("work", "box"));
    assert!(!s.read_only);
    assert!(
        !w.plugin_capture_hooks(),
        "session panes feed no capture hooks"
    );
    // The link's information changes: plugins follow it.
    link.with(|st| {
        st.info = Some(info(
            Role::ReadOnly,
            ViewMode::Follow,
            ConnectionState::Connected { screen_mode: false },
        ));
    });
    w.on_wake(&mut host, Instant::now());
    assert!(w.plugin_session().is_some_and(|s| s.read_only));
    // The session ends: no longer listed.
    link.push(SessionUpdate::Ended { code: Some(0) });
    w.on_wake(&mut host, Instant::now());
    assert!(w.plugin_session().is_none());
}

#[test]
fn detaching_ends_what_plugins_see_of_the_session() {
    let (mut w, mut host, link, _, _) = attached();
    assert!(w.plugin_session().is_some());
    run(&mut w, &mut host, "session_detach");
    assert!(link.with(|s| s.detached));
    assert!(host.closed);
    assert!(w.plugin_session().is_none());
    // Nothing brings it back.
    w.on_wake(&mut host, Instant::now());
    assert!(w.plugin_session().is_none());
}

#[test]
fn session_actions_are_bindable_and_need_a_session() {
    let (mut w, mut host, link, _, _) = attached();
    run(&mut w, &mut host, "session_follow");
    assert_eq!(link.with(|s| s.views.clone()), vec![ViewMode::Independent]);
    run(&mut w, &mut host, "session_follow");
    assert_eq!(
        link.with(|s| s.views.clone()),
        vec![ViewMode::Independent, ViewMode::Follow]
    );
    run(&mut w, &mut host, "session_kill");
    assert!(
        host.confirms
            .last()
            .is_some_and(|(_, r)| r.title.contains("Kill this session")),
        "asked first"
    );
    // A local window refuses them.
    let c = Config::default();
    let mut local = local_window(c);
    let mut h = TestHost::default();
    for a in ["session_detach", "session_kill", "session_follow"] {
        let r = local.perform(&mut h, &ActionRef::parse(a).unwrap());
        assert!(
            matches!(r, Err(crate::action::ActionError::Unavailable(_))),
            "{a}: {r:?}"
        );
    }
}

/// The titles of the session picker's rows.
fn picker_rows(w: &mut TerminalWindow, host: &mut TestHost) -> Vec<String> {
    w.sessions_listed_with(host, super::sessions_ui::Daemon::Local, Ok(Vec::new()), &[]);
    let rows = w
        .palette()
        .expect("the picker")
        .rows()
        .iter()
        .map(|e| e.title.to_string())
        .collect();
    w.close_palette(host, false);
    rows
}

#[test]
fn a_window_that_is_no_admin_is_not_offered_to_manage_its_session() {
    let manages = |t: &String| t.starts_with("Kill this session") || t.starts_with("Size policy");
    // The owner's window is offered all of it.
    let (mut w, mut host, link, _, _) = attached();
    let rows = picker_rows(&mut w, &mut host);
    assert_eq!(rows.iter().filter(|t| manages(t)).count(), 4, "{rows:?}");

    // A connection the daemon did not call an admin's: the rows are left
    // out, the rest stays.
    link.with(|s| s.no_admin = true);
    let rows = picker_rows(&mut w, &mut host);
    assert!(!rows.iter().any(manages), "{rows:?}");
    assert!(rows.iter().any(|t| t == "Detach this window"), "{rows:?}");
    assert!(
        rows.iter().any(|t| t.contains("independent view")),
        "{rows:?}"
    );

    // The two actions say why and ask nothing.
    for a in ["session_kill", "rename_window"] {
        let r = w.perform(&mut host, &ActionRef::parse(a).unwrap());
        assert!(
            matches!(r, Err(crate::action::ActionError::Unavailable(why)) if why.contains("admin")),
            "{a}: {r:?}"
        );
    }
    assert!(host.confirms.is_empty(), "no question");
    assert!(w.palette().is_none(), "no name prompt");
    assert!(link.intents().is_empty(), "nothing was sent");

    // What a client that may write does still works.
    run(&mut w, &mut host, "session_follow");
    assert_eq!(link.with(|s| s.views.clone()), vec![ViewMode::Independent]);
}

pub(super) fn local_window(c: Config) -> TerminalWindow {
    #[derive(Debug)]
    struct Sink;
    impl crate::PaneSource for Sink {
        fn write(&self, _: Vec<u8>) {}
        fn resize(&self, _: crate::WinSize) {}
        fn terminate(&self) {}
        fn engine_role(&self) -> crabitty_vt_core::config::EngineRole {
            crabitty_vt_core::config::EngineRole::Owner
        }
    }
    let engine = crate::apply::engine_config(&c, crabitty_vt_core::Size::new(80, 24));
    let (pane, _input) = Pane::from_source(
        crabitty_vt_core::Terminal::new(engine),
        Arc::new(Sink),
        Arc::new(NoWake),
    );
    let fc = FontConfig {
        families: vec!["TestMono".into()],
        size_pt: 12.0,
        hinting: Hinting::None,
        ..FontConfig::default()
    };
    let fonts = FontSystem::new(
        &fc,
        Scale(1.0),
        Some(&crabitty_text::test_fonts::mono_record()),
    )
    .unwrap();
    let surface = SurfaceSize {
        width: 800,
        height: 600,
        scale: Scale(1.0),
    };
    let renderer = Renderer::new(fonts, crate::apply::render_options(&c), surface);
    let mut w = TerminalWindow::new(c, pane, renderer);
    w.disable_discovery();
    w
}

#[test]
fn a_session_panes_commands_feed_no_local_capture_hook() {
    #[derive(Debug)]
    struct Sink;
    impl crate::PaneSource for Sink {
        fn write(&self, _: Vec<u8>) {}
        fn resize(&self, _: crate::WinSize) {}
        fn terminate(&self) {}
        fn engine_role(&self) -> crabitty_vt_core::config::EngineRole {
            crabitty_vt_core::config::EngineRole::Mirror
        }
        fn owns_geometry(&self) -> bool {
            false
        }
    }
    let (mut w, mut host, link, _a, b) = attached();
    let log = StartLog::default();
    w.process_state().set_plugin_bridge(Box::new(log.clone()));
    let c = Config::default();
    let engine = crate::apply::engine_config(&c, crabitty_vt_core::Size::new(80, 24));
    let (mirror, mut input) = Pane::from_source(
        crabitty_vt_core::Terminal::new(engine),
        Arc::new(Sink),
        Arc::new(NoWake),
    );
    link.push(SessionUpdate::PaneAdded {
        pane: b,
        handle: Box::new(mirror),
    });
    w.on_wake(&mut host, Instant::now());
    w.command_log().attach();
    input.feed(b"\x1b]133;A\x07$ \x1b]133;B\x07make test\x1b]133;C\x07\r\nok\r\n\x1b]133;D;0\x07");
    w.on_wake(&mut host, Instant::now());
    assert!(log.0.lock().unwrap().is_empty(), "no command-started");
    let events = w.command_log().drain();
    assert!(events.is_empty(), "nothing in the local command log");
}

/// Label, enabled and chord of a menu's items; `None` for a separator.
fn menu_rows(items: &[crate::MenuItem]) -> Vec<Option<(String, bool, Option<String>)>> {
    items
        .iter()
        .map(|i| match i {
            crate::MenuItem::Action {
                label,
                enabled,
                chord,
                ..
            } => Some((label.clone(), *enabled, chord.clone())),
            crate::MenuItem::Separator => None,
        })
        .collect()
}

fn menu_row(items: &[crate::MenuItem], label: &str) -> Option<(bool, Option<String>)> {
    menu_rows(items)
        .into_iter()
        .flatten()
        .find(|(l, _, _)| l == label)
        .map(|(_, e, c)| (e, c))
}

/// The labels of the group after the one that follows "Close Pane" (the
/// moves of the pane come between them).
fn parking_block(items: &[crate::MenuItem]) -> Vec<String> {
    let rows = menu_rows(items);
    let close = rows
        .iter()
        .position(|r| r.as_ref().is_some_and(|(l, _, _)| l == "Close Pane"))
        .expect("Close Pane");
    assert_eq!(rows[close + 1], None, "a separator after Close Pane");
    let moves: Vec<String> = rows[close + 2..]
        .iter()
        .map_while(|r| r.as_ref().map(|(l, _, _)| l.clone()))
        .collect();
    assert_eq!(
        moves.first().map(String::as_str),
        Some("Move Pane to New Tab"),
        "the moves of the pane after Close Pane"
    );
    let after = close + 2 + moves.len();
    assert_eq!(rows[after], None, "a separator after the moves");
    rows[after + 1..]
        .iter()
        .map_while(|r| r.as_ref().map(|(l, _, _)| l.clone()))
        .collect()
}

/// The labels of the group that follows the one holding `label` (from the
/// separator after it up to the next separator).
fn group_after(items: &[crate::MenuItem], label: &str) -> Vec<String> {
    let rows = menu_rows(items);
    let at = rows
        .iter()
        .position(|r| r.as_ref().is_some_and(|(l, _, _)| l == label))
        .unwrap_or_else(|| panic!("{label} in {rows:?}"));
    let sep = at
        + rows[at..]
            .iter()
            .position(Option::is_none)
            .expect("a separator after the group");
    rows[sep + 1..]
        .iter()
        .map_while(|r| r.as_ref().map(|(l, _, _)| l.clone()))
        .collect()
}

/// The new-tab drop-down ends with the session pickers after a
/// separator (greyed out when this build has no sessions) and the
/// overview (always there: it lists this process's windows too).
fn check_new_tab_menu(w: &TerminalWindow) {
    let rows = menu_rows(&w.profile_menu());
    assert_eq!(
        rows[0].as_ref().map(|(l, _, _)| l.as_str()),
        Some("New Tab")
    );
    let n = rows.len();
    let sessions = crate::instance::session_connector().is_some();
    assert_eq!(rows[n - 6], None, "{rows:?}");
    assert_eq!(
        rows[n - 5],
        Some(("New Session\u{2026}".to_owned(), sessions, None))
    );
    assert_eq!(
        rows[n - 4],
        Some(("Sessions\u{2026}".to_owned(), sessions, None))
    );
    assert_eq!(
        rows[n - 3],
        Some((
            "Overview\u{2026}".to_owned(),
            true,
            Some("Ctrl+Shift+Space".to_owned())
        ))
    );
    // Making a session of the window and detaching it: only where a way
    // to the session daemon is installed, or (detaching) in a session
    // window.
    let handover = w.handover_possible();
    assert_eq!(
        rows[n - 2],
        Some((
            "Make This Window a Session".to_owned(),
            handover && !w.is_session(),
            None
        ))
    );
    assert_eq!(
        rows[n - 1].as_ref().map(|r| (r.0.as_str(), r.1)),
        Some(("Detach This Window", handover || w.is_session()))
    );
}

#[test]
fn a_local_windows_menus_offer_parking_and_sessions() {
    let w = local_window(Config::default());
    let m = w.context_menu(w.focused_pane());
    assert_eq!(
        parking_block(&m),
        ["Park Pane", "Restore Parked Pane\u{2026}"],
        "no detach in a local window"
    );
    assert_eq!(
        menu_row(&m, "Park Pane"),
        Some((true, Some("Ctrl+Shift+B".into())))
    );
    assert_eq!(
        menu_row(&m, "Restore Parked Pane\u{2026}"),
        Some((false, Some("Ctrl+Shift+J".into()))),
        "nothing is parked"
    );
    assert_eq!(
        menu_row(&m, "Copy"),
        Some((false, Some("Ctrl+Shift+C".into())))
    );
    let rows = menu_rows(&m);
    assert_eq!(
        rows.last().cloned().flatten().map(|r| r.0),
        Some("About".to_owned())
    );
    check_new_tab_menu(&w);
}

#[test]
fn a_session_windows_menus_offer_parking_and_detaching() {
    let (mut w, mut host, link, _a, _b) = attached();
    let m = w.context_menu(w.focused_pane());
    // Parking in its own group; detaching in the sessions group after it.
    assert_eq!(
        parking_block(&m),
        ["Park Pane", "Restore Parked Pane\u{2026}"]
    );
    assert_eq!(
        group_after(&m, "Restore Parked Pane\u{2026}"),
        ["Detach Pane", "Detach Session", "End All Sessions\u{2026}"]
    );
    assert!(menu_row(&m, "Park Pane").unwrap().0);
    assert!(!menu_row(&m, "Restore Parked Pane\u{2026}").unwrap().0);
    assert_eq!(
        menu_row(&m, "Detach Session"),
        Some((true, Some("Ctrl+Shift+X".into())))
    );
    check_new_tab_menu(&w);

    // A task parked in the session can be restored.
    let (mut l, a, _) = split_layout();
    ctx_apply(
        &mut l,
        &Intent::Park {
            pane: crabitty_session_proto::ids::PaneId(a.0),
            reason: crabitty_session_proto::intent::ParkReason::User,
        },
    );
    link.push(layout_update(l, 2));
    w.on_wake(&mut host, Instant::now());
    assert_eq!(w.tray().len(), 1);
    let m = w.context_menu(w.focused_pane());
    assert!(menu_row(&m, "Restore Parked Pane\u{2026}").unwrap().0);
    assert!(menu_row(&m, "Park Pane").unwrap().0);

    // An adopted tmux session has no tray.
    link.with(|s| {
        s.info = Some(SessionInfoView {
            tmux: true,
            ..info(
                Role::ReadWrite,
                ViewMode::Follow,
                ConnectionState::Connected { screen_mode: false },
            )
        });
    });
    w.on_wake(&mut host, Instant::now());
    let m = w.context_menu(w.focused_pane());
    assert!(!menu_row(&m, "Park Pane").unwrap().0);
    assert!(menu_row(&m, "Detach Session").unwrap().0);

    // A read-only attachment cannot park or restore, but can detach.
    link.with(|s| {
        s.info = Some(info(
            Role::ReadOnly,
            ViewMode::Follow,
            ConnectionState::Connected { screen_mode: false },
        ));
    });
    w.on_wake(&mut host, Instant::now());
    let m = w.context_menu(w.focused_pane());
    assert!(!menu_row(&m, "Park Pane").unwrap().0);
    assert!(!menu_row(&m, "Restore Parked Pane\u{2026}").unwrap().0);
    assert!(menu_row(&m, "Detach Session").unwrap().0);
    // Broken, a read-only window would offer to take a pane out of a
    // session it may not change.
    assert!(!menu_row(&m, "Detach Pane").unwrap().0);
    assert!(menu_row(&m, "End All Sessions\u{2026}").unwrap().0);
}

// ------------------------------------------------------------ who is here

fn member(
    client: u64,
    who: crate::session::RosterWho,
    label: &str,
    role: Role,
) -> crate::session::RosterMember {
    crate::session::RosterMember {
        client,
        me: false,
        who,
        label: label.into(),
        role,
        focused: None,
        typing: false,
    }
}

fn me(role: Role) -> crate::session::RosterMember {
    crate::session::RosterMember {
        me: true,
        ..member(1, crate::session::RosterWho::Owner, "alex", role)
    }
}

fn roster(
    w: &mut TerminalWindow,
    host: &mut TestHost,
    link: &FakeLink,
    r: Vec<crate::session::RosterMember>,
) {
    link.push(SessionUpdate::Roster(r));
    w.on_wake(host, Instant::now());
}

/// The pill after the chip: none while nobody else is attached, `shared`
/// while another account watches, `shared · can type` once one may type.
#[test]
fn the_sharing_pill_says_whether_another_account_is_attached_and_may_type() {
    use crate::session::RosterWho::{Account, Device};
    let (mut w, mut host, link, _, _) = attached();
    assert_eq!(w.chrome_model().status.len(), 1);
    // The owner's own phone is not another account.
    roster(
        &mut w,
        &mut host,
        &link,
        vec![
            me(Role::ReadWrite),
            member(4, Device, "alex", Role::ReadWrite),
        ],
    );
    assert_eq!(w.chrome_model().status.len(), 1);
    let dana = member(2, Account, "dana", Role::ReadOnly);
    roster(
        &mut w,
        &mut host,
        &link,
        vec![me(Role::ReadWrite), dana.clone()],
    );
    let pill = w.chrome_model().status[1].clone();
    assert_eq!(pill.text, "shared");
    assert_eq!(pill.tone, crate::plugins::Tone::Accent);
    assert!(pill.clickable);
    let mut sam = member(3, Account, "sam", Role::ReadWrite);
    sam.typing = true;
    roster(
        &mut w,
        &mut host,
        &link,
        vec![me(Role::ReadWrite), dana, sam],
    );
    let pill = w.chrome_model().status[1].clone();
    assert_eq!(pill.text, "shared \u{b7} can type");
    assert_eq!(pill.tone, crate::plugins::Tone::Warning);
    // A click lists them; the lines do nothing.
    assert!(!w.sharing_clicked(&mut host, 0, 1.0, 1.0));
    assert!(w.sharing_clicked(&mut host, 1, 1.0, 1.0));
    let labels: Vec<(String, bool)> = host.menus[0]
        .iter()
        .map(|i| match i {
            crate::MenuItem::Action { label, enabled, .. } => (label.clone(), *enabled),
            crate::MenuItem::Separator => (String::new(), false),
        })
        .collect();
    assert_eq!(
        labels,
        [
            ("dana \u{b7} watching".to_owned(), false),
            ("sam \u{b7} can type \u{b7} typing now".to_owned(), false),
        ]
    );
    // Gone again when they leave.
    roster(&mut w, &mut host, &link, vec![me(Role::ReadWrite)]);
    assert_eq!(w.chrome_model().status.len(), 1);
}

/// A toast when another account comes or goes, not for who was there when
/// the window attached.
#[test]
fn another_account_coming_and_going_shows_a_toast() {
    use crate::session::RosterWho::Account;
    let (mut w, mut host, link, _, _) = attached();
    let dana = member(2, Account, "dana", Role::ReadOnly);
    roster(
        &mut w,
        &mut host,
        &link,
        vec![me(Role::ReadWrite), dana.clone()],
    );
    assert_eq!(w.toast(), None);
    let sam = member(3, Account, "sam", Role::ReadWrite);
    roster(
        &mut w,
        &mut host,
        &link,
        vec![me(Role::ReadWrite), dana.clone(), sam],
    );
    assert_eq!(w.toast(), Some("sam can now type in work"));
    roster(&mut w, &mut host, &link, vec![me(Role::ReadWrite), dana]);
    assert_eq!(w.toast(), Some("sam left work"));
}

/// A window on another account's session says whose it is and what it may
/// do, and shows no toasts about the others there.
#[test]
fn a_window_on_another_accounts_session_says_whose_it_is() {
    use crate::session::RosterWho::{Account, Owner};
    let link = FakeLink::default();
    link.with(|s| {
        s.guest_of = Some("alex".into());
        s.no_admin = true;
    });
    let (mut w, mut host) = window(&link);
    let (l, _, _) = split_layout();
    link.push(layout_update(l, 1));
    w.on_wake(&mut host, Instant::now());
    // Before any roster: as attached (read-write asked).
    assert_eq!(
        w.chrome_model().status[1].text,
        "alex's session \u{b7} can type"
    );
    let mut mine = member(9, Account, "dana", Role::ReadOnly);
    mine.me = true;
    let owner = member(1, Owner, "alex", Role::ReadWrite);
    roster(&mut w, &mut host, &link, vec![owner.clone(), mine.clone()]);
    assert_eq!(
        w.chrome_model().status[1].text,
        "alex's session \u{b7} watching"
    );
    roster(
        &mut w,
        &mut host,
        &link,
        vec![owner, mine, member(7, Account, "sam", Role::ReadOnly)],
    );
    assert_eq!(w.toast(), None);
}

/// A window on another account's session (session sharing): attached as
/// a guest, never an admin.
fn guest_window() -> (TerminalWindow, TestHost, FakeLink, PaneId) {
    let link = FakeLink::default();
    link.with(|s| {
        s.guest_of = Some("alex".into());
        s.no_admin = true;
    });
    let (mut w, mut host) = window(&link);
    let (l, _, b) = split_layout();
    link.push(layout_update(l, 1));
    w.on_wake(&mut host, Instant::now());
    (w, host, link, b)
}

/// What a guest window offers: the pill, no admin rows or actions, layout
/// actions as intents but without this account's profile names, closing
/// only leaves, and the way back named with `--of`.
#[test]
fn a_window_as_a_guest_offers_only_what_a_guest_may_do() {
    let (mut w, mut host, link, _) = guest_window();
    assert!(w.is_guest());
    assert_eq!(
        w.chrome_model().status[1].text,
        "alex's session \u{b7} can type"
    );
    let rows = picker_rows(&mut w, &mut host);
    assert!(
        !rows
            .iter()
            .any(|t| t.starts_with("Kill this session") || t.starts_with("Size policy")),
        "{rows:?}"
    );
    assert!(rows.iter().any(|t| t == "Detach this window"), "{rows:?}");
    for a in ["session_kill", "rename_window"] {
        let r = w.perform(&mut host, &ActionRef::parse(a).unwrap());
        assert!(
            matches!(r, Err(crate::action::ActionError::Unavailable(why)) if why.contains("admin")),
            "{a}: {r:?}"
        );
    }
    // A tab or a split of the guest's own profile: the daemon gets no
    // name of this account's settings.
    run(&mut w, &mut host, "new_tab:keep");
    assert!(
        matches!(
            link.intents().last(),
            Some(Intent::NewTab(Launch {
                profile: None,
                cwd: None,
                argv: None
            }))
        ),
        "{:?}",
        link.intents()
    );
    // Hand-over is a plain window's, never this one's.
    assert!(
        w.perform(&mut host, &ActionRef::parse("session_promote").unwrap())
            .is_err()
    );
    // The way back, for the quit question.
    assert_eq!(
        w.close_state().attach,
        format!("{} attach --of alex -t work", crabitty_brand::BINARY_NAME)
    );
    // Closing leaves, without a question and without ending anything.
    let before = link.intents().len();
    assert!(w.close_requested(&mut host));
    assert!(link.detached());
    assert!(host.confirms.is_empty() && host.asked.is_empty());
    assert_eq!(link.intents().len(), before);
}

/// Nothing of the session reaches the guest's desktop: no notification, no
/// clipboard write or read (refused at once, never asked), no daemon
/// question (declined, never shown), whatever the daemon sends.
#[test]
fn a_window_as_a_guest_gives_the_session_nothing_of_this_desktop() {
    let (mut w, mut host, link, b) = guest_window();
    link.push(SessionUpdate::Notify(
        crabitty_session_proto::msg::Notification {
            event_id: "01HZZZZZZZZZZZZZZZZZZZZZZZ".into(),
            title: "t".into(),
            body: "b".into(),
            urgency: 2,
            session: None,
            pane: None,
            plugin: None,
        },
    ));
    link.push(SessionUpdate::ClipboardWrite {
        pane: b,
        kind: crabitty_session_proto::msg::ClipboardKind::Clipboard,
        data: b"planted".to_vec(),
    });
    link.push(SessionUpdate::ClipboardRead {
        id: 5,
        pane: b,
        kind: crabitty_session_proto::msg::ClipboardKind::Clipboard,
    });
    link.push(SessionUpdate::Confirm(
        crabitty_session_proto::msg::ConfirmPrompt {
            id: 6,
            plugin: "x".into(),
            title: "Allow?".into(),
            detail: String::new(),
            accept: "Allow".into(),
            destructive: false,
            always: false,
        },
    ));
    w.on_wake(&mut host, Instant::now());
    assert!(host.clipboard.is_empty() && host.reads.is_empty());
    assert_eq!(host.notified, 0);
    assert!(host.confirms.is_empty(), "nothing is asked");
    assert_eq!(w.toast(), None);
    assert_eq!(
        link.with(|s| s.answers.clone()),
        vec![
            ClientAnswer::Clipboard { id: 5, data: None },
            ClientAnswer::Confirm {
                id: 6,
                choice: crabitty_session_proto::msg::ConfirmChoice::Decline,
            },
        ]
    );
}

/// When the owner ends the access (`Bye{Kicked}`, the link's
/// `Detached { by_other }`), the window says so in the in-terminal
/// client's sentence; the link is not asked for anything again.
#[test]
fn a_guest_whose_access_ended_is_told_in_one_sentence() {
    let (mut w, mut host, link, _) = guest_window();
    link.push(SessionUpdate::Detached { by_other: true });
    link.push(SessionUpdate::Connection(ConnectionState::Closed(
        "detached by another client".into(),
    )));
    w.on_wake(&mut host, Instant::now());
    assert_eq!(
        w.banner(),
        Some("alex disconnected you from this session or changed your access to it.")
    );
    // One's own session keeps its sentence.
    let (mut w, mut host, link, _, _) = attached();
    link.push(SessionUpdate::Detached { by_other: true });
    w.on_wake(&mut host, Instant::now());
    assert_eq!(
        w.banner(),
        Some("Detached by another client. The session lives on.")
    );
}

// ------------------------------------------- parking in a session window

/// What a session pane's program was sent.
#[derive(Debug, Default)]
pub(super) struct Typed(Mutex<Vec<u8>>);

impl Typed {
    pub(super) fn take(&self) -> Vec<u8> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

impl crate::PaneSource for Typed {
    fn write(&self, bytes: Vec<u8>) {
        self.0.lock().unwrap().extend(bytes);
    }
    fn resize(&self, _: crate::WinSize) {}
    fn terminate(&self) {}
    fn engine_role(&self) -> crabitty_vt_core::config::EngineRole {
        crabitty_vt_core::config::EngineRole::Mirror
    }
    fn owns_geometry(&self) -> bool {
        false
    }
}

/// A mirror of `pane` whose input is recorded, and its feed.
pub(super) fn typed_mirror(link: &FakeLink, pane: PaneId) -> (Arc<Typed>, crate::PaneInput) {
    let c = Config::default();
    let engine = crate::apply::engine_config(&c, crabitty_vt_core::Size::new(40, 24));
    let typed = Arc::new(Typed::default());
    let (mirror, input) = Pane::from_source(
        crabitty_vt_core::Terminal::new(engine),
        typed.clone(),
        Arc::new(NoWake),
    );
    link.push(SessionUpdate::PaneAdded {
        pane,
        handle: Box::new(mirror),
    });
    (typed, input)
}

fn wire(p: PaneId) -> crabitty_session_proto::ids::PaneId {
    crabitty_session_proto::ids::PaneId(p.0)
}

/// A document whose panes `integrated` run under shell integration.
fn layout_with_facts(l: SessionLayout, rev: u64, integrated: &[PaneId]) -> SessionUpdate {
    let facts = integrated
        .iter()
        .map(|p| {
            (
                *p,
                crabitty_session_proto::layout::PaneFacts {
                    pane: wire(*p),
                    instance: crabitty_session_proto::ids::Instance(0),
                    profile: None,
                    program: "bash".into(),
                    integrated: true,
                    exited: None,
                    command_since_ms: None,
                    program_running: Some(true),
                    monitor_activity: false,
                    monitor_silence_s: 0,
                },
            )
        })
        .collect();
    SessionUpdate::Layout(Box::new(LayoutView {
        name: "work".into(),
        layout: l,
        rev,
        facts,
        daemon_now_ms: 0,
        received: Instant::now(),
    }))
}

fn park_in(l: &mut SessionLayout, p: PaneId, reason: crabitty_session_proto::intent::ParkReason) {
    ctx_apply(
        l,
        &Intent::Park {
            pane: wire(p),
            reason,
        },
    );
}

/// The split session with `b` parked (its slot closed: `a` alone has the
/// tab), shown at 80 × 24 in a window with `config`.
fn parked_session(
    config: Config,
) -> (
    TerminalWindow,
    TestHost,
    FakeLink,
    SessionLayout,
    PaneId,
    PaneId,
) {
    let link = FakeLink::default();
    let (mut w, mut host) = window_with(config, &link);
    let (mut l, a, b) = split_layout();
    park_in(&mut l, b, crabitty_session_proto::intent::ParkReason::User);
    link.push(layout_update(l.clone(), 1));
    link.push(SessionUpdate::Size {
        cols: 80,
        rows: 24,
        policy: SizePolicy::Smallest,
    });
    w.on_wake(&mut host, Instant::now());
    assert_eq!(w.parked_panes(), [b]);
    assert_eq!(w.focused_pane(), a);
    (w, host, link, l, a, b)
}

fn padless() -> Config {
    let mut c = Config::default();
    c.window.padding = 0;
    c
}

fn click(
    w: &mut TerminalWindow,
    host: &mut TestHost,
    b: crabitty_vt_core::input::MouseButton,
    x: u32,
    y: u32,
) {
    for kind in [
        crate::MouseInputKind::Press(b),
        crate::MouseInputKind::Release(b),
    ] {
        w.handle_input(
            host,
            crate::InputEvent::Mouse(crate::MouseInput {
                kind,
                x: f64::from(x),
                y: f64::from(y),
                mods: crabitty_vt_core::input::Modifiers::NONE,
                clicks: 1,
            }),
        );
    }
}

fn press_ctrl_z(w: &mut TerminalWindow, host: &mut TestHost) {
    use crabitty_vt_core::input::{Key, KeyEvent, KeyEventKind, Modifiers};
    for kind in [KeyEventKind::Press, KeyEventKind::Release] {
        w.handle_input(
            host,
            crate::InputEvent::Key(crate::KeyInput {
                event: KeyEvent {
                    key: Key::Char('z'),
                    mods: Modifiers::CTRL,
                    kind,
                    shifted: None,
                    base_layout: None,
                    text: String::new(),
                },
                physical: None,
            }),
        );
    }
}

fn screen_text(w: &TerminalWindow, p: PaneId) -> String {
    let t = w.pane_by_id(p).unwrap().lock();
    (0..t.size().rows)
        .filter_map(|r| t.grid().active_row(r).map(|r| r.text()))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The intents sent since `from`, without the tray's "seen" marker.
fn sent_since(link: &FakeLink, from: usize) -> Vec<Intent> {
    link.intents()
        .into_iter()
        .skip(from)
        .filter(|i| !matches!(i, Intent::ToggleTraySeen))
        .collect()
}

/// A click on a card in a session window asks the daemon to restore the
/// task beside the focused pane, and nothing else happens until its
/// document arrives: the pane that had the focus keeps its mirror (it
/// used to be dropped as if it had been swapped out and closed).
#[test]
fn a_tray_click_in_a_session_window_sends_one_intent_and_keeps_the_mirror() {
    let (mut w, mut host, link, mut l, a, b) = parked_session(padless());
    link.push(SessionUpdate::PaneAdded {
        pane: a,
        handle: Box::new(mirror("from the daemon")),
    });
    w.on_wake(&mut host, Instant::now());
    let (_, card, _) = w.tray_layout().expect("the band shows").cards[0];
    let from = link.intents().len();
    click(
        &mut w,
        &mut host,
        crabitty_vt_core::input::MouseButton::Left,
        card[0] + 20,
        card[1] + 5,
    );
    let restore = Intent::RestoreParked {
        selector: crabitty_session_proto::intent::TaskSelector::Pane(wire(b)),
        how: crabitty_session_proto::intent::RestoreHow::Split,
    };
    assert_eq!(sent_since(&link, from), std::slice::from_ref(&restore));
    // Nothing changed before the daemon's answer.
    assert_eq!(w.focused_pane(), a);
    assert_eq!(w.parked_panes(), [b]);
    assert!(screen_text(&w, a).contains("from the daemon"));
    // The daemon's document: b beside a, with the focus; a keeps its
    // mirror.
    ctx_apply(&mut l, &restore);
    link.push(layout_update(l, 2));
    w.on_wake(&mut host, Instant::now());
    assert_eq!(w.tab_panes(w.active_tab()), [a, b]);
    assert_eq!(w.focused_pane(), b);
    assert!(w.parked_panes().is_empty());
    assert!(screen_text(&w, a).contains("from the daemon"));
}

/// Dismissing a parked task in a session window (the close button with
/// its question, a middle click) only asks the daemon; the pane's state
/// goes when the document no longer names it.
#[test]
fn dismiss_in_a_session_window_waits_for_the_daemon() {
    let mut c = padless();
    c.tabs.confirm_close = crabitty_config::model::ConfirmClose::Always;
    let (mut w, mut host, link, mut l, _a, b) = parked_session(c);
    let (_, card, close) = w.tray_layout().expect("the band shows").cards[0];
    let dismiss = Intent::DismissParked { pane: wire(b) };
    let from = link.intents().len();
    click(
        &mut w,
        &mut host,
        crabitty_vt_core::input::MouseButton::Left,
        close[0] + 2,
        close[1] + 2,
    );
    let (pid, _) = host.confirms.pop().expect("asked first");
    assert!(sent_since(&link, from).is_empty(), "not before the answer");
    w.answer_prompt(&mut host, pid, true);
    assert_eq!(sent_since(&link, from), std::slice::from_ref(&dismiss));
    assert_eq!(w.parked_panes(), [b], "until the daemon's document");
    assert!(w.pane_by_id(b).is_some());
    // A middle click takes the same path.
    w.handle_input(
        &mut host,
        crate::InputEvent::Mouse(crate::MouseInput {
            kind: crate::MouseInputKind::Press(crabitty_vt_core::input::MouseButton::Middle),
            x: f64::from(card[0] + 20),
            y: f64::from(card[1] + 5),
            mods: crabitty_vt_core::input::Modifiers::NONE,
            clicks: 1,
        }),
    );
    let (pid, _) = host.confirms.pop().expect("asked again");
    w.answer_prompt(&mut host, pid, true);
    assert_eq!(sent_since(&link, from), [dismiss.clone(), dismiss.clone()]);
    assert!(w.pane_by_id(b).is_some());
    // The document without b.
    ctx_apply(&mut l, &dismiss);
    link.push(layout_update(l, 2));
    w.on_wake(&mut host, Instant::now());
    assert!(w.parked_panes().is_empty());
    assert!(w.pane_by_id(b).is_none());
}

/// The split session at 80 × 24, both panes under shell integration with
/// recorded input, `b` focused and running a command.
struct Running {
    w: TerminalWindow,
    host: TestHost,
    link: FakeLink,
    l: SessionLayout,
    a: PaneId,
    typed_a: Arc<Typed>,
    b: PaneId,
    typed_b: Arc<Typed>,
    /// The panes' feeds, kept open.
    _feeds: Vec<crate::PaneInput>,
}

fn running_session() -> Running {
    let link = FakeLink::default();
    let (mut w, mut host) = window(&link);
    let (l, a, b) = split_layout();
    link.push(layout_with_facts(l.clone(), 1, &[a, b]));
    link.push(SessionUpdate::Size {
        cols: 80,
        rows: 24,
        policy: SizePolicy::Smallest,
    });
    let (typed_a, input_a) = typed_mirror(&link, a);
    let (typed_b, mut input_b) = typed_mirror(&link, b);
    w.on_wake(&mut host, Instant::now());
    input_b.feed(b"\x1b]133;A\x07$ \x1b]133;B\x07scan\r\n\x1b]133;C\x07");
    w.on_wake(&mut host, Instant::now());
    assert_eq!(w.focused_pane(), b);
    Running {
        w,
        host,
        link,
        l,
        a,
        typed_a,
        b,
        typed_b,
        _feeds: vec![input_a, input_b],
    }
}

/// Ctrl+Z on a running command in a session window asks the daemon to
/// park the pane and consumes the key (the program used to get ^Z as
/// well), and arms the double press: the next Ctrl+Z within the second is
/// the undo, whichever pane has the focus by then.
#[test]
fn ctrl_z_in_a_session_window_consumes_the_key_and_arms_the_undo() {
    use crabitty_session_proto::intent::ParkReason;
    let Running {
        mut w,
        mut host,
        link,
        mut l,
        a,
        typed_a,
        b,
        typed_b,
        _feeds,
    } = running_session();
    press_ctrl_z(&mut w, &mut host);
    assert_eq!(
        link.intents(),
        [Intent::Park {
            pane: wire(b),
            reason: ParkReason::CtrlZ,
        }]
    );
    assert!(typed_b.take().is_empty(), "the program saw nothing");
    // The daemon's document: b parked, its slot closed, a focused.
    park_in(&mut l, b, ParkReason::CtrlZ);
    link.push(layout_with_facts(l, 2, &[a, b]));
    w.on_wake(&mut host, Instant::now());
    assert_eq!(w.focused_pane(), a);
    assert_eq!(w.parked_panes(), [b]);
    // The second press is the undo, sent for b; a's program sees nothing.
    press_ctrl_z(&mut w, &mut host);
    assert_eq!(
        link.intents().last(),
        Some(&Intent::UndoPark { pane: wire(b) })
    );
    assert!(typed_a.take().is_empty());
    assert!(typed_b.take().is_empty(), "not before the daemon's answer");
}

/// The undo's Ctrl+Z goes to the parked pane once the daemon applied the
/// undo, even before its document arrives; a refused undo sends ^Z to no
/// program and says there was nothing to undo.
#[test]
fn the_undo_ctrl_z_goes_to_the_parked_pane() {
    let Running {
        mut w,
        mut host,
        link,
        typed_a,
        b,
        typed_b,
        _feeds,
        ..
    } = running_session();
    press_ctrl_z(&mut w, &mut host);
    press_ctrl_z(&mut w, &mut host);
    assert_eq!(
        link.intents().last(),
        Some(&Intent::UndoPark { pane: wire(b) })
    );
    link.push(SessionUpdate::IntentResult {
        id: link.last_id(),
        outcome: IntentOutcome::Applied { rev: 3 },
    });
    w.on_wake(&mut host, Instant::now());
    assert_eq!(typed_b.take(), b"\x1a");
    assert!(typed_a.take().is_empty());
    // Refused: nothing is typed anywhere.
    press_ctrl_z(&mut w, &mut host);
    press_ctrl_z(&mut w, &mut host);
    assert_eq!(
        link.intents().last(),
        Some(&Intent::UndoPark { pane: wire(b) })
    );
    link.push(SessionUpdate::IntentResult {
        id: link.last_id(),
        outcome: IntentOutcome::Failed("nothing to undo".into()),
    });
    w.on_wake(&mut host, Instant::now());
    assert!(typed_b.take().is_empty());
    assert!(typed_a.take().is_empty());
    assert_eq!(
        w.banner(),
        Some("Nothing to undo. Click a card in the tray to bring a parked pane back.")
    );
}

/// The restore actions in a session window: `restore_parked` and its old
/// name `restore_parked_split` beside the focused pane, `restore_parked_here`
/// a swap, `restore_parked_tab` a new tab.
#[test]
fn restore_actions_in_a_session_window_map_to_beside_here_tab() {
    use crabitty_session_proto::intent::{RestoreHow, TaskSelector};
    let (mut w, mut host, link, _l, _a, b) = parked_session(padless());
    let from = link.intents().len();
    for id in [
        "restore_parked",
        "restore_parked_split",
        "restore_parked_here",
        "restore_parked_tab",
    ] {
        run(&mut w, &mut host, &format!("{id}:id={}", b.0));
    }
    let how: Vec<RestoreHow> = sent_since(&link, from)
        .into_iter()
        .map(|i| match i {
            Intent::RestoreParked { selector, how } => {
                assert_eq!(selector, TaskSelector::Pane(wire(b)));
                how
            }
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        how,
        [
            RestoreHow::Split,
            RestoreHow::Split,
            RestoreHow::Replace,
            RestoreHow::Tab
        ]
    );
    // Nothing changes before the daemon's document.
    assert_eq!(w.parked_panes(), [b]);
}

/// A link in a window of another account's session is never opened or
/// revealed, whatever the link policy decided; the owner's own window
/// opens the same link.
#[test]
fn a_window_as_a_guest_opens_no_link() {
    use crate::links::OpenDecision;
    let (mut w, mut host, _, _) = guest_window();
    for d in [
        OpenDecision::Open("https://x.test/".into()),
        OpenDecision::Open("file:///etc/shadow".into()),
        OpenDecision::Reveal("/etc".into()),
    ] {
        w.act_on_link(&mut host, d);
        assert_eq!(
            w.banner(),
            Some("Link not opened: it comes from another account's session")
        );
    }
    // The answer to a question asked before (a "yes" that arrives late)
    // opens nothing either.
    w.answer_link(&mut host, "https://x.test/", true);
    assert!(host.opened.is_empty() && host.revealed.is_empty());
    assert!(host.confirms.is_empty());
    // The owner's own window.
    let link = FakeLink::default();
    let (mut w, mut host) = window(&link);
    w.act_on_link(&mut host, OpenDecision::Open("https://x.test/".into()));
    assert_eq!(host.opened, ["https://x.test/"]);
}

// ------------------------------------------------------------ the label

/// Broken, what the strip cuts from the chip (its state, read-only,
/// independent) would be readable nowhere, or the count of clients would
/// be wrong.
#[test]
fn the_chips_tooltip_says_everything_whole() {
    use crate::session::RosterWho::Device;
    let (mut w, mut host, link, _, _) = attached();
    // The state in a sentence first: the words the chip's check mark
    // stands for in the icon form.
    assert_eq!(
        w.status_tooltip(0).as_deref(),
        Some(
            "Connected to the session work on box.\nSession: work\nComputer: box\nState: connected"
        )
    );
    roster(
        &mut w,
        &mut host,
        &link,
        vec![
            me(Role::ReadWrite),
            member(2, Device, "phone", Role::ReadWrite),
        ],
    );
    let tip = w.status_tooltip(0).unwrap();
    assert!(tip.ends_with("\n2 clients attached"), "{tip}");
    roster(&mut w, &mut host, &link, vec![me(Role::ReadWrite)]);
    let tip = w.status_tooltip(0).unwrap();
    assert!(tip.ends_with("\n1 client attached"), "{tip}");
    link.with(|s| {
        s.info = Some(info(
            Role::ReadOnly,
            ViewMode::Independent,
            ConnectionState::Connected { screen_mode: false },
        ));
    });
    w.on_wake(&mut host, Instant::now());
    let tip = w.status_tooltip(0).unwrap();
    assert!(
        tip.contains("\nRead-only: this window can watch but not type.\n"),
        "{tip}"
    );
    assert!(
        tip.contains("\nIndependent: this window chooses its own tab and pane.\n"),
        "{tip}"
    );
    let chip = w.chrome_model().status[0].text.clone();
    assert!(
        chip.ends_with(" \u{b7} read-only \u{b7} independent"),
        "{chip}"
    );
    // A plain window names itself and says what the name is for.
    let plain = local_window(Config::default());
    let tip = plain.status_tooltip(0).unwrap();
    assert!(
        tip.starts_with(&format!("Window: {}\n", plain.window_name())),
        "{tip}"
    );
}

/// Broken, the label's menu would offer what the daemon refuses (renaming
/// or ending from a read-only or non-admin attachment), or a plain window
/// would offer to become a session where it cannot.
#[test]
fn the_chips_menu_offers_what_this_attachment_may_do() {
    let (mut w, mut host, link, _, _) = attached();
    let rows = |w: &TerminalWindow| {
        menu_rows(&w.chip_menu())
            .into_iter()
            .map(|r| r.map(|(l, e, _)| (l, e)))
            .collect::<Vec<_>>()
    };
    let row = |l: &str, e: bool| Some((l.to_owned(), e));
    assert_eq!(
        rows(&w),
        [
            row("Rename Session\u{2026}", true),
            row("Detach", true),
            row("Overview\u{2026}", true),
            None,
            row("End Session\u{2026}", true),
        ]
    );
    link.with(|s| s.no_admin = true);
    w.on_wake(&mut host, Instant::now());
    assert_eq!(
        rows(&w),
        [
            row("Rename Session\u{2026}", false),
            row("Detach", true),
            row("Overview\u{2026}", true),
            None,
            row("End Session\u{2026}", false),
        ]
    );
    link.with(|s| {
        s.no_admin = false;
        s.info = Some(info(
            Role::ReadOnly,
            ViewMode::Follow,
            ConnectionState::Connected { screen_mode: false },
        ));
    });
    w.on_wake(&mut host, Instant::now());
    assert_eq!(rows(&w)[0], row("Rename Session\u{2026}", false));
    assert_eq!(rows(&w)[4], row("End Session\u{2026}", false));
    let plain = local_window(Config::default());
    assert_eq!(
        rows(&plain),
        [
            row("Rename Window\u{2026}", true),
            row("Make This Window a Session", plain.handover_possible()),
            row("Overview\u{2026}", true),
        ]
    );
}

/// Broken, a click on the chip would do nothing (as before), or the
/// label would not be the window's own kind of item; the sharing pill
/// keeps its index.
#[test]
fn a_click_on_the_label_opens_its_menu() {
    use crate::chrome::{ChromeHit, StatusWidth};
    use crate::input::{MouseInput, MouseInputKind};
    use crabitty_vt_core::input::{Modifiers, MouseButton};
    let (mut w, mut host, _link, _, _) = attached();
    let model = w.chrome_model();
    assert!(model.status[0].clickable);
    assert_eq!(model.status[0].width, StatusWidth::Chip { name: 4 });
    let plain = local_window(Config::default());
    let first = plain.chrome_model().status[0].clone();
    assert!(first.clickable);
    assert_eq!(
        first.width,
        StatusWidth::Chip {
            name: plain.window_name().chars().count()
        }
    );
    let strip = w.strip_layout();
    let (_, r) = *strip.status.iter().find(|(i, _)| *i == 0).unwrap();
    let (x, y) = (
        f64::from(r[0]) + f64::from(r[2]) / 2.0,
        f64::from(r[1]) + f64::from(r[3]) / 2.0,
    );
    assert_eq!(w.chrome_hit(x, y), ChromeHit::Status(0));
    for kind in [
        MouseInputKind::Press(MouseButton::Left),
        MouseInputKind::Release(MouseButton::Left),
    ] {
        w.handle_input(
            &mut host,
            crate::InputEvent::Mouse(MouseInput {
                kind,
                x,
                y,
                mods: Modifiers::NONE,
                clicks: 1,
            }),
        );
    }
    assert_eq!(host.menus.last(), Some(&w.chip_menu()));
}
