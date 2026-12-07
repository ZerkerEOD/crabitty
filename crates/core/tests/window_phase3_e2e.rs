//! The integrated Phase 3 window on real PTYs, headless
//! (`docs/specs/daily-driver.md` section 21): tabs and splits by actions
//! and key chords with input reaching one pane only, the palette running
//! an action, search in scrollback, `set_theme` surviving a reload of the
//! files, notifications from a hidden tab through the policy and the
//! limiter, link clicks, close confirmation of a tab running `sleep`, and
//! a divider drag resizing both programs' terminals (`stty size`). Plus a
//! frame-preparation timing for four panes (ignored; run in release).

#![cfg(unix)]

mod support;

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_config::{ActionRef, Sources};
use crabitty_core::layout::PaneId;
use crabitty_core::render::{Image, Renderer, SoftBackend};
use crabitty_core::{
    InputEvent, KeyInput, LaunchOptions, MouseInput, MouseInputKind, Pane, PaneOptions, Startup,
    TerminalWindow,
};
use crabitty_pty::WinSize;
use crabitty_vt_core::Size;
use crabitty_vt_core::input::{Key, KeyEvent, KeyEventKind, Modifiers, MouseButton, NamedKey};
use support::{RecordingHost, TestWaker, config, fonts, surface_for};

fn have_sh() -> bool {
    Path::new("/bin/sh").is_file()
}

fn sh_config() -> crabitty_config::Config {
    let mut cfg = config();
    cfg.shell.program = Some("/bin/sh".into());
    cfg.shell.args = Vec::new();
    cfg.shell.login = false;
    cfg.shell.env.insert("PS1".into(), "$ ".into());
    cfg
}

struct Live {
    window: TerminalWindow,
    waker: Arc<TestWaker>,
    host: RecordingHost,
    backend: SoftBackend,
    img: Image,
    seen: u64,
}

fn spawn_sh(cfg: &crabitty_config::Config, cols: u16, rows: u16, waker: Arc<TestWaker>) -> Pane {
    let size = Size::new(cols, rows);
    let opts = PaneOptions {
        command: crabitty_core::env::child_command(&cfg.shell, &LaunchOptions::default(), &[]),
        size: WinSize {
            cols,
            rows,
            pixel_width: 0,
            pixel_height: 0,
        },
        engine: crabitty_core::apply::engine_config(cfg, size),
    };
    Pane::spawn_local(opts, waker).expect("spawn sh")
}

impl Live {
    fn new(cols: u16, rows: u16) -> Self {
        Self::with_config(cols, rows, sh_config())
    }

    fn with_config(cols: u16, rows: u16, cfg: crabitty_config::Config) -> Self {
        let waker = Arc::new(TestWaker::default());
        let pane = spawn_sh(&cfg, cols, rows, waker.clone());
        let renderer = Renderer::new(
            fonts(),
            crabitty_core::apply::render_options(&cfg),
            surface_for(Size::new(cols, rows), &cfg),
        );
        let mut window = TerminalWindow::new(cfg, pane, renderer);
        window.disable_discovery();
        // Sizes reach the PTY at once: these tests read them back.
        window.set_pty_resize_debounce(std::time::Duration::ZERO);
        Self::from_window(window, waker)
    }

    fn from_window(window: TerminalWindow, waker: Arc<TestWaker>) -> Self {
        Self {
            window,
            waker,
            host: RecordingHost::default(),
            backend: SoftBackend::new(),
            img: Image::new(1, 1),
            seen: 0,
        }
    }

    fn pump(&mut self) {
        self.seen = self.waker.wait_past(self.seen, Duration::from_millis(20));
        self.window.on_wake(&mut self.host, Instant::now());
        self.window
            .render(&mut self.backend, &mut self.img, Instant::now())
            .expect("soft render");
    }

