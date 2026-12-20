//! A tab dragged out of its strip (`tab_drag`): the reorder inside the
//! strip, when the drag leaves it and the shell is asked for the
//! platform's drag, the mark where a drop would land, and how each end of
//! the drag is carried out, with a fake shell.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use crabitty_config::{ActionRef, Config};
use crabitty_pty::ExitStatus;
use crabitty_render::{ChromeItem, Renderer, SurfaceSize};
use crabitty_text::{FontConfig, FontSystem, Hinting, Scale};
use crabitty_vt_core::input::{Modifiers, MouseButton};

use super::TerminalWindow;
use super::services::DetachedTab;
use super::session_tests::{FakeLink, TestHost, info, layout_update, split_layout, window_with};
use super::tab_drag::{DragOut, TabDragEnd};
use crate::action::ActionError;
use crate::chrome::ChromeColors;
use crate::layout::{TabId, WindowId};
use crate::plugins::{
    BridgeError, BridgeStart, Contributions, CoreEvent, Invocation, PluginBridge, PluginRequest,
    PluginState, PluginSummary, UiEvent,
};
use crate::session::{ConnectionState, Role, ViewMode};
use crate::views::{ViewAnswer, ViewRequest, ViewStart};
use crate::{
    ClipboardKind, ClipboardToken, Host, InputEvent, MouseInput, MouseInputKind, Pane,
    PointerShape, PromptId, TabDrag, Waker,
};

struct NoWake;

impl Waker for NoWake {
    fn wake(&self) {}
}

/// A shell that records the drags the window asks for and the tabs it
/// is handed.
#[derive(Default)]
struct Drags {
    /// What `begin_tab_drag` answers.
    native: bool,
    begun: Vec<TabDrag>,
    redraws: u32,
    /// Tabs given to a new window.
    new_windows: Vec<DetachedTab>,
    /// The windows a tab was handed to (`move_tab_to_window`).
    given: Vec<WindowId>,
    /// The other window, which takes what it is handed.
    target: Option<(TerminalWindow, TestHost)>,
    /// The shell shows plugin pages as tabs.
    views: bool,
}

impl Host for Drags {
    fn request_redraw(&mut self) {
        self.redraws += 1;
    }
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
    fn close(&mut self, _: Option<ExitStatus>) {}
    fn view_tabs(&self) -> bool {
        self.views
    }
    fn begin_tab_drag(&mut self, drag: &TabDrag) -> bool {
        self.begun.push(drag.clone());
        self.native
    }
    fn move_tab_to_new_window(&mut self, tab: DetachedTab) -> Result<(), DetachedTab> {
        self.new_windows.push(tab);
        Ok(())
    }
    fn move_tab_to_window(
        &mut self,
        window: WindowId,
        tab: DetachedTab,
    ) -> Result<(), DetachedTab> {
        self.given.push(window);
        match self.target.as_mut() {
            Some((w, h)) if w.id() == window => w.adopt_tab(h, tab),
            _ => Err(tab),
        }
    }
}

impl Drags {
    fn native() -> Self {
        Self {
            native: true,
            ..Self::default()
        }
    }
}

fn blank(config: &Config) -> Pane {
    Pane::message(
        "",
        "test",
        crate::apply::engine_config(config, crabitty_vt_core::Size::new(80, 24)),
        Arc::new(NoWake),
    )
}

/// An ordinary window of `tabs` tabs of blank panes (no program runs),
/// its strip always shown, 1200 by 800 pixels at scale 1.
fn window(tabs: usize) -> TerminalWindow {
    let mut config = Config::default();
    config.window.padding = 0;
    config.tabs.show = crabitty_config::model::TabBarMode::Always;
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
    let mut host = Drags::default();
    for _ in 1..tabs {
        w.perform(&mut host, &ActionRef::parse("new_tab").unwrap())
            .expect("a new tab");
    }
    w
}

/// `b` joins `a`'s process, and both are on its board.
fn beside(a: &mut TerminalWindow, b: &mut TerminalWindow) {
    b.share_process_state(a.process.clone());
    a.reach_sync();
    b.reach_sync();
}

fn mouse(w: &mut TerminalWindow, host: &mut dyn Host, kind: MouseInputKind, x: f64, y: f64) {
    w.handle_input(
        host,
        InputEvent::Mouse(MouseInput {
            kind,
            x,
            y,
            mods: Modifiers::NONE,
            clicks: 1,
        }),
    );
}

