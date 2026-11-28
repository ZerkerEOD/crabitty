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
use crabitty_session_proto::ids::{Instance, PaneId as WirePane, SessionId, TabId as WireTab};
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
    AttachTarget, LayoutView, OverviewAnswer, OverviewLink, OverviewTarget, OverviewTree, Role,
    SessionConnector, SessionLink, SessionUpdate, ViewMode,
};
use crate::{InputEvent, MenuItem, Pane, PaneInput, PaneSource as Source, Waker, WinSize};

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
}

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
    fn known_daemons(&self) -> Result<Vec<KnownDaemon>, String> {
        Ok(self.with(|d| d.known.clone()))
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
    // Sessions are collapsed: expand "work", then its pane.
    a.select(|r| matches!(&r.kind, NodeKind::Session { name, .. } if name == "work"));
    a.named(NamedKey::Right);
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