    fn until(&mut self, what: &str, mut cond: impl FnMut(&Self) -> bool) {
        let end = Instant::now() + Duration::from_secs(15);
        while Instant::now() < end {
            if cond(self) {
                self.window.on_wake(&mut self.host, Instant::now());
                return;
            }
            self.pump();
        }
        let screens: Vec<String> = self
            .window
            .pane_ids()
            .into_iter()
            .map(|p| format!("--- {p:?}\n{}", self.text(p)))
            .collect();
        assert!(
            cond(self),
            "timed out waiting for {what}:\n{}",
            screens.join("\n")
        );
    }

    fn act(&mut self, action: &str) {
        let a = ActionRef::parse(action).unwrap();
        self.window.perform(&mut self.host, &a).expect(action);
    }

    fn text(&self, pane: PaneId) -> String {
        let t = self.window.pane_by_id(pane).unwrap().lock();
        (0..t.size().rows)
            .filter_map(|r| {
                t.grid()
                    .active_row(r)
                    .map(|row| row.text().trim_end().to_owned())
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn key(&mut self, key: Key, mods: Modifiers, text: &str) {
        self.window.handle_input(
            &mut self.host,
            InputEvent::Key(KeyInput {
                event: KeyEvent {
                    key,
                    mods,
                    kind: KeyEventKind::Press,
                    shifted: None,
                    base_layout: None,
                    text: text.to_owned(),
                },
                physical: None,
            }),
        );
    }

    fn chord(&mut self, c: char) {
        self.key(
            Key::Char(c),
            Modifiers(Modifiers::CTRL.0 | Modifiers::SHIFT.0),
            "",
        );
    }

    /// Types `s` through the window's key handling (`\r` as Enter).
    fn type_keys(&mut self, s: &str) {
        for c in s.chars() {
            if c == '\r' {
                self.key(Key::Named(NamedKey::Enter), Modifiers::NONE, "\r");
            } else {
                self.key(Key::Char(c), Modifiers::NONE, &c.to_string());
            }
        }
    }

    fn mouse(&mut self, kind: MouseInputKind, x: f64, y: f64, mods: Modifiers) {
        self.window.handle_input(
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

    fn prompt(&mut self, pane: PaneId) {
        self.until("the prompt", |l| l.text(pane).contains('$'));
    }
}

#[test]
fn tabs_and_splits_by_chords_input_reaches_one_pane_and_the_palette_runs() {
    if !have_sh() {
        eprintln!("SKIP: /bin/sh is not installed");
        return;
    }
    let mut l = Live::new(80, 24);
    let first = l.window.focused_pane();
    l.prompt(first);
    l.chord('t');
    assert_eq!(l.window.tabs().len(), 2, "Ctrl+Shift+T");
    l.chord('d');
    let tab = l.window.active_tab();
    let panes = l.window.tab_panes(tab);
    assert_eq!(panes.len(), 2, "Ctrl+Shift+D");
    let (left, right) = (panes[0], panes[1]);
    assert_eq!(l.window.focused_pane(), right);
    l.prompt(right);
    l.type_keys("echo ONLY-$((6*7))\r");
    l.until("the right pane's output", |l| {
        l.text(right).contains("ONLY-42")
    });
    assert!(!l.text(left).contains("ONLY"), "typed into one pane");
    assert!(!l.text(first).contains("ONLY"));
    // The palette: open, filter, run.
    l.chord('p');
    assert!(l.window.palette_open());
    l.type_keys("next tab");
    l.key(Key::Named(NamedKey::Enter), Modifiers::NONE, "");
    assert!(!l.window.palette_open());
    assert_eq!(l.window.active_tab(), l.window.tabs()[0]);
    assert!(
        !l.text(first).contains("next tab"),
        "the palette had the keys"
    );
    l.window.shutdown();
}

#[test]
fn search_finds_and_navigates_scrollback_of_a_real_program() {
    if !have_sh() {
        eprintln!("SKIP: /bin/sh is not installed");
        return;
    }
    let mut l = Live::new(80, 24);
    let p = l.window.focused_pane();
    l.prompt(p);
    l.type_keys("i=0; while [ $i -lt 300 ]; do i=$((i+1)); echo row-$i; done; echo DONE\r");
    l.until("the loop", |l| l.text(p).contains("DONE"));
    l.chord('f');
    l.type_keys("row-25");
    l.until("the search", |l| {
        l.window
            .search_bar(p)
            .and_then(|b| b.searcher())
            .is_some_and(|s| s.is_settled() && s.status().complete && s.matches().len() >= 11)
    });
    // row-25 and row-250..row-259: 11 matches (the typed command line
    // does not contain it).
    let n = l
        .window
        .search_bar(p)
        .unwrap()
        .searcher()
        .unwrap()
        .matches()
        .len();
    assert_eq!(n, 11);
    for _ in 0..11 {
        l.key(Key::Named(NamedKey::Enter), Modifiers::SHIFT, "");
    }
    assert_eq!(l.window.selection_text().as_deref(), Some("row-25"));
    assert!(l.window.scroll_back() > 0, "scrolled into history");
    l.key(Key::Named(NamedKey::Escape), Modifiers::NONE, "");
    assert!(l.window.search_bar(p).is_none());
    l.window.shutdown();
}

#[test]
fn set_theme_changes_colours_and_survives_a_reload_of_the_files() {
    if !have_sh() {
        eprintln!("SKIP: /bin/sh is not installed");
        return;
    }
    let dir = std::env::temp_dir().join(format!("core-p3-theme-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let user = dir.join("config.toml");
    let base = "theme = \"classic\"\n[font]\nfamily = [\"TestMono\"]\nsize = 12.0\nhinting = \"none\"\n\
                [cursor]\nblink = false\n[shell]\nprogram = \"/bin/sh\"\nlogin = false\n";
    std::fs::write(&user, base).unwrap();
    let sources = Sources {
        user: Some(user.clone()),
        ..Sources::default()
    };
    let startup = Startup::load_from(sources, None);
    assert!(startup.load_ok, "{:?}", startup.diagnostics);
    let waker = Arc::new(TestWaker::default());
    let pane = spawn_sh(&startup.config, 80, 24, waker.clone());
    let surface = surface_for(Size::new(80, 24), &startup.config);
    let mut window = TerminalWindow::create_with_fonts(startup, pane, fonts(), surface);
    window.disable_discovery();
    // Sizes reach the PTY at once: these tests read them back.
    window.set_pty_resize_debounce(std::time::Duration::ZERO);
    let mut l = Live::from_window(window, waker);
    // The first frame starts the watcher.
    l.pump();
    l.pump();
    let bg = |l: &Live| {
        let c = l.window.pane().lock().background_color();
        [c.r, c.g, c.b]
    };
    assert_eq!(bg(&l), [0, 0, 0], "classic");
    let coral = crabitty_config::parse_str("theme = \"coral-reef\"", crabitty_config::Layer::User)
        .unwrap()
        .config
        .colors
        .background;
    let coral = [coral.r, coral.g, coral.b];
    l.act("set_theme:coral-reef");
    l.until("the theme", |l| bg(l) == coral);
    // A change to the file reloads it; the chosen theme stays above it.
    std::fs::write(&user, format!("{base}[scrollback]\nlines = 1234\n")).unwrap();
    l.until("the reload", |l| {
        l.window.config().scrollback.lines.get() == Some(1234)
    });
    assert_eq!(bg(&l), coral, "survives the reload");
    // An explicit colour in the file still wins over the theme.
    std::fs::write(
        &user,
        format!("{base}[scrollback]\nlines = 1234\n[colors]\nbackground = \"#102030\"\n"),
    )
    .unwrap();
    l.until("explicit colours", |l| bg(l) == [0x10, 0x20, 0x30]);
    l.window.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

/// The opacity actions with the config watcher running: the saved value
/// comes back as a reload a moment later, and a second step taken before
/// that starts from the first.
#[test]
fn opacity_steps_follow_each_other_before_the_reload_arrives() {
    if !have_sh() {
        eprintln!("SKIP: /bin/sh is not installed");
        return;
    }
    let dir = std::env::temp_dir().join(format!("core-p3-opacity-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let user = dir.join("config.toml");
    let base = "theme = \"classic\"\n[font]\nfamily = [\"TestMono\"]\nsize = 12.0\nhinting = \"none\"\n\
                [cursor]\nblink = false\n[shell]\nprogram = \"/bin/sh\"\nlogin = false\n";
    std::fs::write(&user, base).unwrap();
    let sources = Sources {
        user: Some(user.clone()),
        ..Sources::default()
    };
    let startup = Startup::load_from(sources, None);
    assert!(startup.load_ok, "{:?}", startup.diagnostics);
    let waker = Arc::new(TestWaker::default());
    let pane = spawn_sh(&startup.config, 80, 24, waker.clone());
    let surface = surface_for(Size::new(80, 24), &startup.config);
    let mut window = TerminalWindow::create_with_fonts(startup, pane, fonts(), surface);
    window.disable_discovery();
    window.set_pty_resize_debounce(std::time::Duration::ZERO);
    let mut l = Live::from_window(window, waker);
    // The first frame starts the watcher.
    l.pump();
    l.pump();
    assert!(l.window.process_state().config().watching());
    let saved = |user: &Path| {
        std::fs::read_to_string(user)
            .unwrap_or_default()
            .lines()
            .find(|line| line.starts_with("opacity"))
            .unwrap_or_default()
            .to_owned()
    };
    // Two steps at once: the window still has the old value, the file
    // and the toast have the second step.
    l.act("opacity_down");
    assert_eq!(l.window.toast(), Some("Background 95 %"));
    assert_eq!(saved(&user), "opacity = 0.95");
    l.act("opacity_down");
    assert_eq!(l.window.toast(), Some("Background 90 %"));
    assert_eq!(saved(&user), "opacity = 0.9");
    l.until("the reload", |l| l.window.config().window.opacity == 0.9);
    // What the file set before is still there.
    // (Every line of it, in order: the file also gained, as comments, the
    // settings it did not mention.)
    let text = std::fs::read_to_string(&user).unwrap();
    let mut lines = text.lines();
    assert!(base.lines().all(|l| lines.any(|m| m == l)), "{text}");
    assert_eq!(l.window.config().font.size, 12.0);
    // The next step starts from what the reload brought.
    l.act("opacity_up");
    assert_eq!(l.window.toast(), Some("Background 95 %"));
    l.until("the second reload", |l| {
        l.window.config().window.opacity == 0.95
    });
    assert_eq!(saved(&user), "opacity = 0.95");
    l.window.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn notifications_from_a_hidden_tab_are_shown_once_and_limited() {
    if !have_sh() {
        eprintln!("SKIP: /bin/sh is not installed");
        return;
    }
    let mut l = Live::new(80, 24);
    let first = l.window.focused_pane();
    l.prompt(first);
    // Starts in a moment; the tab is hidden by then.
    l.window.pane_by_id(first).unwrap().write(
        b"sleep 1; printf '\\033]9;from-osc-9\\007'; printf '\\033]777;notify;T777;from-777\\007'; \
          printf '\\033]99;i=7:d=0;T99\\033\\\\'; printf '\\033]99;i=7:p=body;from-99\\033\\\\'\r"
            .to_vec(),
    );
    l.act("new_tab");
    l.until("three notifications", |l| l.host.shown.len() >= 3);
    let bodies: Vec<&str> = l.host.shown.iter().map(|n| n.body.as_str()).collect();
    assert!(bodies[0].starts_with("from-osc-9\n"), "{bodies:?}");
    assert_eq!(l.host.shown[1].title, "T777");
    // The pane's burst of 3 is spent: a flood shows nothing more.
    l.window.pane_by_id(first).unwrap().write(
        b"for i in 1 2 3 4 5 6 7 8 9 10; do printf '\\033]9;flood-%s\\007' $i; done; echo FLOODED\r"
            .to_vec(),
    );
    l.until("the flood", |l| l.text(first).contains("FLOODED"));
    l.pump();
    assert_eq!(l.host.shown.len(), 3, "rate-limited");
    assert!(
        l.window.chrome_model().tabs[0].bell,
        "dropped ones mark the tab"
    );
    // A click brings the tab back.
    let id = l.host.shown[0].id;
    assert!(l.window.notification_clicked(&mut l.host, id));
    assert_eq!(l.window.focused_pane(), first);
    l.window.shutdown();
}

#[test]
fn link_click_with_the_modifier_opens_or_asks() {
    if !have_sh() {
        eprintln!("SKIP: /bin/sh is not installed");
        return;
    }
    let mut l = Live::new(80, 24);
    let p = l.window.focused_pane();
    l.prompt(p);
    l.window.pane_by_id(p).unwrap().write(
        b"clear; printf '\\033]8;;https://example.org/doc\\033\\\\DOCS\\033]8;;\\033\\\\ \\033]8;;file:///etc/hostname\\033\\\\FILE\\033]8;;\\033\\\\\\n'\r"
            .to_vec(),
    );
    l.until("the links", |l| l.text(p).contains("DOCS FILE"));
    let row = (0..24u16)
        .find(|r| l.text(p).lines().nth(usize::from(*r)) == Some("DOCS FILE"))
        .unwrap();
    let g = l.window.geometry();
    let at = |col: u16| {
        let r = g.cell_rect(col, row);
        (f64::from(r[0]) + 2.0, f64::from(r[1]) + 2.0)
    };
    let (x, y) = at(1);
    l.mouse(MouseInputKind::Motion, x, y, Modifiers::CTRL);
    l.mouse(
        MouseInputKind::Press(MouseButton::Left),
        x,
        y,
        Modifiers::CTRL,
    );
    l.mouse(
        MouseInputKind::Release(MouseButton::Left),
        x,
        y,
        Modifiers::CTRL,
    );
    assert_eq!(l.host.opened, ["https://example.org/doc"]);
    // A local file asks, then is revealed (never opened).
    l.host.confirm_answer = true;
    let (x, y) = at(6);
    l.mouse(MouseInputKind::Motion, x, y, Modifiers::CTRL);
    l.mouse(
        MouseInputKind::Press(MouseButton::Left),
        x,
        y,
        Modifiers::CTRL,
    );
    assert_eq!(l.host.confirms.len(), 1);
    let id = l.host.confirms[0].0;
    l.window.answer_prompt(&mut l.host, id, true);
    assert_eq!(l.host.revealed, [std::path::PathBuf::from("/etc/hostname")]);
    assert_eq!(l.host.opened.len(), 1);
    l.window.shutdown();
}

#[cfg(target_os = "linux")]
#[test]
fn closing_a_tab_running_sleep_asks_first() {
    if !have_sh() {
        eprintln!("SKIP: /bin/sh is not installed");
        return;
    }
    let mut l = Live::new(80, 24);
    l.prompt(l.window.focused_pane());
    l.act("new_tab");
    let p = l.window.focused_pane();
    l.prompt(p);
    l.type_keys("sleep 30\r");
    l.until("sleep in the foreground", |l| {
        l.window.pane_by_id(p).unwrap().program_running() == Some(true)
    });
    l.act("close_tab");
    assert_eq!(l.host.confirms.len(), 1, "asked");
    assert_eq!(l.window.tabs().len(), 2, "kept until answered");
    assert!(l.host.confirms[0].1.title.contains("tab"));
    // The answer arrives later (the recording host said it would ask).
    l.host.confirm_answer = true;
    l.act("close_tab");
    let id = l.host.confirms[1].0;
    l.window.answer_prompt(&mut l.host, id, true);
    assert_eq!(l.window.tabs().len(), 1);
    l.window.shutdown();
}

#[test]
fn divider_drag_resizes_both_programs() {
    if !have_sh() {
        eprintln!("SKIP: /bin/sh is not installed");
        return;
    }
    let mut l = Live::new(80, 24);
    let left = l.window.focused_pane();
    l.prompt(left);
    l.act("split_right");
    let right = l.window.focused_pane();
    l.prompt(right);
    let d = l.window.layout().dividers[0].1;
    let cw = f64::from(l.window.geometry().cell_width);
    let (x, y) = (f64::from(d[0]) + 0.5, f64::from(d[1] + d[3] / 2));
    l.mouse(
        MouseInputKind::Press(MouseButton::Left),
        x,
        y,
        Modifiers::NONE,
    );
    l.mouse(MouseInputKind::Motion, x - 10.0 * cw, y, Modifiers::NONE);
    l.mouse(
        MouseInputKind::Release(MouseButton::Left),
        x - 10.0 * cw,
        y,
        Modifiers::NONE,
    );
    l.pump();
    let cols = |l: &Live, p: PaneId| l.window.pane_by_id(p).unwrap().lock().size().cols;
    let (a, b) = (cols(&l, left), cols(&l, right));
    assert!(a < 39 && b > 40, "{a} {b}");
    for (p, c) in [(left, a), (right, b)] {
        l.window
            .pane_by_id(p)
            .unwrap()
            .write(b"stty size\r".to_vec());
        let want = format!("24 {c}");
        l.until("stty size", move |l| l.text(p).contains(&want));
    }
    l.window.shutdown();
}

/// Frame preparation for a window of four panes (2 × 2), on full damage
/// and on one changed row (spec 19: measured, no budget of its own).
/// `cargo test --release -p <core crate> --test window_phase3_e2e
/// -- --ignored --nocapture frame_prepare`.
#[test]
#[ignore = "timing; run in release with --ignored --nocapture"]
fn frame_prepare_time_four_panes() {
    if !have_sh() {
        return;
    }
    let mut l = Live::new(160, 48);
    l.act("split_right");
    l.act("split_down");
    l.act("focus_pane:left");
    l.act("split_down");
    let panes = l.window.pane_ids();
    assert_eq!(panes.len(), 4);
    for p in &panes {
        l.window.pane_by_id(*p).unwrap().write(
            b"i=0; while [ $i -lt 60 ]; do i=$((i+1)); echo \"$i the quick brown fox jumps over the lazy dog 0123456789\"; done\r".to_vec(),
        );
    }
    l.until("output in every pane", |l| {
        l.window
            .pane_ids()
            .iter()
            .all(|p| l.text(*p).contains("60 the quick"))
    });
    for _ in 0..5 {
        l.pump();
    }
    let mut full = Vec::new();
    let mut one = Vec::new();
    let mut ignore = Image::new(1, 1);
    for i in 0..50 {
        // Full damage: a colour change re-captures every row of every view.
        let mut c = l.window.config().clone();
        c.colors.background = crabitty_config::ColorValue::new(0, 0, (i % 2) as u8);
        l.window.config_reloaded(
            &mut l.host,
            crabitty_config::ReloadEvent::Applied {
                config: Box::new(c),
                changes: Vec::new(),
                warnings: Vec::new(),
            },
        );
        let t = Instant::now();
        l.window
            .render(&mut l.backend, &mut ignore, Instant::now())
            .unwrap();
        full.push(t.elapsed());
        // One row: a character typed in one pane, echoed.
        let p = panes[i % 4];
        l.window.pane_by_id(p).unwrap().write(b"x".to_vec());
        let seen = l.waker.count();
        l.waker.wait_past(seen, Duration::from_millis(200));
        l.window.on_wake(&mut l.host, Instant::now());
        let t = Instant::now();
        l.window
            .render(&mut l.backend, &mut ignore, Instant::now())
            .unwrap();
        one.push(t.elapsed());
    }
    let med = |v: &mut Vec<Duration>| {
        v.sort();
        (v[v.len() / 2], v[v.len() * 95 / 100])
    };
    let (fm, fp) = med(&mut full);
    let (om, op) = med(&mut one);
    let size = l.window.pane().lock().size();
    println!(
        "4 panes of {}x{} (soft backend draw included): full damage median {:?} p95 {:?}; one row median {:?} p95 {:?}",
        size.cols, size.rows, fm, fp, om, op
    );
    l.window.shutdown();
}