/// The box of the tab shown `n`th in the strip.
fn tab_rect(w: &TerminalWindow, n: usize) -> [u32; 4] {
    w.strip_layout().tabs[n].1
}

/// The middle of a box.
fn middle(r: [u32; 4]) -> (f64, f64) {
    (
        f64::from(r[0]) + f64::from(r[2]) / 2.0,
        f64::from(r[1]) + f64::from(r[3]) / 2.0,
    )
}

/// A point in the left (`left`) or right quarter of the tab shown `n`th.
fn in_tab(w: &TerminalWindow, n: usize, left: bool) -> (f64, f64) {
    let r = tab_rect(w, n);
    let (_, y) = middle(r);
    let q = f64::from(r[2]) / 4.0;
    let x = if left {
        f64::from(r[0]) + q
    } else {
        f64::from(r[0] + r[2]) - q
    };
    (x, y)
}

/// The strip's height.
fn strip_h(w: &TerminalWindow) -> f64 {
    f64::from(w.strip_layout().height())
}

/// Presses the tab shown `n`th.
fn press_tab(w: &mut TerminalWindow, host: &mut dyn Host, n: usize) -> TabId {
    let id = w.strip_layout().tabs[n].0;
    let (x, y) = middle(tab_rect(w, n));
    mouse(w, host, MouseInputKind::Press(MouseButton::Left), x, y);
    id
}

/// Presses the tab shown `n`th and drags it well below the strip.
fn drag_out(w: &mut TerminalWindow, host: &mut dyn Host, n: usize) -> TabId {
    let id = press_tab(w, host, n);
    let (x, _) = middle(tab_rect(w, n));
    let y = strip_h(w) * 3.0 + 1.0;
    mouse(w, host, MouseInputKind::Motion, x, y);
    id
}

/// The window's strip items.
fn strip_items(w: &TerminalWindow) -> Vec<ChromeItem> {
    w.chrome_items(&w.layout())
}

/// The mark at strip x `edge`, as the strip draws it.
fn mark_at(w: &TerminalWindow, edge: u32) -> ChromeItem {
    let colors = ChromeColors::from_config(&w.config().colors);
    crate::chrome::drop_mark(&w.strip_layout(), edge, &colors, 1.0).expect("a strip")
}

// ------------------------------------------------------------ inside

#[test]
fn a_drag_inside_the_strip_reorders_as_before_and_asks_for_no_platform_drag() {
    // Broken, this shows the tab not following the pointer along the
    // strip, the shell asked for a drag that never left the strip, or the
    // drag still held after the release.
    let mut w = window(3);
    let mut host = Drags::native();
    let tabs = w.tabs();
    let a = press_tab(&mut w, &mut host, 0);
    assert_eq!(a, tabs[0]);
    // Along the strip, and below it by less than one strip height: still
    // inside.
    let (x, _) = middle(tab_rect(&w, 2));
    let y = strip_h(&w) * 1.5;
    mouse(&mut w, &mut host, MouseInputKind::Motion, x, y);
    assert_eq!(w.tabs(), [tabs[1], tabs[2], tabs[0]]);
    assert_eq!(w.active_tab(), a, "the dragged tab stays selected");
    assert!(host.begun.is_empty(), "{:?}", host.begun);
    mouse(
        &mut w,
        &mut host,
        MouseInputKind::Release(MouseButton::Left),
        x,
        y,
    );
    assert_eq!(w.mouse.tab_drag, None);
    assert_eq!(w.mouse.tab_drag_out, DragOut::Inside);
    w.shutdown();
}

