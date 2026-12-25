//! The right button while a program in the pane reports the mouse
//! (`mouse.right_click`): who gets the press, that its release follows it,
//! the question asked once per window, the click kept back for the menu,
//! and macOS's Control+click.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crabitty_config::model::RightClick;
use crabitty_config::{ActionRef, Config, Sources};
use crabitty_pty::{ExitStatus, WinSize};
use crabitty_render::{Renderer, SurfaceSize};
use crabitty_text::{FontConfig, FontSystem, Hinting, Scale};
use crabitty_vt_core::Terminal;
use crabitty_vt_core::config::EngineRole;
use crabitty_vt_core::input::{Modifiers, MouseButton};

use super::super::TerminalWindow;
use super::{
    RIGHT_CLICK_NOTE, control_click_as_right, right_click_buttons, right_click_question,
    right_press_opens_menu,
};
use crate::input::{MouseInput, MouseInputKind};
use crate::{
    ClipboardKind, ClipboardToken, Host, InputEvent, MenuItem, Pane, PaneInput, PaneSource,
    PointerShape, PromptId, Waker,
};

struct NoWake;

impl Waker for NoWake {
    fn wake(&self) {}
}

/// A pane's program: what the window wrote to it.
#[derive(Debug, Default)]
struct Program(Mutex<Vec<u8>>);

impl PaneSource for Program {
    fn write(&self, bytes: Vec<u8>) {
        self.0.lock().unwrap().extend(bytes);
    }
    fn resize(&self, _: WinSize) {}
    fn terminate(&self) {}
    fn engine_role(&self) -> EngineRole {
        EngineRole::Owner
    }
}

/// A shell that records menus and the bars it was asked to show; `bars`
/// says whether it has the offer bar.
#[derive(Default)]
struct Shell {
    bars: bool,
    menus: Vec<Vec<MenuItem>>,
    offers: Vec<(PromptId, Vec<String>, Vec<String>)>,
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
    fn close(&mut self, _: Option<ExitStatus>) {}
    fn show_menu(&mut self, items: &[MenuItem], _: f64, _: f64) {
        self.menus.push(items.to_vec());
    }
    fn show_offer(&mut self, id: PromptId, lines: &[String], buttons: &[String]) -> bool {
        if self.bars {
            self.offers.push((id, lines.to_vec(), buttons.to_vec()));
        }
        self.bars
    }
}

struct Fixture {
    w: TerminalWindow,
    input: PaneInput,
    program: Arc<Program>,
    host: Shell,
}

fn config(setting: RightClick) -> Config {
    let mut c = Config::default();
    c.window.padding = 0;
    c.mouse.right_click = setting;
    c
}

fn fixture(setting: RightClick) -> Fixture {
    fixture_from(config(setting))
}

fn fixture_from(c: Config) -> Fixture {
    let engine = crate::apply::engine_config(&c, crabitty_vt_core::Size::new(80, 24));
    let program = Arc::new(Program::default());
    let (pane, input) = Pane::from_source(Terminal::new(engine), program.clone(), Arc::new(NoWake));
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
        height: 600,
        scale: Scale(1.0),
    };
    let renderer = Renderer::new(fonts, crate::apply::render_options(&c), surface);
    let mut w = TerminalWindow::new(c, pane, renderer);
    w.disable_discovery();
    Fixture {
        w,
        input,
        program,
        host: Shell {
            bars: true,
            ..Shell::default()
        },
    }
}

const NONE: Modifiers = Modifiers::NONE;
const SHIFT: Modifiers = Modifiers::SHIFT;

/// The SGR reports of a plain right press and release at column 4, row 2.
const PRESS: &[u8] = b"\x1b[<2;4;2M";
const RELEASE: &[u8] = b"\x1b[<2;4;2m";

impl Fixture {
    /// The program turns mouse reports on (any button, SGR form).
    fn reporting(&mut self) {
        self.input.feed(b"\x1b[?1000h\x1b[?1006h");
    }

    /// A point inside cell (3, 1) of the pane.
    fn at(&self) -> (f64, f64) {
        let g = self
            .w
            .pane_geometry(self.w.focused_pane())
            .expect("the pane is laid out");
        let r = g.cell_rect(3, 1);
        (f64::from(r[0]) + 1.0, f64::from(r[1]) + 1.0)
    }

