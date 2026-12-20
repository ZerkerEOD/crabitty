//! Moving panes and tabs (`moves`): inside the window through the layout
//! intents, between two ordinary windows through the shell, between two
//! session windows through the session daemon, a tab dropped at a place in
//! another window, windows of other processes from what the session daemon
//! says, an ordinary window beside a session window (one of them becomes a
//! session first); the menus, their greyed items with the reasons, the
//! lists, and what nothing may ever be sent.
//!
//! The intents `PaneToTab`, `JoinPane` and `SwapPane` are applied by the
//! shared layout (`session_layout`), which another part of the program
//! fills; the tests that need them applied say so in their first comment
//! (they pass on the tree where both parts are merged).

use std::sync::{Arc, Mutex};
use std::time::Instant;

use crabitty_config::{ActionRef, Config};
use crabitty_pty::ExitStatus;
use crabitty_render::{Renderer, SurfaceSize};
use crabitty_session_proto::features::{MOVE_IN, PANE_MOVES, SHOWN};
use crabitty_session_proto::ids::{ClientId, PaneId as WirePane, SessionId, TabId as WireTab};
use crabitty_session_proto::intent::{Dir, Intent, SizePolicy};
use crabitty_session_proto::move_in::{MoveOutcome, MoveWhat};
use crabitty_session_proto::msg::{ClientKind, ErrorCode, Role as WireRole, SessionInfo};
use crabitty_session_proto::overview::TreeSession;
use crabitty_session_proto::sharing::RosterWho;
use crabitty_session_proto::shown::{ShownSession, ShownView};
use crabitty_text::{FontConfig, FontSystem, Hinting, Scale};

use super::TerminalWindow;
use super::model::wp;
use super::moves::{
    CHAIN_WAITING, MAKING_ME, MAKING_THEM, MoveKind, NO_OTHER_TAB, NO_OTHER_WINDOW, NO_WINDOW_OPEN,
    NONE_TAKES, ONLY_PANE, PICK_TAB, PICK_WINDOW_TAB, PLAIN_TO_REMOTE, READ_ONLY,
    SESSION_TO_PLAIN_REMOTE, SHELL_CANNOT, SWAP_ALONE, TEST_PROMOTE, THEM_LATE, WINDOW_GONE,
    me_failed, move_question, moved_to,
};
use super::overview::TEST_CONNECTOR;
use super::reach::HandoverReport;
use super::services::DetachedTab;
use super::session_tests::{
    FAKE_MOVE_CALLS, FAKE_WIRE, FakeLink, TestHost, attached, info, split_layout, window_with,
};
use crate::layout::{PaneId, WindowId};
use crate::session::{
    CallRefused, ConnectionState, LayoutView, OverviewAnswer, OverviewLink, OverviewTarget,
    OverviewTree, Role, SessionConnector, SessionInfoView, SessionUpdate, ViewMode, move_in_older,
    pane_moves_older, process_tag,
};
use crate::session_layout::SessionLayout;
use crate::{
    ClipboardKind, ClipboardToken, ConfirmRequest, Host, MenuItem, Pane, PointerShape, PromptId,
    Waker,
};

struct NoWake;

impl Waker for NoWake {
    fn wake(&self) {}
}

fn blank(config: &Config) -> Pane {
    Pane::message(
        "",
        "test",
        crate::apply::engine_config(config, crabitty_vt_core::Size::new(80, 24)),
        Arc::new(NoWake),
    )
}

/// An ordinary window of one pane whose new panes are blank ones (no
/// program is started).
fn plain() -> TerminalWindow {
    let mut config = Config::default();
    config.window.padding = 0;
    config.tabs.confirm_close = crabitty_config::model::ConfirmClose::Never;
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
        width: 1200,
        height: 800,
        scale: Scale(1.0),
    };
    let renderer = Renderer::new(fonts, crate::apply::render_options(&config), surface);
    let first = blank(&config);
    let mut w = TerminalWindow::new(config.clone(), first, renderer);
    w.disable_discovery();
    w.set_pane_spawner(Box::new(move |_| Ok(blank(&config))));
    w
}

/// `b` joins `a`'s process, and both are on its board.
fn beside(a: &mut TerminalWindow, b: &mut TerminalWindow) {
    b.share_process_state(a.process.clone());
    a.reach_sync();
    b.reach_sync();
}

/// A shell that hands a tab to `target` (when it is the window asked
/// for), records what it was asked and keeps the menus' tooltips.
#[derive(Default)]
struct Shell {
    inner: TestHost,
    target: Option<(TerminalWindow, TestHost)>,
    /// It cannot move a tab to another window.
    refuse: bool,
    given: Vec<WindowId>,
    tips: Vec<Vec<Option<String>>>,
}

impl Host for Shell {
    fn request_redraw(&mut self) {}
    fn schedule_wake(&mut self, _: Instant) {}
    fn set_title(&mut self, _: &str) {}
    fn bell(&mut self) {}
    fn set_clipboard(&mut self, _: ClipboardKind, _: String) {}
    fn read_clipboard(&mut self, _: ClipboardKind, _: ClipboardToken) {}
    fn ask_clipboard_read(&mut self, _: PromptId) {}
    fn set_pointer(&mut self, _: PointerShape) {}
    fn set_ime_cursor_area(&mut self, _: [u32; 4]) {}
    fn request_surface_size(&mut self, _: u32, _: u32) {}
    fn set_decorations(&mut self, _: bool) {}
    fn close(&mut self, s: Option<ExitStatus>) {
        self.inner.close(s);
    }
    fn confirm(&mut self, id: PromptId, r: &ConfirmRequest) -> bool {
        self.inner.confirm(id, r)
    }
    fn show_menu(&mut self, items: &[MenuItem], x: f64, y: f64) {
        self.inner.show_menu(items, x, y);
    }
    fn show_menu_tipped(&mut self, items: &[MenuItem], tips: &[Option<String>], x: f64, y: f64) {
        self.tips.push(tips.to_vec());
        self.inner.show_menu(items, x, y);
    }
    fn move_tab_to_window(
        &mut self,
        window: WindowId,
        tab: DetachedTab,
    ) -> Result<(), DetachedTab> {
        self.given.push(window);
        if self.refuse {
            return Err(tab);
        }
        match self.target.as_mut() {
            Some((w, h)) if w.id() == window => w.adopt_tab(h, tab),
            _ => Err(tab),
        }
    }
}

fn run(w: &mut TerminalWindow, host: &mut dyn Host, action: &str) {
    let a = ActionRef::parse(action).expect("valid action");
    w.perform(host, &a)
        .unwrap_or_else(|e| panic!("{action}: {e}"));
}

