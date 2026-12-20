//! The overview as a window mode: opening and closing it, keys and text
//! that never reach a pane, previews that never take a pane's record of
//! changed rows, Enter to a pane of another window, to a parked pane and
//! to a daemon's pane, the focus hint of a new session window, a failed
//! host, the links it drops, a paired session window under its daemon, and
//! what plugins and the session see (nothing). The daemons are a test
//! connector; the panes record what they are sent. No display.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_config::{ActionRef, Config};
use crabitty_render::{Image, Renderer, SoftBackend, SurfaceSize};
use crabitty_session_proto::ids::{
    ClientId, Instance, PaneId as WirePane, SessionId, TabId as WireTab,
};
use crabitty_session_proto::intent::{Intent, SizePolicy};
use crabitty_session_proto::layout::PaneFacts;
use crabitty_session_proto::msg::SessionInfo;
use crabitty_session_proto::overview::{TreePane, TreeSession, TreeTab};
use crabitty_text::{FontConfig, FontSystem, Hinting, Scale};
use crabitty_vt_core::config::EngineRole;
use crabitty_vt_core::input::{Key, KeyEvent, KeyEventKind, Modifiers, MouseButton, NamedKey};
use crabitty_vt_core::{Size, Terminal};

use super::TerminalWindow;
use super::model::{wp, wt};
use super::overview::TEST_CONNECTOR;
use super::overview_model::{NodeKind, PaneSource, Row};
use super::session_picker::KnownDaemon;
use super::session_tests::{FakeLink, NoWake, TestHost, split_layout, window_with};
use crate::input::{ImeEvent, KeyInput, MouseInput, MouseInputKind, ScrollInput};
use crate::launch::{FocusHint, PairedVia, SessionWindow};
use crate::layout::PaneId;
use crate::plugins::PaneAccess as _;
use crate::session::{
    AttachTarget, CallRefused, LayoutView, OverviewAnswer, OverviewLink, OverviewTarget,
    OverviewTree, Role, SessionConnector, SessionLink, SessionUpdate, ViewMode,
};
use crate::{InputEvent, MenuItem, Pane, PaneInput, PaneSource as Source, Waker, WinSize};
use crabitty_session_proto::shown::ShownSession;

// ---------------------------------------------------------------- daemons

/// What the test daemons answer and what they were asked.
#[derive(Default)]
struct Daemons {
    /// A daemon's tree answer (default: no session).
    trees: HashMap<OverviewTarget, Result<OverviewTree, String>>,
    asked: HashMap<OverviewTarget, usize>,
    peeks: HashMap<OverviewTarget, usize>,
    /// Links alive per daemon.
    live: HashMap<OverviewTarget, usize>,
    known: Vec<KnownDaemon>,
    /// Who shows the sessions, sent after each tree (`None`: an older
    /// daemon, which sends nothing).
    shown: HashMap<OverviewTarget, Vec<ShownSession>>,
    /// The raises asked for, and how the daemon answers them (`None`: it
    /// says nothing).
    raises: Vec<Raise>,
    raise_answer: Option<Result<bool, CallRefused>>,
    /// Sessions ended and renamed through the connector.
    ended: Vec<(Option<String>, SessionId)>,
    renamed: Vec<(Option<String>, SessionId, String)>,
    /// Moves asked through the connector (put it back): host, into, what,
    /// confirmed.
    moved: Vec<(
        Option<String>,
        SessionId,
        crabitty_session_proto::move_in::MoveWhat,
        bool,
    )>,
}

/// A raise the overview asked for: session, view, token, tab and pane.
type Raise = (
    SessionId,
    ClientId,
    Option<String>,
    Option<(WireTab, WirePane)>,
);

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<Daemons>>);

impl Fake {
    fn with<R>(&self, f: impl FnOnce(&mut Daemons) -> R) -> R {
        f(&mut self.0.lock().unwrap())
    }
    fn asked(&self, t: &OverviewTarget) -> usize {
        self.with(|d| d.asked.get(t).copied().unwrap_or(0))
    }
    fn peeks(&self, t: &OverviewTarget) -> usize {
        self.with(|d| d.peeks.get(t).copied().unwrap_or(0))
    }
    fn live(&self) -> usize {
        self.with(|d| d.live.values().sum())
    }
    /// Gives the overview of this thread's windows these daemons.
    fn install(&self) {
        let c: Arc<dyn SessionConnector> = Arc::new(self.clone());
        TEST_CONNECTOR.with(|t| *t.borrow_mut() = Some(c));
    }
}

impl SessionConnector for Fake {
    fn list(&self, _: Option<&str>) -> Result<Vec<SessionInfo>, String> {
        Err("not in these tests".into())
    }
    fn end_session(&self, host: Option<&str>, session: SessionId) -> Result<(), String> {
        self.with(|d| d.ended.push((host.map(str::to_owned), session)));
        Ok(())
    }
    fn rename_session(
        &self,
        host: Option<&str>,
        session: SessionId,
        name: &str,
    ) -> Result<(), String> {
        self.with(|d| {
            d.renamed
                .push((host.map(str::to_owned), session, name.to_owned()));
        });
        Ok(())
    }
    fn known_daemons(&self) -> Result<Vec<KnownDaemon>, String> {
        Ok(self.with(|d| d.known.clone()))
    }
    fn move_in(
        &self,
        host: Option<&str>,
        into: SessionId,
        what: crabitty_session_proto::move_in::MoveWhat,
        confirmed: bool,
    ) -> Result<crabitty_session_proto::move_in::MoveOutcome, String> {
        self.with(|d| {
            d.moved
                .push((host.map(str::to_owned), into, what, confirmed));
        });
        Ok(crabitty_session_proto::move_in::MoveOutcome::Done {
            session: into,
            name: "build".into(),
            tabs: Vec::new(),
            panes: Vec::new(),
            source_ended: false,
        })
    }
    fn overview(
        &self,
        target: OverviewTarget,
        _waker: Arc<dyn Waker>,
    ) -> Result<Box<dyn OverviewLink>, String> {
        self.with(|d| *d.live.entry(target.clone()).or_default() += 1);
        Ok(Box::new(TestLink {
            target,
            d: self.clone(),
            answers: Vec::new(),
        }))
    }
    fn attach(
        &self,
        _: AttachTarget,
        _: Role,
        _: ViewMode,
        _: Arc<dyn Waker>,
    ) -> Result<Box<dyn SessionLink>, String> {
        Err("not in these tests".into())
    }
}

struct TestLink {
    target: OverviewTarget,
    d: Fake,
    answers: Vec<OverviewAnswer>,
}

impl OverviewLink for TestLink {
    fn ask_tree(&mut self, _dormant: bool) {
        let answer = self.d.with(|d| {
            *d.asked.entry(self.target.clone()).or_default() += 1;
            d.trees
                .get(&self.target)
                .cloned()
                .unwrap_or(Ok(OverviewTree::Tree {
                    sessions: Vec::new(),
                    truncated: false,
                }))
        });
        self.answers.push(OverviewAnswer::Tree(answer));
        if let Some(list) = self.d.with(|d| d.shown.get(&self.target).cloned()) {
            self.answers.push(OverviewAnswer::Shown(list));
        }
    }
    fn raise_view(
        &mut self,
        session: SessionId,
        client: ClientId,
        token: Option<String>,
        focus: Option<(WireTab, WirePane)>,
    ) -> Result<u32, CallRefused> {
        let (n, answer) = self.d.with(|d| {
            d.raises.push((session, client, token, focus));
            (d.raises.len(), d.raise_answer)
        });
        let call = u32::try_from(n).unwrap();
        if let Some(result) = answer {
            self.answers
                .push(OverviewAnswer::RaiseDone { call, result });
        }
        Ok(call)
    }
    fn ask_peek(&mut self, session: SessionId, pane: WirePane) {
        self.d
            .with(|d| *d.peeks.entry(self.target.clone()).or_default() += 1);
        self.answers.push(OverviewAnswer::Peek {
            session,
            pane,
            result: Err("No preview: a test.".into()),
        });
    }
    fn take_answers(&mut self) -> Vec<OverviewAnswer> {
        std::mem::take(&mut self.answers)
    }
}

impl Drop for TestLink {
    fn drop(&mut self) {
        self.d.with(|d| {
            if let Some(n) = d.live.get_mut(&self.target) {
                *n -= 1;
            }
        });
    }
}

fn info(id: u64, name: &str) -> SessionInfo {
    SessionInfo {
        id: SessionId(id),
        name: name.into(),
        tabs: 1,
        panes: 1,
        cols: 80,
        rows: 24,
        policy: SizePolicy::Smallest,
        clients: 0,
        created_ms: 0,
        last_attached_ms: None,
        dormant: false,
        tmux: false,
        last_active_ms: None,
        running: false,
    }
}

