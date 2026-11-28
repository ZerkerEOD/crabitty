//! Parked panes and the shell jobs list in a window without PTYs
//! (`docs/specs/background-tasks.md` sections 3 to 8): every interaction
//! rule of section 6, the tray band, notices, restore targets, the opt-in
//! Ctrl+Z, the jobs gate and the tray goldens. Panes the window starts come
//! from a recording spawner that marks them as integrated shells.

mod support;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_config::ActionRef;
use crabitty_config::model::{ConfirmClose, RestoreReplaces};
use crabitty_core::action::ActionError;
use crabitty_core::instance::PaneRequest;
use crabitty_core::jobs::JobsToken;
use crabitty_core::layout::{Axis, Node, PaneId, SplitPath};
use crabitty_core::palette::PaletteMode;
use crabitty_core::park::{MAX_PARKED, TaskState};
use crabitty_core::{InputEvent, KeyInput, MouseInput, MouseInputKind, Pane, PaneEvent, PaneInput};
use crabitty_pty::ExitStatus;
use crabitty_vt_core::Terminal;
use crabitty_vt_core::input::{Key, KeyEvent, KeyEventKind, Modifiers, MouseButton, NamedKey};
use support::{Harness, Sink, TestWaker, config};

const TOKEN: &str = "00112233445566778899aabbccddeeff";

/// A pane the window started.
struct Started {
    request: PaneRequest,
    input: PaneInput,
    sink: Arc<Sink>,
}

type Spawns = Arc<Mutex<Vec<Started>>>;

/// Panes started as integrated shells with a jobs token.
fn shells(h: &mut Harness) -> Spawns {
    let out: Spawns = Arc::new(Mutex::new(Vec::new()));
    let o = out.clone();
    let waker: Arc<TestWaker> = h.waker.clone();
    h.window
        .set_pane_spawner(Box::new(move |req: &PaneRequest| {
            let size = crabitty_vt_core::Size::new(req.size.cols, req.size.rows);
            let engine = crabitty_core::apply::engine_config(&req.config, size);
            let sink = Arc::new(Sink::default());
            let (mut pane, input) =
                Pane::from_source(Terminal::new(engine), sink.clone(), waker.clone());
            pane.set_launch(crabitty_core::PaneLaunch {
                integrated: true,
                program: "bash".into(),
                jobs_token: JobsToken::from_text(TOKEN),
                ..Default::default()
            });
            o.lock().unwrap().push(Started {
                request: req.clone(),
                input,
                sink,
            });
            Ok(pane)
        }));
    out
}

fn act(h: &mut Harness, action: &str) -> Result<(), ActionError> {
    let a = ActionRef::parse(action).expect("valid action");
    h.window.perform(&mut h.host, &a)
}

/// Program output of the `i`-th started pane, then a wake.
fn feed(h: &mut Harness, s: &Spawns, i: usize, bytes: &[u8]) {
    s.lock().unwrap()[i].input.feed(bytes);
    h.wake();
}

fn written(s: &Spawns, i: usize) -> Vec<u8> {
    s.lock().unwrap()[i].sink.take()
}

/// The text on a pane's screen.
fn screen_text(h: &Harness, pane: PaneId) -> String {
    let t = h.window.pane_by_id(pane).unwrap().lock();
    (0..t.size().rows)
        .filter_map(|r| t.grid().active_row(r).map(|r| r.text()))
        .collect::<Vec<_>>()
        .join("\n")
}

fn size_of(h: &Harness, pane: PaneId) -> (u16, u16) {
    let s = h.window.pane_by_id(pane).unwrap().lock().size();
    (s.cols, s.rows)
}

/// A shell prompt: D (when a command ran), the job report, A, prompt, B.
fn prompt(h: &mut Harness, s: &Spawns, i: usize, status: Option<i32>, jobs: &str) {
    let mut out = Vec::new();
    if let Some(c) = status {
        out.extend(format!("\x1b]133;D;{c}\x07").as_bytes());
    }
    out.extend(format!("\x1b]6133;jobs;{TOKEN};{jobs}\x07").as_bytes());
    out.extend(b"\r\n\x1b]133;A\x07$ \x1b]133;B\x07");
    feed(h, s, i, &out);
}

/// A prompt (A, B), the user types `cmd` and Enter, the shell runs it (C).
fn command(h: &mut Harness, s: &Spawns, i: usize, cmd: &str) {
    feed(
        h,
        s,
        i,
        format!("\r\n\x1b]133;A\x07$ \x1b]133;B\x07{cmd}\r\n\x1b]133;C\x07").as_bytes(),
    );
}

fn key(h: &mut Harness, c: char, mods: Modifiers) {
    h.send(InputEvent::Key(KeyInput {
        event: KeyEvent {
            key: Key::Char(c),
            mods,
            kind: KeyEventKind::Press,
            shifted: None,
            base_layout: None,
            text: String::new(),
        },
        physical: None,
    }));
    h.send(InputEvent::Key(KeyInput {
        event: KeyEvent {
            key: Key::Char(c),
            mods,
            kind: KeyEventKind::Release,
            shifted: None,
            base_layout: None,
            text: String::new(),
        },
        physical: None,
    }));
}

fn ctrl_z(h: &mut Harness) {
    key(h, 'z', Modifiers::CTRL);
}

/// The invariant of spec 2: every pane is in exactly one tree or the tray.
fn check_invariant(h: &Harness) {
    let mut all: Vec<PaneId> = h.window.pane_ids();
    all.extend(h.window.parked_panes());
    let mut sorted = all.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), all.len(), "a pane twice: {all:?}");
    for t in h.window.tabs() {
        h.window.tab_tree(t).unwrap().check().unwrap();
    }
}

// ------------------------------------------------------------- parking

/// A pane parked from a tab of several leaves the tree; its
/// neighbours take its space, the pane focused before it gets the focus,
/// and no shell is started.
#[test]
fn parking_closes_the_slot_and_neighbours_take_the_space() {
    let mut h = Harness::new(80, 24);
    let s = shells(&mut h);
    act(&mut h, "split_right").unwrap();
    let right = h.window.focused_pane();
    act(&mut h, "split_down").unwrap();
    act(&mut h, "resize_pane:up").unwrap();
    h.render();
    let tab = h.window.active_tab();
    let parked = h.window.focused_pane();
    let parked_size = size_of(&h, parked);
    let right_size = size_of(&h, right);
    act(&mut h, "park_pane").unwrap();
    assert_eq!(h.window.parked_panes(), [parked]);
    assert!(!h.window.tab_panes(tab).contains(&parked));
    assert_eq!(h.window.tab_panes(tab).len(), 2);
    assert_eq!(h.window.focused_pane(), right, "the pane focused before");
    assert_eq!(s.lock().unwrap().len(), 2, "no shell was started");
    // The neighbour above takes the slot's rows (less the band's).
    h.render();
    let grown = size_of(&h, right);
    assert_eq!(grown.0, right_size.0);
    assert!(grown.1 > right_size.1, "{right_size:?} -> {grown:?}");
    // The parked pane keeps its size.
    assert_eq!(size_of(&h, parked), parked_size);
    assert!(h.window.tray_layout().is_some(), "the band shows");
    check_invariant(&h);
}