#[test]
fn a_drag_leaves_the_strip_by_height_and_asks_the_shell_once() {
    // Broken, this shows the shell not asked when the pointer goes more
    // than a strip height below the strip, asked again on every motion,
    // with another tab or another point, or the window still reordering
    // or letting go of the drag while the platform's drag runs.
    let mut w = window(3);
    let mut host = Drags::native();
    let tabs = w.tabs();
    let b = drag_out(&mut w, &mut host, 1);
    assert_eq!(b, tabs[1]);
    assert_eq!(host.begun.len(), 1);
    let d = &host.begun[0];
    assert_eq!(d.tab, b);
    assert_eq!(d.title, w.tab_title(b).unwrap_or_default());
    let (x, _) = middle(tab_rect(&w, 1));
    assert_eq!((d.x, d.y), (x, strip_h(&w) * 3.0 + 1.0));
    assert!(w.tab_drag_native());
    // What still comes for that button changes nothing.
    let (x0, y0) = middle(tab_rect(&w, 0));
    mouse(&mut w, &mut host, MouseInputKind::Motion, x0, y0);
    mouse(&mut w, &mut host, MouseInputKind::Motion, x0, 700.0);
    mouse(
        &mut w,
        &mut host,
        MouseInputKind::Release(MouseButton::Left),
        x0,
        y0,
    );
    assert_eq!(w.tabs(), tabs, "no reorder while the platform drags");
    assert_eq!(host.begun.len(), 1, "asked once");
    assert!(w.tab_drag_native(), "it waits for the end of the drag");
    w.tab_drag_ended(&mut host, TabDragEnd::Cancelled);
    assert!(!w.tab_drag_native());
    w.shutdown();
}

#[test]
fn a_drag_above_the_strip_or_out_of_the_window_leaves_it() {
    // Broken, this shows a drag out through the window's top or side not
    // asking for the platform's drag.
    for (x, y) in [(-4.0, 10.0), (600.0, -2.0), (1201.0, 10.0), (600.0, 801.0)] {
        let mut w = window(2);
        let mut host = Drags::native();
        press_tab(&mut w, &mut host, 0);
        mouse(&mut w, &mut host, MouseInputKind::Motion, x, y);
        assert_eq!(host.begun.len(), 1, "at {x},{y}");
        w.shutdown();
    }
}

#[test]
fn without_a_platform_drag_the_reorder_goes_on_and_the_shell_is_asked_once() {
    // Broken, this shows a shell without a platform drag losing the
    // reorder once the pointer went out of the strip, or being asked
    // again for the same press.
    let mut w = window(3);
    let mut host = Drags::default();
    let tabs = w.tabs();
    let a = drag_out(&mut w, &mut host, 0);
    assert_eq!(host.begun.len(), 1);
    assert!(!w.tab_drag_native());
    assert_eq!(w.mouse.tab_drag, Some(a));
    let (x, y) = middle(tab_rect(&w, 2));
    mouse(&mut w, &mut host, MouseInputKind::Motion, x, y);
    assert_eq!(w.tabs(), [tabs[1], tabs[2], tabs[0]]);
    mouse(&mut w, &mut host, MouseInputKind::Motion, x, 700.0);
    assert_eq!(host.begun.len(), 1, "once per press");
    mouse(
        &mut w,
        &mut host,
        MouseInputKind::Release(MouseButton::Left),
        x,
        y,
    );
    assert_eq!(w.mouse.tab_drag, None);
    // The next press may ask again.
    drag_out(&mut w, &mut host, 0);
    assert_eq!(host.begun.len(), 2);
    w.shutdown();
}

#[test]
fn a_new_press_ends_a_platform_drag_the_shell_lost() {
    // Broken, this shows a window whose shell never reported the end of a
    // drag ignoring every later press on its strip and panes.
    let mut w = window(2);
    let mut host = Drags::native();
    drag_out(&mut w, &mut host, 0);
    assert!(w.tab_drag_native());
    let other = press_tab(&mut w, &mut host, 1);
    assert!(!w.tab_drag_native());
    assert_eq!(w.active_tab(), other, "the press selected its tab");
    assert_eq!(w.mouse.tab_drag, Some(other));
    w.shutdown();
}

// ------------------------------------------------------------ the end

#[test]
fn a_cancelled_drag_changes_nothing() {
    // Broken, this shows a cancelled drag moving, closing or reordering a
    // tab, or leaving the drag or its mark behind.
    let mut w = window(3);
    let mut host = Drags::native();
    let tabs = w.tabs();
    let b = drag_out(&mut w, &mut host, 1);
    let (x, y) = in_tab(&w, 0, true);
    assert!(w.tab_drag_over(&mut host, x, y));
    w.tab_drag_left(&mut host);
    w.tab_drag_ended(&mut host, TabDragEnd::Cancelled);
    assert_eq!(w.tabs(), tabs);
    assert_eq!(w.active_tab(), b);
    assert!(host.new_windows.is_empty() && host.given.is_empty());
    assert_eq!(w.mouse.tab_drag, None);
    assert_eq!(w.mouse.drop_mark, None);
    w.shutdown();
}

