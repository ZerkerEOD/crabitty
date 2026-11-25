//! The Phase 3 packages wired into one window, without PTYs
//! (`docs/specs/daily-driver.md` sections 3 to 6, 9, 11, 13, 14 and 21):
//! frames of tabs, splits, the palette and the search bar through the soft
//! backend; key chords and the palette running actions; search over
//! scrollback; notifications through the policy and the limiter; links
//! and pointer shapes; themes, preview and `set_theme`; tab menus and
//! moving a tab to a new window.

mod support;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_config::ActionRef;
use crabitty_core::layout::PaneId;
use crabitty_core::notify::NotificationId;
use crabitty_core::{
    InputEvent, KeyInput, MenuItem, MouseInput, MouseInputKind, PointerShape, ProgramPointer,
};
use crabitty_vt_core::input::{Key, KeyEvent, KeyEventKind, Modifiers, MouseButton, NamedKey};
use support::{Harness, Spawned, config, record_spawns};

fn act(h: &mut Harness, action: &str) {
    let a = ActionRef::parse(action).expect("valid action");
    h.window.perform(&mut h.host, &a).expect(action);
}

fn spawning(
    cols: u16,
    rows: u16,
    c: crabitty_config::Config,
) -> (Harness, Arc<Mutex<Vec<Spawned>>>) {
    let mut h = Harness::with_config(cols, rows, c);
    let s = record_spawns(&mut h.window, h.waker.clone());
    (h, s)
}

fn feed(spawned: &Arc<Mutex<Vec<Spawned>>>, i: usize, bytes: &[u8]) {
    spawned.lock().unwrap()[i].input.feed(bytes);
}

fn key(h: &mut Harness, key: Key, mods: Modifiers, text: &str) {
    h.send(InputEvent::Key(KeyInput {
        event: KeyEvent {
            key,
            mods,
            kind: KeyEventKind::Press,
            shifted: None,
            base_layout: None,
            text: text.to_owned(),
        },
        physical: None,
    }));
}

fn type_text(h: &mut Harness, s: &str) {
    for c in s.chars() {
        key(h, Key::Char(c), Modifiers::NONE, &c.to_string());
    }
}

fn named(h: &mut Harness, k: NamedKey) {
    key(h, Key::Named(k), Modifiers::NONE, "");
}

fn mouse(h: &mut Harness, kind: MouseInputKind, x: f64, y: f64, mods: Modifiers) {
    h.send(InputEvent::Mouse(MouseInput {
        kind,
        x,
        y,
        mods,
        clicks: 1,
    }));
}

/// Draws one frame and lets the after-first-frame work start.
fn first_frame(h: &mut Harness) {
    h.render();
    h.wake();
}

/// Wakes the window until `cond` holds (search and theme threads).
fn until(h: &mut Harness, what: &str, mut cond: impl FnMut(&Harness) -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    let mut seen = h.waker.count();
    while !cond(h) {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        seen = h.waker.wait_past(seen, Duration::from_millis(20));
        h.window
            .on_wake(&mut h.host, Instant::now() + Duration::from_millis(100));
    }
}

/// The pointer shape last asked for (the window starts with the I-beam).
fn pointer(h: &Harness) -> Option<PointerShape> {
    Some(
        h.host
            .pointers
            .last()
            .copied()
            .unwrap_or(PointerShape::Text),
    )
}

fn background(h: &Harness) -> [u8; 3] {
    let t = h.window.pane().lock();
    let c = t.background_color();
    [c.r, c.g, c.b]
}

// ------------------------------------------------------------------ frames

#[test]
fn two_tabs_draw_the_strip() {
    let (mut h, spawned) = spawning(40, 8, config());
    // The strip shows the window's name: a fixed one for the picture.
    assert!(h.window.set_window_name("tabs-1"));
    h.output(b"first");
    act(&mut h, "new_tab");
    feed(&spawned, 0, b"second\x1b]2;two\x07");
    h.wake();
    assert_eq!(h.host.chrome_changes, 1, "the strip appeared");
    let img = h.render();
    support::check_golden("two_tabs_strip", &img);
}