#[test]
fn parking_the_last_pane_of_a_tab_starts_a_shell_in_its_place() {
    let mut h = Harness::new(80, 24);
    let s = shells(&mut h);
    let first = h.window.focused_pane();
    let tab = h.window.active_tab();
    act(&mut h, "park_pane").unwrap();
    assert_eq!(h.window.tabs(), [tab]);
    let panes = h.window.tab_panes(tab);
    assert_eq!(panes.len(), 1);
    assert_ne!(panes[0], first);
    assert_eq!(h.window.focused_pane(), panes[0]);
    // The shell is the parked pane's profile, sized for the slot once the
    // band shows.
    let req = s.lock().unwrap()[0].request.clone();
    h.render();
    assert_eq!(size_of(&h, panes[0]), (req.size.cols, req.size.rows));
    assert_eq!(
        h.window.tab_title(tab).unwrap(),
        "bash",
        "follows the replacement"
    );
    check_invariant(&h);
}

/// Parking the zoomed pane of a tab that keeps several panes
/// zooms the pane that takes the focus, so the view stays one full pane;
/// restoring here into the zoomed tab shows the restored pane zoomed;
/// restoring beside ends the zoom.
#[test]
fn zoom_moves_to_the_neighbour_when_a_zoomed_pane_is_parked() {
    let mut h = Harness::new(80, 24);
    let _s = shells(&mut h);
    act(&mut h, "split_right").unwrap();
    let right = h.window.focused_pane();
    act(&mut h, "split_down").unwrap();
    act(&mut h, "toggle_zoom").unwrap();
    h.render();
    let tab = h.window.active_tab();
    let zoomed = h.window.focused_pane();
    let zoomed_size = size_of(&h, zoomed);
    act(&mut h, "park_pane").unwrap();
    assert_eq!(h.window.focused_pane(), right);
    assert_eq!(h.window.tab_tree(tab).unwrap().zoomed(), Some(right));
    h.render();
    assert_eq!(
        size_of(&h, zoomed),
        zoomed_size,
        "the parked pane keeps its size"
    );
    // Restoring here into the zoomed tab: zoomed again, and the pane it
    // displaced goes to the tray.
    act(&mut h, "restore_parked_here").unwrap();
    assert_eq!(h.window.focused_pane(), zoomed);
    assert_eq!(h.window.tab_tree(tab).unwrap().zoomed(), Some(zoomed));
    assert_eq!(h.window.parked_panes(), [right]);
    // Restoring beside ends the zoom.
    act(&mut h, "restore_parked").unwrap();
    assert_eq!(h.window.tab_tree(tab).unwrap().zoomed(), None);
    assert_eq!(h.window.focused_pane(), right);
    assert_eq!(h.window.tab_panes(tab).len(), 3);
    assert!(h.window.parked_panes().is_empty());
    check_invariant(&h);
}

#[test]
fn focus_moves_never_reach_a_parked_pane() {
    let mut h = Harness::new(80, 24);
    let _s = shells(&mut h);
    act(&mut h, "split_right").unwrap();
    act(&mut h, "split_down").unwrap();
    act(&mut h, "focus_pane:left").unwrap();
    let parked = h.window.focused_pane();
    act(&mut h, "park_pane").unwrap();
    for a in [
        "next_pane",
        "next_pane",
        "next_pane",
        "previous_pane",
        "previous_pane",
        "focus_pane:left",
        "focus_pane:right",
        "focus_pane:up",
        "focus_pane:down",
    ] {
        let _ = act(&mut h, a);
        assert_ne!(h.window.focused_pane(), parked, "{a}");
    }
    // A click where the parked pane was lands on its replacement.
    h.render();
    let l = h.window.layout();
    assert!(l.panes.iter().all(|(p, _)| *p != parked));
}

/// Output keeps being parsed while parked; the preview shows the last
/// lines, refreshed at most every 250 ms; activity is marked.
#[test]
fn a_parked_pane_keeps_running_and_its_preview_follows() {
    let mut h = Harness::new(80, 24);
    let s = shells(&mut h);
    act(&mut h, "split_right").unwrap();
    let parked = h.window.focused_pane();
    command(&mut h, &s, 0, "scan");
    act(&mut h, "park_pane").unwrap();
    let t0 = Instant::now();
    for i in 1..=5 {
        s.lock().unwrap()[0]
            .input
            .feed(format!("line {i}\r\n").as_bytes());
    }
    h.window.on_wake(&mut h.host, t0);
    let task = h.window.tray().get(parked).unwrap();
    assert_eq!(task.preview, ["line 3", "line 4", "line 5"]);
    assert_eq!(task.state, TaskState::Running);
    assert_eq!(task.title, "scan");
    assert!(task.activity);
    // More output 100 ms later: not yet re-read (4 Hz cap) but a wake is
    // scheduled for the due time.
    s.lock().unwrap()[0].input.feed(b"line 6\r\n");
    h.host.wakes.clear();
    h.window
        .on_wake(&mut h.host, t0 + Duration::from_millis(100));
    assert_eq!(
        h.window.tray().get(parked).unwrap().preview,
        ["line 3", "line 4", "line 5"]
    );
    assert!(
        h.host
            .wakes
            .iter()
            .any(|w| *w == t0 + Duration::from_millis(250)),
        "{:?}",
        h.host.wakes
    );
    h.window
        .on_wake(&mut h.host, t0 + Duration::from_millis(250));
    assert_eq!(
        h.window.tray().get(parked).unwrap().preview,
        ["line 4", "line 5", "line 6"]
    );
    // Collapsed: no preview reads at all.
    act(&mut h, "toggle_tray").unwrap();
    assert!(!h.window.tray_expanded_now());
    s.lock().unwrap()[0].input.feed(b"line 7\r\n");
    h.window.on_wake(&mut h.host, t0 + Duration::from_secs(2));
    assert_eq!(
        h.window.tray().get(parked).unwrap().preview,
        ["line 4", "line 5", "line 6"]
    );
}

/// Window resizes do not reach a parked pane; on restore it is resized
/// once to its new place.
#[test]
fn a_parked_pane_keeps_its_size_and_is_resized_once_on_restore() {
    let mut h = Harness::new(80, 24);
    let s = shells(&mut h);
    act(&mut h, "split_right").unwrap();
    h.render();
    let parked = h.window.focused_pane();
    let size = size_of(&h, parked);
    act(&mut h, "park_pane").unwrap();
    h.render();
    let sizes_before = s.lock().unwrap()[0].sink.sizes.lock().unwrap().len();
    let g = h.window.renderer().geometry();
    h.window.surface_changed(
        &mut h.host,
        crabitty_core::render::SurfaceSize {
            width: g.surface.width + 200,
            height: g.surface.height + 80,
            scale: g.surface.scale,
        },
    );
    h.render();
    h.render();
    assert_eq!(size_of(&h, parked), size);
    assert_eq!(
        s.lock().unwrap()[0].sink.sizes.lock().unwrap().len(),
        sizes_before,
        "no SIGWINCH while parked"
    );
    act(&mut h, "restore_parked_tab").unwrap();
    h.render();
    h.render();
    let after = s.lock().unwrap()[0].sink.sizes.lock().unwrap().clone();
    assert_eq!(after.len(), sizes_before + 1, "resized once: {after:?}");
    assert_ne!(size_of(&h, parked), size);
}

