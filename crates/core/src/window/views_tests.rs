//! A plugin's view as a tab of the window (`docs/specs/plugins.md` 28):
//! the tab, its display pane fed only through the replay, keys and mouse,
//! the requests to the plugin and their answers, with a fake bridge.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_config::{ActionRef, Config};
use crabitty_pty::ExitStatus;
use crabitty_render::{ChromeItem, Renderer, SurfaceSize};
use crabitty_text::{FontConfig, FontSystem, Hinting, Scale};
use crabitty_vt_core::Color;
use crabitty_vt_core::grid::RowId;
use crabitty_vt_core::input::{Key, KeyEvent, KeyEventKind, Modifiers, MouseButton, NamedKey};

use super::TerminalWindow;
use crate::action::ActionError;
use crate::layout::PaneId;
use crate::plugins::{
    BridgeError, BridgeStart, Contributions, CoreEvent, Invocation, PaneAccess, PluginBridge,
    PluginRequest, PluginState, PluginSummary, UiEvent,
};
use crate::shown_time::{ShownZone, Zone};
use crate::views::nav::SEARCH_DEBOUNCE;
use crate::views::{
    Block, BlockDetails, Body, Direction, FieldValue, Hit, Hits, Output, Page, Tone, ViewAnswer,
    ViewRequest, ViewStart,
};
use crate::{
    ClipboardKind, ClipboardToken, ConfirmRequest, Host, ImeEvent, InputEvent, KeyInput, MenuItem,
    MouseInput, MouseInputKind, Pane, PointerShape, PromptId, ScrollInput, Waker,
};

const PLUGIN: &str = "dev.example.audit";

struct NoWake;

impl Waker for NoWake {
    fn wake(&self) {}
}

/// Records what the window asks of its host; shows view tabs.
#[derive(Default)]
struct Rec {
    titles: Vec<String>,
    clipboard: Vec<(ClipboardKind, String)>,
    bells: u32,
    menus: Vec<Vec<MenuItem>>,
    closed: Option<Option<ExitStatus>>,
    /// The parts `open_help` asked for, in order.
    helps: Vec<Option<String>>,
    /// This host has no help window.
    no_help: bool,
}

impl Host for Rec {
    fn request_redraw(&mut self) {}
    fn schedule_wake(&mut self, _: Instant) {}
    fn set_title(&mut self, title: &str) {
        self.titles.push(title.to_owned());
    }
    fn bell(&mut self) {
        self.bells += 1;
    }
    fn set_clipboard(&mut self, kind: ClipboardKind, text: String) {
        self.clipboard.push((kind, text));
    }
    fn read_clipboard(&mut self, _: ClipboardKind, _: ClipboardToken) {}
    fn ask_clipboard_read(&mut self, _: PromptId) {}
    fn set_pointer(&mut self, _: PointerShape) {}
    fn set_ime_cursor_area(&mut self, _: [u32; 4]) {}
    fn request_surface_size(&mut self, _: u32, _: u32) {}
    fn set_decorations(&mut self, _: bool) {}
    fn close(&mut self, status: Option<ExitStatus>) {
        self.closed = Some(status);
    }
    fn confirm(&mut self, _: PromptId, _: &ConfirmRequest) -> bool {
        false
    }
    fn show_menu(&mut self, items: &[MenuItem], _: f64, _: f64) {
        self.menus.push(items.to_vec());
    }
    fn view_tabs(&self) -> bool {
        true
    }
    fn open_help(&mut self, page: Option<&str>) -> bool {
        self.helps.push(page.map(str::to_owned));
        !self.no_help
    }
}

/// A bridge that records view requests and hands the window the
/// requests a test pushes.
#[derive(Clone, Default)]
struct Fake {
    asked: Arc<Mutex<Vec<(u64, String, ViewRequest)>>>,
    requests: Arc<Mutex<Vec<PluginRequest>>>,
    contributions: Arc<Mutex<Contributions>>,
}

impl PluginBridge for Fake {
    fn start(&mut self, _: BridgeStart) -> Result<(), BridgeError> {
        Ok(())
    }
    fn contributions(&self) -> Arc<Contributions> {
        Arc::new(self.contributions.lock().unwrap().clone())
    }
    fn run_action(&mut self, _: &ActionRef, _: Invocation) -> Result<(), ActionError> {
        Ok(())
    }
    fn ui_event(&mut self, _: &str, _: UiEvent) {}
    fn core_event(&mut self, _: CoreEvent) {}
    fn set_enabled(&mut self, _: &str, _: bool) {}
    fn take_requests(&mut self) -> Vec<PluginRequest> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
    fn shutdown(&mut self) {}
    fn view_request(
        &self,
        _: &str,
        view: &str,
        id: u64,
        request: ViewRequest,
    ) -> Option<ViewAnswer> {
        self.asked
            .lock()
            .unwrap()
            .push((id, view.to_owned(), request));
        None
    }
}

struct T {
    w: TerminalWindow,
    fake: Fake,
    host: Rec,
}