    fn mouse(&mut self, kind: MouseInputKind, mods: Modifiers) {
        let (x, y) = self.at();
        self.w.handle_input(
            &mut self.host,
            InputEvent::Mouse(MouseInput {
                kind,
                x,
                y,
                mods,
                clicks: 1,
            }),
        );
    }

    /// A right press and its release, both with `mods`.
    fn right_click(&mut self, mods: Modifiers) {
        self.mouse(MouseInputKind::Press(MouseButton::Right), mods);
        self.mouse(MouseInputKind::Release(MouseButton::Right), mods);
    }

    /// What the program was sent since the last look.
    fn written(&self) -> Vec<u8> {
        std::mem::take(&mut *self.program.0.lock().unwrap())
    }

    fn labels(&self) -> Vec<(String, bool)> {
        self.host
            .menus
            .last()
            .expect("a menu")
            .iter()
            .filter_map(|i| match i {
                MenuItem::Action { label, enabled, .. } => Some((label.clone(), *enabled)),
                MenuItem::Separator => None,
            })
            .collect()
    }
}

fn both(press: &[u8], release: &[u8]) -> Vec<u8> {
    [press, release].concat()
}

/// Broken, one setting would send the click where another should (the
/// menu in Claude Code's case, or the program where the person chose
/// the menu).
#[test]
fn the_rule_for_a_right_press_is_one_table() {
    assert!(right_press_opens_menu(RightClick::Ask, false));
    assert!(!right_press_opens_menu(RightClick::Ask, true));
    assert!(right_press_opens_menu(RightClick::Menu, false));
    assert!(!right_press_opens_menu(RightClick::Menu, true));
    assert!(!right_press_opens_menu(RightClick::Program, false));
    assert!(right_press_opens_menu(RightClick::Program, true));
}

/// Broken, "menu" would still hand a plain right-click to the program
/// (the paste in a program that reads the mouse), or Shift would no longer
/// reach the program.
#[test]
fn menu_keeps_a_plain_right_click_and_shift_gives_it_to_the_program() {
    let mut f = fixture(RightClick::Menu);
    f.reporting();
    f.right_click(NONE);
    assert_eq!(f.host.menus.len(), 1, "the menu opens");
    assert!(f.written().is_empty(), "neither press nor release reach it");
    f.right_click(SHIFT);
    assert_eq!(f.host.menus.len(), 1, "no second menu");
    assert_eq!(
        f.written(),
        both(PRESS, RELEASE),
        "a plain click, without Shift"
    );
    assert!(f.host.offers.is_empty(), "only `ask` asks");
}

/// Broken, "program" would open the menu over the program, or Shift would
/// no longer open it.
#[test]
fn program_gives_a_plain_right_click_to_the_program_and_shift_opens_the_menu() {
    let mut f = fixture(RightClick::Program);
    f.reporting();
    f.right_click(NONE);
    assert!(f.host.menus.is_empty());
    assert_eq!(f.written(), both(PRESS, RELEASE));
    f.right_click(SHIFT);
    assert_eq!(f.host.menus.len(), 1);
    assert!(f.written().is_empty());
    assert!(f.host.offers.is_empty());
}

/// Broken, the default would pass the click on without asking, ask on
/// every click, or ask on a Shift+right-click that the person aimed at
/// the program.
#[test]
fn ask_opens_the_menu_and_asks_once_per_window() {
    let mut f = fixture(RightClick::Ask);
    f.reporting();
    f.right_click(SHIFT);
    assert!(
        f.host.offers.is_empty(),
        "Shift goes to the program, no question"
    );
    assert_eq!(f.written(), both(PRESS, RELEASE));
    f.right_click(NONE);
    assert_eq!(f.host.menus.len(), 1, "the menu opens with the question");
    assert!(f.written().is_empty());
    assert_eq!(f.host.offers.len(), 1);
    let (_, lines, buttons) = &f.host.offers[0];
    assert_eq!(lines, &right_click_question());
    assert_eq!(buttons, &right_click_buttons());
    f.right_click(NONE);
    assert_eq!(f.host.menus.len(), 2);
    assert_eq!(f.host.offers.len(), 1, "asked once in this window");
}