#[test]
fn split_with_dim_and_focus_border() {
    let mut c = config();
    c.splits.inactive_dim = 0.5;
    let (mut h, spawned) = spawning(40, 10, c);
    h.output(b"top pane");
    act(&mut h, "split_down");
    feed(&spawned, 0, b"bottom");
    h.wake();
    let img = h.render();
    support::check_golden("split_dim_focus_border", &img);
}

#[test]
fn one_pane_frame_stays_the_phase_2_frame_after_a_split_closes() {
    let (mut h, _spawned) = spawning(30, 6, config());
    h.output(b"hello");
    let before = h.render();
    act(&mut h, "split_right");
    h.render();
    act(&mut h, "close_pane");
    h.output(b" again");
    let after = h.render();
    // A fresh single-pane window shows the same text.
    let mut fresh = Harness::new(30, 6);
    fresh.output(b"hello again");
    assert_eq!(after.pixels, fresh.render().pixels);
    assert_ne!(before.pixels, after.pixels);
}

// ----------------------------------------------------------------- palette

#[test]
fn palette_opens_by_chord_filters_and_runs() {
    let (mut h, _spawned) = spawning(60, 16, config());
    first_frame(&mut h);
    key(
        &mut h,
        Key::Char('p'),
        Modifiers(Modifiers::CTRL.0 | Modifiers::SHIFT.0),
        "",
    );
    assert!(h.window.palette_open());
    type_text(&mut h, "split dow");
    let p = h.window.palette().unwrap();
    assert_eq!(
        p.selected_entry().map(|e| e.action.as_str()),
        Some("split_down")
    );
    let img = h.render();
    support::check_golden("palette_open", &img);
    // Typed keys never reached the program.
    assert!(h.written().is_empty());
    named(&mut h, NamedKey::Enter);
    assert!(!h.window.palette_open());
    assert_eq!(h.window.tab_panes(h.window.active_tab()).len(), 2);
    let recent = h.window.process_state().recent_actions();
    assert_eq!(recent.first().map(ActionRef::as_str), Some("split_down"));
    // Escape closes without running.
    act(&mut h, "open_palette");
    type_text(&mut h, "zoom");
    named(&mut h, NamedKey::Escape);
    assert!(!h.window.palette_open());
    assert!(!h.window.chrome_model().tabs[0].zoomed);
}

/// The palette over a split changes nothing outside its own box: no
/// accent, selection or highlight lands in a pane (the crimson band seen
/// over the right pane was the earlier "Select All" selection, drawn in
/// `colors.selection_background`); with a selection, only its rows
/// differ from the frame without one.
#[test]
fn palette_over_a_split_draws_only_inside_its_box() {
    let (mut h, spawned) = spawning(100, 16, config());
    h.output(b"left pane\r\n$ ");
    act(&mut h, "split_right");
    feed(&spawned, 0, b"right-pane-ok\r\n$ ");
    h.wake();
    first_frame(&mut h);
    let before = h.render();
    act(&mut h, "open_palette");
    type_text(&mut h, "split down");
    let open = h.render();
    let m = h.window.renderer().metrics();
    let (cw, ch) = (u32::from(m.cell_width), u32::from(m.cell_height));
    // The palette's box (palette.rs): 72 columns centred, from one row
    // below the top, at most PALETTE_ROWS + 1 rows of one cell plus
    // padding each.
    let w = before.width;
    let box_w = (72 * cw).min(w - 2 * cw);
    let x0 = (w - box_w) / 2;
    let rows = 2 * ch;
    let y1 = ch + 12 * rows;
    for y in 0..before.height {
        for x in 0..w {
            let i = ((y * w + x) * 4) as usize;
            let inside = x + 1 >= x0 && x <= x0 + box_w && y + 1 >= ch && y <= y1;
            if !inside {
                assert_eq!(
                    before.pixels[i..i + 4],
                    open.pixels[i..i + 4],
                    "({x},{y}) changed outside the palette box"
                );
            }
        }
    }
    named(&mut h, NamedKey::Escape);
    // A selection in the right pane is drawn on its own rows only.
    act(&mut h, "select_all");
    let selected = h.render();
    let right = h.window.layout().rect_of(h.window.focused_pane()).unwrap();
    for y in 0..before.height {
        for x in 0..w {
            let i = ((y * w + x) * 4) as usize;
            if before.pixels[i..i + 4] != selected.pixels[i..i + 4] {
                assert!(
                    x >= right[0] && x < right[0] + right[2] && y < right[1] + 2 * ch + ch,
                    "({x},{y}): the selection reaches outside its rows"
                );
            }
        }
    }
}