/// The labels and enabled flags of a menu's actions, in order.
fn rows(items: &[MenuItem]) -> Vec<(String, bool)> {
    items
        .iter()
        .filter_map(|i| match i {
            MenuItem::Action { label, enabled, .. } => Some((label.clone(), *enabled)),
            MenuItem::Separator => None,
        })
        .collect()
}

/// The pane menu's group of moves: the labels between the separator after
/// "Close Pane" and the next one, with their enabled flags and tips.
fn move_group(w: &TerminalWindow) -> Vec<(String, bool, Option<String>)> {
    let items = w.context_menu(w.focused_pane());
    let tips = w.move_tips(&items);
    let close = items
        .iter()
        .position(|i| matches!(i, MenuItem::Action { label, .. } if label == "Close Pane"))
        .expect("Close Pane");
    assert_eq!(items[close + 1], MenuItem::Separator);
    items[close + 2..]
        .iter()
        .zip(&tips[close + 2..])
        .map_while(|(i, t)| match i {
            MenuItem::Action { label, enabled, .. } => Some((label.clone(), *enabled, t.clone())),
            MenuItem::Separator => None,
        })
        .collect()
}

// ------------------------------------------------------------ the menus

#[test]
fn the_pane_menu_groups_the_moves_after_close_and_greys_them_with_the_reason() {
    // Broken, this shows the moves missing from the pane menu, out of
    // order, offered where they would be refused, greyed without a reason,
    // or swapping in the menu (it is in the command palette only).
    let w = plain();
    let group = move_group(&w);
    assert_eq!(
        group,
        [
            (
                "Move Pane to New Tab".to_owned(),
                false,
                Some(ONLY_PANE.to_owned())
            ),
            (
                "Move Pane to Tab\u{2026}".to_owned(),
                false,
                Some(NO_OTHER_TAB.to_owned())
            ),
            (
                "Move Pane to Window\u{2026}".to_owned(),
                false,
                Some(NO_WINDOW_OPEN.to_owned())
            ),
        ]
    );
    let all = rows(&w.context_menu(w.focused_pane()));
    assert!(!all.iter().any(|(l, _)| l.starts_with("Swap")), "{all:?}");
}

#[test]
fn with_one_other_tab_and_window_the_items_name_them() {
    // Broken, this shows the items not naming the only other tab or
    // window (the person would open a list of one), or naming them when
    // there are more.
    let mut w = plain();
    let mut shell = Shell::default();
    run(&mut w, &mut shell, "new_tab");
    run(&mut w, &mut shell, "split_right");
    let first = w.tabs()[0];
    let title = w.tab_title(first).expect("a title");
    let mut other = plain();
    beside(&mut w, &mut other);
    let group = move_group(&w);
    let labels: Vec<&str> = group.iter().map(|g| g.0.as_str()).collect();
    assert_eq!(
        labels,
        [
            "Move Pane to New Tab",
            format!("Move Pane to Tab '{title}'").as_str(),
            format!("Move Pane to '{}'", other.window_name()).as_str(),
        ]
    );
    assert!(group.iter().all(|g| g.1 && g.2.is_none()), "{group:?}");
    // The tab menu: after Move Tab to New Window.
    let tab = rows(&w.tab_menu());
    let at = tab
        .iter()
        .position(|(l, _)| l == "Move Tab to New Window")
        .expect("Move Tab to New Window");
    assert_eq!(
        tab[at + 1],
        (format!("Move Tab to '{}'", other.window_name()), true)
    );
    // Two other windows: the list.
    let mut third = plain();
    beside(&mut w, &mut third);
    let tab = rows(&w.tab_menu());
    assert_eq!(tab[at + 1], ("Move Tab to Window\u{2026}".to_owned(), true));
    let group = move_group(&w);
    assert_eq!(group[2].0, "Move Pane to Window\u{2026}");
}

#[test]
fn the_tab_menus_greyed_move_carries_its_reason() {
    // Broken, this shows the tab menu's move greyed without the reason
    // (the shells show it as the item's tooltip), or the tooltips out of
    // step with the items.
    let w = plain();
    let items = w.tab_menu();
    let tips = w.move_tips(&items);
    assert_eq!(tips.len(), items.len());
    let at = items
        .iter()
        .position(|i| {
            matches!(i, MenuItem::Action { label, enabled: false, .. }
                if label == "Move Tab to Window\u{2026}")
        })
        .expect("listed, greyed");
    assert_eq!(tips[at].as_deref(), Some(NO_WINDOW_OPEN));
    // Only greyed moves have one.
    for (i, t) in items.iter().zip(&tips) {
        if let MenuItem::Action { label, .. } = i
            && label != "Move Tab to Window\u{2026}"
        {
            assert_eq!(t, &None, "{label}");
        }
    }
}

// ------------------------------------------------ inside one window

#[test]
fn a_pane_alone_in_its_tab_is_refused_with_the_menus_sentence() {
    // Broken, this shows the key of a move doing nothing silently, saying
    // something else than the greyed item, or changing the layout.
    let mut w = plain();
    let mut host = TestHost::default();
    let tabs = w.tabs();
    for (action, why) in [
        ("pane_to_tab", ONLY_PANE),
        ("swap_pane:left", SWAP_ALONE),
        ("move_pane_to_tab", NO_OTHER_TAB),
        ("move_pane_to_window", NO_WINDOW_OPEN),
        ("move_tab_to_window", NO_WINDOW_OPEN),
    ] {
        run(&mut w, &mut host, action);
        assert_eq!(w.banner(), Some(why), "{action}");
        assert_eq!(w.tabs(), tabs, "{action}");
    }
}

#[test]
fn pane_to_tab_makes_the_pane_a_tab_and_keeps_it_running() {
    // Passes only on the merged tree (the layout applies `PaneToTab`).
    // Broken, this shows the pane not leaving its split, a new pane made
    // in its place, or its id changed.
    let mut w = plain();
    let mut host = TestHost::default();
    run(&mut w, &mut host, "split_right");
    let pane = w.focused_pane();
    let before = w.active_tab();
    run(&mut w, &mut host, "pane_to_tab");
    assert_eq!(w.tabs().len(), 2, "{:?}", w.banner());
    assert_eq!(w.tab_panes(before).len(), 1);
    let new = w.tabs().into_iter().find(|t| *t != before).unwrap();
    assert_eq!(w.tab_panes(new), [pane]);
    assert!(w.pane_by_id(pane).is_some());
}

#[test]
fn swap_pane_changes_places_with_the_neighbour() {
    // Passes only on the merged tree (the layout applies `SwapPane`).
    // Broken, this shows the panes keeping their places, a pane lost, or
    // the focus moving to the other pane.
    let mut w = plain();
    let mut host = TestHost::default();
    run(&mut w, &mut host, "split_right");
    let tab = w.active_tab();
    let before = w.tab_panes(tab);
    let focused = w.focused_pane();
    run(&mut w, &mut host, "swap_pane:left");
    let after = w.tab_panes(tab);
    assert_eq!(after, [before[1], before[0]], "{:?}", w.banner());
    assert_eq!(w.focused_pane(), focused);
}