#[test]
fn dropped_on_its_own_strip_the_tab_goes_to_the_marked_place() {
    // Broken, this shows a drop on the window's own strip leaving the tab
    // where it was, or putting it one place off (the dragged tab counted
    // twice).
    let mut w = window(3);
    let mut host = Drags::native();
    let tabs = w.tabs();
    let a = drag_out(&mut w, &mut host, 0);
    let (x, y) = in_tab(&w, 2, false);
    let index = w.tab_drop_index(x, y);
    assert_eq!(index, Some(2));
    w.tab_drag_ended(
        &mut host,
        TabDragEnd::Onto {
            window: w.id(),
            index,
        },
    );
    assert_eq!(w.tabs(), [tabs[1], tabs[2], a]);
    assert_eq!(w.active_tab(), a);
    assert!(host.new_windows.is_empty() && host.given.is_empty());
    w.shutdown();
}

#[test]
fn dropped_on_its_own_panes_the_tab_stays() {
    // Broken, this shows a drop on the window's own panes moving the tab
    // to the end or out of the window.
    let mut w = window(3);
    let mut host = Drags::native();
    let tabs = w.tabs();
    drag_out(&mut w, &mut host, 0);
    assert_eq!(w.tab_drop_index(600.0, 400.0), None);
    w.tab_drag_ended(
        &mut host,
        TabDragEnd::Onto {
            window: w.id(),
            index: None,
        },
    );
    assert_eq!(w.tabs(), tabs);
    assert!(host.new_windows.is_empty() && host.given.is_empty());
    w.shutdown();
}

#[test]
fn dropped_outside_every_window_the_tab_becomes_a_window() {
    // Broken, this shows a tab released outside every window staying put,
    // another tab leaving than the dragged one, or the drag left behind.
    let mut w = window(3);
    let mut host = Drags::native();
    let tabs = w.tabs();
    let b = drag_out(&mut w, &mut host, 1);
    // Something else selected meanwhile: the dragged tab is the one that
    // leaves.
    w.select_tab_id(&mut host, tabs[2]);
    w.tab_drag_ended(&mut host, TabDragEnd::Outside);
    assert_eq!(host.new_windows.len(), 1);
    assert_eq!(w.tabs(), [tabs[0], tabs[2]]);
    assert!(!w.tabs().contains(&b));
    assert!(!w.tab_drag_native());
    w.shutdown();
    drop(host);
}

#[test]
fn the_only_tab_dropped_outside_does_nothing() {
    // Broken, this shows a window's only tab released outside asking the
    // shell for a new window, closing the window, or a message about it.
    let mut w = window(1);
    let mut host = Drags::native();
    let a = drag_out(&mut w, &mut host, 0);
    assert_eq!(host.begun.len(), 1, "the only tab may leave its strip");
    w.tab_drag_ended(&mut host, TabDragEnd::Outside);
    assert!(host.new_windows.is_empty());
    assert_eq!(w.tabs(), [a]);
    assert!(w.banner.is_none(), "no message");
    w.shutdown();
}

#[test]
fn dropped_on_another_window_the_tab_moves_there() {
    // Broken, this shows a tab dropped on another window of the process
    // staying in its own, or not handed to that window.
    //
    // The move itself is `drop_tab_on_window`, which another part of the
    // program fills: this passes on the tree where both parts are merged.
    let mut a = window(3);
    let mut b = window(1);
    beside(&mut a, &mut b);
    let tabs = a.tabs();
    let b_id = b.id();
    let mut host = Drags::native();
    host.target = Some((b, TestHost::default()));
    let moved = drag_out(&mut a, &mut host, 1);
    let index = {
        let (t, th) = host.target.as_mut().unwrap();
        let (x, y) = in_tab(t, 0, true);
        assert!(t.tab_drag_over(th, x, y));
        t.tab_drag_left(th);
        t.tab_drop_index(x, y)
    };
    assert_eq!(index, Some(0));
    a.tab_drag_ended(
        &mut host,
        TabDragEnd::Onto {
            window: b_id,
            index,
        },
    );
    assert_eq!(host.given, [b_id]);
    assert_eq!(a.tabs(), [tabs[0], tabs[2]]);
    let (mut t, _) = host.target.take().unwrap();
    assert_eq!(t.tabs().len(), 2);
    assert!(!a.tabs().contains(&moved));
    a.shutdown();
    t.shutdown();
}