#[test]
fn rename_tab_is_a_palette_prompt() {
    let (mut h, _spawned) = spawning(60, 16, config());
    act(&mut h, "rename_tab");
    assert!(h.window.palette_open());
    for _ in 0..40 {
        named(&mut h, NamedKey::Backspace);
    }
    type_text(&mut h, "logs");
    named(&mut h, NamedKey::Enter);
    let t = h.window.active_tab();
    assert_eq!(h.window.tab_title(t).as_deref(), Some("logs"));
    assert_eq!(h.host.titles.last().map(String::as_str), Some("logs"));
}

#[test]
fn themes_are_listed_previewed_and_restored() {
    let (mut h, _spawned) = spawning(60, 16, config());
    first_frame(&mut h);
    until(&mut h, "the theme list", |h| {
        h.window
            .registry()
            .dynamic()
            .iter()
            .any(|e| e.action.as_str() == "set_theme:coral-reef")
    });
    let classic = background(&h);
    act(&mut h, "open_palette:themes");
    type_text(&mut h, "coral");
    assert_ne!(background(&h), classic, "previewed");
    // The shell hears of the preview, so its other windows can follow, and
    // of the undo.
    let own = h.window.config().colors.clone();
    let told = h.host.colors_shown.last().cloned().expect("told");
    assert_ne!(told.background, own.background, "the previewed theme");
    named(&mut h, NamedKey::Escape);
    assert_eq!(background(&h), classic, "restored");
    assert_eq!(h.host.colors_shown.last(), Some(&own), "the undo");
    // Running the entry keeps the theme (no config files here: applied
    // directly).
    act(&mut h, "open_palette:themes");
    type_text(&mut h, "coral");
    named(&mut h, NamedKey::Enter);
    let coral = background(&h);
    assert_ne!(coral, classic);
    assert_eq!(
        h.window.config().theme,
        crabitty_config::model::ThemeSetting::Name("coral-reef".into())
    );
    // An invalid name is refused.
    let bad = ActionRef::parse("set_theme:../x").unwrap();
    assert!(h.window.perform(&mut h.host, &bad).is_err());
}

// ------------------------------------------------------------------ search

fn scrollback(h: &mut Harness, lines: usize) {
    let mut out = Vec::new();
    for i in 0..lines {
        out.extend_from_slice(
            format!("line {i} {}\r\n", if i % 7 == 0 { "needle" } else { "" }).as_bytes(),
        );
    }
    h.output(&out);
}

fn settled(h: &Harness) -> bool {
    let id = h.window.focused_pane();
    h.window
        .search_bar(id)
        .and_then(|b| b.searcher())
        .is_some_and(|s| s.is_settled() && s.status().complete)
}