#[test]
fn move_pane_to_tab_joins_the_only_other_tab_at_once() {
    // Passes only on the merged tree (the layout applies `JoinPane`).
    // Broken, this shows a list of one tab opened, the pane not joining,
    // or a new pane made.
    let mut w = plain();
    let mut host = TestHost::default();
    run(&mut w, &mut host, "new_tab");
    run(&mut w, &mut host, "split_right");
    let pane = w.focused_pane();
    let first = w.tabs()[0];
    run(&mut w, &mut host, "move_pane_to_tab");
    assert!(w.palette().is_none(), "no list for one tab");
    assert!(w.tab_panes(first).contains(&pane), "{:?}", w.banner());
    assert!(w.pane_by_id(pane).is_some());
}

#[test]
fn move_pane_to_tab_lists_the_other_tabs_and_joins_the_one_chosen() {
    // The list's part needs nothing of the layout; the join at the end
    // passes only on the merged tree (`JoinPane`). Broken, this shows no
    // list, a list with this tab in it, or the pane joining another tab
    // than the one chosen.
    let mut w = plain();
    let mut host = TestHost::default();
    run(&mut w, &mut host, "new_tab");
    run(&mut w, &mut host, "new_tab");
    run(&mut w, &mut host, "split_right");
    let pane = w.focused_pane();
    let tabs = w.tabs();
    run(&mut w, &mut host, "move_pane_to_tab");
    let p = w.palette().expect("the list");
    assert_eq!(p.header.as_deref(), Some(PICK_TAB));
    let listed: Vec<String> = p.rows().iter().map(|e| e.title.to_string()).collect();
    assert_eq!(listed.len(), 2, "{listed:?}");
    assert!(listed[0].starts_with("1. "), "{listed:?}");
    assert!(listed[1].starts_with("2. "), "{listed:?}");
    w.close_palette(&mut host, false);
    // The second row: the second tab.
    w.move_picked(&mut host, "1");
    assert!(w.tab_panes(tabs[1]).contains(&pane), "{:?}", w.banner());
}

// ----------------------------------------- two ordinary windows

/// `a` with two tabs, `b` beside it in the shell as the only other window.
fn two_plain() -> (TerminalWindow, Shell) {
    let mut a = plain();
    let mut b = plain();
    let mut shell = Shell::default();
    run(&mut a, &mut shell, "new_tab");
    beside(&mut a, &mut b);
    shell.target = Some((b, TestHost::default()));
    (a, shell)
}

#[test]
fn a_tab_moves_to_another_ordinary_window_selected_with_its_panes_alive() {
    // Broken, this shows the tab not arriving, arriving unselected, its
    // panes ended or left behind in the first window, or nothing said.
    let (mut a, mut shell) = two_plain();
    let moving = a.active_tab();
    let panes = a.tab_panes(moving);
    run(&mut a, &mut shell, "move_tab_to_window");
    let (b, _) = shell.target.as_ref().unwrap();
    assert_eq!(shell.given, [b.id()]);
    assert_eq!(b.tabs().len(), 2);
    assert_eq!(b.active_tab(), moving);
    for p in &panes {
        assert!(b.pane_by_id(*p).is_some(), "{p:?} arrived");
        assert!(a.pane_by_id(*p).is_none(), "{p:?} left");
    }
    assert_eq!(a.tabs().len(), 1);
    assert!(!a.tabs().contains(&moving));
    assert_eq!(a.toast(), Some(moved_to(b.window_name()).as_str()));
    assert!(!shell.inner.closed);
}

#[test]
fn a_tab_the_shell_cannot_move_stays_where_it_was() {
    // Broken, this shows a refused move losing the tab, its panes or its
    // place, or saying nothing.
    let (mut a, mut shell) = two_plain();
    shell.refuse = true;
    let tabs = a.tabs();
    let active = a.active_tab();
    let panes = a.pane_ids();
    run(&mut a, &mut shell, "move_tab_to_window");
    assert_eq!(a.tabs(), tabs);
    assert_eq!(a.active_tab(), active);
    assert_eq!(a.pane_ids(), panes);
    for p in &panes {
        assert!(a.pane_by_id(*p).is_some());
    }
    assert_eq!(a.banner(), Some(SHELL_CANNOT));
    let (b, _) = shell.target.as_ref().unwrap();
    assert_eq!(b.tabs().len(), 1);
}

#[test]
fn a_pane_moves_to_another_ordinary_window_as_a_tab_of_its_own() {
    // Broken, this shows the pane's whole tab moving, the pane arriving
    // as a split, or a new pane made in its place.
    let (mut a, mut shell) = two_plain();
    run(&mut a, &mut shell, "split_right");
    let tab = a.active_tab();
    let pane = a.focused_pane();
    run(&mut a, &mut shell, "move_pane_to_window");
    let (b, _) = shell.target.as_ref().unwrap();
    assert_eq!(b.tabs().len(), 2);
    assert_eq!(b.tab_panes(b.active_tab()), [pane]);
    assert!(b.pane_by_id(pane).is_some());
    assert_eq!(a.tab_panes(tab).len(), 1);
    assert!(a.pane_by_id(pane).is_none());
}

#[test]
fn a_windows_only_tab_takes_the_whole_window_parked_panes_too() {
    // Broken, this shows the parked pane left behind (or ended), the
    // emptied window kept open, or the tab not arriving.
    let mut a = plain();
    let mut b = plain();
    let mut shell = Shell::default();
    run(&mut a, &mut shell, "split_right");
    run(&mut a, &mut shell, "park_pane");
    let parked = a.parked_panes();
    assert_eq!(parked.len(), 1, "{:?}", a.banner());
    let tab = a.active_tab();
    let shown = a.tab_panes(tab);
    beside(&mut a, &mut b);
    shell.target = Some((b, TestHost::default()));
    run(&mut a, &mut shell, "move_tab_to_window");
    let (b, _) = shell.target.as_ref().unwrap();
    assert_eq!(b.tabs().len(), 2);
    assert_eq!(b.active_tab(), tab);
    assert_eq!(b.tab_panes(tab), shown);
    assert_eq!(b.parked_panes(), parked);
    for p in shown.iter().chain(&parked) {
        assert!(b.pane_by_id(*p).is_some());
    }
    assert!(shell.inner.closed, "the emptied window closes");
}