/// A session of one tab (`tab`) of one focused pane (`pane`).
fn tree(session: u64, name: &str, tab: u64, pane: u64) -> OverviewTree {
    OverviewTree::Tree {
        sessions: vec![TreeSession {
            info: info(session, name),
            tabs: vec![TreeTab {
                tab: WireTab(tab),
                name: None,
                active: true,
                panes: vec![TreePane {
                    pane: WirePane(pane),
                    title: "vim".into(),
                    cwd: None,
                    program: "vim".into(),
                    cols: 80,
                    rows: 24,
                    focused: true,
                    running: Some(true),
                    exited: false,
                    command_since_ms: None,
                }],
            }],
            parked: Vec::new(),
        }],
        truncated: false,
    }
}

// ---------------------------------------------------------------- windows

/// What a pane's program was sent.
#[derive(Debug, Default)]
struct Rec(Mutex<Vec<u8>>);

impl Rec {
    fn take(&self) -> Vec<u8> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

impl Source for Rec {
    fn write(&self, bytes: Vec<u8>) {
        self.0.lock().unwrap().extend(bytes);
    }
    fn resize(&self, _: WinSize) {}
    fn terminate(&self) {}
    fn engine_role(&self) -> EngineRole {
        EngineRole::Owner
    }
}

type Made = Arc<Mutex<Vec<(PaneId, PaneInput, Arc<Rec>)>>>;

fn pane(config: &Config, cols: u16, rows: u16) -> (Pane, PaneInput, Arc<Rec>) {
    let engine = crate::apply::engine_config(config, Size::new(cols, rows));
    let rec = Arc::new(Rec::default());
    let (pane, input) = Pane::from_source(Terminal::new(engine), rec.clone(), Arc::new(NoWake));
    (pane, input, rec)
}

fn fonts() -> FontSystem {
    let fc = FontConfig {
        families: vec!["TestMono".into()],
        size_pt: 12.0,
        hinting: Hinting::None,
        ..FontConfig::default()
    };
    FontSystem::new(
        &fc,
        Scale(1.0),
        Some(&crabitty_text::test_fonts::mono_record()),
    )
    .expect("test font loads")
}

/// A plain window whose panes record what they are sent; new tabs and
/// splits get such panes too.
struct Win {
    w: TerminalWindow,
    host: TestHost,
    made: Made,
    /// The first pane's input and source.
    input: PaneInput,
    rec: Arc<Rec>,
    /// One backend for every frame (it keeps the glyph atlas).
    backend: SoftBackend,
}

impl Win {
    fn new() -> Self {
        let mut config = Config::default();
        config.window.padding = 0;
        config.cursor.blink = false;
        let (first, input, rec) = pane(&config, 80, 24);
        let surface = SurfaceSize {
            width: 1000,
            height: 700,
            scale: Scale(1.0),
        };
        let renderer = Renderer::new(fonts(), crate::apply::render_options(&config), surface);
        let mut w = TerminalWindow::new(config, first, renderer);
        w.disable_discovery();
        w.set_pty_resize_debounce(Duration::ZERO);
        let made: Made = Arc::new(Mutex::new(Vec::new()));
        let m = made.clone();
        w.set_pane_spawner(Box::new(move |req: &crate::instance::PaneRequest| {
            let (p, i, r) = pane(&req.config, req.size.cols, req.size.rows);
            m.lock().unwrap().push((PaneId(0), i, r));
            Ok(p)
        }));
        Self {
            w,
            host: TestHost::default(),
            made,
            input,
            rec,
            backend: SoftBackend::new(),
        }
    }

    /// Another window of the same process.
    fn beside(a: &Self) -> Self {
        let mut b = Self::new();
        b.w.share_process_state(a.w.process.clone());
        b
    }

    fn wake(&mut self) {
        self.w.on_wake(&mut self.host, Instant::now());
    }

    /// A wake `secs` seconds from now: whatever the overview waits for is
    /// due.
    fn later(&mut self, secs: u64) {
        self.w
            .on_wake(&mut self.host, Instant::now() + Duration::from_secs(secs));
        self.w
            .overview_wake(&mut self.host, Instant::now() + Duration::from_secs(secs));
    }

    fn act(&mut self, action: &str) {
        let a = ActionRef::parse(action).expect("valid action");
        self.w.perform(&mut self.host, &a).expect("the action runs");
    }

    fn key(&mut self, key: Key, mods: Modifiers, text: &str) {
        for kind in [KeyEventKind::Press, KeyEventKind::Release] {
            let event = KeyEvent {
                key,
                mods,
                kind,
                shifted: None,
                base_layout: None,
                text: if kind == KeyEventKind::Press {
                    text.into()
                } else {
                    String::new()
                },
            };
            self.w.handle_input(
                &mut self.host,
                InputEvent::Key(KeyInput {
                    event,
                    physical: None,
                }),
            );
        }
    }

    fn named(&mut self, n: NamedKey) {
        self.key(Key::Named(n), Modifiers::NONE, "");
    }

    fn typed(&mut self, s: &str) {
        for c in s.chars() {
            self.key(Key::Char(c), Modifiers::NONE, &c.to_string());
        }
    }

    fn rows(&self) -> Vec<Row> {
        self.w.overview().expect("open").rows().to_vec()
    }

    /// Selects the first row `f` likes.
    fn select(&mut self, f: impl Fn(&Row) -> bool) {
        let i = self
            .rows()
            .iter()
            .position(f)
            .unwrap_or_else(|| panic!("no such row in {:#?}", self.rows()));
        self.w.overview_test_select(&mut self.host, i);
    }

    fn filter(&self) -> String {
        self.w.overview().expect("open").filter().to_owned()
    }