#[test]
fn search_finds_matches_in_scrollback_and_navigates() {
    let (mut h, _spawned) = spawning(40, 8, config());
    scrollback(&mut h, 60);
    key(
        &mut h,
        Key::Char('f'),
        Modifiers(Modifiers::CTRL.0 | Modifiers::SHIFT.0),
        "",
    );
    let id = h.window.focused_pane();
    assert_eq!(h.window.search_query(id), Some(""));
    type_text(&mut h, "needle");
    assert!(h.written().is_empty(), "the bar has the keyboard");
    until(&mut h, "the search", settled);
    let bar = h.window.search_bar(id).unwrap();
    assert_eq!(bar.searcher().unwrap().matches().len(), 9);
    let img = h.render();
    support::check_golden("search_bar_matches", &img);
    // Enter: the newest match; Shift+Enter: older ones, scrolled into view
    // and selected.
    named(&mut h, NamedKey::Enter);
    assert_eq!(h.window.selection_text().as_deref(), Some("needle"));
    for _ in 0..4 {
        key(&mut h, Key::Named(NamedKey::Enter), Modifiers::SHIFT, "");
    }
    assert!(
        h.window.scroll_back() > 0,
        "an older match is in scrollback"
    );
    assert_eq!(h.window.selection_text().as_deref(), Some("needle"));
    assert_eq!(h.window.search_bar(id).unwrap().count_text(), "5 of 9");
    act(&mut h, "search_next");
    assert_eq!(h.window.search_bar(id).unwrap().count_text(), "6 of 9");
    // Escape closes the bar; the selection stays; keys reach the program.
    named(&mut h, NamedKey::Escape);
    assert!(h.window.search_bar(id).is_none());
    assert_eq!(h.window.selection_text().as_deref(), Some("needle"));
    type_text(&mut h, "x");
    assert_eq!(h.written(), b"x");
}

// ----------------------------------------------------------- notifications

#[test]
fn program_notifications_in_a_hidden_tab_are_shown_once_and_limited() {
    let (mut h, spawned) = spawning(40, 8, config());
    h.output(b"\x1b]2;builder\x07");
    act(&mut h, "new_tab");
    // OSC 9 in the selected tab of a focused window: not shown.
    feed(&spawned, 0, b"\x1b]9;seen\x07");
    h.wake();
    assert!(h.host.shown.is_empty());
    // OSC 777 in the hidden tab: shown, naming the tab.
    h.output(b"\x1b]777;notify;Build;done\x07");
    assert_eq!(h.host.shown.len(), 1);
    let n = h.host.shown[0].clone();
    assert_eq!(n.title, "Build");
    assert_eq!(n.body, "done\nin builder");
    // A flood: the pane's bucket (3) holds; the rest only mark the tab.
    for i in 0..20 {
        h.output(format!("\x1b]9;n{i}\x07").as_bytes());
    }
    assert_eq!(h.host.shown.len(), 3, "burst of 3 per pane");
    assert!(
        h.window.chrome_model().tabs[0].bell,
        "dropped ones mark the tab"
    );
    // OSC 99 too (vt-core assembles it).
    // A click selects the tab and focuses the pane.
    assert!(h.window.notification_clicked(&mut h.host, n.id));
    assert_eq!(h.window.active_tab(), h.window.tabs()[0]);
    assert!(
        !h.window
            .notification_clicked(&mut h.host, NotificationId(9999))
    );
}

#[test]
fn osc_99_and_bell_notifications_follow_the_settings() {
    let mut c = config();
    c.notifications.bell = true;
    let (mut h, _spawned) = spawning(40, 8, c);
    h.send(InputEvent::Focus(false));
    h.output(b"\x1b]99;i=1:d=0;Hello\x1b\\\x1b]99;i=1:p=body;World\x1b\\");
    assert_eq!(h.host.shown.len(), 1);
    assert_eq!(h.host.shown[0].title, "Hello");
    assert!(h.host.shown[0].body.starts_with("World\n"));
    h.output(b"\x07");
    assert_eq!(h.host.shown.len(), 2);
    assert_eq!(h.host.shown[1].title, "Bell");
}

#[test]
fn progress_reaches_the_tab_and_the_taskbar() {
    let (mut h, _spawned) = spawning(40, 8, config());
    h.output(b"\x1b]9;4;1;40\x07");
    assert_eq!(
        h.window.chrome_model().tabs[0].progress,
        Some(crabitty_core::chrome::TabProgress::Normal(40))
    );
    assert_eq!(
        h.host.progress.last(),
        Some(&Some(crabitty_core::chrome::TabProgress::Normal(40)))
    );
    h.output(b"\x1b]9;4;0\x07");
    assert_eq!(h.window.chrome_model().tabs[0].progress, None);
}

// ------------------------------------------------------- links and pointers