#[test]
fn the_window_list_shows_every_other_window_and_moves_to_the_one_chosen() {
    // Broken, this shows no list with two other windows, a window missing
    // from it, or the tab given to another window than the one chosen.
    let (mut a, mut shell) = two_plain();
    let mut c = plain();
    // Windows of one process never share a name; these were made apart.
    assert!(c.set_window_name("third"));
    beside(&mut a, &mut c);
    run(&mut a, &mut shell, "move_tab_to_window");
    let p = a.palette().expect("the list");
    assert_eq!(p.header.as_deref(), Some(PICK_WINDOW_TAB));
    let listed: Vec<String> = p.rows().iter().map(|e| e.title.to_string()).collect();
    assert_eq!(listed.len(), 2, "{listed:?}");
    let b_name = shell.target.as_ref().unwrap().0.window_name().to_owned();
    let i = listed
        .iter()
        .position(|r| r.starts_with(&b_name))
        .expect("the other window is listed");
    assert!(listed[i].contains("1 tab"), "{listed:?}");
    a.close_palette(&mut shell, false);
    let moving = a.active_tab();
    a.move_picked(&mut shell, &i.to_string());
    let (b, _) = shell.target.as_ref().unwrap();
    assert_eq!(shell.given, [b.id()]);
    assert_eq!(b.active_tab(), moving);
}

// ----------------------------------------------------- session windows

#[test]
fn a_session_window_sends_no_pane_move_to_a_daemon_without_it() {
    // Broken, this shows a pane move sent to a daemon that does not know
    // it (it would be refused as an unknown request, or worse), or the
    // person told nothing.
    let (mut w, mut host, link, _a, b) = attached();
    let sent = link.intents().len();
    for action in ["pane_to_tab", "swap_pane:left", "move_pane_to_window"] {
        run(&mut w, &mut host, action);
        assert_eq!(w.banner(), Some(pane_moves_older().as_str()), "{action}");
        assert_eq!(link.intents().len(), sent, "{action}");
    }
    assert!(link.with(|s| s.moves_to.is_empty()));
    // A daemon that can: the intents go, with this window's ids (the link
    // maps them).
    link.with(|s| s.features = MOVE_IN | PANE_MOVES);
    run(&mut w, &mut host, "pane_to_tab");
    assert_eq!(
        link.intents().last(),
        Some(&Intent::PaneToTab { pane: wp(b) })
    );
    run(&mut w, &mut host, "swap_pane:left");
    assert_eq!(
        link.intents().last(),
        Some(&Intent::SwapPane {
            pane: wp(b),
            dir: Dir::Left
        })
    );
    // The menu says it too.
    link.with(|s| s.features = MOVE_IN);
    let group = move_group(&w);
    assert!(!group[0].1, "{group:?}");
    assert_eq!(group[0].2.as_deref(), Some(pane_moves_older().as_str()));
}

#[test]
fn a_read_only_or_tmux_session_window_moves_nothing() {
    // Broken, this shows a read-only attachment or a tmux session asked to
    // move what it may not change.
    let (mut w, mut host, link, _a, _b) = attached();
    link.with(|s| {
        s.features = MOVE_IN | PANE_MOVES;
        s.info = Some(info(
            Role::ReadOnly,
            ViewMode::Follow,
            ConnectionState::Connected { screen_mode: false },
        ));
    });
    w.on_wake(&mut host, Instant::now());
    let sent = link.intents().len();
    run(&mut w, &mut host, "pane_to_tab");
    assert_eq!(w.banner(), Some(READ_ONLY));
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
    run(&mut w, &mut host, "swap_pane:right");
    assert_eq!(w.banner(), Some(super::overview::BRING_TMUX));
    assert_eq!(link.intents().len(), sent);
}

/// A layout update naming the session `name`.
fn named_layout(l: SessionLayout, rev: u64, name: &str) -> SessionUpdate {
    SessionUpdate::Layout(Box::new(LayoutView {
        name: name.into(),
        layout: l,
        rev,
        facts: Vec::new(),
        daemon_now_ms: 0,
        received: Instant::now(),
    }))
}

/// The split session window "work" (session 3) of [`attached`], and a
/// window of the same process showing session "main" (session 9) of the
/// same daemon; both daemons can move panes.
fn two_sessions() -> (
    TerminalWindow,
    TestHost,
    FakeLink,
    TerminalWindow,
    TestHost,
    PaneId,
) {
    let (mut w, mut host, link, _a, b) = attached();
    link.with(|s| {
        s.features = MOVE_IN | PANE_MOVES;
        s.daemon_session = Some(SessionId(3));
    });
    let other = FakeLink::default();
    other.with(|s| {
        s.features = MOVE_IN | PANE_MOVES;
        s.daemon_session = Some(SessionId(9));
        s.info = Some(SessionInfoView {
            name: "main".into(),
            ..info(
                Role::ReadWrite,
                ViewMode::Follow,
                ConnectionState::Connected { screen_mode: false },
            )
        });
    });
    let mut config = Config::default();
    config.window.padding = 0;
    let (mut m, mut mhost) = window_with(config, &other);
    let (l, _, _) = split_layout();
    other.push(named_layout(l, 1, "main"));
    m.share_process_state(w.process.clone());
    m.on_wake(&mut mhost, Instant::now());
    w.on_wake(&mut host, Instant::now());
    w.reach_sync();
    m.reach_sync();
    (w, host, link, m, mhost, b)
}

#[test]
fn a_pane_goes_to_another_session_window_through_the_daemon() {
    // Broken, this shows the move sent with this window's ids instead of
    // the daemon's, into the wrong session, unselected, the daemon's
    // question not asked or not sent again confirmed, the other window not
    // brought forward, or nothing said once done or refused.
    let (mut w, mut host, link, mut m, mut mhost, b) = two_sessions();
    run(&mut w, &mut host, "move_pane_to_window");
    let what = MoveWhat::PaneAsTab {
        session: SessionId(3),
        pane: WirePane(b.0 + FAKE_WIRE),
    };
    assert_eq!(
        link.with(|s| s.moves_to.clone()),
        [(SessionId(9), what, true, false)],
        "{:?}",
        w.banner()
    );
    // The daemon asks first: its own sentence; yes sends it again.
    let asked = "The session 'main' is shared with another account.";
    link.push(SessionUpdate::MovedIn {
        call: FAKE_MOVE_CALLS + 1,
        outcome: MoveOutcome::NeedsConfirm(asked.into()),
    });
    w.on_wake(&mut host, Instant::now());
    let (pid, q) = host.confirms.last().cloned().expect("asked");
    assert_eq!(q, move_question(asked));
    w.answer_prompt(&mut host, pid, true);
    assert_eq!(
        link.with(|s| s.moves_to.clone()),
        [
            (SessionId(9), what, true, false),
            (SessionId(9), what, true, true)
        ]
    );
    // Done: the other window comes forward, this one says where it went.
    link.push(SessionUpdate::MovedIn {
        call: FAKE_MOVE_CALLS + 2,
        outcome: MoveOutcome::Done {
            session: SessionId(9),
            name: "main".into(),
            tabs: vec![WireTab(70)],
            panes: vec![WirePane(b.0 + FAKE_WIRE)],
            source_ended: false,
        },
    });
    w.on_wake(&mut host, Instant::now());
    assert_eq!(w.toast(), Some(moved_to("main").as_str()));
    let presented = mhost.presented.len();
    m.on_wake(&mut mhost, Instant::now());
    assert_eq!(mhost.presented.len(), presented + 1, "brought forward");
    // Refused: the daemon's sentence.
    run(&mut w, &mut host, "move_pane_to_window");
    let refused = "That session has too many panes.";
    link.push(SessionUpdate::MovedIn {
        call: FAKE_MOVE_CALLS + 3,
        outcome: MoveOutcome::Refused {
            code: ErrorCode::Failed,
            text: refused.into(),
        },
    });
    w.on_wake(&mut host, Instant::now());
    assert_eq!(w.toast(), Some(refused));
}