#[test]
fn the_tray_is_full_at_its_limit() {
    let mut h = Harness::new(80, 24);
    let _s = shells(&mut h);
    for _ in 0..MAX_PARKED {
        act(&mut h, "park_pane").unwrap();
    }
    assert_eq!(h.window.parked_panes().len(), MAX_PARKED);
    let focused = h.window.focused_pane();
    act(&mut h, "park_pane").unwrap();
    assert_eq!(h.window.focused_pane(), focused, "refused");
    assert!(
        h.window
            .banner()
            .unwrap()
            .contains("at most 16 parked tasks")
    );
    // Many cards: some fit, the rest are summarised.
    let l = h.window.tray_layout().unwrap();
    let (_, more) = l.more.unwrap();
    assert_eq!(l.cards.len() + more, MAX_PARKED);
    check_invariant(&h);
}

/// The first park says how to bring the pane back, naming the chord bound
/// to `restore_parked`; later parks in the window do not.
#[test]
fn the_first_park_says_how_to_bring_the_pane_back() {
    let mut h = Harness::new(80, 24);
    let _s = shells(&mut h);
    act(&mut h, "split_right").unwrap();
    assert_eq!(h.window.banner(), None);
    act(&mut h, "park_pane").unwrap();
    assert_eq!(
        h.window.banner(),
        Some(
            "Pane parked. Press Ctrl+Shift+J or click its card to bring it back beside the \
             focused pane."
        )
    );
    // A click on the banner dismisses it; the next park says nothing.
    h.render();
    let focused = h.window.focused_pane();
    let (_, r) = h
        .window
        .layout()
        .panes
        .into_iter()
        .find(|(p, _)| *p == focused)
        .unwrap();
    h.send(InputEvent::Mouse(MouseInput {
        kind: MouseInputKind::Press(MouseButton::Left),
        x: f64::from(r[0] + 20),
        y: f64::from(r[1] + 2),
        mods: Modifiers::NONE,
        clicks: 1,
    }));
    assert_eq!(h.window.banner(), None);
    act(&mut h, "park_pane").unwrap();
    assert_eq!(h.window.parked_panes().len(), 2);
    assert_eq!(h.window.banner(), None);
}

/// With no chord bound to `restore_parked`, the hint says to click the
/// card.
#[test]
fn the_first_park_hint_without_a_restore_chord() {
    let mut c = config();
    c.keybinds
        .insert("ctrl+shift+j".into(), crabitty_config::Action::None.into());
    let mut h = Harness::with_config(80, 24, c);
    let _s = shells(&mut h);
    act(&mut h, "park_pane").unwrap();
    assert_eq!(
        h.window.banner(),
        Some("Pane parked. Click its card in the tray to bring it back beside the focused pane.")
    );
}

/// The pane menu's parking items follow the tray: restore greyed out while
/// it is empty, park greyed out while it is full.
#[test]
fn the_pane_menu_follows_the_tray() {
    let mut h = Harness::new(80, 24);
    let _s = shells(&mut h);
    let menu = |h: &mut Harness| {
        h.send(InputEvent::Mouse(MouseInput {
            kind: MouseInputKind::Press(MouseButton::Right),
            x: 200.0,
            y: 200.0,
            mods: Modifiers::NONE,
            clicks: 1,
        }));
        let items = h.host.menus.last().cloned().expect("a menu");
        let state = |label: &str| {
            items.iter().find_map(|i| match i {
                crabitty_core::MenuItem::Action {
                    label: l, enabled, ..
                } if l == label => Some(*enabled),
                _ => None,
            })
        };
        (
            state("Park Pane"),
            state("Restore Parked Pane\u{2026}"),
            state("Detach Session"),
        )
    };
    h.render();
    assert_eq!(menu(&mut h), (Some(true), Some(false), None));
    act(&mut h, "park_pane").unwrap();
    h.render();
    assert_eq!(menu(&mut h), (Some(true), Some(true), None));
    for _ in 1..MAX_PARKED {
        act(&mut h, "park_pane").unwrap();
    }
    h.render();
    assert_eq!(menu(&mut h), (Some(false), Some(true), None));
}

// ------------------------------------------------- notices and states

/// A parked command finishes: state, unseen card, banner, and a desktop
/// notification only while the window is unfocused.
#[test]
fn a_finished_parked_task_gives_a_notice() {
    let mut h = Harness::new(80, 24);
    let s = shells(&mut h);
    act(&mut h, "split_right").unwrap();
    let parked = h.window.focused_pane();
    prompt(&mut h, &s, 0, None, "");
    command(&mut h, &s, 0, "make all");
    act(&mut h, "park_pane").unwrap();
    // Focused window: banner, no desktop notification.
    feed(&mut h, &s, 0, b"done\r\n\x1b]133;D;0\x07");
    let t = h.window.tray().get(parked).unwrap();
    assert_eq!(t.state, TaskState::Done { exit: Some(0) });
    assert!(t.unseen);
    let banner = h.window.banner().unwrap().to_owned();
    assert!(
        banner.contains("Parked task \"make all\" finished (exit 0)"),
        "{banner}"
    );
    assert!(banner.contains("Ctrl+Shift+J"), "{banner}");
    assert!(h.host.shown.is_empty());
    // A new command, then the window loses focus and it fails.
    command(&mut h, &s, 0, "make test");
    assert_eq!(
        h.window.tray().get(parked).unwrap().state,
        TaskState::Running
    );
    h.send(InputEvent::Focus(false));
    feed(&mut h, &s, 0, b"\x1b]133;D;2\x07");
    let n = h.host.shown.last().expect("a desktop notification");
    assert_eq!(n.title, "Parked task failed");
    assert!(n.body.contains("make test: failed (exit 2)"), "{}", n.body);
    assert_eq!(n.source.2, parked);
    // Clicking it expands the band and marks it seen; nothing moves.
    let panes = h.window.pane_ids();
    h.window.notification_activated(&mut h.host, parked);
    assert!(!h.window.tray().get(parked).unwrap().unseen);
    assert_eq!(h.window.pane_ids(), panes);
}

/// A parked pane whose program exits is held whatever `shell.on_exit`
/// says; restoring it shows the exit banner and a key closes it.
#[test]
fn a_parked_pane_is_held_when_its_program_ends() {
    let mut h = Harness::new(80, 24);
    let s = shells(&mut h);
    act(&mut h, "split_right").unwrap();
    let parked = h.window.focused_pane();
    act(&mut h, "park_pane").unwrap();
    s.lock().unwrap()[0]
        .input
        .post(PaneEvent::Exited(Some(ExitStatus {
            code: Some(3),
            signal: None,
        })));
    h.wake();
    let t = h.window.tray().get(parked).unwrap();
    assert_eq!(
        t.state,
        TaskState::Ended {
            code: Some(3),
            signal: None
        }
    );
    assert!(h.window.banner().unwrap().contains("ended (exit 3)"));
    assert!(h.window.pane_by_id(parked).is_some(), "held");
    act(&mut h, "restore_parked_tab").unwrap();
    assert_eq!(h.window.focused_pane(), parked);
    assert!(h.window.exit_status().is_some());
    key(&mut h, 'x', Modifiers::NONE);
    assert!(h.window.pane_by_id(parked).is_none(), "a key closes it");
}

