//! Tabs and split panes in one window without PTYs
//! (`docs/specs/daily-driver.md` sections 3, 4 and 21): the model, the
//! per-pane engine state, input and mouse routing, close semantics,
//! working-directory inheritance, titles, bells, activity, command
//! records, the strip and hot reload. Panes the window starts come from a
//! recording spawner (`support::record_spawns`).

mod support;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_config::model::{ConfirmClose, NewWorkingDirectory, TabBarMode};
use crabitty_config::{ActionRef, Change, ReloadEvent};
use crabitty_core::action::ActionError;
use crabitty_core::chrome::{CaptionButton, CaptionMode, ChromeHit, Edge, TabProgress};
use crabitty_core::instance::{CommandEvent, CommandLog};
use crabitty_core::layout::{Axis, Node};
use crabitty_core::{InputEvent, KeyInput, MouseInput, MouseInputKind};
use crabitty_vt_core::input::{Key, KeyEvent, KeyEventKind, Modifiers, MouseButton};
use support::{Harness, Spawned, config, record_spawns};

fn act(h: &mut Harness, action: &str) -> Result<(), ActionError> {
    let a = ActionRef::parse(action).expect("valid action");
    h.window.perform(&mut h.host, &a)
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

fn click(h: &mut Harness, button: MouseButton, x: f64, y: f64, clicks: u8) {
    for kind in [
        MouseInputKind::Press(button),
        MouseInputKind::Release(button),
    ] {
        h.send(InputEvent::Mouse(MouseInput {
            kind,
            x,
            y,
            mods: Modifiers::NONE,
            clicks,
        }));
    }
}

fn mouse(h: &mut Harness, kind: MouseInputKind, x: f64, y: f64) {
    h.send(InputEvent::Mouse(MouseInput {
        kind,
        x,
        y,
        mods: Modifiers::NONE,
        clicks: 1,
    }));
}

fn type_char(h: &mut Harness, c: char, mods: Modifiers) {
    h.send(InputEvent::Key(KeyInput {
        event: KeyEvent {
            key: Key::Char(c),
            mods,
            kind: KeyEventKind::Press,
            shifted: None,
            base_layout: None,
            text: if mods == Modifiers::NONE {
                c.to_string()
            } else {
                String::new()
            },
        },
        physical: None,
    }));
}

fn size_of(h: &Harness, pane: crabitty_core::layout::PaneId) -> (u16, u16) {
    let s = h.window.pane_by_id(pane).unwrap().lock().size();
    (s.cols, s.rows)
}

fn feed(spawned: &Arc<Mutex<Vec<Spawned>>>, i: usize, bytes: &[u8]) {
    spawned.lock().unwrap()[i].input.feed(bytes);
}

fn taken(spawned: &Arc<Mutex<Vec<Spawned>>>, i: usize) -> Vec<u8> {
    spawned.lock().unwrap()[i].sink.take()
}

#[test]
fn split_right_sizes_both_panes_and_focuses_the_new_one() {
    let (mut h, spawned) = spawning(80, 24, config());
    let first = h.window.focused_pane();
    act(&mut h, "split_right").unwrap();
    let tab = h.window.active_tab();
    let panes = h.window.tab_panes(tab);
    assert_eq!(panes.len(), 2);
    assert_eq!(panes[0], first);
    let second = panes[1];
    assert_eq!(h.window.focused_pane(), second);
    // 804 px: 803 after the divider, half snapped to 40 cells = 400 px for
    // the first pane, 403 px for the second; 2 px padding each side.
    let req = spawned.lock().unwrap()[0].request.size;
    assert_eq!((req.cols, req.rows), (39, 24));
    h.render();
    assert_eq!(size_of(&h, first), (39, 24));
    assert_eq!(size_of(&h, second), (39, 24));
    let l = h.window.layout();
    assert_eq!(
        l.panes,
        [(first, [0, 0, 400, 388]), (second, [401, 0, 403, 388])]
    );
    assert_eq!(l.dividers.len(), 1);
    // Down splits the focused (second) pane.
    act(&mut h, "split_down").unwrap();
    h.render();
    let third = h.window.focused_pane();
    assert_eq!(h.window.tab_panes(tab), [first, second, third]);
    assert_eq!(size_of(&h, second), (39, 11));
    assert_eq!(size_of(&h, third), (39, 11));
    // The source saw the PTY resize of the first pane.
    assert!(h.sink.sizes.lock().unwrap().iter().any(|s| s.cols == 39));
    h.window.tab_tree(tab).unwrap().check().unwrap();
}

#[test]
fn a_split_below_the_minimum_is_refused_with_a_banner() {
    let (mut h, spawned) = spawning(3, 4, config());
    act(&mut h, "split_right").unwrap();
    assert_eq!(h.window.tab_panes(h.window.active_tab()).len(), 1);
    assert!(spawned.lock().unwrap().is_empty(), "nothing started");
    assert!(h.window.banner().unwrap().contains("not enough room"));
}

#[test]
fn keys_go_to_the_focused_pane_and_focus_reports_follow() {
    let mut c = config();
    c.keybinds.insert(
        "ctrl+shift+d".into(),
        ActionRef::parse("split_right").unwrap(),
    );
    c.keybinds.insert(
        "ctrl+alt+h".into(),
        ActionRef::parse("focus_pane:left").unwrap(),
    );
    let (mut h, spawned) = spawning(80, 24, c);
    let first = h.window.focused_pane();
    h.output(b"\x1b[?1004h");
    // The bound chord splits; nothing reaches the program.
    type_char(
        &mut h,
        'd',
        Modifiers(Modifiers::CTRL.0 | Modifiers::SHIFT.0),
    );
    assert_eq!(h.window.tab_panes(h.window.active_tab()).len(), 2);
    assert_eq!(h.written(), b"\x1b[O", "first pane lost focus");
    feed(&spawned, 0, b"\x1b[?1004h");
    type_char(&mut h, 'x', Modifiers::NONE);
    assert_eq!(taken(&spawned, 0), b"x");
    assert!(h.written().is_empty());
    type_char(&mut h, 'h', Modifiers(Modifiers::CTRL.0 | Modifiers::ALT.0));
    assert_eq!(h.window.focused_pane(), first);
    assert_eq!(h.written(), b"\x1b[I");
    assert_eq!(taken(&spawned, 0), b"\x1b[O");
    type_char(&mut h, 'y', Modifiers::NONE);
    assert_eq!(h.written(), b"y");
    // Window focus reaches the focused pane only.
    h.send(InputEvent::Focus(false));
    assert_eq!(h.written(), b"\x1b[O");
    assert!(taken(&spawned, 0).is_empty());
}

/// Broken, the press that focuses a pane would be kept from a program that
/// reports the mouse (it used to be), its release would be lost, or the
/// report would use the other pane's cells.
#[test]
fn the_press_that_focuses_a_pane_reaches_its_program_in_pane_cells() {
    let mut c = config();
    c.splits.focus_follows_mouse = false;
    let (mut h, spawned) = spawning(80, 24, c);
    let first = h.window.focused_pane();
    act(&mut h, "split_right").unwrap();
    let second = h.window.focused_pane();
    h.render();
    h.output(b"\x1b[?1000h\x1b[?1006h");
    feed(&spawned, 0, b"\x1b[?1000h\x1b[?1006h");
    h.wake();
    // A press in the first pane focuses it and is reported there, in the
    // first pane's own cells, with its release.
    click(&mut h, MouseButton::Left, 2.0 + 35.0, 2.0 + 20.0, 1);
    assert_eq!(h.window.focused_pane(), first);
    assert_eq!(h.written(), b"\x1b[<0;4;2M\x1b[<0;4;2m");
    assert!(taken(&spawned, 0).is_empty());
    // The second pane reports relative to its own origin (403, 2).
    click(&mut h, MouseButton::Left, 403.0 + 15.0, 2.0 + 5.0, 1);
    assert_eq!(h.window.focused_pane(), second);
    assert_eq!(taken(&spawned, 0), b"\x1b[<0;2;1M\x1b[<0;2;1m");
    assert!(h.written().is_empty());
    // A press in the focused pane is reported as before.
    click(&mut h, MouseButton::Left, 403.0 + 15.0, 2.0 + 5.0, 1);
    assert_eq!(taken(&spawned, 0), b"\x1b[<0;2;1M\x1b[<0;2;1m");
}

/// Broken, one pointer event after the pane changed under a still pointer
/// (or the first one in the window) would take the focus: the pointer
/// must really move.
#[test]
fn focus_follows_mouse_needs_a_real_move() {
    let mut c = config();
    c.splits.focus_follows_mouse = true;
    let (mut h, _s) = spawning(80, 24, c);
    let first = h.window.focused_pane();
    act(&mut h, "split_right").unwrap();
    let second = h.window.focused_pane();
    mouse(&mut h, MouseInputKind::Motion, 50.0, 50.0);
    assert_eq!(h.window.focused_pane(), second, "the first event places it");
    mouse(&mut h, MouseInputKind::Motion, 50.0, 50.0);
    assert_eq!(h.window.focused_pane(), second, "the same place again");
    mouse(&mut h, MouseInputKind::Motion, 52.0, 50.0);
    assert_eq!(h.window.focused_pane(), first);
    // Off: the pointer never takes the focus.
    let mut c = config();
    c.splits.focus_follows_mouse = false;
    let (mut h, _s) = spawning(80, 24, c);
    act(&mut h, "split_right").unwrap();
    let second = h.window.focused_pane();
    for x in [50.0, 52.0, 70.0, 90.0] {
        mouse(&mut h, MouseInputKind::Motion, x, 50.0);
    }
    assert_eq!(h.window.focused_pane(), second);
}

#[test]
fn selection_is_per_pane_and_survives_focus_changes() {
    let (mut h, spawned) = spawning(80, 24, config());
    let first = h.window.focused_pane();
    h.output(b"left side");
    act(&mut h, "split_right").unwrap();
    feed(&spawned, 0, b"right side");
    h.wake();
    h.render();
    // Focus the first pane, select a word there.
    click(&mut h, MouseButton::Left, 50.0, 10.0, 1);
    click(&mut h, MouseButton::Left, 2.0 + 15.0, 2.0 + 8.0, 2);
    assert_eq!(h.window.selection_text().as_deref(), Some("left"));
    // Select in the second pane: the first keeps its selection.
    click(&mut h, MouseButton::Left, 500.0, 10.0, 1);
    click(&mut h, MouseButton::Left, 403.0 + 15.0, 2.0 + 8.0, 2);
    assert_eq!(h.window.selection_text().as_deref(), Some("right"));
    assert!(h.window.pane_selection(first).is_some());
    act(&mut h, "select_all").unwrap();
    assert_eq!(h.window.selection_text().as_deref(), Some("right side"));
}

#[test]
fn divider_drag_and_keyboard_resize_move_whole_cells() {
    let (mut h, _s) = spawning(80, 24, config());
    let first = h.window.focused_pane();
    act(&mut h, "split_right").unwrap();
    let second = h.window.focused_pane();
    h.render();
    // Grab the divider (x = 400) within 3 px and drag it to x = 304.
    mouse(
        &mut h,
        MouseInputKind::Press(MouseButton::Left),
        402.0,
        100.0,
    );
    mouse(&mut h, MouseInputKind::Motion, 304.0, 100.0);
    mouse(
        &mut h,
        MouseInputKind::Release(MouseButton::Left),
        304.0,
        100.0,
    );
    assert_eq!(
        h.window.focused_pane(),
        second,
        "a divider press focuses nothing"
    );
    h.render();
    assert_eq!(size_of(&h, first), (29, 24));
    assert_eq!(size_of(&h, second), (49, 24));
    act(&mut h, "resize_pane:left").unwrap();
    h.render();
    assert_eq!(size_of(&h, first), (28, 24), "the second pane grows left");
    act(&mut h, "equalize_panes").unwrap();
    h.render();
    assert_eq!(size_of(&h, first), (39, 24));
    assert!(matches!(
        act(&mut h, "resize_pane:sideways"),
        Err(ActionError::BadArgument(_))
    ));
}

#[test]
fn zoom_keeps_hidden_grids_and_ends_on_split() {
    let (mut h, _s) = spawning(80, 24, config());
    let first = h.window.focused_pane();
    act(&mut h, "split_right").unwrap();
    let second = h.window.focused_pane();
    h.render();
    act(&mut h, "toggle_zoom").unwrap();
    h.render();
    assert_eq!(h.window.layout().panes, [(second, [0, 0, 804, 388])]);
    assert_eq!(size_of(&h, second), (80, 24));
    assert_eq!(size_of(&h, first), (39, 24), "no resize storm");
    assert!(h.window.chrome_model().tabs[0].zoomed);
    act(&mut h, "toggle_zoom").unwrap();
    act(&mut h, "toggle_zoom").unwrap();
    act(&mut h, "split_down").unwrap();
    assert_eq!(
        h.window.tab_tree(h.window.active_tab()).unwrap().zoomed(),
        None
    );
}

#[test]
fn tabs_open_select_move_and_show_the_strip() {
    let (mut h, spawned) = spawning(80, 24, config());
    let t1 = h.window.active_tab();
    assert_eq!(
        h.window.chrome_hit(10.0, 5.0),
        ChromeHit::Client,
        "no strip yet"
    );
    act(&mut h, "new_tab").unwrap();
    let t2 = h.window.active_tab();
    assert_ne!(t1, t2);
    assert_eq!(h.window.tabs(), [t1, t2]);
    assert_eq!(h.host.chrome_changes, 1, "the strip appeared");
    // The new pane was started for the area below the 30 px strip.
    let req = spawned.lock().unwrap()[0].request.size;
    assert_eq!((req.cols, req.rows), (80, 22));
    h.render();
    let first = h.window.tab_panes(t1)[0];
    assert_eq!(size_of(&h, first), (80, 24), "hidden tabs keep their size");
    act(&mut h, "previous_tab").unwrap();
    h.render();
    assert_eq!(size_of(&h, first), (80, 22));
    act(&mut h, "next_tab").unwrap();
    act(&mut h, "next_tab").unwrap();
    assert_eq!(h.window.active_tab(), t1, "wraps");
    act(&mut h, "move_tab_right").unwrap();
    assert_eq!(h.window.tabs(), [t2, t1]);
    assert_eq!(h.window.active_tab(), t1);
    act(&mut h, "goto_tab:1").unwrap();
    assert_eq!(h.window.active_tab(), t2);
    act(&mut h, "goto_tab:last").unwrap();
    assert_eq!(h.window.active_tab(), t1);
    assert!(matches!(
        act(&mut h, "goto_tab:zero"),
        Err(ActionError::BadArgument(_))
    ));
    // Strip clicks: the other tab selects; the new-tab button opens one.
    let layout = h.window.strip_layout();
    let [x, y, w, hh] = layout.tabs[0].1;
    click(
        &mut h,
        MouseButton::Left,
        f64::from(x + 5),
        f64::from(y + hh / 2),
        1,
    );
    assert_eq!(h.window.active_tab(), t2);
    let _ = w;
    let [x, y, ..] = layout.new_tab;
    click(
        &mut h,
        MouseButton::Left,
        f64::from(x + 5),
        f64::from(y + 5),
        1,
    );
    assert_eq!(h.window.tabs().len(), 3);
    // Middle click closes a tab.
    let layout = h.window.strip_layout();
    let [x, y, ..] = layout.tabs[2].1;
    click(
        &mut h,
        MouseButton::Middle,
        f64::from(x + 5),
        f64::from(y + 5),
        1,
    );
    assert_eq!(h.window.tabs(), [t2, t1]);
    // Profile drop-down and tab menu are native menus.
    let layout = h.window.strip_layout();
    let [x, y, ..] = layout.profile_menu;
    click(
        &mut h,
        MouseButton::Left,
        f64::from(x + 2),
        f64::from(y + 5),
        1,
    );
    assert_eq!(h.host.menus.len(), 1);
    let [x, y, ..] = layout.tabs[0].1;
    click(
        &mut h,
        MouseButton::Right,
        f64::from(x + 5),
        f64::from(y + 5),
        1,
    );
    assert_eq!(h.host.menus.len(), 2);
    // Dragging the strip's empty area moves the window; a double click
    // maximises.
    let layout = h.window.strip_layout();
    let [mx, _, mw, _] = layout.profile_menu;
    let free = f64::from(mx + mw + 20);
    assert!(
        layout.status.iter().all(|(_, r)| f64::from(r[0]) > free),
        "{layout:?}"
    );
    click(&mut h, MouseButton::Left, free, 10.0, 1);
    click(&mut h, MouseButton::Left, free, 10.0, 2);
    assert_eq!(h.host.window_ops, ["begin_move", "toggle_maximize"]);
}

#[test]
fn tab_drag_reorders() {
    let (mut h, _s) = spawning(80, 24, config());
    let t1 = h.window.active_tab();
    act(&mut h, "new_tab").unwrap();
    let t2 = h.window.active_tab();
    let layout = h.window.strip_layout();
    let a = layout.tabs[0].1;
    let b = layout.tabs[1].1;
    mouse(
        &mut h,
        MouseInputKind::Press(MouseButton::Left),
        f64::from(a[0] + 5),
        10.0,
    );
    mouse(&mut h, MouseInputKind::Motion, f64::from(b[0] + 5), 10.0);
    mouse(
        &mut h,
        MouseInputKind::Release(MouseButton::Left),
        f64::from(b[0] + 5),
        10.0,
    );
    assert_eq!(h.window.tabs(), [t2, t1]);
    assert_eq!(h.window.active_tab(), t1);
}

#[test]
fn drawn_caption_buttons_and_resize_band() {
    let (mut h, _s) = spawning(80, 24, config());
    h.window.set_caption_mode(&mut h.host, CaptionMode::Drawn);
    assert_eq!(h.host.chrome_changes, 1);
    let layout = h.window.strip_layout();
    assert_eq!(layout.height(), 36);
    assert_eq!(
        h.window.chrome_hit(400.0, 1.0),
        ChromeHit::Resize(Edge::Top)
    );
    let (b, r) = layout.buttons[0];
    assert_eq!(b, CaptionButton::Minimize);
    let (x, y) = (f64::from(r[0] + 5), f64::from(r[1] + 10));
    assert_eq!(
        h.window.chrome_hit(x, y),
        ChromeHit::Caption(CaptionButton::Minimize)
    );
    click(&mut h, MouseButton::Left, x, y, 1);
    assert_eq!(h.host.window_ops, ["minimize"]);
    mouse(&mut h, MouseInputKind::Press(MouseButton::Left), 400.0, 1.0);
    assert_eq!(h.host.resizes, [Edge::Top]);
    h.window.set_maximized(&mut h.host, true);
    assert_eq!(h.window.chrome_hit(400.0, 1.0), ChromeHit::Drag);
    h.window.set_fullscreen(&mut h.host, true);
    assert_eq!(h.window.strip_layout().height(), 0, "full screen hides it");
    // The pane area starts below the caption.
    h.window.set_fullscreen(&mut h.host, false);
    h.render();
    assert_eq!(size_of(&h, h.window.focused_pane()), (80, 21));
}

#[test]
fn close_asks_when_a_program_runs() {
    let (mut h, spawned) = spawning(80, 24, config());
    let first = h.window.focused_pane();
    act(&mut h, "split_right").unwrap();
    let second = h.window.focused_pane();
    // Nothing runs: closes at once; focus returns to the first pane.
    act(&mut h, "close_pane").unwrap();
    assert!(h.host.confirms.is_empty());
    assert_eq!(h.window.tab_panes(h.window.active_tab()), [first]);
    assert!(*spawned.lock().unwrap()[0].sink.terminated.lock().unwrap());
    let _ = second;
    // A running program: the host is asked; a shell without a prompt says
    // no, which keeps the pane.
    *h.sink.running.lock().unwrap() = Some(true);
    act(&mut h, "split_right").unwrap();
    act(&mut h, "focus_pane:left").unwrap();
    act(&mut h, "close_pane").unwrap();
    assert_eq!(h.host.confirms.len(), 1);
    assert!(h.host.confirms[0].1.destructive);
    assert_eq!(h.window.tab_panes(h.window.active_tab()).len(), 2);
    // With a prompt: no keeps it, yes closes it.
    h.host.confirm_answer = true;
    act(&mut h, "close_pane").unwrap();
    let id = h.host.confirms[1].0;
    h.window.answer_prompt(&mut h.host, id, false);
    assert_eq!(h.window.tab_panes(h.window.active_tab()).len(), 2);
    act(&mut h, "close_pane").unwrap();
    let id = h.host.confirms[2].0;
    h.window.answer_prompt(&mut h.host, id, true);
    assert_eq!(h.window.tab_panes(h.window.active_tab()).len(), 1);
    assert!(*h.sink.terminated.lock().unwrap());
    // A stale answer does nothing.
    h.window.answer_prompt(&mut h.host, id, true);
    assert!(h.host.closed.is_none());
}

#[test]
fn confirm_close_always_never_and_the_window() {
    let mut c = config();
    c.tabs.confirm_close = ConfirmClose::Always;
    let (mut h, _s) = spawning(80, 24, c);
    h.host.confirm_answer = true;
    assert!(!h.window.close_requested(&mut h.host));
    let id = h.host.confirms[0].0;
    h.window.answer_prompt(&mut h.host, id, true);
    assert_eq!(h.host.closed, Some(None), "the window closes");

    let mut c = config();
    c.tabs.confirm_close = ConfirmClose::Never;
    let (mut h, _s) = spawning(80, 24, c);
    *h.sink.running.lock().unwrap() = Some(true);
    assert!(h.window.close_requested(&mut h.host));
    act(&mut h, "new_tab").unwrap();
    act(&mut h, "close_tab").unwrap();
    assert!(h.host.confirms.is_empty());
    assert_eq!(h.window.tabs().len(), 1);
    act(&mut h, "close_window").unwrap();
    assert_eq!(h.host.closed, Some(None));
}

#[test]
fn last_pane_closes_the_tab_and_the_last_tab_the_window() {
    let (mut h, _s) = spawning(80, 24, config());
    act(&mut h, "new_tab").unwrap();
    act(&mut h, "split_down").unwrap();
    act(&mut h, "close_pane").unwrap();
    assert_eq!(h.window.tabs().len(), 2);
    act(&mut h, "close_pane").unwrap();
    assert_eq!(h.window.tabs().len(), 1);
    assert!(h.host.closed.is_none());
    act(&mut h, "close_pane").unwrap();
    assert_eq!(h.host.closed, Some(None));
}

#[test]
fn an_exited_pane_closes_or_holds_alone() {
    let mut c = config();
    c.shell.on_exit = crabitty_config::model::OnExit::Hold;
    let (mut h, spawned) = spawning(80, 24, c);
    act(&mut h, "split_right").unwrap();
    let second = h.window.focused_pane();
    spawned.lock().unwrap()[0]
        .input
        .post(crabitty_core::PaneEvent::Exited(None));
    h.wake();
    assert_eq!(h.window.pane_exit_status(second), Some(None));
    assert!(h.window.banner().unwrap().contains("Press a key"));
    type_char(&mut h, 'q', Modifiers::NONE);
    assert_eq!(h.window.tab_panes(h.window.active_tab()).len(), 1);
    assert!(h.host.closed.is_none(), "only the pane closed");
}

#[test]
fn new_tabs_and_splits_inherit_the_working_directory() {
    let dir = std::env::temp_dir();
    // Unix: resolved, so the comparison is exact. Windows: as is, since
    // `canonicalize` gives a verbatim `\\?\C:\...` path that no OSC 7 URL
    // spells.
    #[cfg(unix)]
    let dir = dir.canonicalize().unwrap();
    let (mut h, spawned) = spawning(80, 24, config());
    // OSC 7 from the local host names an existing directory; on Windows the
    // URL path is `/C:/...` (RFC 8089 appendix E.2).
    let url_path = if cfg!(windows) {
        format!("/{}", dir.display().to_string().replace('\\', "/"))
    } else {
        dir.display().to_string()
    };
    let url = format!("\x1b]7;file://localhost{url_path}\x07");
    h.output(url.as_bytes());
    act(&mut h, "split_right").unwrap();
    assert_eq!(
        spawned.lock().unwrap()[0].request.working_directory,
        Some(dir.clone())
    );
    // A remote host is ignored; the program's own directory is next.
    act(&mut h, "focus_pane:left").unwrap();
    h.output(b"\x1b]7;file://elsewhere.example/srv\x07");
    *h.sink.cwd.lock().unwrap() = Some(dir.clone());
    act(&mut h, "new_tab").unwrap();
    assert_eq!(
        spawned.lock().unwrap()[1].request.working_directory,
        Some(dir.clone())
    );
    // Neither: the profile's directory applies (`None` here).
    act(&mut h, "goto_tab:1").unwrap();
    *h.sink.cwd.lock().unwrap() = None;
    act(&mut h, "new_tab").unwrap();
    assert_eq!(spawned.lock().unwrap()[2].request.working_directory, None);
    // A path that does not exist is not inherited.
    act(&mut h, "goto_tab:1").unwrap();
    h.output(b"\x1b]7;file:///no/such/dir/anywhere\x07");
    act(&mut h, "new_tab").unwrap();
    assert_eq!(spawned.lock().unwrap()[3].request.working_directory, None);
    // `home` and `profile`.
    let mut c = config();
    c.tabs.working_directory = NewWorkingDirectory::Home;
    c.splits.working_directory = NewWorkingDirectory::Profile;
    let (mut h, spawned) = spawning(80, 24, c);
    h.output(url.as_bytes());
    act(&mut h, "new_tab").unwrap();
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(std::path::PathBuf::from);
    assert_eq!(spawned.lock().unwrap()[0].request.working_directory, home);
    act(&mut h, "split_down").unwrap();
    assert_eq!(spawned.lock().unwrap()[1].request.working_directory, None);
    // `new_window` asks the shell with the inherited directory.
    act(&mut h, "goto_tab:1").unwrap();
    let mut c = config();
    c.tabs.working_directory = NewWorkingDirectory::Inherit;
    let (mut h, _s) = spawning(80, 24, c);
    h.output(url.as_bytes());
    act(&mut h, "new_window:work").unwrap();
    assert_eq!(h.host.window_requests[0].working_directory, Some(dir));
    assert_eq!(h.host.window_requests[0].profile.as_deref(), Some("work"));
}

/// Every tab shows a label, active or not, set by the program or not
/// (spec section 3.7): the spawner's program name, else `Tab N`.
#[test]
fn every_tab_has_a_label_without_program_titles() {
    let (mut h, spawned) = spawning(80, 24, config());
    act(&mut h, "new_tab").unwrap();
    act(&mut h, "new_tab").unwrap();
    // The recording spawner names no program: numbered fallbacks.
    let model = h.window.chrome_model();
    let titles: Vec<&str> = model.tabs.iter().map(|t| t.title.as_str()).collect();
    assert_eq!(titles, ["Tab 1", "Tab 2", "Tab 3"]);
    // A spawner that says what it ran: the program's file name.
    let waker = h.waker.clone();
    h.window.set_pane_spawner(Box::new(move |req| {
        let size = crabitty_vt_core::Size::new(req.size.cols, req.size.rows);
        let engine = crabitty_core::apply::engine_config(&req.config, size);
        let (mut pane, _input) = crabitty_core::Pane::from_source(
            crabitty_vt_core::Terminal::new(engine),
            Arc::new(support::Sink::default()),
            waker.clone(),
        );
        pane.set_launch(crabitty_core::PaneLaunch {
            program: crabitty_core::PaneLaunch::program_name("/usr/bin/fish\x07".as_ref()),
            ..Default::default()
        });
        Ok(pane)
    }));
    act(&mut h, "new_tab").unwrap();
    // Only one inactive tab sets an OSC title; the others keep theirs.
    feed(&spawned, 0, b"\x1b]2;osc\x07");
    h.wake();
    let model = h.window.chrome_model();
    let titles: Vec<&str> = model.tabs.iter().map(|t| t.title.as_str()).collect();
    assert_eq!(titles, ["Tab 1", "osc", "Tab 3", "fish"]);
    assert_eq!(model.active, 3);
    assert_eq!(h.host.titles.last().map(String::as_str), Some("fish"));
    assert_eq!(
        crabitty_core::PaneLaunch::program_name(r"C:\Windows\System32\cmd.exe".as_ref()),
        "cmd.exe"
    );
}

#[test]
fn titles_bells_activity_and_progress_feed_the_tabs() {
    let (mut h, spawned) = spawning(80, 24, config());
    let t1 = h.window.active_tab();
    h.output(b"\x1b]2;editor\x07");
    assert_eq!(h.host.titles.last().map(String::as_str), Some("editor"));
    act(&mut h, "new_tab").unwrap();
    let t2 = h.window.active_tab();
    feed(&spawned, 0, b"\x1b]2;build\x07");
    h.wake();
    assert_eq!(h.host.titles.last().map(String::as_str), Some("build"));
    assert_eq!(h.window.tab_title(t1).as_deref(), Some("editor"));
    h.window
        .rename_tab(&mut h.host, t2, Some("mine\x07".into()));
    assert_eq!(h.window.tab_title(t2).as_deref(), Some("mine"));
    assert_eq!(h.host.titles.last().map(String::as_str), Some("mine"));
    // A bell in the hidden tab marks it; the platform bell rings too.
    let bells = h.host.bells;
    h.output(b"\x07");
    assert_eq!(h.host.bells, bells + 1);
    let model = h.window.chrome_model();
    assert!(model.tabs[0].bell && !model.tabs[1].bell);
    // Output in a hidden tab within the grace is not activity; after it
    // is.
    h.output(b"prompt redraw");
    assert!(!h.window.chrome_model().tabs[0].activity);
    h.input.feed(b"more output");
    h.window
        .on_wake(&mut h.host, Instant::now() + Duration::from_secs(3));
    assert!(h.window.chrome_model().tabs[0].activity);
    act(&mut h, "goto_tab:1").unwrap();
    let model = h.window.chrome_model();
    assert!(
        !model.tabs[0].bell && !model.tabs[0].activity,
        "cleared on select"
    );
    // Progress shows on the tab and the taskbar.
    h.output(b"\x1b]9;4;1;40\x07");
    let p = h.window.chrome_model().tabs[0].progress;
    assert_eq!(p, Some(TabProgress::Normal(40)));
    assert_eq!(h.host.progress.last(), Some(&Some(TabProgress::Normal(40))));
}

#[test]
fn default_tab_titles_say_more_than_the_bare_directory() {
    let (mut h, _s) = spawning(80, 24, config());
    let tab = h.window.active_tab();
    let title = |h: &Harness| h.window.tab_title(tab).unwrap();
    // The home folder as the window reads it: `HOME`, else (Windows)
    // `USERPROFILE`.
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_default();
    // The home folder as a shell reports it in OSC 7: the path itself, or
    // on Windows (`C:\Users\dana`) `/C:/Users/dana` (RFC 8089 appendix
    // E.2). A run showed a Windows `HOME` sent as it is: a URL with no
    // path, which the terminal rightly ignores.
    let reported = if cfg!(windows) {
        let b = home.as_bytes();
        (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':')
            .then(|| format!("/{}", home.replace('\\', "/")))
    } else {
        Some(home)
    };
    // fish's default title is the directory: `~` at home. With a shell
    // name it reads `fish ~` (unit tests in `window::title`); the test
    // spawner names no program, so here it stays `~`.
    if let Some(reported) = reported.filter(|r| !r.is_empty() && r != "/") {
        let reported = reported.replace(' ', "%20");
        h.output(format!("\x1b]7;file://{reported}\x07\x1b]2;~\x07").as_bytes());
        assert_eq!(title(&h), "~");
    }
    h.output(b"\x1b]7;file:///srv/work/crabshell\x07\x1b]2;/srv/work/crabshell\x07");
    assert_eq!(title(&h), "crabshell");
    h.output(b"\x1b]7;file:///srv/work/crabshell/src\x07");
    assert_eq!(title(&h), "crabshell/src");
    // A running command (prompt marks) names the tab with the directory.
    h.output(b"\x1b]133;A\x07$ \x1b]133;B\x07cargo build\r\n\x1b]133;C\x07");
    assert_eq!(title(&h), "cargo \u{b7} crabshell/src");
    h.output(b"\x1b]133;D;0\x07");
    assert_eq!(title(&h), "crabshell/src");
    // A deliberate program title wins.
    h.output(b"\x1b]2;vim notes.txt\x07");
    assert_eq!(title(&h), "vim notes.txt");
    // "Exactly what the program sets", and templates.
    h.output(b"\x1b]2;~/x\x07");
    h.window.set_tab_title_mode("program");
    assert_eq!(title(&h), "~/x");
    h.window.set_tab_title_mode("[{dir}]");
    assert_eq!(title(&h), "[crabshell/src]");
    // The user's name wins over everything.
    h.window.set_tab_title_mode("auto");
    h.window.rename_tab(&mut h.host, tab, Some("mine".into()));
    assert_eq!(title(&h), "mine");
}

/// `tabs.title` reaches the window when it is created and is live: a
/// reload that changes it retitles the tabs that are open, and the window
/// title follows.
#[test]
fn the_tab_title_setting_applies_at_creation_and_on_reload() {
    let reload = |h: &mut Harness, setting: &str| {
        let mut c = config();
        c.tabs.title = setting.into();
        h.window.config_reloaded(
            &mut h.host,
            ReloadEvent::Applied {
                config: Box::new(c),
                changes: Vec::new(),
                warnings: Vec::new(),
            },
        );
    };
    let mut c = config();
    c.tabs.title = "<{dir}>".into();
    let (mut h, _s) = spawning(80, 24, c);
    let tab = h.window.active_tab();
    h.output(b"\x1b]7;file:///srv/work/crabshell\x07\x1b]2;~/x\x07");
    assert_eq!(h.window.tab_title(tab).as_deref(), Some("<crabshell>"));

    reload(&mut h, "program");
    assert_eq!(h.window.tab_title(tab).as_deref(), Some("~/x"));
    assert_eq!(h.host.titles.last().map(String::as_str), Some("~/x"));
    reload(&mut h, "[{dir}]");
    assert_eq!(h.window.tab_title(tab).as_deref(), Some("[crabshell]"));
    assert_eq!(
        h.host.titles.last().map(String::as_str),
        Some("[crabshell]")
    );
    let model = h.window.chrome_model();
    assert_eq!(model.tabs[0].title, "[crabshell]");
    // Back to the default: the program's `~/x` is a bare directory, so the
    // tab shows the directory it knows.
    reload(&mut h, "auto");
    assert_eq!(h.window.tab_title(tab).as_deref(), Some("crabshell"));
    assert_eq!(h.host.titles.last().map(String::as_str), Some("crabshell"));
}

/// A folder a shell reports retitles the tab and the window at once, not
/// at the next title change or prompt mark.
#[cfg(unix)]
#[test]
fn a_reported_folder_retitles_the_tab_and_the_window_at_once() {
    let mut c = config();
    c.tabs.title = "[{dir}]".into();
    let (mut h, _s) = spawning(80, 24, c);
    let tab = h.window.active_tab();
    h.output(b"\x1b]7;file:///srv/work/crabshell\x07");
    assert_eq!(
        h.host.titles.last().map(String::as_str),
        Some("[crabshell]")
    );
    h.output(b"\x1b]7;file:///srv/work/crabshell/src\x07");
    assert_eq!(
        h.host.titles.last().map(String::as_str),
        Some("[crabshell/src]")
    );
    assert_eq!(h.window.chrome_model().tabs[0].title, "[crabshell/src]");
    assert_eq!(h.window.tab_title(tab).as_deref(), Some("[crabshell/src]"));
}

/// The window keeps the folders its panes reported for the shell: one
/// entry per pane with its latest folder, however many reports came; a
/// report of the same folder is no change.
#[cfg(unix)]
#[test]
fn reported_folders_are_kept_once_per_pane_with_the_latest_folder() {
    use std::path::PathBuf;
    let (mut h, spawned) = spawning(80, 24, config());
    let first = h.window.focused_pane();
    assert!(h.window.take_reported_folders().is_empty());
    h.output(b"\x1b]7;file:///srv/one\x07\x1b]7;file://localhost/srv/two\x07");
    assert_eq!(
        h.window.take_reported_folders(),
        [(first, PathBuf::from("/srv/two"))]
    );
    assert!(h.window.take_reported_folders().is_empty(), "taken once");
    // The shell says the same folder at its next prompt: nothing new.
    h.output(b"\x1b]7;file:///srv/two\x07");
    assert!(h.window.take_reported_folders().is_empty());
    // Two panes: in the order of their first report, each once.
    act(&mut h, "split_right").unwrap();
    let second = h.window.focused_pane();
    assert_ne!(first, second);
    feed(&spawned, 0, b"\x1b]7;file:///srv/a\x07");
    h.wake();
    h.output(b"\x1b]7;file:///srv/c\x07");
    feed(&spawned, 0, b"\x1b]7;file:///srv/b\x07");
    h.wake();
    assert_eq!(
        h.window.take_reported_folders(),
        [
            (second, PathBuf::from("/srv/b")),
            (first, PathBuf::from("/srv/c"))
        ]
    );
}

/// A folder the window would not start a pane in is not kept for the
/// shell: another machine's folder, or a path that climbs with `..`.
#[cfg(unix)]
#[test]
fn a_reported_folder_of_another_host_or_with_dots_is_not_kept() {
    let (mut h, _s) = spawning(80, 24, config());
    h.output(b"\x1b]7;file://elsewhere.example/srv/x\x07");
    assert!(h.window.take_reported_folders().is_empty());
    h.output(b"\x1b]7;file:///srv/x/../y\x07");
    assert!(h.window.take_reported_folders().is_empty());
    // A path that is not absolute never becomes a report at all.
    h.output(b"\x1b]7;file:srv/x\x07\x1b]7;srv/x\x07");
    assert!(h.window.take_reported_folders().is_empty());
}

#[test]
fn command_records_reach_the_log_with_gaps() {
    let (mut h, _s) = spawning(80, 24, config());
    let log = Arc::new(CommandLog::new());
    let id = crabitty_core::layout::WindowId::next();
    h.window.attach_to_instance(id, log.clone());
    h.output(b"\x1b]133;A\x07$ \x1b]133;B\x07true\r\n\x1b]133;C\x07\x1b]133;D;0\x07");
    log.attach();
    h.output(b"\x1b]7;file:///srv\x07\x1b]133;A\x07$ \x1b]133;B\x07false\r\n\x1b]133;C\x07");
    h.output(b"\x1b]133;D;1\x07\x1b]133;A\x07$ \x1b]133;D\x07");
    let events = log.drain();
    assert_eq!(events.len(), 3, "{events:?}");
    assert_eq!(events[0], CommandEvent::Gap { missed: 1 });
    let CommandEvent::Finished(r) = &events[1] else {
        panic!("{events:?}");
    };
    assert_eq!(r.window, id);
    assert_eq!(r.pane, h.window.focused_pane());
    assert_eq!(r.exit_code, Some(1));
    assert!(r.duration.is_some() && r.output_started.is_some());
    assert_eq!(r.cwd.as_deref(), Some("/srv"));
    let CommandEvent::Finished(r) = &events[2] else {
        panic!("{events:?}");
    };
    assert_eq!(r.duration, None, "D without C has no duration");
}

#[test]
fn hot_reload_reaches_every_pane() {
    let (mut h, _s) = spawning(80, 24, config());
    act(&mut h, "split_right").unwrap();
    act(&mut h, "new_tab").unwrap();
    let mut c = config();
    c.colors.background = crabitty_config::ColorValue::new(1, 2, 3);
    h.window.config_reloaded(
        &mut h.host,
        ReloadEvent::Applied {
            config: Box::new(c),
            changes: Vec::<Change>::new(),
            warnings: Vec::new(),
        },
    );
    for p in h.window.pane_ids() {
        let bg = h.window.pane_by_id(p).unwrap().lock().background_color();
        assert_eq!((bg.r, bg.g, bg.b), (1, 2, 3), "pane {p:?}");
    }
    // `tabs.show = never` hides the strip on reload.
    let mut c = config();
    c.colors.background = crabitty_config::ColorValue::new(1, 2, 3);
    c.tabs.show = TabBarMode::Never;
    let changes = h.host.chrome_changes;
    h.window.config_reloaded(
        &mut h.host,
        ReloadEvent::Applied {
            config: Box::new(c),
            changes: Vec::new(),
            warnings: Vec::new(),
        },
    );
    assert_eq!(h.host.chrome_changes, changes + 1);
    assert_eq!(h.window.strip_layout().height(), 0);
}

#[test]
fn notification_activation_selects_the_tab_and_pane() {
    let (mut h, _s) = spawning(80, 24, config());
    let first = h.window.focused_pane();
    act(&mut h, "split_right").unwrap();
    act(&mut h, "new_tab").unwrap();
    h.window.notification_activated(&mut h.host, first);
    assert_eq!(h.window.focused_pane(), first);
    assert_eq!(h.window.tabs()[0], h.window.active_tab());
}

#[test]
fn next_previous_pane_and_duplicate_tab() {
    let (mut h, spawned) = spawning(80, 24, config());
    let first = h.window.focused_pane();
    act(&mut h, "split_right").unwrap();
    act(&mut h, "next_pane").unwrap();
    assert_eq!(h.window.focused_pane(), first, "wraps");
    act(&mut h, "previous_pane").unwrap();
    assert_ne!(h.window.focused_pane(), first);
    act(&mut h, "duplicate_tab").unwrap();
    assert_eq!(h.window.tabs().len(), 2);
    assert_eq!(spawned.lock().unwrap().len(), 2);
    // Unknown actions, and actions not available here.
    assert!(matches!(
        act(&mut h, "dev.example.thing"),
        Err(ActionError::Unknown(_))
    ));
    assert!(matches!(
        act(&mut h, "search_next"),
        Err(ActionError::Unavailable(_))
    ));
    assert!(matches!(
        act(&mut h, "close_pane:now"),
        Err(ActionError::BadArgument(_))
    ));
    act(&mut h, "toggle_fullscreen").unwrap();
    assert_eq!(h.host.window_ops, ["toggle_fullscreen"]);
}

#[test]
fn tree_shape_after_mixed_splits() {
    let (mut h, _s) = spawning(80, 24, config());
    let a = h.window.focused_pane();
    act(&mut h, "split_right").unwrap();
    let b = h.window.focused_pane();
    act(&mut h, "split_down").unwrap();
    let c = h.window.focused_pane();
    let tree = h.window.tab_tree(h.window.active_tab()).unwrap();
    let Node::Split {
        axis: Axis::Horizontal,
        first,
        second,
        ..
    } = tree.root()
    else {
        panic!("{tree:?}");
    };
    assert_eq!(**first, Node::Leaf(a));
    let Node::Split {
        axis: Axis::Vertical,
        first,
        second,
        ..
    } = &**second
    else {
        panic!("{tree:?}");
    };
    assert_eq!((&**first, &**second), (&Node::Leaf(b), &Node::Leaf(c)));
}

/// Frames of two panes side by side, compared with the engine grids of
/// each pane.
#[test]
fn two_panes_side_by_side_match_their_grids() {
    let (mut h, spawned) = spawning(80, 24, config());
    h.output(b"left");
    act(&mut h, "split_right").unwrap();
    feed(&spawned, 0, b"right");
    h.wake();
    let img = h.render();
    support::check_golden("two_panes_side_by_side", &img);
}