// ------------------------------------------------------------ the mark

#[test]
fn the_drop_place_counts_the_tabs_without_the_dragged_one() {
    // Broken, this shows a drop on the strip of the window the drag began
    // in landing one place off, or a drop on another window's strip at
    // the wrong place, or a place given off the strip.
    let mut w = window(3);
    let mut host = Drags::native();
    // Another window's strip: every tab counts.
    let cases = [
        (0, true, 0),
        (0, false, 1),
        (1, true, 1),
        (1, false, 2),
        (2, true, 2),
        (2, false, 3),
    ];
    for (n, left, want) in cases {
        let (x, y) = in_tab(&w, n, left);
        assert_eq!(w.tab_drop_index(x, y), Some(want), "tab {n} left={left}");
    }
    // Past the tabs (the new-tab button) and off the strip.
    let new_tab = w.strip_layout().new_tab;
    let (x, y) = middle(new_tab);
    assert_eq!(w.tab_drop_index(x, y), Some(3));
    assert_eq!(w.tab_drop_index(600.0, 400.0), None);
    // The window the drag began in: the middle tab is out of the count.
    drag_out(&mut w, &mut host, 1);
    let cases = [(0, true, 0), (0, false, 1), (2, true, 1), (2, false, 2)];
    for (n, left, want) in cases {
        let (x, y) = in_tab(&w, n, left);
        assert_eq!(w.tab_drop_index(x, y), Some(want), "tab {n} left={left}");
    }
    let (x, y) = in_tab(&w, 1, true);
    assert_eq!(w.tab_drop_index(x, y), Some(1), "over itself: it stays");
    let (x, y) = middle(new_tab);
    assert_eq!(w.tab_drop_index(x, y), Some(2));
    w.tab_drag_ended(&mut host, TabDragEnd::Cancelled);
    w.shutdown();
}

#[test]
fn the_mark_stands_between_the_tabs_and_after_the_last_over_the_panes() {
    // Broken, this shows no mark, a mark at the wrong edge, a mark over
    // the panes of the window the drag began in, a drag over a window
    // answered "not taken", or no redraw when the mark moves.
    let mut w = window(3);
    let mut host = Drags::default();
    let r: Vec<[u32; 4]> = (0..3).map(|n| tab_rect(&w, n)).collect();
    // Over the second tab's left half: between the first and the second.
    let (x, y) = in_tab(&w, 1, true);
    let before = host.redraws;
    assert!(w.tab_drag_over(&mut host, x, y));
    assert_eq!(w.mouse.drop_mark, Some(r[1][0]));
    assert!(strip_items(&w).contains(&mark_at(&w, r[1][0])));
    assert!(host.redraws > before, "the mark moved: a redraw");
    // The same place again: no redraw.
    let before = host.redraws;
    assert!(w.tab_drag_over(&mut host, x + 1.0, y));
    assert_eq!(host.redraws, before);
    // Over the panes: after the last tab.
    assert!(w.tab_drag_over(&mut host, 600.0, 400.0));
    let end = r[2][0] + r[2][2];
    assert_eq!(w.mouse.drop_mark, Some(end));
    assert!(strip_items(&w).contains(&mark_at(&w, end)));
    // Gone when the drag leaves.
    w.tab_drag_left(&mut host);
    assert_eq!(w.mouse.drop_mark, None);
    assert!(!strip_items(&w).contains(&mark_at(&w, end)));
    // The window the drag began in: over its own panes, no mark (a drop
    // there changes nothing), but a drop is still taken.
    let mut host = Drags::native();
    drag_out(&mut w, &mut host, 0);
    assert!(w.tab_drag_over(&mut host, 600.0, 400.0));
    assert_eq!(w.mouse.drop_mark, None);
    w.tab_drag_ended(&mut host, TabDragEnd::Cancelled);
    w.shutdown();
}

#[test]
fn hovering_moves_no_tab() {
    // Broken, this shows the tabs of a window sliding about while a drag
    // passes over its strip.
    let mut w = window(3);
    let mut host = Drags::default();
    let tabs = w.tabs();
    let boxes = w.strip_layout().tabs;
    let width = w.strip_layout().strip[2];
    for x in (0..width).step_by(37) {
        w.tab_drag_over(&mut host, f64::from(x), 10.0);
        assert_eq!(w.tabs(), tabs);
        assert_eq!(w.strip_layout().tabs, boxes);
    }
    w.tab_drag_left(&mut host);
    w.shutdown();
}