/// Spec 6: the last pane of the last tab closing with tasks parked brings
/// the most recent one back instead of closing the window.
#[test]
fn the_last_pane_closing_restores_the_most_recent_task() {
    let mut h = Harness::new(80, 24);
    let s = shells(&mut h);
    let first = h.window.focused_pane();
    act(&mut h, "park_pane").unwrap();
    let second = h.window.focused_pane();
    act(&mut h, "park_pane").unwrap();
    let third = h.window.focused_pane();
    assert_eq!(h.window.parked_panes(), [first, second]);
    // The visible pane's program exits (`shell.on_exit = close`).
    s.lock().unwrap()[1]
        .input
        .post(PaneEvent::Exited(Some(ExitStatus {
            code: Some(0),
            signal: None,
        })));
    h.wake();
    assert!(h.host.closed.is_none(), "the window stays");
    assert!(h.window.pane_by_id(third).is_none());
    assert_eq!(h.window.focused_pane(), second, "the most recent came back");
    assert_eq!(h.window.parked_panes(), [first]);
    assert!(h.window.banner().unwrap().contains("came back"));
}

// --------------------------------------------------------- restoring

#[test]
fn restoring_by_picker_with_two_parked_tasks() {
    let mut h = Harness::new(80, 24);
    let s = shells(&mut h);
    let first = h.window.focused_pane();
    act(&mut h, "split_right").unwrap();
    let a = h.window.focused_pane();
    command(&mut h, &s, 0, "scan one");
    act(&mut h, "park_pane").unwrap();
    act(&mut h, "split_right").unwrap();
    let b = h.window.focused_pane();
    command(&mut h, &s, 1, "scan two");
    act(&mut h, "park_pane").unwrap();
    assert_eq!(h.window.parked_panes(), [a, b]);
    assert_eq!(h.window.focused_pane(), first);
    // Several: the picker opens.
    act(&mut h, "restore_parked").unwrap();
    let p = h.window.palette().expect("the picker");
    assert_eq!(p.mode, PaletteMode::Parked);
    let rows: Vec<String> = p.rows().iter().map(|e| e.title.to_string()).collect();
    assert_eq!(rows.len(), 8, "{rows:?}");
    assert!(
        rows.iter()
            .any(|r| r.starts_with("Restore beside: scan one (running"))
    );
    assert!(
        rows.iter()
            .any(|r| r.starts_with("Restore here, swapping with this pane: scan two (running"))
    );
    assert!(
        rows.iter()
            .any(|r| r.starts_with("Restore in a new tab: scan two"))
    );
    // Type to filter, Enter runs the row.
    h.send(InputEvent::Ime(crabitty_core::ImeEvent::Commit(
        "here two".into(),
    )));
    let top = h
        .window
        .palette()
        .unwrap()
        .selected_entry()
        .unwrap()
        .clone();
    assert_eq!(
        top.action.as_str(),
        format!("restore_parked_here:id={}", b.0)
    );
    key_named(&mut h, Key::Named(NamedKey::Enter));
    assert!(h.window.palette().is_none());
    assert_eq!(h.window.focused_pane(), b);
    // A swap: the pane it took the place of is parked, not closed.
    assert_eq!(h.window.parked_panes(), [a, first]);
    // `last` and positions.
    assert_eq!(
        act(&mut h, "restore_parked:3"),
        Err(ActionError::Unavailable("no such parked task"))
    );
    act(&mut h, "restore_parked_tab:1").unwrap();
    assert_eq!(h.window.focused_pane(), a);
    assert_eq!(h.window.tabs().len(), 2);
    check_invariant(&h);
}

fn key_named(h: &mut Harness, k: Key) {
    for kind in [KeyEventKind::Press, KeyEventKind::Release] {
        h.send(InputEvent::Key(KeyInput {
            event: KeyEvent {
                key: k,
                mods: Modifiers::NONE,
                kind,
                shifted: None,
                base_layout: None,
                text: String::new(),
            },
            physical: None,
        }));
    }
}

/// Restoring here always swaps; the pane in the place goes to
/// the tray even when it is an idle shell at its prompt, whatever
/// `parking.restore_replaces` says (it is no longer read).
#[test]
fn restoring_here_swaps_and_never_closes_a_pane() {
    let mut c = config();
    c.parking.restore_replaces = RestoreReplaces::CloseIdle;
    let mut h = Harness::with_config(80, 24, c);
    let s = shells(&mut h);
    act(&mut h, "split_right").unwrap();
    let a = h.window.focused_pane();
    command(&mut h, &s, 0, "scan");
    act(&mut h, "park_pane").unwrap();
    act(&mut h, "split_right").unwrap();
    let idle = h.window.focused_pane();
    // An idle shell: it printed something and is back at its prompt.
    feed(&mut h, &s, 1, b"hello\r\n");
    prompt(&mut h, &s, 1, None, "");
    act(&mut h, "restore_parked_here").unwrap();
    assert_eq!(h.window.focused_pane(), a);
    assert_eq!(h.window.parked_panes(), [idle]);
    assert!(h.window.pane_by_id(idle).is_some(), "not closed");
    assert!(!*s.lock().unwrap()[1].sink.terminated.lock().unwrap());
    assert!(screen_text(&h, idle).contains("hello"));
    check_invariant(&h);
}

/// Restoring beside splits the focused pane along its longer
/// side as seen on screen: a wide pane side by side, a tall one stacked.
#[test]
fn restoring_tiles_beside_the_focused_pane_along_its_longer_side() {
    // A wide pane (the whole window): side by side.
    let mut h = Harness::new(80, 24);
    let _s = shells(&mut h);
    let first = h.window.focused_pane();
    act(&mut h, "park_pane").unwrap();
    let shell = h.window.focused_pane();
    act(&mut h, "restore_parked").unwrap();
    let tab = h.window.active_tab();
    let tree = h.window.tab_tree(tab).unwrap();
    assert_eq!(tree.axis_at(&SplitPath(vec![])), Some(Axis::Horizontal));
    assert_eq!(tree.panes(), [shell, first]);
    assert_eq!(h.window.focused_pane(), first);
    // A tall one (a quarter of the width, the full height): stacked.
    let mut h = Harness::new(80, 24);
    let _s = shells(&mut h);
    let first = h.window.focused_pane();
    act(&mut h, "park_pane").unwrap();
    act(&mut h, "split_right").unwrap();
    act(&mut h, "split_right").unwrap();
    let tall = h.window.focused_pane();
    h.render();
    let r = h.window.layout().rect_of(tall).unwrap();
    assert!(r[3] > r[2], "{r:?}");
    act(&mut h, "restore_parked").unwrap();
    let tab = h.window.active_tab();
    let tree = h.window.tab_tree(tab).unwrap();
    assert_eq!(
        tree.axis_at(&SplitPath(vec![true, true])),
        Some(Axis::Vertical)
    );
    let panes = tree.panes();
    assert_eq!(panes[panes.len() - 2..], [tall, first]);
    assert_eq!(h.window.focused_pane(), first);
    check_invariant(&h);
}