#[test]
fn a_session_windows_only_tab_is_sent_as_a_tab() {
    // Broken, this shows the whole session asked for (the session daemon
    // then asks the person every time, even with nothing parked; it takes
    // the parked panes along with the last tab by itself), or a tab move
    // refused on a daemon that can move tabs but not panes.
    let (mut w, mut host, link, _m, _mhost, _b) = two_sessions();
    link.with(|s| s.features = MOVE_IN);
    let tab = WireTab(w.active_tab().0 + FAKE_WIRE);
    run(&mut w, &mut host, "move_tab_to_window");
    assert_eq!(
        link.with(|s| s.moves_to.clone()),
        [(
            SessionId(9),
            MoveWhat::Tab {
                session: SessionId(3),
                tab
            },
            true,
            false
        )],
        "{:?}",
        w.banner()
    );
    // A pane of a split needs pane moves.
    run(&mut w, &mut host, "move_pane_to_window");
    assert_eq!(w.banner(), Some(pane_moves_older().as_str()));
    assert_eq!(link.with(|s| s.moves_to.len()), 1);
    // A daemon without moves between sessions at all.
    link.with(|s| s.features = crabitty_session_proto::features::SHOWN);
    run(&mut w, &mut host, "move_tab_to_window");
    assert_eq!(w.banner(), Some(move_in_older().as_str()));
    assert_eq!(link.with(|s| s.moves_to.len()), 1);
}

#[test]
fn the_kinds_of_the_moving_actions() {
    // Broken, this shows a moving action not recognised (its key would go
    // to the program) or another action taken for one.
    for (id, kind) in [
        ("pane_to_tab", MoveKind::PaneToTab),
        ("move_pane_to_tab", MoveKind::PaneToOtherTab),
        ("swap_pane", MoveKind::Swap),
        ("move_pane_to_window", MoveKind::PaneToWindow),
        ("move_tab_to_window", MoveKind::TabToWindow),
    ] {
        assert_eq!(MoveKind::of(id), Some(kind), "{id}");
    }
    assert_eq!(MoveKind::of("move_tab_to_new_window"), None);
    assert_eq!(MoveKind::of("detach_pane"), None);
}

// --------------------------------------------- a tab dropped at a place

#[test]
fn a_tab_dropped_on_another_ordinary_window_stands_at_the_place() {
    // Broken, this shows the dropped tab landing after the last tab
    // whatever the place, unselected, its panes left behind or ended, or
    // the first window keeping it.
    let (mut a, mut shell) = two_plain();
    let moving = a.active_tab();
    let panes = a.tab_panes(moving);
    let target = shell.target.as_ref().unwrap().0.id();
    let theirs = shell.target.as_ref().unwrap().0.tabs();
    a.drop_tab_on_window(&mut shell, target, Some(0));
    let (b, _) = shell.target.as_ref().unwrap();
    assert_eq!(shell.given, [target]);
    assert_eq!(b.tabs(), [moving, theirs[0]], "{:?}", a.banner());
    assert_eq!(b.active_tab(), moving);
    for p in &panes {
        assert!(b.pane_by_id(*p).is_some(), "{p:?} arrived");
        assert!(a.pane_by_id(*p).is_none(), "{p:?} left");
    }
    assert!(!a.tabs().contains(&moving));
    // No place: after the last tab, as the menu moves it.
    let next = a.active_tab();
    a.drop_tab_on_window(&mut shell, target, None);
    let (b, _) = shell.target.as_ref().unwrap();
    assert_eq!(b.tabs().last(), Some(&next));
    assert!(shell.inner.closed, "the window's only tab took the window");
}

#[test]
fn a_tab_dropped_on_a_window_that_cannot_take_it_stays() {
    // Broken, this shows a drop onto a window that closed, or that the
    // shell cannot give the tab to, losing the tab or saying nothing; or a
    // drop on the window it came from treated as a move to another one.
    let (mut a, mut shell) = two_plain();
    let tabs = a.tabs();
    let panes = a.pane_ids();
    a.drop_tab_on_window(&mut shell, WindowId(u64::MAX), Some(0));
    assert_eq!(a.banner(), Some(WINDOW_GONE));
    assert_eq!(a.tabs(), tabs);
    assert!(shell.given.is_empty());
    shell.refuse = true;
    let target = shell.target.as_ref().unwrap().0.id();
    a.drop_tab_on_window(&mut shell, target, Some(0));
    assert_eq!(a.banner(), Some(SHELL_CANNOT));
    assert_eq!(a.tabs(), tabs);
    assert_eq!(a.pane_ids(), panes);
    let me = a.id();
    shell.given.clear();
    a.drop_tab_on_window(&mut shell, me, Some(0));
    assert!(shell.given.is_empty());
    assert_eq!(a.tabs(), tabs);
}

#[test]
fn a_tab_dropped_on_another_session_window_is_sent_with_its_place() {
    // Broken, this shows the drop sent as a plain tab move (it would land
    // after the last tab), with this window's ids instead of the daemon's,
    // into the wrong session, or a place sent to a daemon that does not
    // know it (it would refuse the request).
    let (mut w, mut host, link, m, _mhost, _b) = two_sessions();
    let tab = WireTab(w.active_tab().0 + FAKE_WIRE);
    w.drop_tab_on_window(&mut host, m.id(), Some(1));
    assert_eq!(
        link.with(|s| s.moves_to.clone()),
        [(
            SessionId(9),
            MoveWhat::TabAt {
                session: SessionId(3),
                tab,
                index: 1
            },
            true,
            false
        )],
        "{:?}",
        w.banner()
    );
    // No place: the tab as the menu sends it.
    w.drop_tab_on_window(&mut host, m.id(), None);
    assert_eq!(
        link.with(|s| s.moves_to.last().map(|x| x.1)),
        Some(MoveWhat::Tab {
            session: SessionId(3),
            tab
        })
    );
    // A daemon that moves tabs but not to a place: after the last tab.
    link.with(|s| s.features = MOVE_IN);
    w.drop_tab_on_window(&mut host, m.id(), Some(0));
    assert_eq!(
        link.with(|s| s.moves_to.last().map(|x| x.1)),
        Some(MoveWhat::Tab {
            session: SessionId(3),
            tab
        })
    );
    assert_eq!(link.with(|s| s.moves_to.len()), 3);
}