    fn render(&mut self) {
        let mut img = Image::new(1, 1);
        self.w
            .render(&mut self.backend, &mut img, Instant::now())
            .expect("soft backend draws");
    }
}

fn local_pane(row: &Row, window: crate::layout::WindowId, pane: PaneId) -> bool {
    matches!(&row.kind, NodeKind::Pane { source: PaneSource::Local { window: w, pane: p }, .. }
        if *w == window && *p == pane)
}

// ------------------------------------------------------------------ tests

#[test]
fn overview_opens_from_the_action_and_the_new_tab_menu() {
    Fake::default().install();
    let mut a = Win::new();
    a.wake();
    // The action, again to close it.
    a.act("open_overview");
    assert!(a.w.overview_open());
    a.act("open_overview");
    assert!(!a.w.overview_open());
    // The new-tab menu: right after "Sessions…", with its chord.
    let menu = a.w.profile_menu();
    let items: Vec<(String, String, Option<String>, bool)> = menu
        .iter()
        .filter_map(|i| match i {
            MenuItem::Action {
                label,
                action,
                chord,
                enabled,
            } => Some((
                label.clone(),
                action.as_str().to_owned(),
                chord.clone(),
                *enabled,
            )),
            MenuItem::Separator => None,
        })
        .collect();
    let at = items
        .iter()
        .position(|i| i.0 == "Sessions\u{2026}")
        .expect("Sessions… is in the menu");
    let (label, action, chord, enabled) = items[at + 1].clone();
    assert_eq!(
        (label.as_str(), action.as_str()),
        ("Overview\u{2026}", "open_overview")
    );
    assert!(enabled && chord.is_some(), "{items:?}");
    a.act(&action);
    assert!(a.w.overview_open());
    // The palette lists the action with its title.
    let entries = a.w.registry().palette_entries(
        crate::palette::PaletteMode::Actions,
        Some(a.w.keymap()),
        &[],
    );
    assert!(
        entries
            .iter()
            .any(|e| e.action.id() == "open_overview" && e.title == "Overview\u{2026}")
    );
    // Esc on an empty filter closes it; the chord opens it again.
    a.named(NamedKey::Escape);
    assert!(!a.w.overview_open());
    let cs = Modifiers(Modifiers::CTRL.0 | Modifiers::SHIFT.0);
    a.key(Key::Char(' '), cs, "");
    assert!(a.w.overview_open(), "Ctrl+Shift+Space opens it");
    a.key(Key::Char(' '), cs, "");
    assert!(!a.w.overview_open(), "and closes it");
}

#[test]
fn keys_do_not_reach_panes_while_open() {
    Fake::default().install();
    let mut a = Win::new();
    a.wake();
    a.act("open_overview");
    a.wake();
    a.rec.take();
    a.typed("x");
    a.named(NamedKey::Down);
    a.named(NamedKey::Up);
    a.named(NamedKey::F(5));
    a.key(Key::Char('c'), Modifiers::CTRL, "");
    // Bound to paste: swallowed, nothing is read.
    let cs = Modifiers(Modifiers::CTRL.0 | Modifiers::SHIFT.0);
    a.key(Key::Char('v'), cs, "");
    a.w.handle_input(&mut a.host, InputEvent::Ime(ImeEvent::Commit("y".into())));
    for kind in [
        MouseInputKind::Press(MouseButton::Left),
        MouseInputKind::Release(MouseButton::Left),
    ] {
        a.w.handle_input(
            &mut a.host,
            InputEvent::Mouse(MouseInput {
                kind,
                x: 900.0,
                y: 400.0,
                mods: Modifiers::NONE,
                clicks: 1,
            }),
        );
    }
    a.w.handle_input(
        &mut a.host,
        InputEvent::Scroll(ScrollInput {
            lines: 3.0,
            columns: 0.0,
            x: 900.0,
            y: 400.0,
            mods: Modifiers::NONE,
            precise: false,
        }),
    );
    a.later(1);
    assert!(a.rec.take().is_empty(), "nothing reached the pane");
    assert!(a.host.reads.is_empty(), "no paste was asked for");
    assert_eq!(a.filter(), "xy");
    // Esc clears the filter, then closes; typing reaches the pane again.
    a.named(NamedKey::Escape);
    assert!(a.w.overview_open());
    a.named(NamedKey::Escape);
    assert!(!a.w.overview_open());
    a.typed("z");
    assert_eq!(a.rec.take(), b"z");
}

#[test]
fn the_filter_takes_typed_text_and_ime_text() {
    Fake::default().install();
    let mut a = Win::new();
    a.wake();
    a.act("open_overview");
    a.typed("ab");
    a.w.handle_input(
        &mut a.host,
        InputEvent::Ime(ImeEvent::Commit("\u{e9}\u{7}".into())),
    );
    assert_eq!(a.filter(), "ab\u{e9}");
    a.named(NamedKey::Backspace);
    assert_eq!(a.filter(), "ab");
    // Ctrl and a letter types nothing.
    a.key(Key::Char('k'), Modifiers::CTRL, "k");
    assert_eq!(a.filter(), "ab");
    assert!(a.rec.take().is_empty());
}

#[test]
fn previewing_a_pane_of_another_window_does_not_steal_its_damage() {
    Fake::default().install();
    let mut a = Win::new();
    let mut b = Win::beside(&a);
    a.wake();
    b.input.feed(b"hello from b\r\n");
    b.wake();
    let (bw, bp) = (b.w.id(), b.w.focused_pane());
    let damage =
        |b: &Win| -> Vec<u16> { b.w.pane_by_id(bp).unwrap().lock().damage().rows().collect() };
    let before = damage(&b);
    assert!(!before.is_empty());
    a.act("open_overview");
    a.wake();
    a.select(|r| local_pane(r, bw, bp));
    a.later(1);
    let p = a.w.overview().unwrap().preview().unwrap().clone();
    assert!(p.ready, "{p:?}");
    a.render();
    a.render();
    // The other window's pane still has its record of changed rows.
    assert_eq!(damage(&b), before);
    let (_, cells, _) = a.w.overview_preview_cells().expect("a preview is shown");
    let text: Vec<String> = cells.iter().map(|r| r.concat()).collect();
    assert!(text.iter().any(|r| r.contains("hello from b")), "{text:?}");
}

#[test]
fn enter_on_a_pane_of_another_window_asks_that_window_to_focus_it() {
    Fake::default().install();
    let mut a = Win::new();
    let mut b = Win::beside(&a);
    let first_tab = b.w.active_tab();
    let first_pane = b.w.focused_pane();
    b.act("new_tab");
    assert_ne!(b.w.active_tab(), first_tab);
    b.wake();
    a.wake();
    a.act("open_overview");
    a.wake();
    a.select(|r| local_pane(r, b.w.id(), first_pane));
    a.named(NamedKey::Enter);
    assert!(!a.w.overview_open(), "Enter closes the overview");
    assert!(b.host.presented.is_empty());
    b.wake();
    assert_eq!(b.w.active_tab(), first_tab);
    assert_eq!(b.w.focused_pane(), first_pane);
    assert_eq!(b.host.presented, vec![None], "brought to the front");
    // A window that has closed meanwhile: said so.
    let mut c = Win::beside(&a);
    c.wake();
    a.act("open_overview");
    a.wake();
    let (cw, cp) = (c.w.id(), c.w.focused_pane());
    a.select(|r| local_pane(r, cw, cp));
    drop(c);
    a.named(NamedKey::Enter);
    assert_eq!(a.w.banner(), Some("That window has closed."));
}

#[test]
fn enter_on_a_parked_pane_restores_it_beside() {
    Fake::default().install();
    let mut a = Win::new();
    a.act("split_right");
    assert_eq!(a.w.pane_ids().len(), 2);
    let parked = a.w.focused_pane();
    a.act("park_pane");
    assert_eq!(a.w.parked_panes(), vec![parked]);
    assert_eq!(a.w.pane_ids().len(), 1);
    a.wake();
    a.act("open_overview");
    a.wake();
    let aw = a.w.id();
    a.select(|r| {
        local_pane(r, aw, parked) && matches!(r.kind, NodeKind::Pane { parked: true, .. })
    });
    a.named(NamedKey::Enter);
    assert!(!a.w.overview_open());
    assert!(a.w.parked_panes().is_empty());
    let panes = a.w.tab_panes(a.w.active_tab());
    assert_eq!(panes.len(), 2, "beside the focused pane, nothing closed");
    assert!(panes.contains(&parked));
    assert_eq!(a.w.focused_pane(), parked);
}

#[test]
fn enter_on_a_daemon_pane_requests_a_session_window_with_the_pane_to_focus() {
    let fake = Fake::default();
    fake.with(|d| {
        d.trees
            .insert(OverviewTarget::Local, Ok(tree(3, "work", 7, 9)));
    });
    fake.install();
    let mut a = Win::new();
    a.wake();
    a.act("open_overview");
    a.wake();
    assert_eq!(fake.asked(&OverviewTarget::Local), 1);
    // Sessions show their panes as the overview opens.
    a.select(|r| matches!(&r.kind, NodeKind::Session { name, .. } if name == "work"));
    assert!(
        a.rows()
            .iter()
            .any(|r| r.expanded
                && matches!(&r.kind, NodeKind::Session { name, .. } if name == "work"))
    );
    a.select(|r| {
        matches!(&r.kind, NodeKind::Pane { source: PaneSource::Remote { pane, .. }, .. }
            if *pane == WirePane(9))
    });
    // Its preview is a peek on the daemon's link.
    a.later(2);
    assert_eq!(fake.peeks(&OverviewTarget::Local), 1);
    a.named(NamedKey::Enter);
    assert!(!a.w.overview_open());
    let want = SessionWindow {
        session: Some("work".into()),
        focus: Some(Box::new(FocusHint::Pane {
            tab: WireTab(7),
            pane: WirePane(9),
        })),
        ..SessionWindow::default()
    };
    let got = a.host.windows.last().and_then(|r| r.session.clone());
    assert_eq!(got.as_ref(), Some(&want));
    // The hint stays in this process: the command line has none of it.
    let plain = SessionWindow {
        focus: None,
        ..want.clone()
    };
    assert_eq!(want.gui_args(), plain.gui_args());
}

#[test]
fn the_focus_hint_is_applied_once() {
    Fake::default().install();
    let link = FakeLink::default();
    let mut c = Config::default();
    c.window.padding = 0;
    let (mut w, mut host) = window_with(c, &link);
    let (l, a, b) = split_layout();
    // The daemon's ids are not this process's.
    let facts = |p: PaneId| PaneFacts {
        pane: WirePane(p.0 + 1000),
        instance: Instance(1),
        profile: None,
        program: "sh".into(),
        integrated: false,
        exited: None,
        command_since_ms: None,
        program_running: None,
        monitor_activity: false,
        monitor_silence_s: 0,
    };
    let view = |rev: u64| {
        SessionUpdate::Layout(Box::new(LayoutView {
            name: "work".into(),
            layout: l.clone(),
            rev,
            facts: vec![(a, facts(a)), (b, facts(b))],
            daemon_now_ms: 0,
            received: Instant::now(),
        }))
    };
    w.session.as_mut().unwrap().focus_hint = Some(FocusHint::Pane {
        tab: WireTab(55),
        pane: WirePane(a.0 + 1000),
    });
    link.push(view(1));
    w.on_wake(&mut host, Instant::now());
    let tab = w.active_tab();
    assert_eq!(
        link.intents(),
        vec![
            Intent::GotoTab { tab: wt(tab) },
            Intent::FocusPane { pane: wp(a) }
        ]
    );
    // A later document applies nothing.
    link.push(view(2));
    w.on_wake(&mut host, Instant::now());
    assert_eq!(link.intents().len(), 2);
    assert!(w.session.as_ref().unwrap().focus_hint.is_none());
}

#[test]
fn a_failed_host_is_not_asked_again_until_refreshed() {
    let fake = Fake::default();
    let host = OverviewTarget::Ssh("box".into());
    fake.with(|d| {
        d.trees
            .insert(host.clone(), Err("Cannot list sessions: no route.".into()));
    });
    fake.install();
    let mut a = Win::new();
    a.wake();
    a.act("open_overview");
    a.wake();
    // "Another host…" answered: listed, expanded, asked once.
    assert!(a.w.overview_daemon_chosen(&mut a.host, host.clone()));
    assert_eq!(fake.asked(&host), 1);
    a.wake();
    assert!(
        a.rows()
            .iter()
            .any(|r| r.title == "Cannot list sessions: no route."),
        "{:#?}",
        a.rows()
    );
    // Time passes: it is not asked again; the local daemon, which
    // answered, is asked on its own time.
    let local = fake.asked(&OverviewTarget::Local);
    a.later(30);
    a.later(60);
    assert_eq!(fake.asked(&host), 1);
    assert!(fake.asked(&OverviewTarget::Local) > local);
    // Ctrl+R asks again.
    a.key(Key::Char('r'), Modifiers::CTRL, "");
    assert_eq!(fake.asked(&host), 2);
    a.later(30);
    assert_eq!(fake.asked(&host), 2);
    // Collapsed and expanded again: asked again.
    a.select(|r| matches!(&r.kind, NodeKind::Daemon { which } if *which == host));
    a.named(NamedKey::Left);
    a.named(NamedKey::Right);
    assert_eq!(fake.asked(&host), 3);
}

#[test]
fn closing_the_overview_drops_its_links() {
    let fake = Fake::default();
    fake.install();
    let mut a = Win::new();
    a.wake();
    a.act("open_overview");
    assert_eq!(fake.live(), 1, "the local daemon's link");
    assert!(a.w.overview_daemon_chosen(&mut a.host, OverviewTarget::Ssh("h2".into())));
    assert_eq!(fake.live(), 2);
    a.wake();
    a.render();
    a.named(NamedKey::Escape);
    assert!(!a.w.overview_open());
    assert_eq!(fake.live(), 0, "every link went with it");
    // Not open: a host typed in the prompt goes to the session picker.
    assert!(!a.w.overview_daemon_chosen(&mut a.host, OverviewTarget::Ssh("h3".into())));
    assert_eq!(fake.live(), 0);
    // The panes draw again.
    a.render();
}

#[test]
fn a_paired_session_window_is_listed_under_its_daemon() {
    let fake = Fake::default();
    let sel = "07".repeat(16);
    let paired = OverviewTarget::Paired {
        sel: sel.clone(),
        via: Some(PairedVia::Hosted),
        name: "box".into(),
    };
    fake.with(|d| {
        d.known = vec![KnownDaemon {
            key_id: [7; 16],
            name: "box".into(),
            hosted: true,
            role: "read-write".into(),
            ..KnownDaemon::default()
        }];
        d.trees.insert(paired.clone(), Ok(tree(4, "work", 1, 2)));
    });
    fake.install();
    let link = FakeLink::default();
    let mut c = Config::default();
    c.window.padding = 0;
    let (mut w, mut host) = window_with(c, &link);
    // Opened as `attach -D` would open it.
    w.session.as_mut().unwrap().target = Some(SessionWindow {
        session: Some("work".into()),
        paired: Some(sel.clone()),
        via: Some(PairedVia::Hosted),
        ..SessionWindow::default()
    });
    w.on_wake(&mut host, Instant::now());
    let me = w.id();
    let mine = w
        .overview_windows()
        .into_iter()
        .find(|l| l.id == me)
        .and_then(|l| l.session)
        .expect("a session window");
    assert_eq!(mine.daemon, paired);
    assert_eq!(mine.name, "work");
    // In the overview: under the paired daemon once it answered.
    let perform = |w: &mut TerminalWindow, host: &mut TestHost| {
        let a = ActionRef::parse("open_overview").unwrap();
        w.perform(host, &a).unwrap();
    };
    perform(&mut w, &mut host);
    let rows = |w: &TerminalWindow| w.overview().unwrap().rows().to_vec();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !rows(&w)
        .iter()
        .any(|r| matches!(&r.kind, NodeKind::Daemon { which } if *which == paired))
    {
        assert!(Instant::now() < deadline, "the paired daemon is listed");
        std::thread::sleep(Duration::from_millis(20));
        w.on_wake(&mut host, Instant::now());
    }
    let i = rows(&w)
        .iter()
        .position(|r| matches!(&r.kind, NodeKind::Daemon { which } if *which == paired))
        .unwrap();
    w.overview_test_select(&mut host, i);
    w.handle_input(
        &mut host,
        InputEvent::Key(KeyInput {
            event: KeyEvent {
                key: Key::Named(NamedKey::Right),
                mods: Modifiers::NONE,
                kind: KeyEventKind::Press,
                shifted: None,
                base_layout: None,
                text: String::new(),
            },
            physical: None,
        }),
    );
    assert_eq!(fake.asked(&paired), 1);
    w.on_wake(&mut host, Instant::now());
    let tree = w.overview().unwrap().tree().to_vec();
    let here = tree
        .iter()
        .find(|n| n.kind == NodeKind::ThisProcess)
        .unwrap();
    assert!(
        !here
            .children
            .iter()
            .any(|n| matches!(n.kind, NodeKind::Window { window, .. } if window == me)),
        "not under Windows here: {here:#?}"
    );
    let daemon = tree
        .iter()
        .find(|n| matches!(&n.kind, NodeKind::Daemon { which } if *which == paired))
        .unwrap();
    assert!(
        daemon.children.iter().any(
            |n| matches!(&n.kind, NodeKind::Session { name, open_here, .. }
                if name == "work" && *open_here == Some(me))
        ),
        "{daemon:#?}"
    );
}

#[test]
fn the_overview_is_not_in_the_pane_registry_or_the_session_document() {
    Fake::default().install();
    let mut a = Win::new();
    a.act("split_right");
    a.wake();
    let registry = |a: &Win| a.w.process.plugin_panes().panes();
    let document = |w: &TerminalWindow| format!("{:?}", w.session_layout());
    let (reg, doc) = (registry(&a), document(&a.w));
    a.act("open_overview");
    a.wake();
    a.later(1);
    a.render();
    a.wake();
    assert_eq!(registry(&a), reg);
    assert_eq!(document(&a.w), doc);
    assert!(a.made.lock().unwrap().len() == 1, "no pane was started");
    // A session window: opening and moving through the overview sends
    // the daemon nothing.
    let link = FakeLink::default();
    let mut c = Config::default();
    c.window.padding = 0;
    let (mut w, mut host) = window_with(c, &link);
    w.on_wake(&mut host, Instant::now());
    let doc = document(&w);
    let open = ActionRef::parse("open_overview").unwrap();
    w.perform(&mut host, &open).unwrap();
    w.on_wake(&mut host, Instant::now());
    w.overview_wake(&mut host, Instant::now() + Duration::from_secs(2));
    w.perform(&mut host, &open).unwrap();
    assert!(link.intents().is_empty(), "{:?}", link.intents());
    assert_eq!(document(&w), doc);
}

// ------------------------------------------------- bring here and raising

use super::overview::{
    BRING_ALREADY, BRING_GUEST, BRING_NOT_CONNECTED, BRING_OLDER, BRING_OTHER_DAEMON,
    BRING_PLAIN_REMOTE, BRING_SAVED, BRING_TMUX, RAISE_ASKED, brought, end_question, merged_text,
    move_question,
};
use super::overview_model::{BringTarget, OverviewKey};
use crabitty_session_proto::move_in::{MoveOutcome, MoveWhat};
use crabitty_session_proto::msg::{ClientKind, ErrorCode};
use crabitty_session_proto::sharing::RosterWho;
use crabitty_session_proto::shown::ShownView;

use crate::session::{ActivationToken, ConnectionState, SessionInfoView};
use crate::{ClipboardKind, ClipboardToken, ConfirmRequest, Host, PointerShape, PromptId};

/// What the bring link was asked.
#[derive(Default)]
struct Brings {
    /// `move_in` calls: what, select, confirmed.
    moves: Vec<(MoveWhat, bool, bool)>,
    /// `client_place` calls.
    places: Vec<(u64, bool)>,
    /// The feature bits the link says it negotiated.
    features: u64,
    /// `move_in` refuses so.
    refuse: Option<CallRefused>,
}

/// A session link that can bring in (the window tests' link with
/// `move_in`, `client_place` and `features`).
#[derive(Clone, Default)]
struct BringLink {
    inner: FakeLink,
    rec: Arc<Mutex<Brings>>,
}

impl BringLink {
    fn with<R>(&self, f: impl FnOnce(&mut Brings) -> R) -> R {
        f(&mut self.rec.lock().unwrap())
    }
    fn named(name: &str) -> Self {
        let l = Self::default();
        l.inner.with(|s| {
            s.info = Some(SessionInfoView {
                name: name.into(),
                host: "box".into(),
                alias: None,
                role: Role::ReadWrite,
                view: ViewMode::Follow,
                state: ConnectionState::Connected { screen_mode: false },
                tmux: false,
            });
        });
        l.with(|b| b.features = crabitty_session_proto::features::MOVE_IN);
        l
    }
}

impl SessionLink for BringLink {
    fn info(&self) -> SessionInfoView {
        self.inner.info()
    }
    fn send_intent(&self, i: Intent) -> crate::session::IntentId {
        self.inner.send_intent(i)
    }
    fn take_updates(&self) -> Vec<SessionUpdate> {
        self.inner.take_updates()
    }
    fn report_area(&self, cols: u16, rows: u16, cell_px: (u16, u16)) {
        self.inner.report_area(cols, rows, cell_px);
    }
    fn presence(&self, p: crate::session::Presence) {
        self.inner.presence(p);
    }
    fn answer(&self, a: crate::session::ClientAnswer) {
        self.inner.answer(a);
    }
    fn set_view(&self, v: ViewMode) {
        self.inner.set_view(v);
    }
    fn open_channel(&self, p: &str, n: &str) -> Result<crate::session::ChannelId, String> {
        self.inner.open_channel(p, n)
    }
    fn channel_send(&self, c: crate::session::ChannelId, b: Vec<u8>) {
        self.inner.channel_send(c, b);
    }
    fn detach(&self) {
        self.inner.detach();
    }
    fn guest_of(&self) -> Option<String> {
        self.inner.guest_of()
    }
    fn features(&self) -> u64 {
        self.with(|b| b.features)
    }
    fn move_in(&self, what: MoveWhat, select: bool, confirmed: bool) -> Result<u32, CallRefused> {
        self.with(|b| {
            if let Some(r) = b.refuse {
                return Err(r);
            }
            b.moves.push((what, select, confirmed));
            Ok(u32::try_from(b.moves.len()).unwrap())
        })
    }
    fn client_place(&self, window: u64, raise: bool) -> Result<(), CallRefused> {
        self.with(|b| b.places.push((window, raise)));
        Ok(())
    }
    fn pane_moves(&self) -> bool {
        self.with(|b| b.features & crabitty_session_proto::features::PANE_MOVES != 0)
    }
}

/// A shell that hands out an activation token and keeps the menus'
/// tooltips; everything else as the window tests' host.
#[derive(Default)]
struct TokenHost {
    inner: TestHost,
    token: Option<String>,
    tips: Vec<Vec<Option<String>>>,
}

impl Host for TokenHost {
    fn request_redraw(&mut self) {}
    fn schedule_wake(&mut self, _: Instant) {}
    fn set_title(&mut self, _: &str) {}
    fn bell(&mut self) {}
    fn set_clipboard(&mut self, k: ClipboardKind, t: String) {
        self.inner.set_clipboard(k, t);
    }
    fn read_clipboard(&mut self, k: ClipboardKind, t: ClipboardToken) {
        self.inner.read_clipboard(k, t);
    }
    fn ask_clipboard_read(&mut self, _: PromptId) {}
    fn set_pointer(&mut self, _: PointerShape) {}
    fn set_ime_cursor_area(&mut self, _: [u32; 4]) {}
    fn request_surface_size(&mut self, _: u32, _: u32) {}
    fn set_decorations(&mut self, _: bool) {}
    fn close(&mut self, s: Option<crabitty_pty::ExitStatus>) {
        self.inner.close(s);
    }
    fn confirm(&mut self, id: PromptId, r: &ConfirmRequest) -> bool {
        self.inner.confirm(id, r)
    }
    fn request_window(&mut self, r: crate::instance::WindowRequest) {
        self.inner.request_window(r);
    }
    fn present_window(&mut self, token: Option<&str>) {
        self.inner.present_window(token);
    }
    fn show_menu(&mut self, items: &[MenuItem], x: f64, y: f64) {
        self.inner.show_menu(items, x, y);
    }
    fn show_menu_tipped(&mut self, items: &[MenuItem], tips: &[Option<String>], x: f64, y: f64) {
        self.tips.push(tips.to_vec());
        self.inner.show_menu(items, x, y);
    }
    fn grant_activation(&mut self) -> Option<String> {
        self.token.clone()
    }
}

/// A session window of session `work` on the local daemon, attached
/// through `link`, in a new process of its own.
fn bring_window(link: &BringLink) -> (TerminalWindow, TestHost) {
    let mut config = Config::default();
    config.window.padding = 0;
    let pane = TerminalWindow::session_placeholder(&config, "Connecting", Arc::new(NoWake));
    let surface = SurfaceSize {
        width: 1000,
        height: 700,
        scale: Scale(1.0),
    };
    let renderer = Renderer::new(fonts(), crate::apply::render_options(&config), surface);
    let mut w = TerminalWindow::new(config, pane, renderer);
    w.disable_discovery();
    let mut host = TestHost::default();
    w.attach_session(&mut host, Box::new(link.clone()));
    w.on_wake(&mut host, Instant::now());
    (w, host)
}

/// What to bring: tab 7 of session 3 ("build") of the local daemon.
fn tab_target() -> BringTarget {
    BringTarget {
        daemon: OverviewTarget::Local,
        session: SessionId(3),
        session_name: "build".into(),
        what: MoveWhat::Tab {
            session: SessionId(3),
            tab: WireTab(7),
        },
        label: "logs".into(),
        single_tab: true,
        dormant: false,
        tmux: false,
        open_here: None,
    }
}

fn open_overview(w: &mut TerminalWindow, host: &mut dyn Host) {
    let a = ActionRef::parse("open_overview").unwrap();
    w.perform(host, &a).unwrap();
    w.on_wake(host, Instant::now());
}

#[test]
fn each_refusal_of_a_bring_is_its_sentence() {
    // Broken: a bring the daemon cannot do would be sent anyway, or the
    // person would be told nothing (or the wrong reason).
    Fake::default().install();
    let link = BringLink::named("work");
    let (w, _host) = bring_window(&link);
    let base = tab_target();
    let cases = [
        (
            BringTarget {
                daemon: OverviewTarget::Ssh("box".into()),
                ..base.clone()
            },
            BRING_OTHER_DAEMON,
        ),
        (
            BringTarget {
                dormant: true,
                ..base.clone()
            },
            BRING_SAVED,
        ),
        (
            BringTarget {
                tmux: true,
                ..base.clone()
            },
            BRING_TMUX,
        ),
        (
            BringTarget {
                session_name: "work".into(),
                ..base.clone()
            },
            BRING_ALREADY,
        ),
        (
            BringTarget {
                open_here: Some(w.id()),
                session_name: "other".into(),
                ..base.clone()
            },
            BRING_ALREADY,
        ),
    ];
    for (b, want) in cases {
        assert_eq!(w.bring_refusal(&b), Some(want), "{b:?}");
    }
    assert_eq!(w.bring_refusal(&base), None);
    // An older daemon: no MOVE_IN among the features it gave.
    link.with(|b| b.features = crabitty_session_proto::features::SHOWN);
    assert_eq!(w.bring_refusal(&base), Some(BRING_OLDER));
    link.with(|b| b.features = 0);
    assert_eq!(
        w.bring_refusal(&base),
        None,
        "not known: the daemon decides"
    );
    // Not connected now.
    let mut i = link.info();
    i.state = ConnectionState::Reconnecting {
        next_attempt_ms: 1000,
        unacked_input: 0,
    };
    link.inner.with(|s| s.info = Some(i));
    let (w2, _h2) = bring_window(&link);
    assert_eq!(w2.bring_refusal(&base), Some(BRING_NOT_CONNECTED));
    // Another account's session takes nothing.
    let guest = BringLink::named("work");
    guest.inner.with(|s| s.guest_of = Some("dana".into()));
    let (w3, _h3) = bring_window(&guest);
    assert_eq!(w3.bring_refusal(&base), Some(BRING_GUEST));
    // A plain window takes only this computer's sessions.
    let a = Win::new();
    let remote = BringTarget {
        daemon: OverviewTarget::Ssh("box".into()),
        ..base.clone()
    };
    assert_eq!(a.w.bring_refusal(&remote), Some(BRING_PLAIN_REMOTE));
    // The link refuses: an older daemon said so after all.
    let (mut w4, mut h4) = bring_window(&link_refusing(CallRefused::Unsupported));
    w4.overview_bring(&mut h4, base);
    assert_eq!(w4.banner(), Some(BRING_OLDER));
}

fn link_refusing(r: CallRefused) -> BringLink {
    let l = BringLink::named("work");
    l.with(|b| b.refuse = Some(r));
    l
}

#[test]
fn a_bring_asked_first_is_sent_again_confirmed_and_ends_with_a_toast() {
    // Broken: the daemon's question would not be asked, the answer would
    // not be sent confirmed, or a done move would leave the overview open
    // and say nothing.
    Fake::default().install();
    let link = BringLink::named("work");
    let (mut w, mut host) = bring_window(&link);
    open_overview(&mut w, &mut host);
    assert!(w.overview_open());
    w.overview_bring(&mut host, tab_target());
    let what = tab_target().what;
    assert_eq!(link.with(|b| b.moves.clone()), vec![(what, true, false)]);
    // The daemon asks first: its own sentence, as it is.
    let asked = "The session 'build' is open in another window.";
    link.inner.push(SessionUpdate::MovedIn {
        call: 1,
        outcome: MoveOutcome::NeedsConfirm(asked.into()),
    });
    w.on_wake(&mut host, Instant::now());
    let (pid, q) = host.confirms.last().cloned().expect("asked");
    assert_eq!(q, move_question(asked));
    assert_eq!(q.detail, asked);
    w.answer_prompt(&mut host, pid, true);
    assert_eq!(
        link.with(|b| b.moves.clone()),
        vec![(what, true, false), (what, true, true)]
    );
    // Done: the overview closes and says what came.
    link.inner.push(SessionUpdate::MovedIn {
        call: 2,
        outcome: MoveOutcome::Done {
            session: SessionId(1),
            name: "work".into(),
            tabs: vec![WireTab(7)],
            panes: vec![WirePane(70)],
            source_ended: false,
        },
    });
    w.on_wake(&mut host, Instant::now());
    assert!(!w.overview_open());
    assert_eq!(w.toast(), Some(brought("logs", true).as_str()));
    // A refusal is the daemon's sentence as it is.
    w.overview_bring(&mut host, tab_target());
    let refused = "The tab has gone.";
    link.inner.push(SessionUpdate::MovedIn {
        call: 3,
        outcome: MoveOutcome::Refused {
            code: ErrorCode::NotFound,
            text: refused.into(),
        },
    });
    w.on_wake(&mut host, Instant::now());
    assert_eq!(w.banner(), Some(refused));
    // A call the overview did not send is left alone.
    link.inner.push(SessionUpdate::MovedIn {
        call: 99,
        outcome: MoveOutcome::Refused {
            code: ErrorCode::NotFound,
            text: "not ours".into(),
        },
    });
    w.on_wake(&mut host, Instant::now());
    assert_eq!(w.banner(), Some(refused));
}

#[test]
fn shift_enter_and_space_bring_the_selected_row() {
    // Broken: the keys would not reach the bring, or would type into the
    // filter.
    let fake = Fake::default();
    fake.with(|d| {
        d.trees
            .insert(OverviewTarget::Local, Ok(tree(3, "build", 7, 9)));
    });
    fake.install();
    let link = BringLink::named("work");
    let (mut w, mut host) = bring_window(&link);
    open_overview(&mut w, &mut host);
    let rows = w.overview().unwrap().rows().to_vec();
    let i = rows
        .iter()
        .position(|r| matches!(&r.kind, NodeKind::Tab) && r.id.0.ends_with("/t7"))
        .unwrap_or_else(|| panic!("{rows:#?}"));
    w.overview_test_select(&mut host, i);
    let key =
        |w: &mut TerminalWindow, host: &mut TestHost, key: Key, mods: Modifiers, text: &str| {
            w.handle_input(
                host,
                InputEvent::Key(KeyInput {
                    event: KeyEvent {
                        key,
                        mods,
                        kind: KeyEventKind::Press,
                        shifted: None,
                        base_layout: None,
                        text: text.into(),
                    },
                    physical: None,
                }),
            );
        };
    key(
        &mut w,
        &mut host,
        Key::Named(NamedKey::Enter),
        Modifiers::SHIFT,
        "",
    );
    key(&mut w, &mut host, Key::Char(' '), Modifiers::NONE, " ");
    let what = MoveWhat::Tab {
        session: SessionId(3),
        tab: WireTab(7),
    };
    assert_eq!(
        link.with(|b| b.moves.clone()),
        vec![(what, true, false), (what, true, false)]
    );
    assert_eq!(w.overview().unwrap().filter(), "");
}

#[test]
fn a_raise_carries_the_token_and_falls_back_to_a_window() {
    // Broken: another process's window would not be asked to come
    // forward, the token would be lost, or a raise that was not sent would
    // leave the person with nothing.
    let me = crate::session::process_tag();
    let mut other = me;
    other[0] ^= 0xff;
    let raisable = ShownView {
        client: ClientId(40),
        kind: ClientKind::Gui,
        who: RosterWho::Owner,
        role: Role::ReadWrite,
        connected: true,
        process: Some(other),
        window: Some(3),
        raise: true,
    };
    for answer in [Ok(true), Ok(false)] {
        let fake = Fake::default();
        fake.with(|d| {
            d.trees
                .insert(OverviewTarget::Local, Ok(tree(3, "build", 7, 9)));
            d.shown.insert(
                OverviewTarget::Local,
                vec![ShownSession {
                    session: SessionId(3),
                    views: vec![raisable.clone()],
                }],
            );
            d.raise_answer = Some(answer);
        });
        fake.install();
        let mut a = Win::new();
        let mut host = TokenHost {
            token: Some("tok-1".into()),
            ..TokenHost::default()
        };
        a.w.on_wake(&mut host, Instant::now());
        open_overview(&mut a.w, &mut host);
        let rows = a.w.overview().unwrap().rows().to_vec();
        let i = rows
            .iter()
            .position(|r| matches!(&r.kind, NodeKind::Pane { source: PaneSource::Remote { pane, .. }, .. } if *pane == WirePane(9)))
            .unwrap();
        a.w.overview_test_select(&mut host, i);
        a.w.handle_input(
            &mut host,
            InputEvent::Key(KeyInput {
                event: KeyEvent {
                    key: Key::Named(NamedKey::Enter),
                    mods: Modifiers::NONE,
                    kind: KeyEventKind::Press,
                    shifted: None,
                    base_layout: None,
                    text: String::new(),
                },
                physical: None,
            }),
        );
        assert_eq!(
            fake.with(|d| d.raises.clone()),
            vec![(
                SessionId(3),
                ClientId(40),
                Some("tok-1".into()),
                Some((WireTab(7), WirePane(9)))
            )]
        );
        a.w.overview_wake(&mut host, Instant::now());
        assert!(!a.w.overview_open(), "{answer:?}");
        if answer == Ok(true) {
            assert_eq!(a.w.toast(), Some(RAISE_ASKED));
            assert!(host.inner.windows.is_empty());
        } else {
            let w = host.inner.windows.last().and_then(|r| r.session.clone());
            let w = w.expect("a window of this process instead");
            assert_eq!(w.session.as_deref(), Some("build"));
            assert_eq!(w.note.as_deref(), Some("Also open in: another window."));
        }
    }
}

#[test]
fn enter_to_another_window_passes_the_token_to_its_present() {
    // Broken: the other window would come forward without the asking
    // window's token, and a compositor that guards focus would refuse it.
    Fake::default().install();
    let mut a = Win::new();
    let mut b = Win::beside(&a);
    b.wake();
    let mut host = TokenHost {
        token: Some("tok-2".into()),
        ..TokenHost::default()
    };
    a.w.on_wake(&mut host, Instant::now());
    open_overview(&mut a.w, &mut host);
    let (bw, bp) = (b.w.id(), b.w.focused_pane());
    let i =
        a.w.overview()
            .unwrap()
            .rows()
            .iter()
            .position(|r| local_pane(r, bw, bp))
            .unwrap();
    a.w.overview_test_select(&mut host, i);
    a.w.overview_keys_for_test(&mut host, vec![OverviewKey::Enter]);
    b.wake();
    assert_eq!(b.host.presented, vec![Some("tok-2".to_owned())]);
}

#[test]
fn a_raise_asked_by_another_client_presents_with_its_token() {
    // Broken: the window asked to come forward would stay where it is, or
    // come without the token.
    Fake::default().install();
    let link = BringLink::named("work");
    let (mut w, mut host) = bring_window(&link);
    link.inner.push(SessionUpdate::RaiseAsked {
        token: Some(ActivationToken("tok-3".into())),
        focus: None,
    });
    w.on_wake(&mut host, Instant::now());
    assert_eq!(host.presented, vec![Some("tok-3".to_owned())]);
}

#[test]
fn the_note_shows_once_the_window_has_attached() {
    // Broken: the note would never show, show before the window shows the
    // session (lost behind "Connecting"), or show again at each reconnect;
    // or the daemon would not learn which window shows the session.
    Fake::default().install();
    let link = BringLink::named("work");
    let (mut w, mut host) = bring_window(&link);
    w.session.as_mut().unwrap().target = Some(SessionWindow {
        session: Some("work".into()),
        note: Some("Also open in: a phone.".into()),
        ..SessionWindow::default()
    });
    w.on_wake(&mut host, Instant::now());
    assert_eq!(w.toast(), None, "not before it has attached");
    let connected = || SessionUpdate::Connection(ConnectionState::Connected { screen_mode: false });
    link.inner.push(connected());
    w.on_wake(&mut host, Instant::now());
    assert_eq!(w.toast(), Some("Also open in: a phone."));
    assert_eq!(link.with(|b| b.places.clone()), vec![(w.id().0, true)]);
    w.clear_toast();
    link.inner.push(connected());
    w.on_wake(&mut host, Instant::now());
    assert_eq!(w.toast(), None, "once");
    assert_eq!(
        link.with(|b| b.places.len()),
        2,
        "said again after a reconnect"
    );
}

#[test]
fn a_window_whose_session_was_brought_elsewhere() {
    // Broken: the emptied window would stay open beside the window that
    // shows the session now, or say nothing when no window shows it.
    Fake::default().install();
    // No window here shows the session it joined: it says so and offers to
    // go there.
    let link = BringLink::named("work");
    let (mut w, mut host) = bring_window(&link);
    link.inner.push(SessionUpdate::Merged {
        into: SessionId(9),
        into_name: "main".into(),
    });
    w.on_wake(&mut host, Instant::now());
    assert!(!host.closed);
    assert_eq!(w.banner(), Some(merged_text("main").as_str()));
    let (pid, q) = host.confirms.last().cloned().unwrap();
    assert_eq!(q.detail, "This session was brought into 'main'.");
    w.answer_prompt(&mut host, pid, true);
    let got = host.windows.last().and_then(|r| r.session.clone()).unwrap();
    assert_eq!(got.session.as_deref(), Some("main"));
    assert!(host.closed);
    // A window of this process shows it: this one closes quietly.
    let link = BringLink::named("work");
    let (mut w, mut host) = bring_window(&link);
    let main = BringLink::named("main");
    let (mut m, mut mhost) = bring_window(&main);
    m.share_process_state(w.process.clone());
    m.on_wake(&mut mhost, Instant::now());
    link.inner.push(SessionUpdate::Merged {
        into: SessionId(9),
        into_name: "main".into(),
    });
    w.on_wake(&mut host, Instant::now());
    assert!(host.closed);
    assert!(host.confirms.is_empty());
}

#[test]
fn delete_on_a_session_asks_and_ends_it_through_the_daemon() {
    // Broken: Delete would end a session without asking, or not at all.
    let fake = Fake::default();
    fake.with(|d| {
        d.trees
            .insert(OverviewTarget::Local, Ok(tree(3, "build", 7, 9)));
    });
    fake.install();
    let mut a = Win::new();
    a.wake();
    a.act("open_overview");
    a.wake();
    a.select(|r| matches!(&r.kind, NodeKind::Session { name, .. } if name == "build"));
    a.named(NamedKey::Delete);
    let (pid, q) = a.host.confirms.last().cloned().expect("asked first");
    // The one pane runs vim.
    assert_eq!(q, end_question("build", Some(1), false));
    assert_eq!(q.title, "End session 'build'?");
    assert_eq!(
        q.detail,
        "1 program is running in it. It ends with the session."
    );
    assert!(
        fake.with(|d| d.ended.is_empty()),
        "nothing before the answer"
    );
    a.w.answer_prompt(&mut a.host, pid, true);
    let deadline = Instant::now() + Duration::from_secs(5);
    while fake.with(|d| d.ended.is_empty()) {
        assert!(Instant::now() < deadline, "the session is ended");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(fake.with(|d| d.ended.clone()), vec![(None, SessionId(3))]);
    let deadline = Instant::now() + Duration::from_secs(5);
    while a.w.toast().is_none() {
        assert!(Instant::now() < deadline, "it says so");
        std::thread::sleep(Duration::from_millis(10));
        a.wake();
    }
    assert_eq!(a.w.toast(), Some("Ended session 'build'."));
}

#[test]
fn f2_renames_a_session_no_window_shows_through_the_daemon() {
    // Broken: F2 would rename this window instead, or a prompt cancelled
    // here would rename the next session the window names.
    let fake = Fake::default();
    fake.with(|d| {
        d.trees
            .insert(OverviewTarget::Local, Ok(tree(3, "build", 7, 9)));
    });
    fake.install();
    let mut a = Win::new();
    a.wake();
    a.act("open_overview");
    a.wake();
    a.select(|r| matches!(&r.kind, NodeKind::Session { name, .. } if name == "build"));
    a.named(NamedKey::F(2));
    a.w.window_name_answered(&mut a.host, "deploy");
    let deadline = Instant::now() + Duration::from_secs(5);
    while fake.with(|d| d.renamed.is_empty()) {
        assert!(Instant::now() < deadline, "renamed");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        fake.with(|d| d.renamed.clone()),
        vec![(None, SessionId(3), "deploy".to_owned())]
    );
    // The window's own prompt afterwards renames the window.
    let before = a.w.window_name().to_owned();
    a.w.open_window_name_prompt(&mut a.host);
    a.w.window_name_answered(&mut a.host, "f2-renamed-here");
    assert_ne!(a.w.window_name(), before);
    assert_eq!(fake.with(|d| d.renamed.len()), 1);
}

#[test]
fn the_right_click_menu_greys_what_cannot_be_done_with_the_reason() {
    // Broken: the menu would offer what would be refused, or grey it
    // without saying why.
    let fake = Fake::default();
    fake.with(|d| {
        d.trees
            .insert(OverviewTarget::Local, Ok(tree(3, "build", 7, 9)));
    });
    fake.install();
    let mut a = Win::new();
    let mut host = TokenHost::default();
    a.w.on_wake(&mut host, Instant::now());
    open_overview(&mut a.w, &mut host);
    let rows = a.w.overview().unwrap().rows().to_vec();
    let i = rows
        .iter()
        .position(|r| matches!(&r.kind, NodeKind::Session { name, .. } if name == "build"))
        .unwrap();
    a.w.overview_test_menu(&mut host, i);
    let menu = host.inner.menus.last().cloned().expect("a menu");
    let tips = host.tips.last().cloned().unwrap();
    let items: Vec<(String, bool, Option<String>)> = menu
        .iter()
        .zip(tips)
        .filter_map(|(m, t)| match m {
            MenuItem::Action { label, enabled, .. } => Some((label.clone(), *enabled, t)),
            MenuItem::Separator => None,
        })
        .collect();
    let labels: Vec<&str> = items.iter().map(|i| i.0.as_str()).collect();
    assert_eq!(
        labels,
        [
            "Go There",
            "Bring Here",
            "Rename\u{2026}",
            "Detach",
            "End\u{2026}"
        ]
    );
    for (label, enabled, tip) in &items {
        assert_eq!(*enabled, tip.is_none(), "{label}: {tip:?}");
    }
    // This window is not a session: bring is offered when it can become
    // one, else greyed with that reason; detach is only for the session
    // this window shows.
    assert!(
        items[1].2.is_none() || items[1].2.as_deref() == Some(super::overview::BRING_PLAIN_CANNOT),
        "{items:?}"
    );
    assert_eq!(
        items[3].2.as_deref(),
        Some(super::overview::DETACH_ONLY_HERE)
    );
    // Choosing Go There goes, as Enter does.
    let MenuItem::Action { action, .. } = &menu[0] else {
        panic!("{menu:?}");
    };
    a.w.menu_selected(&mut host, action);
    assert!(!a.w.overview_open());
    assert!(host.inner.windows.last().is_some());
    // A menu chosen after the overview closed does nothing.
    a.w.menu_selected(&mut host, action);
    assert_eq!(host.inner.windows.len(), 1);
}

#[test]
fn the_hint_stays_when_a_banner_shows() {
    // Broken: a banner would take the hint's place again.
    Fake::default().install();
    let mut a = Win::new();
    a.wake();
    a.act("open_overview");
    a.wake();
    let lines = a.w.overview_hint_for_test();
    assert_eq!(lines.len(), 2);
    a.w.show_warning(&mut a.host, "Something.".into());
    let lines = a.w.overview_hint_for_test();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines[0].starts_with("Enter: go there"));
    a.render();
}

/// `n` sessions of one tab of one pane each.
fn many(n: u64) -> OverviewTree {
    let sessions = (1..=n)
        .flat_map(|i| match tree(i, &format!("s{i}"), i, i) {
            OverviewTree::Tree { sessions, .. } => sessions,
            OverviewTree::Flat(_) => Vec::new(),
        })
        .collect();
    OverviewTree::Tree {
        sessions,
        truncated: false,
    }
}

#[test]
fn the_wheel_in_the_overview_follows_wheel_acceleration() {
    // Broken, this shows the overview's list left out of wheel
    // acceleration, or slow notches (400 ms apart) or acceleration at 1
    // changing how far it scrolls.
    let moved = |max: f32, every: Duration| {
        let fake = Fake::default();
        fake.with(|d| {
            d.trees.insert(OverviewTarget::Local, Ok(many(150)));
        });
        fake.install();
        let mut a = Win::new();
        a.w.config.mouse.scroll_acceleration = max;
        a.wake();
        a.act("open_overview");
        a.wake();
        assert!(a.rows().len() >= 150, "{}", a.rows().len());
        let before = a.w.overview_test_top().expect("open");
        let start = Instant::now();
        for i in 0..10u32 {
            // Down the list: towards later rows.
            let s = ScrollInput {
                lines: -3.0,
                columns: 0.0,
                x: 300.0,
                y: 300.0,
                mods: Modifiers::NONE,
                precise: false,
            };
            a.w.scroll_at(&mut a.host, s, start + every * i);
        }
        a.w.overview_test_top().expect("still open") - before
    };
    let fast = Duration::from_millis(20);
    let slow = Duration::from_millis(400);
    assert_eq!(moved(1.0, fast), 30);
    assert_eq!(moved(4.0, slow), 30);
    let accelerated = moved(4.0, fast);
    assert!(accelerated > 30, "{accelerated}");
}

/// The rows of the overview's last menu: label, enabled and tooltip.
fn menu_items(host: &TokenHost) -> Vec<(String, bool, Option<String>, ActionRef)> {
    let menu = host.inner.menus.last().cloned().expect("a menu");
    let tips = host.tips.last().cloned().expect("tips");
    menu.iter()
        .zip(tips)
        .filter_map(|(m, t)| match m {
            MenuItem::Action {
                label,
                enabled,
                action,
                ..
            } => Some((label.clone(), *enabled, t, action.clone())),
            MenuItem::Separator => None,
        })
        .collect()
}

/// Two sessions of the local daemon in one tree: `build` (3) with tab 7
/// and pane 8, and `work` (1) with tab 70 and pane 9.
fn build_and_work() -> OverviewTree {
    let mut sessions = Vec::new();
    for t in [tree(3, "build", 7, 8), tree(1, "work", 70, 9)] {
        if let OverviewTree::Tree { sessions: s, .. } = t {
            sessions.extend(s);
        }
    }
    OverviewTree::Tree {
        sessions,
        truncated: false,
    }
}

#[test]
fn bring_here_as_a_tab_comes_after_bring_here_on_a_panes_row_only() {
    // Broken, this shows "Bring Here as a Tab" missing from a pane's row,
    // out of place, offered on a session's row, offered to a daemon that
    // cannot move panes (or greyed without the reason), or bringing the
    // pane as a split.
    let fake = Fake::default();
    fake.with(|d| {
        d.trees
            .insert(OverviewTarget::Local, Ok(tree(3, "build", 7, 9)));
    });
    fake.install();
    let link = BringLink::named("work");
    let (mut w, _) = bring_window(&link);
    let mut host = TokenHost::default();
    w.on_wake(&mut host, Instant::now());
    open_overview(&mut w, &mut host);
    let rows = w.overview().unwrap().rows().to_vec();
    let pane_row = rows
        .iter()
        .position(|r| {
            matches!(&r.kind, NodeKind::Pane { source: PaneSource::Remote { pane, .. }, .. }
                if *pane == WirePane(9))
        })
        .unwrap_or_else(|| panic!("{rows:#?}"));
    w.overview_test_menu(&mut host, pane_row);
    let items = menu_items(&host);
    let labels: Vec<&str> = items.iter().map(|i| i.0.as_str()).collect();
    let at = labels.iter().position(|l| *l == "Bring Here").unwrap();
    assert_eq!(labels[at + 1], "Bring Here as a Tab", "{labels:?}");
    // The daemon gave no pane moves: greyed with the reason.
    let as_tab = &items[at + 1];
    assert!(!as_tab.1);
    assert_eq!(
        as_tab.2.as_deref(),
        Some(crate::session::pane_moves_older().as_str())
    );
    // A session's row has none.
    let session_row = rows
        .iter()
        .position(|r| matches!(&r.kind, NodeKind::Session { name, .. } if name == "build"))
        .unwrap();
    w.overview_test_menu(&mut host, session_row);
    assert!(
        !menu_items(&host)
            .iter()
            .any(|i| i.0 == "Bring Here as a Tab")
    );
    // A daemon that can: chosen, the pane comes as a tab of its own.
    link.with(|b| b.features |= crabitty_session_proto::features::PANE_MOVES);
    w.overview_test_menu(&mut host, pane_row);
    let items = menu_items(&host);
    let as_tab = items
        .iter()
        .find(|i| i.0 == "Bring Here as a Tab")
        .cloned()
        .unwrap();
    assert!(as_tab.1, "{:?}", as_tab.2);
    w.menu_selected(&mut host, &as_tab.3);
    assert_eq!(
        link.with(|b| b.moves.clone()),
        [(
            MoveWhat::PaneAsTab {
                session: SessionId(3),
                pane: WirePane(9)
            },
            true,
            false
        )]
    );
}

#[test]
fn a_pane_brought_as_a_tab_is_put_back_as_a_pane() {
    // Broken, this shows "Put It Back" missing after a pane came as a tab,
    // or sending the whole tab back (the pane would become a tab of the
    // session it came from instead of a pane beside its focused pane).
    let fake = Fake::default();
    fake.install();
    let link = BringLink::named("work");
    link.with(|b| b.features |= crabitty_session_proto::features::PANE_MOVES);
    let (mut w, _) = bring_window(&link);
    let mut host = TokenHost::default();
    w.on_wake(&mut host, Instant::now());
    let target = BringTarget {
        what: MoveWhat::Pane {
            session: SessionId(3),
            pane: WirePane(9),
            beside: None,
            axis: None,
        },
        label: "vim".into(),
        single_tab: false,
        ..tab_target()
    };
    let as_tab = super::overview::as_tab_target(&target).expect("a pane's row");
    assert_eq!(
        as_tab.what,
        MoveWhat::PaneAsTab {
            session: SessionId(3),
            pane: WirePane(9)
        }
    );
    w.overview_bring(&mut host, as_tab);
    link.inner.push(SessionUpdate::MovedIn {
        call: 1,
        outcome: MoveOutcome::Done {
            session: SessionId(1),
            name: "work".into(),
            tabs: vec![WireTab(70)],
            panes: vec![WirePane(9)],
            source_ended: false,
        },
    });
    w.on_wake(&mut host, Instant::now());
    assert_eq!(w.toast(), Some(brought("vim", true).as_str()));
    // Put it back from the tab's row.
    fake.with(|d| {
        d.trees.insert(OverviewTarget::Local, Ok(build_and_work()));
    });
    open_overview(&mut w, &mut host);
    let rows = w.overview().unwrap().rows().to_vec();
    let tab_row = rows
        .iter()
        .position(|r| matches!(&r.kind, NodeKind::Tab) && r.id.0.ends_with("/t70"))
        .unwrap_or_else(|| panic!("{rows:#?}"));
    w.overview_test_menu(&mut host, tab_row);
    let back = menu_items(&host)
        .into_iter()
        .find(|i| i.0 == "Put It Back")
        .expect("Put It Back is offered");
    w.menu_selected(&mut host, &back.3);
    let deadline = Instant::now() + Duration::from_secs(5);
    while fake.with(|d| d.moved.is_empty()) {
        assert!(Instant::now() < deadline, "the pane is put back");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        fake.with(|d| d.moved.clone()),
        [(
            None,
            SessionId(3),
            MoveWhat::Pane {
                session: SessionId(1),
                pane: WirePane(9),
                beside: None,
                axis: None
            },
            false
        )]
    );
}