#[test]
fn links_open_with_the_modifier_by_policy() {
    let (mut h, _spawned) = spawning(60, 6, config());
    h.output(b"\x1b]8;;https://example.com/a\x1b\\web\x1b]8;;\x1b\\ \x1b]8;;mailto:me@example.com\x1b\\mail\x1b]8;;\x1b\\ see http://plain.example/x.");
    let (x, y) = h.cell_center(1, 0);
    // Without the modifier: nothing happens beyond a selection press.
    mouse(&mut h, MouseInputKind::Motion, x, y, Modifiers::NONE);
    assert_eq!(pointer(&h), Some(PointerShape::Text));
    mouse(&mut h, MouseInputKind::Motion, x, y, Modifiers::CTRL);
    assert_eq!(pointer(&h), Some(PointerShape::Link));
    mouse(
        &mut h,
        MouseInputKind::Press(MouseButton::Left),
        x,
        y,
        Modifiers::CTRL,
    );
    mouse(
        &mut h,
        MouseInputKind::Release(MouseButton::Left),
        x,
        y,
        Modifiers::CTRL,
    );
    assert_eq!(h.host.opened, ["https://example.com/a"]);
    assert!(h.window.selection().is_none(), "the click is the link's");
    // mailto asks first (links.confirm = non_web).
    h.host.confirm_answer = true;
    let (x, y) = h.cell_center(5, 0);
    mouse(&mut h, MouseInputKind::Motion, x, y, Modifiers::CTRL);
    mouse(
        &mut h,
        MouseInputKind::Press(MouseButton::Left),
        x,
        y,
        Modifiers::CTRL,
    );
    assert_eq!(h.host.confirms.len(), 1);
    assert_eq!(h.host.opened.len(), 1, "not before the answer");
    let id = h.host.confirms[0].0;
    h.window.answer_prompt(&mut h.host, id, true);
    assert_eq!(
        h.host.opened.last().map(String::as_str),
        Some("mailto:me@example.com")
    );
    // A detected URL, without its trailing full stop.
    let (x, y) = h.cell_center(20, 0);
    mouse(&mut h, MouseInputKind::Motion, x, y, Modifiers::CTRL);
    mouse(
        &mut h,
        MouseInputKind::Press(MouseButton::Left),
        x,
        y,
        Modifiers::CTRL,
    );
    assert_eq!(
        h.host.opened.last().map(String::as_str),
        Some("http://plain.example/x")
    );
}

#[test]
fn program_pointer_shape_applies_while_reporting() {
    let (mut h, _spawned) = spawning(40, 6, config());
    h.output(b"\x1b]22;wait\x1b\\");
    let (x, y) = h.cell_center(3, 2);
    mouse(&mut h, MouseInputKind::Motion, x, y, Modifiers::NONE);
    assert_eq!(pointer(&h), Some(PointerShape::Text), "no reporting");
    h.output(b"\x1b[?1000h");
    mouse(&mut h, MouseInputKind::Motion, x + 20.0, y, Modifiers::NONE);
    assert_eq!(
        pointer(&h),
        Some(PointerShape::Program(ProgramPointer::Wait))
    );
    h.output(b"\x1b]22;\x1b\\");
    mouse(&mut h, MouseInputKind::Motion, x, y, Modifiers::NONE);
    assert_eq!(pointer(&h), Some(PointerShape::Default));
    assert_eq!(
        PointerShape::Program(ProgramPointer::NsResize).css_name(),
        "ns-resize"
    );
}

#[test]
fn dividers_show_resize_pointers() {
    let (mut h, _spawned) = spawning(40, 10, config());
    act(&mut h, "split_right");
    let l = h.window.layout();
    let d = l.dividers[0].1;
    let (x, y) = (f64::from(d[0]) + 0.5, f64::from(d[1] + d[3] / 2));
    mouse(&mut h, MouseInputKind::Motion, x, y, Modifiers::NONE);
    assert_eq!(pointer(&h), Some(PointerShape::ColResize));
    act(&mut h, "split_down");
    let l = h.window.layout();
    let d = l
        .dividers
        .iter()
        .map(|(_, r)| *r)
        .find(|r| r[2] > r[3])
        .unwrap();
    let (x, y) = (f64::from(d[0] + d[2] / 2), f64::from(d[1]) + 0.5);
    mouse(&mut h, MouseInputKind::Motion, x, y, Modifiers::NONE);
    assert_eq!(pointer(&h), Some(PointerShape::RowResize));
}