// ------------------------------------- windows of other processes

/// What the test session daemon says about its sessions, and the raises
/// asked of it.
#[derive(Default)]
struct Told {
    sessions: Vec<TreeSession>,
    shown: Vec<ShownSession>,
    asked: usize,
    raises: Vec<(SessionId, ClientId)>,
    links: usize,
    /// It answers nothing.
    silent: bool,
}

#[derive(Clone, Default)]
struct Daemon(Arc<Mutex<Told>>);

impl Daemon {
    fn with<R>(&self, f: impl FnOnce(&mut Told) -> R) -> R {
        f(&mut self.0.lock().unwrap())
    }
    fn install(&self) {
        let c: Arc<dyn SessionConnector> = Arc::new(self.clone());
        TEST_CONNECTOR.with(|t| *t.borrow_mut() = Some(c));
    }
}

struct Asked {
    d: Daemon,
    answers: Vec<OverviewAnswer>,
}

impl OverviewLink for Asked {
    fn ask_tree(&mut self, _: bool) {
        let (sessions, shown, silent) = self.d.with(|t| {
            t.asked += 1;
            (t.sessions.clone(), t.shown.clone(), t.silent)
        });
        if silent {
            return;
        }
        self.answers
            .push(OverviewAnswer::Tree(Ok(OverviewTree::Tree {
                sessions,
                truncated: false,
            })));
        self.answers.push(OverviewAnswer::Shown(shown));
    }
    fn ask_peek(&mut self, _: SessionId, _: WirePane) {}
    fn take_answers(&mut self) -> Vec<OverviewAnswer> {
        std::mem::take(&mut self.answers)
    }
    fn raise_view(
        &mut self,
        session: SessionId,
        client: ClientId,
        _: Option<String>,
        _: Option<(WireTab, WirePane)>,
    ) -> Result<u32, CallRefused> {
        self.d.with(|t| t.raises.push((session, client)));
        Ok(1)
    }
}

impl SessionConnector for Daemon {
    fn list(&self, _: Option<&str>) -> Result<Vec<SessionInfo>, String> {
        Err("not in these tests".into())
    }
    fn attach(
        &self,
        _: crate::session::AttachTarget,
        _: Role,
        _: ViewMode,
        _: Arc<dyn Waker>,
    ) -> Result<Box<dyn crate::session::SessionLink>, String> {
        Err("not in these tests".into())
    }
    fn overview(
        &self,
        target: OverviewTarget,
        _: Arc<dyn Waker>,
    ) -> Result<Box<dyn OverviewLink>, String> {
        assert_eq!(target, OverviewTarget::Local, "the window's own daemon");
        self.with(|t| t.links += 1);
        Ok(Box::new(Asked {
            d: self.clone(),
            answers: Vec::new(),
        }))
    }
}

fn session_info(id: u64, name: &str, tabs: u32) -> SessionInfo {
    SessionInfo {
        id: SessionId(id),
        name: name.into(),
        tabs,
        panes: tabs,
        cols: 80,
        rows: 24,
        policy: SizePolicy::default(),
        clients: 1,
        created_ms: 0,
        last_attached_ms: None,
        dormant: false,
        tmux: false,
        last_active_ms: None,
        running: false,
    }
}

fn tree_session(id: u64, name: &str, tabs: u32) -> TreeSession {
    TreeSession {
        info: session_info(id, name, tabs),
        tabs: Vec::new(),
        parked: Vec::new(),
    }
}

/// A view of a session: `client`, its kind and the process it is in.
fn view(client: u64, kind: ClientKind, process: [u8; 16], raise: bool) -> ShownView {
    ShownView {
        client: ClientId(client),
        kind,
        who: RosterWho::Owner,
        role: WireRole::ReadWrite,
        connected: true,
        process: Some(process),
        window: Some(client),
        raise,
    }
}

/// Another process's tag.
fn other_process() -> [u8; 16] {
    let mut t = process_tag();
    t[0] ^= 0xff;
    t
}

/// The split session window "work" (session 3) of [`attached`], alone in
/// its process, whose session daemon says who shows its sessions.
fn alone_with_shown() -> (TerminalWindow, TestHost, FakeLink) {
    let (mut w, mut host, link, _a, _b) = attached();
    link.with(|s| {
        s.features = MOVE_IN | PANE_MOVES | SHOWN;
        s.daemon_session = Some(SessionId(3));
    });
    // Each window its own process: only then are other processes asked
    // about.
    w.config.instance.mode = crabitty_config::model::InstanceMode::Multiple;
    w.on_wake(&mut host, Instant::now());
    w.reach_sync();
    (w, host, link)
}

#[test]
fn a_session_shown_by_another_process_is_listed_and_the_move_raises_its_window() {
    // Broken, this shows a window of another process (each window its own
    // process) missing from the list, so the person is told no window is
    // open; this window's own session, a session shown only in the
    // terminal client or only in this process listed; the move sent
    // elsewhere than into that session; or that window not asked to come
    // forward once the tab arrived.
    let d = Daemon::default();
    let other = other_process();
    d.with(|t| {
        t.sessions = vec![
            tree_session(3, "work", 1),
            tree_session(9, "build", 2),
            tree_session(11, "logs", 1),
            tree_session(12, "mine", 1),
        ];
        t.shown = vec![
            ShownSession {
                session: SessionId(3),
                views: vec![view(1, ClientKind::Gui, process_tag(), true)],
            },
            ShownSession {
                session: SessionId(9),
                views: vec![
                    view(41, ClientKind::Gui, other, false),
                    view(42, ClientKind::Gui, other, true),
                ],
            },
            ShownSession {
                session: SessionId(11),
                views: vec![view(43, ClientKind::Tui, other, false)],
            },
            ShownSession {
                session: SessionId(12),
                views: vec![view(44, ClientKind::Gui, process_tag(), true)],
            },
        ];
    });
    d.install();
    let (mut w, mut host, link) = alone_with_shown();
    // The menu is not greyed: the session daemon is asked when it runs.
    let tab = rows(&w.tab_menu());
    assert!(
        tab.contains(&("Move Tab to Window\u{2026}".to_owned(), true)),
        "{tab:?}"
    );
    run(&mut w, &mut host, "move_tab_to_window");
    assert_eq!(d.with(|t| t.asked), 1, "asked once when it runs");
    assert!(
        link.with(|s| s.moves_to.is_empty()),
        "nothing before the answer"
    );
    w.on_wake(&mut host, Instant::now());
    // One window can take it: it goes there at once.
    let tab = WireTab(w.active_tab().0 + FAKE_WIRE);
    assert_eq!(
        link.with(|s| s.moves_to.clone()),
        [(
            SessionId(9),
            MoveWhat::Tab {
                session: SessionId(3),
                tab
            },
            true,
            false
        )],
        "{:?}",
        w.banner()
    );
    assert!(d.with(|t| t.raises.is_empty()), "not before it is done");
    link.push(SessionUpdate::MovedIn {
        call: FAKE_MOVE_CALLS + 1,
        outcome: MoveOutcome::Done {
            session: SessionId(9),
            name: "build".into(),
            tabs: vec![tab],
            panes: Vec::new(),
            source_ended: false,
        },
    });
    w.on_wake(&mut host, Instant::now());
    assert_eq!(w.toast(), Some(moved_to("build").as_str()));
    // The view that said it can come forward.
    assert_eq!(d.with(|t| t.raises.clone()), [(SessionId(9), ClientId(42))]);
}