/// When the longer side has no room the other side is
/// used, and when neither has, the task comes back in a new tab (it is no
/// longer refused). In pixels with 10 × 16 cells and a 1-pixel divider,
/// side by side needs 41 pixels of width, stacked 33 of height.
#[test]
fn restoring_beside_falls_back_to_the_other_axis_then_a_new_tab() {
    let mut h = Harness::new(80, 24);
    let _s = shells(&mut h);
    let first = h.window.focused_pane();
    act(&mut h, "park_pane").unwrap();
    let second = h.window.focused_pane();
    act(&mut h, "park_pane").unwrap();
    let shell = h.window.focused_pane();
    assert_eq!(h.window.parked_panes(), [first, second]);
    let g = h.window.renderer().geometry();
    h.window.surface_changed(
        &mut h.host,
        crabitty_core::render::SurfaceSize {
            width: 40,
            height: 40,
            scale: g.surface.scale,
        },
    );
    h.render();
    // 40 × 40: side by side is the longer side (a tie) but needs 41
    // pixels; stacked fits.
    act(&mut h, &format!("restore_parked:id={}", first.0)).unwrap();
    let tab = h.window.active_tab();
    let tree = h.window.tab_tree(tab).unwrap();
    assert_eq!(tree.axis_at(&SplitPath(vec![])), Some(Axis::Vertical));
    assert_eq!(tree.panes(), [shell, first]);
    assert_eq!(h.window.focused_pane(), first);
    // About 40 × 20: neither side fits; a new tab, selected.
    act(&mut h, &format!("restore_parked:id={}", second.0)).unwrap();
    assert_eq!(h.window.tabs().len(), 2);
    assert_ne!(h.window.active_tab(), tab);
    assert_eq!(h.window.tab_panes(h.window.active_tab()), [second]);
    assert_eq!(h.window.focused_pane(), second);
    assert!(h.window.parked_panes().is_empty());
    check_invariant(&h);
}

/// The scenario this behaviour was changed for: a pane running a program
/// is parked (a shell takes its place), the user works in that shell,
/// restores the program beside it, and parks it again: the shell is still
/// there with its text, alone in the tab with the focus, and no other
/// shell was started.
#[test]
fn park_restore_park_returns_to_the_pane_worked_in() {
    let mut h = Harness::new(80, 24);
    let s = shells(&mut h);
    let a = h.window.focused_pane();
    h.output(b"\x1b]133;A\x07$ \x1b]133;B\x07make\r\n\x1b]133;C\x07building\r\n");
    let tab = h.window.active_tab();
    act(&mut h, "park_pane").unwrap();
    let b = h.window.focused_pane();
    assert_ne!(b, a);
    assert_eq!(s.lock().unwrap().len(), 1, "a shell in its place");
    // Work in the shell: it prints, and is back at its prompt.
    command(&mut h, &s, 0, "echo hello-from-b");
    feed(&mut h, &s, 0, b"hello-from-b\r\n");
    prompt(&mut h, &s, 0, Some(0), "");
    act(&mut h, "restore_parked").unwrap();
    assert_eq!(h.window.tab_panes(tab), [b, a], "beside the shell");
    assert_eq!(h.window.focused_pane(), a);
    assert!(!*s.lock().unwrap()[0].sink.terminated.lock().unwrap());
    assert!(screen_text(&h, b).contains("hello-from-b"));
    act(&mut h, "park_pane").unwrap();
    assert_eq!(h.window.tab_panes(tab), [b], "the shell alone");
    assert_eq!(h.window.focused_pane(), b);
    assert_eq!(h.window.parked_panes(), [a]);
    assert_eq!(s.lock().unwrap().len(), 1, "no new shell");
    assert!(!*s.lock().unwrap()[0].sink.terminated.lock().unwrap());
    assert!(screen_text(&h, b).contains("hello-from-b"));
    check_invariant(&h);
}

#[test]
fn empty_tray_actions_say_why() {
    let mut h = Harness::new(80, 24);
    assert_eq!(
        act(&mut h, "restore_parked"),
        Err(ActionError::Unavailable("no parked tasks"))
    );
    assert_eq!(
        act(&mut h, "dismiss_parked:last"),
        Err(ActionError::Unavailable("no parked tasks"))
    );
    assert!(matches!(
        act(&mut h, "restore_parked:x"),
        Err(ActionError::BadArgument(_))
    ));
}

// ------------------------------------------------ closing and windows

#[test]
fn dismissing_a_running_task_asks_first() {
    let mut h = Harness::new(80, 24);
    let s = shells(&mut h);
    act(&mut h, "split_right").unwrap();
    let parked = h.window.focused_pane();
    command(&mut h, &s, 0, "scan");
    act(&mut h, "park_pane").unwrap();
    h.host.confirm_answer = true;
    act(&mut h, "dismiss_parked").unwrap();
    let (id, req) = h.host.confirms.last().cloned().unwrap();
    assert!(
        req.detail.contains("\"scan\" is still running"),
        "{}",
        req.detail
    );
    assert_eq!(h.window.parked_panes(), [parked], "not before the answer");
    h.window.answer_prompt(&mut h.host, id, true);
    assert!(h.window.parked_panes().is_empty());
    assert!(*s.lock().unwrap()[0].sink.terminated.lock().unwrap());
    // `never`: no question.
    let mut c = h.window.config().clone();
    c.tabs.confirm_close = ConfirmClose::Never;
    h.window.config_reloaded(
        &mut h.host,
        crabitty_config::ReloadEvent::Applied {
            config: Box::new(c),
            changes: Vec::new(),
            warnings: Vec::new(),
        },
    );
    act(&mut h, "park_pane").unwrap();
    let n = h.host.confirms.len();
    act(&mut h, "dismiss_parked").unwrap();
    assert_eq!(h.host.confirms.len(), n);
    assert!(h.window.parked_panes().is_empty());
}

/// The window's close confirmation names running parked tasks (spec 6).
#[test]
fn closing_the_window_names_running_parked_tasks() {
    let mut h = Harness::new(80, 24);
    let s = shells(&mut h);
    act(&mut h, "split_right").unwrap();
    command(&mut h, &s, 0, "nmap -sV 10.0.0.0/24");
    act(&mut h, "park_pane").unwrap();
    assert!(!h.window.close_requested(&mut h.host), "asks");
    let (_, req) = h.host.confirms.last().cloned().unwrap();
    assert!(
        req.detail
            .contains("1 parked task is still running: \"nmap -sV 10.0.0.0/24\""),
        "{}",
        req.detail
    );
    assert!(req.detail.contains("Closing the window ends them"));
    // A finished parked task does not keep the window.
    feed(&mut h, &s, 0, b"\x1b]133;D;0\x07");
    let n = h.host.confirms.len();
    assert!(h.window.close_requested(&mut h.host));
    assert_eq!(h.host.confirms.len(), n);
}

/// `move_tab_to_new_window` carries the tab's panes only; the tray stays.
#[test]
fn moving_a_tab_out_leaves_the_tray() {
    let mut h = Harness::new(80, 24);
    let _s = shells(&mut h);
    act(&mut h, "park_pane").unwrap();
    let parked = h.window.parked_panes();
    act(&mut h, "new_tab").unwrap();
    h.host.take_tabs = true;
    act(&mut h, "move_tab_to_new_window").unwrap();
    let moved = h.host.moved_tabs.pop().unwrap();
    assert_eq!(moved.pane_ids().len(), 1);
    assert!(!moved.pane_ids().iter().any(|p| parked.contains(p)));
    assert_eq!(h.window.parked_panes(), parked);
    check_invariant(&h);
}