// ------------------------------------------------------- tabs and windows

#[test]
fn tab_menu_and_close_other_tabs() {
    let (mut h, _spawned) = spawning(40, 8, config());
    act(&mut h, "new_tab");
    act(&mut h, "new_tab");
    let strip = h.window.strip_layout();
    let r = strip.tabs[1].1;
    mouse(
        &mut h,
        MouseInputKind::Press(MouseButton::Right),
        f64::from(r[0] + 5),
        f64::from(r[1] + 5),
        Modifiers::NONE,
    );
    let menu = h.host.menus.last().unwrap();
    let actions: Vec<&str> = menu
        .iter()
        .filter_map(|m| match m {
            MenuItem::Action { action, .. } => Some(action.as_str()),
            MenuItem::Separator => None,
        })
        .collect();
    assert!(actions.contains(&"close_other_tabs"));
    assert!(actions.contains(&"move_tab_to_new_window"));
    let keep = h.window.active_tab();
    act(&mut h, "close_other_tabs");
    assert_eq!(h.window.tabs(), [keep]);
}

#[test]
fn a_tab_moves_to_a_new_window_with_its_panes() {
    let (mut h, spawned) = spawning(40, 8, config());
    act(&mut h, "new_tab");
    let moving = h.window.active_tab();
    let pane: PaneId = h.window.focused_pane();
    // A shell that cannot: the tab stays.
    let a = ActionRef::parse("move_tab_to_new_window").unwrap();
    assert!(h.window.perform(&mut h.host, &a).is_err());
    assert_eq!(h.window.tabs().len(), 2);
    h.host.take_tabs = true;
    act(&mut h, "move_tab_to_new_window");
    assert_eq!(h.window.tabs().len(), 1);
    let tab = h.host.moved_tabs.pop().unwrap();
    assert_eq!(tab.id(), moving);
    // The new window gets the configuration of the window it left.
    assert_eq!(tab.config(), h.window.config());
    assert_eq!(tab.config(), &config());
    let waker = Arc::new(support::TestWaker::default());
    let renderer = crabitty_core::render::Renderer::new(
        support::fonts(),
        crabitty_core::apply::render_options(&config()),
        support::surface_for(crabitty_vt_core::Size::new(40, 8), &config()),
    );
    let mut w =
        crabitty_core::TerminalWindow::from_detached_tab(config(), tab, renderer, waker.clone());
    assert_eq!(w.pane_ids(), [pane]);
    // Its output now wakes the new window.
    let seen = waker.count();
    feed(&spawned, 0, b"moved");
    assert!(waker.wait_past(seen, Duration::from_secs(5)) > seen);
    let mut host = support::RecordingHost::default();
    w.on_wake(&mut host, Instant::now());
    let t = w.pane().lock();
    assert_eq!(t.grid().active_row(0).unwrap().text().trim_end(), "moved");
}

#[test]
fn plugin_bindings_are_inert_without_a_plugin_host() {
    // Plugins spec 4.1 item 4: until a host read its manifest index (here:
    // never, no host), a binding to a plugin action warns about nothing
    // and its chord does nothing (it does not reach the program). The
    // warning once the index is read is in tests/plugins_live.rs.
    let mut c = config();
    c.keybinds.insert(
        "ctrl+shift+y".into(),
        ActionRef::parse("dev.plugin.thing").unwrap(),
    );
    let mut h = Harness::with_config(40, 6, c);
    assert_eq!(h.window.banner(), None);
    key(
        &mut h,
        Key::Char('y'),
        Modifiers::CTRL | Modifiers::SHIFT,
        "Y",
    );
    assert!(h.written().is_empty(), "{:?}", h.written());
}