#[test]
fn with_two_sessions_shown_elsewhere_the_list_names_both() {
    // Broken, this shows sessions of other processes left out of the list
    // when there are several, or one listed twice for its two views.
    let d = Daemon::default();
    let other = other_process();
    d.with(|t| {
        t.sessions = vec![tree_session(9, "build", 2), tree_session(10, "docs", 1)];
        t.shown = vec![
            ShownSession {
                session: SessionId(9),
                views: vec![
                    view(41, ClientKind::Gui, other, true),
                    view(45, ClientKind::Gui, other, true),
                ],
            },
            ShownSession {
                session: SessionId(10),
                views: vec![view(42, ClientKind::Gui, other, true)],
            },
        ];
    });
    d.install();
    let (mut w, mut host, link) = alone_with_shown();
    run(&mut w, &mut host, "move_tab_to_window");
    w.on_wake(&mut host, Instant::now());
    let p = w.palette().expect("the list");
    assert_eq!(p.header.as_deref(), Some(PICK_WINDOW_TAB));
    let listed: Vec<String> = p.rows().iter().map(|e| e.title.to_string()).collect();
    assert_eq!(listed.len(), 2, "{listed:?}");
    assert!(listed[0].starts_with("build") && listed[0].contains("2 tabs"));
    assert!(listed[1].starts_with("docs"));
    w.close_palette(&mut host, false);
    w.move_picked(&mut host, "1");
    assert_eq!(
        link.with(|s| s.moves_to.first().map(|x| x.0)),
        Some(SessionId(10))
    );
}

#[test]
fn the_sentence_with_no_window_to_take_it_never_says_none_is_open() {
    // Broken, this shows the window saying that no other window is open
    // while windows of other processes are (each window its own process),
    // or a session window not saying that it asked.
    assert!(!NO_OTHER_WINDOW.contains("is open"), "{NO_OTHER_WINDOW}");
    let mut p = plain();
    let mut host = TestHost::default();
    // One process owns every window: none is open, and that is said.
    run(&mut p, &mut host, "move_tab_to_window");
    assert_eq!(p.banner(), Some(NO_WINDOW_OPEN));
    // Each window its own process: an ordinary window cannot know.
    p.config.instance.mode = crabitty_config::model::InstanceMode::Multiple;
    run(&mut p, &mut host, "move_tab_to_window");
    assert_eq!(p.banner(), Some(NO_OTHER_WINDOW));
    // A session window whose daemon says only the terminal client shows
    // another session: no window of another process can take it.
    let d = Daemon::default();
    d.with(|t| {
        t.sessions = vec![tree_session(9, "build", 1)];
        t.shown = vec![ShownSession {
            session: SessionId(9),
            views: vec![view(43, ClientKind::Tui, other_process(), false)],
        }];
    });
    d.install();
    let (mut w, mut host, link) = alone_with_shown();
    run(&mut w, &mut host, "move_tab_to_window");
    w.on_wake(&mut host, Instant::now());
    assert_eq!(w.banner(), Some(NONE_TAKES));
    assert!(link.with(|s| s.moves_to.is_empty()));
    // No answer in time: this process's windows alone, and the sentence
    // that claims nothing about other processes.
    d.with(|t| t.silent = true);
    run(&mut w, &mut host, "move_tab_to_window");
    w.on_wake(&mut host, Instant::now());
    assert_eq!(w.banner(), Some(NONE_TAKES), "still waiting");
    w.moves_expire_for_test();
    w.on_wake(&mut host, Instant::now());
    assert_eq!(w.banner(), Some(NO_OTHER_WINDOW));
    assert_eq!(d.with(|t| t.links), 2, "one question per move");
    assert!(link.with(|s| s.moves_to.is_empty()));
}

// --------------------------- an ordinary window beside a session window

/// An ordinary window of two tabs beside the session window "main"
/// (session 9) of this computer's session daemon, in one process.
fn plain_beside_session() -> (TerminalWindow, Shell, TerminalWindow, TestHost, FakeLink) {
    let mlink = FakeLink::default();
    mlink.with(|s| {
        s.features = MOVE_IN | PANE_MOVES;
        s.daemon_session = Some(SessionId(9));
        s.info = Some(SessionInfoView {
            name: "main".into(),
            ..info(
                Role::ReadWrite,
                ViewMode::Follow,
                ConnectionState::Connected { screen_mode: false },
            )
        });
    });
    let mut config = Config::default();
    config.window.padding = 0;
    let (mut m, mut mhost) = window_with(config, &mlink);
    let (l, _, _) = split_layout();
    mlink.push(named_layout(l, 1, "main"));
    m.on_wake(&mut mhost, Instant::now());
    let mut p = plain();
    let mut shell = Shell::default();
    run(&mut p, &mut shell, "new_tab");
    // The blank panes' own notices are taken now, so that a later wake
    // does not put one over a line of the move.
    p.on_wake(&mut shell, Instant::now());
    p.share_process_state(m.process.clone());
    p.reach_sync();
    m.reach_sync();
    (p, shell, m, mhost, mlink)
}