#[test]
fn tabs_share_the_window_tray() {
    let mut h = Harness::new(80, 24);
    let _s = shells(&mut h);
    act(&mut h, "park_pane").unwrap();
    let parked = h.window.parked_panes();
    act(&mut h, "new_tab").unwrap();
    assert_eq!(h.window.parked_panes(), parked);
    act(&mut h, "close_tab").unwrap();
    assert_eq!(
        h.window.parked_panes(),
        parked,
        "closing a tab keeps the tray"
    );
}

// -------------------------------------------------------------- band

/// The band collapses, then hides, when the window is too small.
#[test]
fn the_band_collapses_then_hides_without_room() {
    for (rows, want) in [(24u16, Some(true)), (6, Some(false)), (2, None)] {
        let mut h = Harness::new(80, rows);
        let _s = shells(&mut h);
        act(&mut h, "park_pane").unwrap();
        match want {
            Some(expanded) => {
                assert!(h.window.tray_layout().is_some(), "{rows}");
                assert_eq!(h.window.tray_expanded_now(), expanded, "{rows}");
            }
            None => assert!(h.window.tray_layout().is_none(), "{rows}"),
        }
    }
}

#[test]
fn clicks_on_the_band_restore_beside_toggle_and_dismiss() {
    let mut h = Harness::new(80, 24);
    let _s = shells(&mut h);
    let first = h.window.focused_pane();
    act(&mut h, "split_right").unwrap();
    let parked = h.window.focused_pane();
    act(&mut h, "park_pane").unwrap();
    h.render();
    let click = |h: &mut Harness, b: MouseButton, x: u32, y: u32| {
        for kind in [MouseInputKind::Press(b), MouseInputKind::Release(b)] {
            h.send(InputEvent::Mouse(MouseInput {
                kind,
                x: f64::from(x),
                y: f64::from(y),
                mods: Modifiers::NONE,
                clicks: 1,
            }));
        }
    };
    let l = h.window.tray_layout().unwrap();
    let t = l.toggle;
    click(&mut h, MouseButton::Left, t[0] + 2, t[1] + 2);
    assert!(!h.window.tray_expanded_now());
    let l = h.window.tray_layout().unwrap();
    let (_, card, _) = l.cards[0];
    click(&mut h, MouseButton::Left, card[0] + 20, card[1] + 5);
    // A click restores beside the focused pane.
    assert_eq!(h.window.focused_pane(), parked, "a click restores");
    let tab = h.window.active_tab();
    assert_eq!(h.window.tab_panes(tab), [first, parked]);
    assert!(h.window.parked_panes().is_empty());
    // Right click: the native menu with the three targets and Dismiss.
    act(&mut h, "park_pane").unwrap();
    h.render();
    let l = h.window.tray_layout().unwrap();
    let (_, card, close) = l.cards[0];
    click(&mut h, MouseButton::Right, card[0] + 20, card[1] + 5);
    let menu = h.host.menus.last().unwrap();
    let labels: Vec<&str> = menu
        .iter()
        .filter_map(|i| match i {
            crabitty_core::MenuItem::Action { label, .. } => Some(label.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        labels,
        [
            "Restore Beside",
            "Restore Here (Swap)",
            "Restore in a New Tab",
            "Dismiss"
        ]
    );
    assert_eq!(menu.len(), 5, "with a separator before Dismiss");
    // The close button dismisses (the pane runs no command).
    click(&mut h, MouseButton::Left, close[0] + 2, close[1] + 2);
    assert!(h.window.parked_panes().is_empty());
    assert!(h.window.tray_layout().is_none());
}

// ------------------------------------------------------------ Ctrl+Z

fn ctrl_z_config() -> crabitty_config::Config {
    let mut c = config();
    c.parking.ctrl_z = true;
    c
}

/// The opt-in rule end to end: a running command parks (in a split tab
/// its slot closes and the neighbour takes the focus); a second press
/// within a second puts the slot back and delivers the Ctrl+Z to the
/// parked pane, not to the neighbour; at a prompt and in a full-screen
/// program the key passes through.
#[test]
fn ctrl_z_parks_a_running_command_and_a_double_press_suspends() {
    let mut h = Harness::with_config(80, 24, ctrl_z_config());
    let s = shells(&mut h);
    let first = h.window.focused_pane();
    act(&mut h, "split_right").unwrap();
    let pane = h.window.focused_pane();
    let tab = h.window.active_tab();
    // At a prompt: passes (the shell gets ^Z).
    prompt(&mut h, &s, 0, None, "");
    ctrl_z(&mut h);
    assert_eq!(written(&s, 0), b"\x1a");
    assert!(h.window.parked_panes().is_empty());
    // A running command: parked, the program sees nothing.
    command(&mut h, &s, 0, "scan");
    let before = h.window.tab_tree(tab).unwrap().clone();
    ctrl_z(&mut h);
    assert_eq!(h.window.parked_panes(), [pane]);
    assert_eq!(h.window.tab_panes(tab), [first], "the slot closed");
    assert_eq!(h.window.focused_pane(), first);
    assert!(written(&s, 0).is_empty());
    let _ = h.written();
    // Pressed again at once: back in place, and the parked program gets
    // ^Z; the neighbour's program gets nothing.
    ctrl_z(&mut h);
    assert_eq!(h.window.focused_pane(), pane);
    assert!(h.window.parked_panes().is_empty());
    assert_eq!(h.window.tab_tree(tab).unwrap(), &before);
    assert_eq!(written(&s, 0), b"\x1a");
    assert!(h.written().is_empty());
    // A full-screen program: passes.
    feed(&mut h, &s, 0, b"\x1b[?1049h");
    ctrl_z(&mut h);
    assert_eq!(written(&s, 0), b"\x1a");
    assert!(h.window.parked_panes().is_empty());
}

/// `parking.ctrl_z` is on by default: a plain window parks a running
/// command on Ctrl+Z.
#[test]
fn ctrl_z_parks_by_default() {
    assert!(crabitty_config::Config::default().parking.ctrl_z);
    let mut h = Harness::new(80, 24);
    let s = shells(&mut h);
    act(&mut h, "split_right").unwrap();
    let pane = h.window.focused_pane();
    command(&mut h, &s, 0, "scan");
    ctrl_z(&mut h);
    assert_eq!(h.window.parked_panes(), [pane]);
    assert!(written(&s, 0).is_empty());
}

#[test]
fn ctrl_z_passes_through_when_the_setting_is_off() {
    let mut c = config();
    c.parking.ctrl_z = false;
    let mut h = Harness::with_config(80, 24, c);
    let s = shells(&mut h);
    act(&mut h, "split_right").unwrap();
    command(&mut h, &s, 0, "scan");
    ctrl_z(&mut h);
    assert_eq!(written(&s, 0), b"\x1a");
    assert!(h.window.parked_panes().is_empty());
}

/// Moving a divider (a mouse drag, `resize_pane`) keeps the layout's Ctrl+Z
/// undo of a closed slot: the second press within a second puts the tab
/// back as it was before the park, the moved divider included.
#[test]
fn ctrl_z_undo_after_a_divider_move_uses_the_undo_slot() {
    let mut h = Harness::with_config(80, 24, ctrl_z_config());
    let s = shells(&mut h);
    act(&mut h, "split_right").unwrap();
    let right = h.window.focused_pane();
    act(&mut h, "split_down").unwrap();
    let pane = h.window.focused_pane();
    let tab = h.window.tabs()[0];
    command(&mut h, &s, 1, "scan");
    let before = h.window.tab_tree(tab).unwrap().clone();
    ctrl_z(&mut h);
    assert_eq!(h.window.parked_panes(), [pane]);
    assert_eq!(h.window.focused_pane(), right);
    assert_eq!(h.window.session_layout().undo_parked(), Some(pane));
    assert_eq!(h.window.session_layout().undo_replacement(), None);
    let closed = h.window.tab_tree(tab).unwrap().clone();
    // Drag the divider (x = 400) to x = 304, then one cell left by key.
    for (kind, x) in [
        (MouseInputKind::Press(MouseButton::Left), 402.0),
        (MouseInputKind::Motion, 304.0),
        (MouseInputKind::Release(MouseButton::Left), 304.0),
    ] {
        h.send(InputEvent::Mouse(MouseInput {
            kind,
            x,
            y: 100.0,
            mods: Modifiers::NONE,
            clicks: 1,
        }));
    }
    let dragged = h.window.tab_tree(tab).unwrap().clone();
    assert_ne!(dragged, closed, "the divider moved");
    act(&mut h, "resize_pane:left").unwrap();
    assert_ne!(h.window.tab_tree(tab).unwrap(), &dragged, "moved again");
    assert_eq!(
        h.window.session_layout().undo_parked(),
        Some(pane),
        "the undo survives divider moves"
    );
    // Pressed again within the second: the tab as it was before the park,
    // and the parked program gets ^Z.
    ctrl_z(&mut h);
    assert_eq!(h.window.focused_pane(), pane);
    assert!(h.window.parked_panes().is_empty());
    assert_eq!(h.window.tab_tree(tab).unwrap(), &before);
    assert_eq!(written(&s, 1), b"\x1a");
    assert!(written(&s, 0).is_empty());
    assert_eq!(h.window.session_layout().undo_parked(), None);
    check_invariant(&h);
}

/// The undo of a Ctrl+Z park of the last pane of a tab: the shell started
/// in its place ends, the parked pane takes its leaf back and gets ^Z.
#[test]
fn ctrl_z_undo_of_the_last_pane_of_a_tab_ends_its_shell() {
    let mut h = Harness::with_config(80, 24, ctrl_z_config());
    let s = shells(&mut h);
    act(&mut h, "new_tab").unwrap();
    let pane = h.window.focused_pane();
    let tab = h.window.active_tab();
    command(&mut h, &s, 0, "scan");
    ctrl_z(&mut h);
    assert_eq!(h.window.parked_panes(), [pane]);
    let repl = h.window.focused_pane();
    assert_eq!(h.window.tab_panes(tab), [repl]);
    assert_eq!(h.window.session_layout().undo_parked(), Some(pane));
    assert_eq!(h.window.session_layout().undo_replacement(), Some(repl));
    assert!(written(&s, 0).is_empty());
    ctrl_z(&mut h);
    assert_eq!(h.window.tab_panes(tab), [pane]);
    assert_eq!(h.window.focused_pane(), pane);
    assert!(h.window.parked_panes().is_empty());
    assert!(h.window.pane_by_id(repl).is_none(), "the shell ended");
    assert!(*s.lock().unwrap()[1].sink.terminated.lock().unwrap());
    assert_eq!(written(&s, 0), b"\x1a");
    assert!(written(&s, 1).is_empty());
    check_invariant(&h);
}

/// A second Ctrl+Z whose undo can no longer be made (the tab changed since
/// the park) is consumed: no program gets ^Z, a banner says so, and the
/// pane stays parked.
#[test]
fn a_failed_undo_consumes_ctrl_z() {
    let mut h = Harness::with_config(80, 24, ctrl_z_config());
    let s = shells(&mut h);
    let first = h.window.focused_pane();
    act(&mut h, "split_right").unwrap();
    let pane = h.window.focused_pane();
    command(&mut h, &s, 0, "scan");
    ctrl_z(&mut h);
    assert_eq!(h.window.parked_panes(), [pane]);
    assert_eq!(h.window.focused_pane(), first);
    // The tab changes, and the focus comes back to where the park left it.
    act(&mut h, "split_down").unwrap();
    act(&mut h, "focus_pane:up").unwrap();
    assert_eq!(h.window.focused_pane(), first);
    assert_eq!(h.window.session_layout().undo_parked(), None);
    let _ = h.written();
    ctrl_z(&mut h);
    assert_eq!(h.window.parked_panes(), [pane], "still parked");
    assert_eq!(h.window.focused_pane(), first);
    assert!(h.written().is_empty(), "the focused program saw nothing");
    assert!(written(&s, 0).is_empty(), "nor the parked one");
    assert!(written(&s, 1).is_empty());
    assert_eq!(
        h.window.banner(),
        Some("Nothing to undo. Click a card in the tray to bring a parked pane back.")
    );
}

// --------------------------------------------------------------- jobs

/// The jobs gate in the window: the indicator, `fg` typed only at an empty
/// prompt reported by the shell, a forged report and forged marks refused.
#[test]
fn jobs_are_listed_and_fg_is_typed_only_at_the_shells_prompt() {
    let mut h = Harness::new(80, 24);
    let s = shells(&mut h);
    act(&mut h, "split_right").unwrap();
    let pane = h.window.focused_pane();
    prompt(&mut h, &s, 0, None, "1:r:sleep 100 %26,2:s:vim");
    let jobs = h.window.pane_jobs(pane).unwrap();
    assert_eq!(jobs.summary().unwrap(), "2 jobs: 1 running · 1 stopped");
    // Several jobs and no number: the picker, whose rows say the output
    // shares the pane.
    act(&mut h, "job_foreground").unwrap();
    let p = h.window.palette().unwrap();
    assert_eq!(p.mode, PaletteMode::Jobs);
    let rows: Vec<String> = p.rows().iter().map(|e| e.title.to_string()).collect();
    assert!(
        rows.contains(
            &"Foreground job 1: sleep 100 & (running; output shares this pane)".to_owned()
        ),
        "{rows:?}"
    );
    assert!(
        rows.iter()
            .any(|r| r.starts_with("Continue job 2 in background: vim"))
    );
    key_named(&mut h, Key::Named(NamedKey::Escape));
    // At the prompt: typed exactly.
    act(&mut h, "job_background:2").unwrap();
    assert_eq!(written(&s, 0), b"bg %2\r");
    // Used: the next needs the next prompt's report.
    assert_eq!(
        act(&mut h, "job_foreground:1"),
        Err(ActionError::Unavailable(
            "the job list is out of date: wait for the next prompt"
        ))
    );
    command(&mut h, &s, 0, "bg %2");
    prompt(&mut h, &s, 0, Some(0), "1:r:sleep 100 %26,2:r:vim");
    // A program running in the foreground forges D, A, B and a report:
    // nothing may be typed.
    command(&mut h, &s, 0, "ssh host");
    feed(
        &mut h,
        &s,
        0,
        b"\x1b]133;D;0\x07\x1b]6133;jobs;ffffffffffffffffffffffffffffffff;9:s:x\x07\x1b]133;A\x07$ \x1b]133;B\x07",
    );
    assert_eq!(
        act(&mut h, "job_foreground:1"),
        Err(ActionError::Unavailable(
            "the job list is out of date: wait for the next prompt"
        ))
    );
    assert!(written(&s, 0).is_empty());
    assert!(
        h.window
            .pane_jobs(pane)
            .unwrap()
            .table
            .iter()
            .all(|j| j.number != 9)
    );
    assert_eq!(h.window.pane_jobs(pane).unwrap().refused, 1);
}

/// A background job that vanishes after a foreground command gives a
/// notice; `fg` by the user does not.
#[test]
fn a_finished_job_gives_a_notice_unless_the_user_brought_it_back() {
    let mut h = Harness::new(80, 24);
    let s = shells(&mut h);
    act(&mut h, "split_right").unwrap();
    prompt(&mut h, &s, 0, None, "1:r:sleep 5");
    command(&mut h, &s, 0, "make");
    prompt(&mut h, &s, 0, Some(0), "");
    assert!(
        h.window
            .banner()
            .unwrap()
            .contains("Background job [1] sleep 5 finished")
    );
    prompt(&mut h, &s, 0, None, "2:r:sleep 9");
    h.window.config_reloaded(
        &mut h.host,
        crabitty_config::ReloadEvent::Applied {
            config: Box::new(config()),
            changes: Vec::new(),
            warnings: Vec::new(),
        },
    );
    assert!(h.window.banner().is_none());
    command(&mut h, &s, 0, "fg %2");
    prompt(&mut h, &s, 0, Some(0), "");
    assert!(h.window.banner().is_none(), "the user brought it back");
}

// ------------------------------------------------------------ goldens

/// Two parked tasks: "scan --all" still running with four lines of output,
/// "make" finished while parked (unseen). Returns the window and the time
/// just before the scan started (for a deterministic elapsed time).
fn golden_window(theme: &str) -> (Harness, Spawns, Instant) {
    let mut c = crabitty_config::parse_str(
        &format!("theme = \"{theme}\""),
        crabitty_config::Layer::User,
    )
    .expect("theme resolves")
    .config;
    c.font.family = vec!["TestMono".into()];
    c.font.size = 12.0;
    c.font.hinting = crabitty_config::model::Hinting::None;
    c.cursor.blink = false;
    let mut h = Harness::with_config(80, 24, c);
    let s = shells(&mut h);
    h.output(b"$ ");
    act(&mut h, "split_right").unwrap();
    let t = Instant::now();
    command(&mut h, &s, 0, "scan --all");
    for i in 1..=4 {
        s.lock().unwrap()[0]
            .input
            .feed(format!("host 10.0.0.{i} up\r\n").as_bytes());
    }
    act(&mut h, "park_pane").unwrap();
    act(&mut h, "split_right").unwrap();
    command(&mut h, &s, 1, "make");
    feed(&mut h, &s, 1, b"cc -c a.c\r\nld -o a a.o\r\n");
    act(&mut h, "park_pane").unwrap();
    feed(&mut h, &s, 1, b"\x1b]133;D;0\x07");
    // A fresh shell on the right, as a replacement used to be.
    act(&mut h, "split_right").unwrap();
    (h, s, t)
}

/// Renders at `now` (the cards' elapsed times follow the frame's clock).
fn render_at(h: &mut Harness, now: Instant) -> crabitty_core::render::Image {
    h.window.on_wake(&mut h.host, now);
    let mut img = crabitty_core::render::Image::new(1, 1);
    h.window
        .render(&mut h.backend, &mut img, now)
        .expect("soft backend draws");
    img
}

/// SoftBackend goldens of the band: dark (classic) and light
/// (coral-reef), expanded and collapsed. The running card shows 1:15: the
/// frame is drawn 75.5 s after a moment just before the command started.
#[test]
fn tray_goldens() {
    for (theme, name) in [("classic", "tray_dark"), ("coral-reef", "tray_light")] {
        let (mut h, _s, t) = golden_window(theme);
        let now = t + Duration::from_millis(75_500);
        let img = render_at(&mut h, now);
        support::check_golden(&format!("{name}_expanded"), &img);
        act(&mut h, "toggle_tray").unwrap();
        let img = render_at(&mut h, now);
        support::check_golden(&format!("{name}_collapsed"), &img);
    }
}

#[test]
fn panes_keep_axis_after_restore_split() {
    let mut h = Harness::new(80, 24);
    let _s = shells(&mut h);
    act(&mut h, "park_pane").unwrap();
    act(&mut h, "restore_parked_split").unwrap();
    let tab = h.window.active_tab();
    match h.window.tab_tree(tab).unwrap().root() {
        Node::Split { axis, .. } => assert_eq!(*axis, Axis::Horizontal),
        n => panic!("{n:?}"),
    }
}

/// The tray band, the plugin status segments and the high-risk indicator
/// coexist (background-tasks spec 4.1; plugins spec 6.6.1): parking a pane
/// adds the band at the bottom, the panes give it their height, and the
/// strip, its segments and the indicator stay exactly where they were.
#[test]
fn the_tray_band_leaves_status_segments_and_the_indicator_in_place() {
    use crabitty_core::plugins::{PluginState, PluginSummary, StatusSegment, Tone};
    let mut c = config();
    c.tabs.show = crabitty_config::model::TabBarMode::Always;
    let mut h = Harness::with_config(100, 30, c);
    let _s = shells(&mut h);
    let segment = |plugin: &str, item: &str, text: &str| StatusSegment {
        plugin: plugin.into(),
        item: item.into(),
        window: None,
        text: text.into(),
        tooltip: None,
        action: None,
        tone: Tone::Normal,
        right: true,
        priority: 0,
    };
    let summary = PluginSummary {
        id: "io.example.audit".into(),
        name: "Audit".into(),
        version: "1.0.0".into(),
        trust: "bundled",
        untrusted: false,
        state: PluginState::Active,
        high_risk_active: true,
        high_risk_capability: Some("terminal.commands".into()),
    };
    let now = Instant::now();
    h.window.set_plugin_status(
        &mut h.host,
        &[
            segment("io.example.ssh", "summary", "SSH 2"),
            segment("io.example.audit", "state", "Audit"),
        ],
        &[summary],
        now,
    );
    h.render();
    let before = h.window.strip_layout();
    assert_eq!(
        before.status.len(),
        3,
        "the window's name and both segments shown: {before:?}"
    );
    let indicator = before.indicator.expect("the indicator shows");
    assert!(h.window.plugin_indicator().is_some());
    let rows_before = size_of(&h, h.window.focused_pane()).1;
    act(&mut h, "park_pane").unwrap();
    h.render();
    let after = h.window.strip_layout();
    assert_eq!(after.strip, before.strip);
    assert_eq!(after.status, before.status);
    assert_eq!(after.indicator, Some(indicator));
    let band = h.window.tray_layout().expect("the band shows").band;
    let strip = after.strip;
    assert!(
        band[1] >= strip[1] + strip[3],
        "the band is below the strip"
    );
    let rows_after = size_of(&h, h.window.focused_pane()).1;
    assert!(
        rows_after < rows_before,
        "the panes give the band their height: {rows_before} -> {rows_after}"
    );
}