impl T {
    fn new() -> Self {
        let config = Config::default();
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
            width: 800,
            height: 400,
            scale: Scale(1.0),
        };
        let pane = Pane::message(
            "",
            "test",
            crate::apply::engine_config(&config, crabitty_vt_core::Size::new(80, 24)),
            Arc::new(NoWake),
        );
        let renderer = Renderer::new(fonts, crate::apply::render_options(&config), surface);
        let mut w = TerminalWindow::new(config, pane, renderer);
        w.disable_discovery();
        w.set_view_zone(ShownZone::of(Zone::utc()));
        let fake = Fake::default();
        fake.contributions.lock().unwrap().plugins = vec![PluginSummary {
            id: PLUGIN.into(),
            name: "Audit Log".into(),
            version: "1.0.0".into(),
            trust: "bundled",
            untrusted: false,
            state: PluginState::Active,
            high_risk_active: false,
            high_risk_capability: None,
        }];
        fake.contributions.lock().unwrap().generation = 1;
        w.process_state().set_plugin_bridge(Box::new(fake.clone()));
        let mut t = Self {
            w,
            fake,
            host: Rec::default(),
        };
        t.wake();
        t
    }

    fn wake(&mut self) {
        self.w.on_wake(&mut self.host, Instant::now());
    }

    fn push(&mut self, r: PluginRequest) {
        self.fake.requests.lock().unwrap().push(r);
    }

    fn open(&mut self, view: &str, start: ViewStart) {
        self.push(PluginRequest::OpenView {
            plugin: PLUGIN.into(),
            view: view.into(),
            title: "Command History".into(),
            window: None,
            start,
        });
        self.wake();
    }

    fn asked(&self) -> Vec<(u64, String, ViewRequest)> {
        self.fake.asked.lock().unwrap().clone()
    }

    fn last(&self) -> (u64, ViewRequest) {
        let (id, _, r) = self.asked().last().cloned().expect("a request");
        (id, r)
    }

    /// The plugin answers request `id` of `history`; waits for a page's
    /// preparation.
    fn answer(&mut self, id: u64, answer: ViewAnswer) {
        self.push(PluginRequest::ViewAnswer {
            plugin: PLUGIN.into(),
            view: "history".into(),
            id,
            answer,
        });
        self.wake();
        self.settle();
    }

    /// Wakes until no page is being prepared.
    fn settle(&mut self) {
        let until = Instant::now() + Duration::from_secs(20);
        while self.w.view_jobs() > 0 {
            assert!(Instant::now() < until, "a page was never prepared");
            std::thread::sleep(Duration::from_millis(2));
            self.wake();
        }
    }

    fn key_with(&mut self, key: Key, text: &str, mods: Modifiers) {
        for kind in [KeyEventKind::Press, KeyEventKind::Release] {
            self.w.handle_input(
                &mut self.host,
                InputEvent::Key(KeyInput {
                    event: KeyEvent {
                        key,
                        kind,
                        mods,
                        shifted: None,
                        base_layout: None,
                        text: if kind == KeyEventKind::Press {
                            text.into()
                        } else {
                            String::new()
                        },
                    },
                    physical: None,
                }),
            );
        }
    }

    fn key(&mut self, key: NamedKey) {
        self.key_with(Key::Named(key), "", Modifiers::NONE);
    }

    fn typed(&mut self, text: &str) {
        for c in text.chars() {
            self.key_with(Key::Char(c), &c.to_string(), Modifiers::NONE);
        }
    }

    fn perform(&mut self, action: &str) -> Result<(), ActionError> {
        self.w
            .perform(&mut self.host, &ActionRef::parse(action).unwrap())
    }

    /// The view tab's pane.
    fn pane(&self) -> PaneId {
        self.w.views.shown_pane().expect("a view tab is shown")
    }

    /// Every row of the shown view's pane, its scrollback included.
    fn text(&self) -> String {
        let t = self.w.pane_by_id(self.pane()).unwrap().lock();
        let g = t.grid();
        let last = g.active_row_id(t.size().rows - 1).0;
        (g.oldest_row_id().0..=last)
            .filter_map(|r| {
                g.row_by_id(RowId(r))
                    .map(|r| r.text().trim_end().to_owned())
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The text of the pane's top row on screen.
    fn top_row(&self) -> String {
        let st = self.w.pane_state(self.pane()).unwrap();
        let t = st.pane.lock();
        let top = st.viewport_top(&t);
        t.grid()
            .row_by_id(top)
            .map(|r| r.text().trim_end().to_owned())
            .unwrap_or_default()
    }

    /// Rows the view's pane is scrolled back from its newest end.
    fn scrolled_back(&self) -> u32 {
        let st = self.w.pane_state(self.pane()).unwrap();
        let t = st.pane.lock();
        st.scroll_back_in(&t)
    }

    /// The surface point of the middle of viewport cell (col, row) of the
    /// view's pane.
    fn cell(&self, col: u16, row: u16) -> (f64, f64) {
        let r = self
            .w
            .pane_geometry(self.pane())
            .unwrap()
            .cell_rect(col, row);
        (
            f64::from(r[0]) + f64::from(r[2]) / 2.0,
            f64::from(r[1]) + f64::from(r[3]) / 2.0,
        )
    }

    fn click(&mut self, (x, y): (f64, f64), clicks: u8) {
        for kind in [
            MouseInputKind::Press(MouseButton::Left),
            MouseInputKind::Release(MouseButton::Left),
        ] {
            self.w.handle_input(
                &mut self.host,
                InputEvent::Mouse(MouseInput {
                    kind,
                    x,
                    y,
                    mods: Modifiers::NONE,
                    clicks,
                }),
            );
        }
    }

    fn status(&self) -> String {
        self.w.shown_view().expect("shown").status().text()
    }
}

fn hit(i: usize) -> Hit {
    Hit {
        source: "s1".into(),
        block: Some(format!("b{i}")),
        title: format!("command {i}"),
        detail: Some("web-01".into()),
        ..Hit::default()
    }
}

fn hits(n: usize) -> Hits {
    Hits {
        hits: (1..=n).map(hit).collect(),
        ..Hits::default()
    }
}

fn block(i: usize, lines: usize) -> Block {
    Block {
        id: format!("b{i}"),
        command: format!("command {i}"),
        detail: None,
        badges: Vec::new(),
        tone: Tone::Normal,
        started: Some(1_700_000_000_000 + i as u64 * 1_000),
        ended: Some(1_700_000_000_500 + i as u64 * 1_000),
        exit: Some(0),
        body: Body::Lines((1..=lines).map(|l| format!("output {i}.{l}")).collect()),
    }
}

fn page(from: usize, to: usize, lines: usize, older: bool, newer: bool) -> Page {
    Page {
        title: "web-01: bash".into(),
        blocks: (from..=to).map(|i| block(i, lines)).collect(),
        older,
        newer,
        note: None,
        pending: false,
    }
}

fn search(query: &str) -> ViewRequest {
    ViewRequest::Search {
        query: query.into(),
        next: None,
        max: crate::views::nav::ASK_HITS,
    }
}

/// A view tab shown with the hits of an empty search.
fn with_hits(n: usize) -> T {
    let mut t = T::new();
    t.open("history", ViewStart::Search(String::new()));
    let (id, r) = t.last();
    assert_eq!(r, search(""));
    t.answer(id, ViewAnswer::Hits(Ok(hits(n))));
    t
}

/// A view tab shown at a source's timeline, its first page answered.
fn with_timeline(blocks: usize, lines: usize, older: bool) -> T {
    let mut t = T::new();
    t.open("history", ViewStart::Timeline("s1".into(), None));
    let (id, r) = t.last();
    assert!(matches!(r, ViewRequest::Timeline { .. }), "{r:?}");
    t.answer(
        id,
        ViewAnswer::Page(Ok(page(1, blocks, lines, older, false))),
    );
    t
}

#[test]
fn open_view_opens_a_tab_and_a_second_open_selects_it() {
    let mut t = with_hits(2);
    let model = t.w.chrome_model();
    assert_eq!(model.tabs.len(), 2);
    assert!(!model.tabs[0].view);
    assert!(model.tabs[1].view, "the view tab has its mark");
    assert_eq!(model.tabs[1].title, "Command History");
    assert_eq!(model.active, 1);
    assert_eq!(
        t.host.titles.last().map(String::as_str),
        Some("Command History")
    );
    assert!(t.text().contains("command 1"), "{}", t.text());
    assert_eq!(t.status(), "2 results");
    // A frame draws the tab's lines and its pane.
    let mut backend = crabitty_render::SoftBackend::new();
    let mut img = crabitty_render::Image::new(1, 1);
    t.w.render(&mut backend, &mut img, Instant::now()).unwrap();
    // The layout's tab again, then the same view opened again: its tab is
    // selected and starts at the new place.
    t.perform("goto_tab:1").unwrap();
    assert_eq!(t.w.chrome_model().active, 0);
    assert!(t.w.views.shown_pane().is_none());
    t.open("history", ViewStart::Search("make".into()));
    assert_eq!(t.w.view_tabs().len(), 1);
    assert_eq!(t.w.chrome_model().active, 1);
    assert_eq!(t.last().1, search("make"));
    assert_eq!(t.w.shown_view().unwrap().query(), Some("make"));
    // Cycling covers both kinds of tab.
    t.perform("next_tab").unwrap();
    assert_eq!(t.w.chrome_model().active, 0);
    t.perform("previous_tab").unwrap();
    assert_eq!(t.w.chrome_model().active, 1);
    t.w.shutdown();
}

/// A view a plugin opens while the person types into a pane gets its tab
/// but not the keyboard: the pane stays shown, so the next keys reach the
/// pane and none the view's query (which would go to the plugin). The
/// harness's pane has no program to type into, so the note a key into a
/// pane leaves (`after_typing`) is made directly.
#[test]
fn a_view_opened_while_the_person_types_does_not_take_the_keys() {
    let mut t = T::new();
    t.w.views.note_typing();
    t.open("history", ViewStart::Search(String::new()));
    let model = t.w.chrome_model();
    assert_eq!(model.tabs.len(), 2, "the tab is there");
    assert_eq!(model.active, 0, "the pane stays shown");
    assert!(t.w.views.shown_pane().is_none());
    assert_eq!(t.w.view_query(), None, "no view has the keyboard");
    // The same view opened again while typing starts again, still unshown.
    t.w.views.note_typing();
    t.open("history", ViewStart::Search("x".into()));
    assert_eq!(t.w.view_tabs().len(), 1);
    assert_eq!(t.w.chrome_model().active, 0);
    // The person selects the tab: it shows.
    t.perform("next_tab").unwrap();
    assert_eq!(t.w.chrome_model().active, 1);
    // Typing, then the person asks a plugin for something: the view it
    // opens shows at once.
    t.perform("goto_tab:1").unwrap();
    t.w.views.note_typing();
    t.w.views.person_asked();
    t.open("history", ViewStart::Search(String::new()));
    assert_eq!(t.w.chrome_model().active, 1);
    // Long after the last key, a plugin's view shows as before.
    t.perform("goto_tab:1").unwrap();
    t.open("history", ViewStart::Search(String::new()));
    assert_eq!(t.w.chrome_model().active, 1);
    t.w.shutdown();
}

#[test]
fn a_view_tab_is_not_in_the_layout_the_registry_or_the_window_record() {
    let mut t = with_hits(1);
    let (tab, pane, _) = t.w.view_tabs()[0].clone();
    assert!(tab.0 >= crate::layout::RESERVE_IDS_MAX && pane.0 >= crate::layout::RESERVE_IDS_MAX);
    // The layout model (the session document and the window record are
    // made from it) has one tab of one pane.
    assert_eq!(t.w.tabs().len(), 1);
    assert!(!t.w.tabs().contains(&tab));
    assert!(!t.w.pane_ids().contains(&pane));
    assert!(t.w.session_layout().tab(tab).is_none());
    assert!(!t.w.session_layout().contains_pane(pane));
    assert!(!t.w.panes.contains_key(&pane));
    // Plugins never see it.
    t.wake();
    let access = t.w.process_state().plugin_panes();
    assert!(access.panes().iter().all(|p| p.pane != pane));
    for w in access.windows() {
        assert_eq!(w.tabs, 1);
        assert!(!w.panes.contains(&pane));
    }
    // Nor does a daemon's presence report.
    assert!(!t.w.visible_panes().contains(&pane));
    // Nor the overview: the window is listed with its layout tabs only.
    let layout_tabs = t.w.tabs();
    let me = t.w.id();
    let listed = t.w.overview_windows();
    let mine = listed
        .iter()
        .find(|w| w.id == me)
        .expect("this window is listed");
    let ids: Vec<crate::layout::TabId> = mine.tabs.iter().map(|lt| lt.id).collect();
    assert_eq!(ids, layout_tabs);
    assert_ne!(mine.active_tab, Some(tab));
    for w in &listed {
        assert!(w.tabs.iter().all(|lt| lt.id != tab), "{listed:?}");
        assert!(
            w.tabs
                .iter()
                .flat_map(|lt| &lt.panes)
                .chain(&w.parked)
                .all(|p| p.id != pane),
            "{listed:?}"
        );
    }
    // Send text from a plugin cannot reach it.
    t.push(PluginRequest::SendText {
        plugin: PLUGIN.into(),
        pane,
        text: "echo hi\r".into(),
        paste: false,
        reply: None,
    });
    let before = t.text();
    t.wake();
    assert_eq!(t.text(), before);
    t.w.shutdown();
}

#[test]
fn typing_edits_the_query_and_sends_one_debounced_search() {
    let mut t = with_hits(2);
    let before = t.asked().len();
    t.typed("mak");
    t.w.handle_input(&mut t.host, InputEvent::Ime(ImeEvent::Commit("e".into())));
    assert_eq!(t.w.shown_view().unwrap().query(), Some("make"));
    // Nothing is sent while typing goes on.
    t.wake();
    assert_eq!(t.asked().len(), before);
    std::thread::sleep(SEARCH_DEBOUNCE + Duration::from_millis(30));
    t.wake();
    let asked = t.asked();
    assert_eq!(asked.len(), before + 1, "{asked:?}");
    assert_eq!(asked[before].2, search("make"));
    // Backspace edits it too; a digit is text in a search.
    t.key(NamedKey::Backspace);
    t.typed("2");
    assert_eq!(t.w.shown_view().unwrap().query(), Some("mak2"));
    // The plugin hears of the query only through the search request.
    t.w.shutdown();
}

#[test]
fn enter_on_a_hit_opens_the_timeline_and_enter_on_a_block_its_details() {
    let mut t = with_hits(3);
    t.key(NamedKey::Down);
    t.key(NamedKey::Enter);
    let (id, r) = t.last();
    assert_eq!(
        r,
        ViewRequest::Timeline {
            source: "s1".into(),
            anchor: Some("b2".into()),
            direction: Direction::Around,
            max: crate::views::page::ASK_BLOCKS,
        }
    );
    t.answer(id, ViewAnswer::Page(Ok(page(1, 3, 2, false, false))));
    let nav = t.w.shown_view().unwrap();
    assert_eq!(nav.breadcrumb(), "Search › web-01: bash");
    assert_eq!(nav.selected_block(), Some("b2"));
    assert!(t.text().contains("output 3.2"), "{}", t.text());
    t.key(NamedKey::Enter);
    let (id, r) = t.last();
    assert_eq!(
        r,
        ViewRequest::Details {
            source: "s1".into(),
            block: "b2".into(),
        }
    );
    t.answer(
        id,
        ViewAnswer::Details(Ok(BlockDetails {
            title: "command 2".into(),
            fields: vec![("Exit".into(), FieldValue::Exit(0))],
            actions: vec![("copy".into(), "Copy command".into())],
        })),
    );
    assert_eq!(
        t.w.shown_view().unwrap().breadcrumb(),
        "Search › web-01: bash › Details"
    );
    assert!(t.text().contains("1  Copy command"), "{}", t.text());
    // A digit runs the action.
    t.typed("1");
    assert_eq!(
        t.last().1,
        ViewRequest::Action {
            source: "s1".into(),
            block: "b2".into(),
            action: "copy".into(),
        }
    );
    // Back twice to the hits; a double click on the first one opens its
    // timeline.
    t.key(NamedKey::Escape);
    t.key(NamedKey::Escape);
    assert_eq!(t.w.shown_view().unwrap().breadcrumb(), "Search");
    let at = t.cell(2, 0);
    t.click(at, 1);
    t.click(at, 2);
    assert!(
        matches!(&t.last().1, ViewRequest::Timeline { anchor: Some(b), .. } if b == "b1"),
        "{:?}",
        t.last()
    );
    t.w.shutdown();
}

#[test]
fn back_returns_and_back_on_an_empty_search_closes_the_tab() {
    let mut t = with_hits(2);
    t.key(NamedKey::Enter);
    let (id, _) = t.last();
    t.answer(id, ViewAnswer::Page(Ok(page(1, 2, 1, false, false))));
    assert_eq!(t.w.shown_view().unwrap().query(), None);
    // Alt+Left is Back too.
    t.key_with(Key::Named(NamedKey::Left), "", Modifiers::ALT);
    assert_eq!(t.w.shown_view().unwrap().query(), Some(""));
    assert!(t.text().contains("command 2"), "{}", t.text());
    // Esc in a search with a query clears it; again closes the tab.
    t.typed("x");
    t.key(NamedKey::Escape);
    assert_eq!(t.w.shown_view().unwrap().query(), Some(""));
    t.key(NamedKey::Escape);
    assert!(t.w.view_tabs().is_empty());
    assert_eq!(t.last().1, ViewRequest::Closed);
    assert_eq!(t.w.chrome_model().tabs.len(), 1);
    t.w.shutdown();
}

#[test]
fn a_timeline_page_is_prepared_off_the_ui_thread_and_a_stale_one_is_dropped() {
    let mut t = with_timeline(2, 1, false);
    assert!(t.text().contains("output 2.1"), "{}", t.text());
    assert!(
        t.w.views
            .prepared_on
            .iter()
            .all(|n| n.as_deref() == Some("view-page")),
        "{:?}",
        t.w.views.prepared_on
    );
    assert_eq!(t.w.views.prepared_on.len(), 1);
    // An answer and an invalidation in one wake: the answer's page is
    // being prepared when the model asks again, so it is dropped.
    t.perform("scroll_to_top").unwrap();
    let (id, _) = {
        t.push(PluginRequest::InvalidateView {
            plugin: PLUGIN.into(),
            view: "history".into(),
            source: None,
        });
        t.wake();
        t.last()
    };
    t.push(PluginRequest::ViewAnswer {
        plugin: PLUGIN.into(),
        view: "history".into(),
        id,
        answer: ViewAnswer::Page(Ok(page(7, 8, 1, false, false))),
    });
    t.push(PluginRequest::InvalidateView {
        plugin: PLUGIN.into(),
        view: "history".into(),
        source: Some("s1".into()),
    });
    t.wake();
    let (newer, r) = t.last();
    assert_ne!(newer, id);
    assert!(matches!(r, ViewRequest::Timeline { .. }));
    t.settle();
    assert_eq!(t.w.views.prepared_on.len(), 2, "prepared, then dropped");
    assert!(!t.text().contains("output 7.1"), "{}", t.text());
    // The current one shows.
    t.answer(newer, ViewAnswer::Page(Ok(page(4, 5, 1, false, false))));
    assert!(t.text().contains("output 5.1"), "{}", t.text());
    t.w.shutdown();
}

#[test]
fn scrolling_near_the_top_asks_for_older_blocks_and_keeps_the_anchor_row() {
    let mut t = with_timeline(50, 2, true);
    // The newest end shows; nothing more is asked yet.
    let before = t.asked().len();
    let (x, y) = t.cell(1, 1);
    t.w.handle_input(
        &mut t.host,
        InputEvent::Scroll(ScrollInput {
            lines: 120.0,
            columns: 0.0,
            x,
            y,
            mods: Modifiers::NONE,
            precise: false,
        }),
    );
    let asked = t.asked();
    assert_eq!(asked.len(), before + 1, "{asked:?}");
    let (id, _, r) = asked[before].clone();
    let ViewRequest::Timeline {
        anchor, direction, ..
    } = r
    else {
        panic!("{r:?}");
    };
    assert_eq!(
        (anchor.as_deref(), direction),
        (Some("b1"), Direction::Older)
    );
    let top = t.top_row();
    assert!(!top.is_empty());
    t.answer(
        id,
        ViewAnswer::Page(Ok(Page {
            title: "web-01: bash".into(),
            blocks: (1..=20).map(|i| block(1000 - 50 + i, 2)).collect(),
            older: true,
            newer: false,
            note: None,
            pending: false,
        })),
    );
    let nav = t.w.shown_view().unwrap();
    assert_eq!(nav.page().unwrap().len(), 70);
    assert_eq!(t.top_row(), top, "the row at the top stays");
    t.w.shutdown();
}

#[test]
fn plugin_bytes_reach_the_pane_only_through_the_replay() {
    let mut t = T::new();
    t.open("history", ViewStart::Timeline("s1".into(), None));
    let (id, _) = t.last();
    let hostile = b"plain \x1b[31mred\x1b[0m\r\n\
        \x1b]0;evil title\x07\x1b]2;evil two\x1b\\\
        \x1b]52;c;ZXZpbA==\x07\
        \x1b]8;;https://example.invalid/\x07link\x1b]8;;\x07\r\n\
        bell\x07 \x1b[6n\x1b[c\x1b]9;notify\x07\r\n\
        \x1b[?1049hFULLSCREEN";
    let mut b = block(1, 0);
    b.body = Body::Output(Output {
        bytes: hostile.to_vec(),
        cols: 80,
        cut_before: 0,
        tail: None,
    });
    t.answer(
        id,
        ViewAnswer::Page(Ok(Page {
            title: "web-01: bash".into(),
            blocks: vec![b],
            ..Page::default()
        })),
    );
    t.wake();
    let text = t.text();
    assert!(text.contains("plain red"), "{text}");
    assert!(text.contains("link"), "{text}");
    assert!(!text.contains("FULLSCREEN"), "{text}");
    assert!(
        text.contains(crate::views::replay::FULL_SCREEN_NOTE),
        "{text}"
    );
    // Nothing reached the window: title, clipboard, bell.
    assert!(t.host.titles.iter().all(|s| !s.contains("evil")));
    assert!(t.host.clipboard.is_empty());
    assert_eq!(t.host.bells, 0);
    // The display terminal: no title, no link, the primary screen; the
    // colour survived.
    let pane = t.pane();
    let term = t.w.pane_by_id(pane).unwrap().lock();
    assert_eq!(term.title(), "");
    assert_eq!(term.active_screen(), crabitty_vt_core::Screen::Primary);
    let g = term.grid();
    let mut red = false;
    for r in g.oldest_row_id().0..=g.active_row_id(term.size().rows - 1).0 {
        let Some(row) = g.row_by_id(RowId(r)) else {
            continue;
        };
        for c in row.cells() {
            assert!(c.hyperlink().is_none());
            red |= c.text() == "r" && c.style().fg == Color::Palette(1);
        }
    }
    assert!(red, "the colour is kept");
    drop(term);
    // Its events were dropped, its replies went nowhere.
    t.wake();
    assert!(t.w.pane_by_id(pane).unwrap().try_event().is_none());
    assert_eq!(t.host.bells, 0);
    t.w.shutdown();
}

#[test]
fn jump_to_prompt_and_select_output_work_in_a_view_tab() {
    let mut t = with_timeline(30, 3, false);
    let pane = t.pane();
    // At the end; the previous prompt is above.
    let scroll = |t: &T| t.w.pane_state(pane).unwrap().scroll_top;
    assert_eq!(scroll(&t), None);
    t.perform("scroll_to_previous_prompt").unwrap();
    let first = scroll(&t).expect("scrolled to a prompt");
    t.perform("scroll_to_previous_prompt").unwrap();
    assert!(scroll(&t).unwrap() < first);
    assert!(t.top_row().contains("command"), "{}", t.top_row());
    t.perform("scroll_to_next_prompt").unwrap();
    assert_eq!(scroll(&t), Some(first));
    // The output of the last command shown, as in a pane.
    t.perform("scroll_to_bottom").unwrap();
    t.perform("copy_command_output").unwrap();
    let (kind, copied) = t.host.clipboard.last().cloned().expect("copied");
    assert_eq!(kind, ClipboardKind::Clipboard);
    assert!(
        copied.contains("output 30.1") && copied.contains("output 30.3"),
        "{copied}"
    );
    assert!(!copied.contains("command 30"), "{copied}");
    // The scrollback search bar works in it.
    t.perform("search").unwrap();
    assert!(t.w.search_bar(pane).is_some());
    assert!(t.w.search_has_keyboard());
    t.w.shutdown();
}

#[test]
fn closing_the_tab_tells_the_plugin() {
    let mut t = with_hits(1);
    // The strip's close button.
    let model = t.w.chrome_model();
    let tab = model.tabs[1].id;
    t.w.request_close(&mut t.host, super::CloseTarget::Tab(tab));
    assert!(t.w.view_tabs().is_empty());
    assert_eq!(t.last().1, ViewRequest::Closed);
    assert!(t.host.closed.is_none(), "the window stays");
    assert_eq!(t.w.chrome_model().active, 0);
    // A late answer finds no tab.
    t.answer(1, ViewAnswer::Hits(Ok(hits(1))));
    // `close_tab` while it is shown, too.
    t.open("history", ViewStart::Search(String::new()));
    let n = t.asked().len();
    t.perform("close_tab").unwrap();
    assert_eq!(t.asked().len(), n + 1);
    assert_eq!(t.last().1, ViewRequest::Closed);
    t.w.shutdown();
}

#[test]
fn close_view_from_the_plugin_closes_the_tab() {
    let mut t = with_hits(1);
    let n = t.asked().len();
    t.push(PluginRequest::CloseView {
        plugin: PLUGIN.into(),
        view: "history".into(),
    });
    t.wake();
    assert!(t.w.view_tabs().is_empty());
    // The plugin closed it: it is not told again.
    assert_eq!(t.asked().len(), n);
    assert_eq!(t.w.chrome_model().tabs.len(), 1);
    t.w.shutdown();
}

#[test]
fn invalidate_asks_the_current_screen_again() {
    let mut t = with_hits(2);
    let n = t.asked().len();
    t.push(PluginRequest::InvalidateView {
        plugin: PLUGIN.into(),
        view: "history".into(),
        source: Some("other".into()),
    });
    t.wake();
    assert_eq!(t.asked().len(), n + 1);
    assert_eq!(t.last().1, search(""));
    // A timeline asks again only for its own source.
    t.key(NamedKey::Enter);
    let (id, _) = t.last();
    t.answer(id, ViewAnswer::Page(Ok(page(1, 2, 1, false, false))));
    let n = t.asked().len();
    t.push(PluginRequest::InvalidateView {
        plugin: PLUGIN.into(),
        view: "history".into(),
        source: Some("other".into()),
    });
    t.wake();
    assert_eq!(t.asked().len(), n);
    t.push(PluginRequest::InvalidateView {
        plugin: PLUGIN.into(),
        view: "history".into(),
        source: Some("s1".into()),
    });
    t.wake();
    assert!(
        matches!(
            t.last().1,
            ViewRequest::Timeline {
                direction: Direction::Around,
                ..
            }
        ),
        "{:?}",
        t.last()
    );
    // Another plugin's or view's invalidation is not this tab's.
    let n = t.asked().len();
    t.push(PluginRequest::InvalidateView {
        plugin: "dev.example.other".into(),
        view: "history".into(),
        source: None,
    });
    t.wake();
    assert_eq!(t.asked().len(), n);
    t.w.shutdown();
}

#[test]
fn split_and_park_do_nothing_on_a_view_tab() {
    let mut t = with_hits(2);
    let tabs = t.w.tabs();
    let panes = t.w.pane_ids();
    for action in [
        "split_right",
        "split_down",
        "park_pane",
        "toggle_zoom",
        "rename_tab",
        "duplicate_tab",
        "move_tab_to_new_window",
        "close_other_tabs",
        "paste",
        "clear_scrollback",
        "close_pane",
    ] {
        t.perform(action)
            .unwrap_or_else(|e| panic!("{action}: {e}"));
        assert_eq!(t.w.tabs(), tabs, "{action}");
        assert_eq!(t.w.pane_ids(), panes, "{action}");
        assert_eq!(t.w.chrome_model().active, 1, "{action}");
    }
    assert!(t.text().contains("command 2"), "{}", t.text());
    assert!(t.host.closed.is_none());
    // The pane's menu has no paste, no split, no park.
    let at = t.cell(1, 1);
    t.w.handle_input(
        &mut t.host,
        InputEvent::Mouse(MouseInput {
            kind: MouseInputKind::Press(MouseButton::Right),
            x: at.0,
            y: at.1,
            mods: Modifiers::NONE,
            clicks: 1,
        }),
    );
    let labels: Vec<String> = t
        .host
        .menus
        .last()
        .expect("a menu")
        .iter()
        .filter_map(|i| match i {
            MenuItem::Action { label, .. } => Some(label.clone()),
            MenuItem::Separator => None,
        })
        .collect();
    assert_eq!(labels, ["Copy", "Select All", "Find", "Close Tab"]);
    t.w.shutdown();
}

/// Broken, this shows a plugin's page moved to another tab or window, a
/// pane moved while the page is shown, or the person told nothing.
#[test]
fn moving_does_nothing_on_a_view_tab_and_says_why() {
    let mut t = with_hits(2);
    let tabs = t.w.tabs();
    let panes = t.w.pane_ids();
    for action in [
        "pane_to_tab",
        "move_pane_to_tab",
        "move_pane_to_window",
        "move_tab_to_window",
        "swap_pane:left",
    ] {
        t.perform(action)
            .unwrap_or_else(|e| panic!("{action}: {e}"));
        assert_eq!(t.w.tabs(), tabs, "{action}");
        assert_eq!(t.w.pane_ids(), panes, "{action}");
        assert_eq!(t.w.chrome_model().active, 1, "{action}");
        assert_eq!(t.w.banner(), Some(super::moves::VIEW_TAB), "{action}");
    }
    t.w.shutdown();
}

/// Broken, this shows help not opening while a view tab is shown, its
/// part name lost on the way to the shell, the view tab disturbed, or a
/// shell without a help window leaving the person without a word.
#[test]
fn help_opens_at_its_part_while_a_view_tab_shows() {
    let mut t = with_hits(1);
    let tabs = t.w.tabs();
    t.perform("open_help").expect("open_help");
    t.perform("open_help:closing").expect("open_help:closing");
    assert_eq!(t.host.helps, [None, Some("closing".to_owned())]);
    assert_eq!(t.w.tabs(), tabs);
    assert_eq!(t.w.chrome_model().active, 1);
    let said = |t: &T| {
        t.w.banner
            .as_ref()
            .is_some_and(|b| b.text.starts_with("Help cannot open"))
    };
    assert!(!said(&t));
    assert!(t.perform("open_help:nowhere").is_err());
    assert_eq!(t.host.helps.len(), 2);
    t.host.no_help = true;
    t.perform("open_help").expect("open_help");
    assert!(said(&t));
    t.w.shutdown();
}

#[test]
fn a_view_tab_does_not_hold_the_window_open() {
    let mut t = with_hits(1);
    // Closing the window with a view tab shown asks nothing and goes.
    assert!(t.w.close_requested(&mut t.host));
    // The layout's last tab closing closes the window too.
    t.perform("goto_tab:1").unwrap();
    t.perform("close_tab").unwrap();
    assert!(t.host.closed.is_some(), "the window closes");
    let n = t.asked().len();
    t.w.shutdown();
    // The plugin hears its view closed with the window.
    assert_eq!(t.asked().len(), n + 1);
    assert_eq!(t.last().1, ViewRequest::Closed);
}

#[test]
fn the_ninth_view_tab_is_refused() {
    let mut t = T::new();
    for i in 0..8 {
        t.open(&format!("v{i}"), ViewStart::Search(String::new()));
    }
    assert_eq!(t.w.view_tabs().len(), 8);
    let shown = t.w.views.shown_pane();
    t.open("v8", ViewStart::Search(String::new()));
    assert_eq!(t.w.view_tabs().len(), 8);
    assert_eq!(t.w.views.shown_pane(), shown, "nothing new is selected");
    assert_eq!(
        t.w.banner(),
        Some("Audit Log: too many views are open in this window")
    );
    let asked = t.asked();
    let (_, view, r) = asked.last().unwrap();
    assert_eq!((view.as_str(), r), ("v8", &ViewRequest::Closed));
    t.w.shutdown();
}

#[test]
fn an_error_is_shown_without_the_plugins_name_twice() {
    let mut t = T::new();
    t.open("history", ViewStart::Search(String::new()));
    let (id, _) = t.last();
    t.answer(
        id,
        ViewAnswer::Hits(Err("Audit Log took too long to answer.".into())),
    );
    assert_eq!(t.status(), "Audit Log took too long to answer.");
    let drawn: Vec<String> =
        t.w.view_line_items()
            .into_iter()
            .filter_map(|i| match i {
                ChromeItem::Text(t) => Some(t.text),
                _ => None,
            })
            .collect();
    assert!(
        drawn
            .iter()
            .any(|s| s == "Audit Log took too long to answer."),
        "{drawn:?}"
    );
    t.w.shutdown();
}

#[test]
fn view_facts_say_what_the_tab_shows_and_which_hit_and_block_are_selected() {
    // Broken, a test that drives a window from outside the core (the macOS
    // testing module, the Windows shell's report) would read another hit
    // or block as selected than the one the tab marks, miss the query or
    // the timeline's title, or read rows the pane does not show.
    let mut t0 = T::new();
    assert_eq!(t0.w.view_facts(), None, "no view tab is shown");
    t0.w.shutdown();
    let mut t = with_hits(3);
    t.key(NamedKey::Down);
    let f = t.w.view_facts().expect("a view tab is shown");
    assert_eq!(f.view, "history");
    assert_eq!(f.query.as_deref(), Some(""));
    assert_eq!(f.breadcrumb, "Search");
    assert_eq!(f.hits.len(), 3);
    assert_eq!(
        f.hits[1],
        (
            "s1".to_owned(),
            Some("b2".to_owned()),
            "command 2".to_owned()
        )
    );
    assert_eq!(f.selected_hit, Some(1));
    assert_eq!(
        t.w.shown_view()
            .unwrap()
            .selected_hit()
            .map(|h| h.title.as_str()),
        Some("command 2")
    );
    assert!(
        f.rows.iter().any(|r| r.contains("command 3")),
        "{:?}",
        f.rows
    );
    assert_eq!(f.page_title, None);
    t.key(NamedKey::Enter);
    let (id, _) = t.last();
    t.answer(id, ViewAnswer::Page(Ok(page(1, 3, 2, false, false))));
    let f = t.w.view_facts().expect("still shown");
    assert_eq!(f.query, None);
    assert_eq!(f.page_title.as_deref(), Some("web-01: bash"));
    assert_eq!(f.selected_block.as_deref(), Some("b2"));
    assert!(f.hits.is_empty() && f.selected_hit.is_none(), "{f:?}");
    assert!(
        f.rows.iter().any(|r| r.contains("output 3.2")),
        "{:?}",
        f.rows
    );
    t.w.shutdown();
}

#[test]
fn the_wheel_in_a_view_tab_follows_wheel_acceleration() {
    // Broken, this shows the History tab and the other view tabs left out
    // of wheel acceleration, or slow notches (400 ms apart) or acceleration
    // at 1 changing how far they scroll.
    let moved = |max: f32, every: Duration| {
        let mut t = with_timeline(100, 2, false);
        t.w.config.mouse.scroll_acceleration = max;
        let (x, y) = t.cell(1, 1);
        let start = Instant::now();
        for i in 0..10u32 {
            let s = ScrollInput {
                lines: 3.0,
                columns: 0.0,
                x,
                y,
                mods: Modifiers::NONE,
                precise: false,
            };
            t.w.scroll_at(&mut t.host, s, start + every * i);
        }
        let back = t.scrolled_back();
        t.w.shutdown();
        back
    };
    let fast = Duration::from_millis(20);
    let slow = Duration::from_millis(400);
    assert_eq!(moved(1.0, fast), 30);
    assert_eq!(moved(4.0, slow), 30);
    let accelerated = moved(4.0, fast);
    assert!(accelerated > 30, "{accelerated}");
}