#[test]
fn an_ordinary_window_becomes_a_session_first_then_its_tab_moves() {
    // Broken, this shows the move refused with a sentence that tells the
    // person to do it by hand, no hand-over asked, the move sent before
    // the window is a session (with ids that the hand-over changes), or
    // not sent once it is one.
    let (mut p, mut shell, _m, _mhost, mlink) = plain_beside_session();
    let (tx, rx) = std::sync::mpsc::channel();
    TEST_PROMOTE.with(|t| *t.borrow_mut() = Some(Ok(rx)));
    let tab = rows(&p.tab_menu());
    assert!(
        tab.contains(&("Move Tab to 'main'".to_owned(), true)),
        "{tab:?}"
    );
    run(&mut p, &mut shell, "move_tab_to_window");
    assert!(
        TEST_PROMOTE.with(|t| t.borrow().is_none()),
        "the hand-over was asked"
    );
    assert_eq!(p.banner(), Some(MAKING_ME));
    assert!(shell.given.is_empty());
    // Another move meanwhile waits its turn.
    run(&mut p, &mut shell, "move_pane_to_window");
    assert_eq!(p.banner(), Some(CHAIN_WAITING));
    // The window is a session now: its link, its layout under new ids.
    let plink = FakeLink::default();
    plink.with(|s| {
        s.features = MOVE_IN | PANE_MOVES;
        s.daemon_session = Some(SessionId(3));
    });
    tx.send(HandoverReport::Session("work".into())).unwrap();
    let mut phost = TestHost::default();
    p.attach_session(&mut phost, Box::new(plink.clone()));
    let (l, _, _) = split_layout();
    plink.push(super::session_tests::layout_update(l, 1));
    p.on_wake(&mut phost, Instant::now());
    p.on_wake(&mut phost, Instant::now());
    let tab = WireTab(p.active_tab().0 + FAKE_WIRE);
    assert_eq!(
        plink.with(|s| s.moves_to.clone()),
        [(
            SessionId(9),
            MoveWhat::Tab {
                session: SessionId(3),
                tab
            },
            true,
            false
        )],
        "{:?}",
        p.banner()
    );
    assert!(mlink.with(|s| s.moves_to.is_empty()));
}

#[test]
fn an_ordinary_window_that_does_not_become_a_session_moves_nothing() {
    // Broken, this shows a move made (or half made) although the window
    // could not become a session, or nothing said.
    let (mut p, mut shell, _m, _mhost, mlink) = plain_beside_session();
    let tabs = p.tabs();
    let panes = p.pane_ids();
    TEST_PROMOTE.with(|t| *t.borrow_mut() = Some(Err("sessions are not set up".into())));
    run(&mut p, &mut shell, "move_tab_to_window");
    assert_eq!(
        p.banner(),
        Some(me_failed("sessions are not set up").as_str())
    );
    let (tx, rx) = std::sync::mpsc::channel();
    TEST_PROMOTE.with(|t| *t.borrow_mut() = Some(Ok(rx)));
    run(&mut p, &mut shell, "move_tab_to_window");
    tx.send(HandoverReport::Failed("the session daemon said no".into()))
        .unwrap();
    p.on_wake(&mut shell, Instant::now());
    assert_eq!(
        p.banner(),
        Some(me_failed("the session daemon said no").as_str())
    );
    assert_eq!(p.tabs(), tabs);
    assert_eq!(p.pane_ids(), panes);
    assert!(shell.given.is_empty());
    assert!(mlink.with(|s| s.moves_to.is_empty()));
    assert!(!p.is_session());
}

#[test]
fn an_ordinary_target_is_asked_to_become_a_session_then_the_tab_moves() {
    // Broken, this shows the move refused with a sentence that tells the
    // person to do it by hand, the other window not asked, the move sent
    // before it is a session (the daemon has no session to put it in), or
    // not sent once it is one.
    let (mut p, mut shell, mut m, mut mhost, mlink) = plain_beside_session();
    run(&mut m, &mut mhost, "move_tab_to_window");
    assert_eq!(m.banner(), Some(MAKING_THEM));
    assert!(mlink.with(|s| s.moves_to.is_empty()));
    // The other window becomes the session "other" (session 4).
    let plink = FakeLink::default();
    plink.with(|s| {
        s.features = MOVE_IN | PANE_MOVES;
        s.daemon_session = Some(SessionId(4));
        s.info = Some(SessionInfoView {
            name: "other".into(),
            ..info(
                Role::ReadWrite,
                ViewMode::Follow,
                ConnectionState::Connected { screen_mode: false },
            )
        });
    });
    p.attach_session(&mut shell, Box::new(plink.clone()));
    let (l, _, _) = split_layout();
    plink.push(named_layout(l, 1, "other"));
    p.on_wake(&mut shell, Instant::now());
    p.reach_sync();
    m.on_wake(&mut mhost, Instant::now());
    let tab = WireTab(m.active_tab().0 + FAKE_WIRE);
    assert_eq!(
        mlink.with(|s| s.moves_to.clone()),
        [(
            SessionId(4),
            MoveWhat::Tab {
                session: SessionId(9),
                tab
            },
            true,
            false
        )],
        "{:?}",
        m.banner()
    );
}

#[test]
fn an_ordinary_target_that_does_not_become_a_session_in_time_takes_nothing() {
    // Broken, this shows a move that waits for ever, is sent to a window
    // that is still ordinary, or ends without a word.
    let (_p, _shell, mut m, mut mhost, mlink) = plain_beside_session();
    run(&mut m, &mut mhost, "move_tab_to_window");
    assert_eq!(m.banner(), Some(MAKING_THEM));
    m.moves_expire_for_test();
    m.on_wake(&mut mhost, Instant::now());
    assert_eq!(m.banner(), Some(THEM_LATE));
    assert!(mlink.with(|s| s.moves_to.is_empty()));
    // Nothing waits any more: the next move is not refused for it.
    run(&mut m, &mut mhost, "move_tab_to_window");
    assert_ne!(m.banner(), Some(CHAIN_WAITING));
}

#[test]
fn a_session_of_another_computer_and_an_ordinary_window_say_why_not() {
    // Broken, this shows an ordinary window made a session of this
    // computer for a session of another computer (the move would then be
    // refused between two daemons), in either direction.
    let (mut p, mut shell, mut m, mut mhost, mlink) = plain_beside_session();
    mlink.with(|s| {
        s.info = Some(SessionInfoView {
            name: "main".into(),
            alias: Some("box".into()),
            ..info(
                Role::ReadWrite,
                ViewMode::Follow,
                ConnectionState::Connected { screen_mode: false },
            )
        });
    });
    m.on_wake(&mut mhost, Instant::now());
    m.reach_sync();
    run(&mut m, &mut mhost, "move_tab_to_window");
    assert_eq!(m.banner(), Some(SESSION_TO_PLAIN_REMOTE));
    TEST_PROMOTE.with(|t| *t.borrow_mut() = Some(Err("unused".into())));
    run(&mut p, &mut shell, "move_tab_to_window");
    assert_eq!(p.banner(), Some(PLAIN_TO_REMOTE));
    assert!(TEST_PROMOTE.with(|t| t.borrow().is_some()), "no hand-over");
    assert!(mlink.with(|s| s.moves_to.is_empty()));
    assert_eq!(p.tabs().len(), 2);
}