/// Broken, a pane whose program does not use the mouse would lose its
/// menu to the new setting.
#[test]
fn without_mouse_reports_a_right_click_opens_the_menu_in_every_setting() {
    for setting in [RightClick::Ask, RightClick::Menu, RightClick::Program] {
        let mut f = fixture(setting);
        f.right_click(NONE);
        f.right_click(SHIFT);
        assert_eq!(f.host.menus.len(), 2, "{setting:?}");
        assert!(f.written().is_empty(), "{setting:?}");
        assert!(f.host.offers.is_empty(), "{setting:?}: nothing asked");
        assert!(
            !f.labels()
                .iter()
                .any(|(l, _)| l == "Send Right-Click to the Program"),
            "{setting:?}"
        );
    }
}

/// Broken, a program would see a release without its press (or a press
/// without its release) when Shift changes between the two.
#[test]
fn a_release_follows_its_press_whatever_is_held_then() {
    let mut f = fixture(RightClick::Program);
    f.reporting();
    f.mouse(MouseInputKind::Press(MouseButton::Right), NONE);
    f.mouse(MouseInputKind::Release(MouseButton::Right), SHIFT);
    assert_eq!(f.written(), both(PRESS, RELEASE));
    // A press kept for the menu: its release, with Shift let go, is not
    // the program's.
    f.mouse(MouseInputKind::Press(MouseButton::Right), SHIFT);
    f.mouse(MouseInputKind::Release(MouseButton::Right), NONE);
    assert!(f.written().is_empty());
    assert_eq!(f.host.menus.len(), 1);
}