#[test]
fn the_mark_is_a_thin_accent_bar_as_tall_as_the_tabs() {
    // Broken, this shows the mark drawn in another colour, as wide as a
    // tab, outside the strip, or not centred on the edge.
    let mut w = window(2);
    let strip = w.strip_layout();
    let colors = ChromeColors::from_config(&w.config().colors);
    let r = strip.tabs[1].1;
    let Some(ChromeItem::Rect { rect, color, .. }) =
        crate::chrome::drop_mark(&strip, r[0], &colors, 1.0)
    else {
        panic!("a filled rectangle")
    };
    assert_eq!(color, colors.accent);
    assert_eq!(rect, [r[0] as f32 - 1.0, r[1] as f32, 2.0, r[3] as f32]);
    // At the strip's end it stays inside.
    let w_end = strip.strip[2];
    let Some(ChromeItem::Rect { rect, .. }) = crate::chrome::drop_mark(&strip, w_end, &colors, 2.0)
    else {
        panic!("a filled rectangle")
    };
    assert!(rect[0] + rect[2] <= w_end as f32, "{rect:?}");
    assert_eq!(rect[2], 4.0, "two logical pixels at scale 2");
    w.shutdown();
}

#[test]
fn a_window_that_cannot_take_a_tab_shows_no_mark() {
    // Broken, this shows a read-only session window marking a place for a
    // tab it would refuse, or answering that it would take it.
    let link = FakeLink::default();
    link.with(|s| {
        s.info = Some(info(
            Role::ReadOnly,
            ViewMode::Follow,
            ConnectionState::Connected { screen_mode: false },
        ));
    });
    let mut c = Config::default();
    c.window.padding = 0;
    c.tabs.show = crabitty_config::model::TabBarMode::Always;
    let (mut w, mut host) = window_with(c, &link);
    let (l, _, _) = split_layout();
    link.push(layout_update(l, 1));
    w.on_wake(&mut host, Instant::now());
    assert!(w.take_facts().refusal.is_some());
    let (x, y) = in_tab(&w, 0, true);
    assert!(!w.tab_drag_over(&mut host, x, y));
    assert_eq!(w.mouse.drop_mark, None);
    assert!(!w.tab_drag_over(&mut host, 500.0, 400.0));
    assert_eq!(w.mouse.drop_mark, None);
    w.shutdown();
}

// ------------------------------------------------------------ plugin pages

const PLUGIN: &str = "dev.example.audit";

/// A plugin bridge that opens what a test asks and answers nothing.
#[derive(Clone, Default)]
struct Fake {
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
    fn view_request(&self, _: &str, _: &str, _: u64, _: ViewRequest) -> Option<ViewAnswer> {
        None
    }
}

#[test]
fn a_plugins_page_never_leaves_its_window() {
    // Broken, this shows a plugin's page dragged out of the strip asking
    // the shell for a drag between windows (it cannot move).
    let mut w = window(1);
    let mut host = Drags::native();
    host.views = true;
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
    w.on_wake(&mut host, Instant::now());
    fake.requests.lock().unwrap().push(PluginRequest::OpenView {
        plugin: PLUGIN.into(),
        view: "history".into(),
        title: "Command History".into(),
        window: None,
        start: ViewStart::Search(String::new()),
    });
    w.on_wake(&mut host, Instant::now());
    let model = w.chrome_model();
    assert_eq!(model.tabs.len(), 2, "the page has its tab");
    assert!(model.tabs[1].view);
    drag_out(&mut w, &mut host, 1);
    assert!(host.begun.is_empty(), "{:?}", host.begun);
    assert!(!w.tab_drag_native());
    // Out of the window as well.
    mouse(&mut w, &mut host, MouseInputKind::Motion, -5.0, 10.0);
    assert!(host.begun.is_empty());
    mouse(
        &mut w,
        &mut host,
        MouseInputKind::Release(MouseButton::Left),
        -5.0,
        10.0,
    );
    // The layout's tab still leaves.
    drag_out(&mut w, &mut host, 0);
    assert_eq!(host.begun.len(), 1);
    w.tab_drag_ended(&mut host, TabDragEnd::Cancelled);
    w.shutdown();
}