/// Broken, the setting would change what the left button does for a
/// program that reads the mouse.
#[test]
fn the_left_button_is_unchanged() {
    for setting in [RightClick::Ask, RightClick::Menu, RightClick::Program] {
        let mut f = fixture(setting);
        f.reporting();
        f.mouse(MouseInputKind::Press(MouseButton::Left), NONE);
        f.mouse(MouseInputKind::Release(MouseButton::Left), NONE);
        assert_eq!(
            f.written(),
            b"\x1b[<0;4;2M\x1b[<0;4;2m".to_vec(),
            "{setting:?}"
        );
        assert!(f.host.menus.is_empty() && f.host.offers.is_empty());
    }
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("right-click-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch folder");
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const FILE: &str = "[window]\npadding = 0\n";

/// Makes `dir/config.toml` the window's user config file.
fn user_file(w: &TerminalWindow, dir: &std::path::Path) -> Sources {
    let user = dir.join("config.toml");
    std::fs::write(&user, FILE).expect("the file is written");
    let sources = Sources {
        user: Some(user),
        ..Sources::default()
    };
    w.process_state().config().know_sources(&sources);
    sources
}

/// The `right_click` line of the user file, or nothing.
fn saved(sources: &Sources) -> String {
    std::fs::read_to_string(sources.user.as_ref().unwrap())
        .unwrap_or_default()
        .lines()
        .find(|l| l.starts_with("right_click"))
        .unwrap_or_default()
        .to_owned()
}

/// Broken, the answer would be lost (asked again in every window), not
/// written where Settings shows it, or wait for a restart.
#[test]
fn the_answer_is_written_to_the_config_and_in_force_at_once() {
    for (button, line, setting) in [
        (0, "right_click = \"menu\"", RightClick::Menu),
        (1, "right_click = \"program\"", RightClick::Program),
    ] {
        let dir = Scratch::new();
        let mut f = fixture(RightClick::Ask);
        let sources = user_file(&f.w, &dir.0);
        f.reporting();
        f.right_click(NONE);
        let id = f.host.offers[0].0;
        f.w.offer_answered(&mut f.host, id, Some(button));
        assert_eq!(saved(&sources), line);
        let text = std::fs::read_to_string(sources.user.as_ref().unwrap()).unwrap();
        // Every line that was there is still a line, in order (the file
        // also gained, as comments, the settings it did not mention).
        let mut lines = text.lines();
        assert!(
            FILE.lines().all(|l| lines.any(|m| m == l)),
            "what was there stays: {text}"
        );
        assert!(text.contains("\n[keybinds]\n"), "{text}");
        assert!(text.contains("[mouse]"), "{text}");
        assert_eq!(f.w.config().mouse.right_click, setting);
        // In force at once in this window.
        f.written();
        f.right_click(NONE);
        let to_program = setting == RightClick::Program;
        assert_eq!(f.written().is_empty(), !to_program, "{setting:?}");
        // A window that starts from the file does not ask.
        let loaded = crabitty_config::load(&sources).expect("the file loads");
        assert_eq!(loaded.config.mouse.right_click, setting);
        let mut g = fixture_from(loaded.config);
        g.reporting();
        g.right_click(NONE);
        assert!(g.host.offers.is_empty(), "{setting:?}");
    }
}

/// Broken, a dismissed question would store an answer the person never
/// gave, or come back on every click in the same window.
#[test]
fn a_question_closed_without_an_answer_leaves_ask() {
    let dir = Scratch::new();
    let mut f = fixture(RightClick::Ask);
    let sources = user_file(&f.w, &dir.0);
    f.reporting();
    f.right_click(NONE);
    let id = f.host.offers[0].0;
    // An answer to some other bar changes nothing.
    f.w.offer_answered(&mut f.host, PromptId(id.0 + 1000), Some(1));
    assert_eq!(f.w.config().mouse.right_click, RightClick::Ask);
    // "Not now", then the bar going away on its own.
    f.w.offer_answered(&mut f.host, id, Some(2));
    f.w.offer_answered(&mut f.host, id, None);
    assert_eq!(saved(&sources), "");
    assert_eq!(f.w.config().mouse.right_click, RightClick::Ask);
    f.right_click(NONE);
    assert_eq!(f.host.offers.len(), 1, "not again in this window");
    assert_eq!(f.host.menus.len(), 2);
    // Another window asks again.
    let mut g = fixture(RightClick::Ask);
    g.reporting();
    g.right_click(NONE);
    assert_eq!(g.host.offers.len(), 1);
}

/// Broken, a shell without the bar would leave the person with a menu
/// and no word about why or how to change it.
#[test]
fn without_a_bar_the_window_says_it_in_a_banner() {
    let mut f = fixture(RightClick::Ask);
    f.host.bars = false;
    f.reporting();
    f.right_click(NONE);
    assert_eq!(f.host.menus.len(), 1);
    assert!(f.host.offers.is_empty());
    assert_eq!(f.w.banner(), Some(RIGHT_CLICK_NOTE));
}

/// Broken, the menu would have no way to give the click to the program
/// after all, would send it with Shift, or send it twice.
#[test]
fn the_kept_click_is_sent_by_the_menu_item() {
    let mut f = fixture(RightClick::Menu);
    f.reporting();
    f.right_click(SHIFT);
    f.written();
    f.mouse(MouseInputKind::Press(MouseButton::Right), NONE);
    let labels = f.labels();
    assert_eq!(
        labels[0],
        ("Send Right-Click to the Program".to_owned(), true),
        "first while the program has the mouse: {labels:?}"
    );
    f.mouse(MouseInputKind::Release(MouseButton::Right), NONE);
    assert!(f.written().is_empty());
    let send = ActionRef::parse("send_right_click").unwrap();
    f.w.perform(&mut f.host, &send)
        .expect("the kept click is sent");
    assert_eq!(f.written(), both(PRESS, RELEASE));
    assert!(f.w.perform(&mut f.host, &send).is_err(), "only once");
    assert!(f.written().is_empty());
    // A later left press forgets a kept click.
    f.mouse(MouseInputKind::Press(MouseButton::Right), NONE);
    f.mouse(MouseInputKind::Release(MouseButton::Right), NONE);
    f.mouse(MouseInputKind::Press(MouseButton::Left), NONE);
    f.mouse(MouseInputKind::Release(MouseButton::Left), NONE);
    f.written();
    assert!(f.w.perform(&mut f.host, &send).is_err());
    assert!(f.written().is_empty());
}

/// Broken, the menu would leave out the overview (Ctrl+Shift+Space), help
/// or ending every session, or put them out of order.
#[test]
fn the_menu_lists_overview_help_and_the_session_items_in_order() {
    let mut f = fixture(RightClick::Menu);
    f.right_click(NONE);
    let labels: Vec<String> = f.labels().into_iter().map(|(l, _)| l).collect();
    let pos = |l: &str| {
        labels
            .iter()
            .position(|x| x == l)
            .unwrap_or_else(|| panic!("{l} in {labels:?}"))
    };
    let order = [
        "Copy",
        "Split Right",
        "Park Pane",
        "Detach Pane",
        "Overview\u{2026}",
        "Settings",
        "Help\u{2026}",
        "About",
    ];
    for w in order.windows(2) {
        assert!(
            pos(w[0]) < pos(w[1]),
            "{} before {}: {labels:?}",
            w[0],
            w[1]
        );
    }
    assert_eq!(labels.last().map(String::as_str), Some("About"));
    // A plain window has no session to detach; ending every session is
    // offered where sessions can exist.
    assert!(!labels.iter().any(|l| l == "Detach Session"));
    let sessions = crate::instance::session_connector().is_some();
    assert_eq!(
        labels.iter().any(|l| l == "End All Sessions\u{2026}"),
        sessions
    );
    let detach = f
        .labels()
        .into_iter()
        .find(|(l, _)| l == "Detach Pane")
        .unwrap();
    assert_eq!(detach.1, f.w.handover_possible());
    let overview = f
        .host
        .menus
        .last()
        .unwrap()
        .iter()
        .find_map(|i| match i {
            MenuItem::Action { label, chord, .. } if label == "Overview\u{2026}" => {
                Some(chord.clone())
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(overview.as_deref(), Some("Ctrl+Shift+Space"));
}

/// Broken, after a Control+click whose release the menu took, the next
/// ordinary click's release would count as a right release: a drag would
/// not end and a program would get the wrong button.
#[test]
fn a_control_click_whose_release_never_came_ends_at_the_next_plain_press() {
    let ev = |kind, mods| MouseInput {
        kind,
        x: 1.0,
        y: 1.0,
        mods,
        clicks: 1,
    };
    let mut active = false;
    let p = control_click_as_right(
        ev(MouseInputKind::Press(MouseButton::Left), Modifiers::CTRL),
        &mut active,
        true,
        false,
    );
    assert_eq!(p.kind, MouseInputKind::Press(MouseButton::Right));
    assert!(active);
    // No release: the menu took it. A plain click follows.
    let press = ev(MouseInputKind::Press(MouseButton::Left), NONE);
    let release = ev(MouseInputKind::Release(MouseButton::Left), NONE);
    assert_eq!(
        control_click_as_right(press, &mut active, true, false),
        press
    );
    assert!(!active);
    assert_eq!(
        control_click_as_right(release, &mut active, true, false),
        release
    );
    // A second Control+click right after the first still is one.
    active = true;
    let p = control_click_as_right(
        ev(MouseInputKind::Press(MouseButton::Left), Modifiers::CTRL),
        &mut active,
        true,
        false,
    );
    assert_eq!(p.kind, MouseInputKind::Press(MouseButton::Right));
    assert!(active);
}

/// Broken, macOS's Control+click would reach the program as a Control
/// left press, ignore the setting, or take a link's click away; or other
/// systems would lose Ctrl+click.
#[test]
fn control_click_is_a_right_click_on_macos_only() {
    let ev = |kind, mods| MouseInput {
        kind,
        x: 1.0,
        y: 1.0,
        mods,
        clicks: 1,
    };
    let ctrl = Modifiers::CTRL;
    let press = ev(MouseInputKind::Press(MouseButton::Left), ctrl);
    let release = ev(MouseInputKind::Release(MouseButton::Left), ctrl);
    let mut active = false;
    let p = control_click_as_right(press, &mut active, true, false);
    assert_eq!(p.kind, MouseInputKind::Press(MouseButton::Right));
    assert_eq!(p.mods, Modifiers::NONE);
    assert!(active);
    // Control let go before the button: still the right release.
    let r = control_click_as_right(
        ev(MouseInputKind::Release(MouseButton::Left), NONE),
        &mut active,
        true,
        false,
    );
    assert_eq!(r.kind, MouseInputKind::Release(MouseButton::Right));
    assert!(!active);
    // Shift stays: it still chooses where the click goes.
    let p = control_click_as_right(
        ev(MouseInputKind::Press(MouseButton::Left), ctrl | SHIFT),
        &mut active,
        true,
        false,
    );
    assert_eq!(p.mods, SHIFT);
    let _ = control_click_as_right(release, &mut active, true, false);
    // Over a link with its modifier held, the click opens the link.
    let p = control_click_as_right(press, &mut active, true, true);
    assert_eq!(p, press);
    assert!(!active);
    // Elsewhere nothing changes.
    let mut active = false;
    assert_eq!(
        control_click_as_right(press, &mut active, false, false),
        press
    );
    assert_eq!(
        control_click_as_right(release, &mut active, false, false),
        release
    );
    assert!(!active);
}

/// Broken, a right-click in a pane without the focus would only focus it
/// and open nothing, so the person has to click twice.
#[test]
fn a_right_click_in_an_unfocused_pane_focuses_it_and_opens_the_menu() {
    let (mut w, mut host, _link, a, b) = super::super::session_tests::attached();
    assert_eq!(w.focused_pane(), b);
    let g = w.pane_geometry(a).expect("pane a is laid out");
    let r = g.cell_rect(g.first.0 + 1, g.first.1 + 1);
    let before = host.menus.len();
    w.handle_input(
        &mut host,
        InputEvent::Mouse(MouseInput {
            kind: MouseInputKind::Press(MouseButton::Right),
            x: f64::from(r[0]) + 1.0,
            y: f64::from(r[1]) + 1.0,
            mods: NONE,
            clicks: 1,
        }),
    );
    assert_eq!(host.menus.len(), before + 1, "the menu opens at once");
    let menu = host.menus.last().unwrap();
    assert!(
        menu.iter()
            .any(|i| matches!(i, MenuItem::Action { label, .. } if label == "Copy"))
    );
}

/// Broken, a right press meant for the program of a pane without the
/// focus would only focus the pane (the program never saw it), or its
/// release would be lost while the focus moved.
#[test]
fn a_right_press_for_the_program_in_an_unfocused_pane_reaches_it_with_its_release() {
    use super::super::session_tests::{
        FakeLink, layout_update, split_layout, typed_mirror, window_with,
    };
    let link = FakeLink::default();
    let mut c = config(RightClick::Program);
    c.splits.focus_follows_mouse = false;
    let (mut w, mut host) = window_with(c, &link);
    let (l, a, b) = split_layout();
    link.push(layout_update(l, 1));
    link.push(crate::session::SessionUpdate::Size {
        cols: 80,
        rows: 24,
        policy: crabitty_session_proto::intent::SizePolicy::Smallest,
    });
    let (typed, mut input) = typed_mirror(&link, a);
    w.on_wake(&mut host, Instant::now());
    input.feed(b"\x1b[?1000h\x1b[?1006h");
    w.on_wake(&mut host, Instant::now());
    assert_eq!(w.focused_pane(), b);
    let g = w.pane_geometry(a).expect("pane a is laid out");
    let r = g.cell_rect(g.first.0 + 1, g.first.1 + 1);
    let menus = host.menus.len();
    for kind in [
        MouseInputKind::Press(MouseButton::Right),
        MouseInputKind::Release(MouseButton::Right),
    ] {
        w.handle_input(
            &mut host,
            InputEvent::Mouse(MouseInput {
                kind,
                x: f64::from(r[0]) + 1.0,
                y: f64::from(r[1]) + 1.0,
                mods: NONE,
                clicks: 1,
            }),
        );
    }
    assert_eq!(typed.take(), b"\x1b[<2;2;2M\x1b[<2;2;2m");
    assert_eq!(host.menus.len(), menus, "no menu");
    assert!(
        link.intents()
            .iter()
            .any(|i| matches!(i, crabitty_session_proto::intent::Intent::FocusPane { pane } if pane.0 == a.0)),
        "the pane is asked to take the focus"
    );
}
