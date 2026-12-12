//! The wheel and the touchpad in a pane, with the scrolling settings of
//! `[mouse]`: wheel reports per notch to a program that takes the mouse
//! (`program_scroll_steps`), the touchpad's rate in such a program and its
//! speed (`touchpad_scroll_speed`), and wheel acceleration
//! (`scroll_acceleration`) in the scrollback and on the arrow-key path. The
//! times of the events are given by the tests (`scroll_at`).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_config::Config;
use crabitty_pty::{ExitStatus, WinSize};
use crabitty_render::{Renderer, SurfaceSize};
use crabitty_text::{FontConfig, FontSystem, Hinting, Scale};
use crabitty_vt_core::Terminal;
use crabitty_vt_core::config::EngineRole;
use crabitty_vt_core::input::Modifiers;

use super::super::TerminalWindow;
use crate::input::ScrollInput;
use crate::{
    ClipboardKind, ClipboardToken, Host, Pane, PaneInput, PaneSource, PointerShape, PromptId, Waker,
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

struct Shell;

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
}

struct Fixture {
    w: TerminalWindow,
    input: PaneInput,
    program: Arc<Program>,
    host: Shell,
    start: Instant,
}

/// The configuration of every test, with `change` made to it.
fn fixture(change: impl FnOnce(&mut Config)) -> Fixture {
    let mut c = Config::default();
    c.window.padding = 0;
    change(&mut c);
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
        host: Shell,
        start: Instant::now(),
    }
}

impl Fixture {
    /// 500 lines of output, so that there is scrollback to move through.
    fn history(&mut self) {
        for i in 0..500 {
            self.input.feed(format!("line {i}\r\n").as_bytes());
        }
    }

    /// The program asks for the mouse (button events, SGR form).
    fn reporting(&mut self) {
        self.input.feed(b"\x1b[?1000h\x1b[?1006h");
    }

    /// The alternate screen with alternate scroll (mode 1007).
    fn alternate_scroll(&mut self) {
        self.input.feed(b"\x1b[?1049h\x1b[?1007h");
    }

    /// A point inside the pane.
    fn at(&self) -> (f64, f64) {
        let g = self
            .w
            .pane_geometry(self.w.focused_pane())
            .expect("the pane is laid out");
        let r = g.cell_rect(3, 1);
        (f64::from(r[0]) + 1.0, f64::from(r[1]) + 1.0)
    }

    /// One scroll event `after` the start: `lines` and `columns`, from a
    /// wheel or (`precise`) a touchpad.
    fn scroll(&mut self, after: Duration, lines: f64, columns: f64, precise: bool) {
        let (x, y) = self.at();
        let s = ScrollInput {
            lines,
            columns,
            x,
            y,
            mods: Modifiers::NONE,
            precise,
        };
        let now = self.start + after;
        self.w.scroll_at(&mut self.host, s, now);
    }

    /// `n` wheel notches up of `lines` each, `every` apart.
    fn notches(&mut self, n: u32, every: Duration, lines: f64) {
        for i in 0..n {
            self.scroll(every * i, lines, 0.0, false);
        }
    }

    /// What the program was sent since the last look.
    fn written(&self) -> Vec<u8> {
        std::mem::take(&mut *self.program.0.lock().unwrap())
    }
}

/// How many times `needle` is in `hay`.
fn count(hay: &[u8], needle: &[u8]) -> usize {
    hay.windows(needle.len()).filter(|w| *w == needle).count()
}

/// SGR wheel-up, wheel-down, wheel-left and wheel-right presses.
const UP: &[u8] = b"\x1b[<64;";
const DOWN: &[u8] = b"\x1b[<65;";
const LEFT: &[u8] = b"\x1b[<66;";
const RIGHT: &[u8] = b"\x1b[<67;";

#[test]
fn a_notch_sends_as_many_reports_as_the_wheel_steps_setting() {
    // Broken, this shows a program that takes the mouse receiving one
    // report per notch whatever `program_scroll_steps` says, or a number
    // that depends on `scroll_lines` instead.
    for steps in [1u16, 3, 20] {
        for lines in [1u16, 3, 7] {
            let mut f = fixture(|c| {
                c.mouse.program_scroll_steps = steps;
                c.mouse.scroll_lines = lines;
            });
            f.reporting();
            let notch = f64::from(lines);
            f.notches(1, Duration::ZERO, notch);
            let w = f.written();
            assert_eq!(count(&w, UP), usize::from(steps), "{steps} x {lines}");
            // Two notches down, slowly: twice as many.
            f.scroll(Duration::from_secs(1), -notch, 0.0, false);
            f.scroll(Duration::from_secs(2), -notch, 0.0, false);
            let w = f.written();
            assert_eq!(count(&w, DOWN), 2 * usize::from(steps), "{steps}");
        }
    }
}

#[test]
fn a_touchpad_in_a_mouse_program_keeps_its_rate_and_follows_its_speed() {
    // Broken, this shows a touchpad that scrolls a mouse program slower
    // when `scroll_lines` is raised (one report per `scroll_lines` lines of
    // finger travel), or a touchpad speed that does not reach such a
    // program.
    let reports = |scroll_lines: u16, speed: f32| {
        let mut f = fixture(|c| {
            c.mouse.scroll_lines = scroll_lines;
            c.mouse.touchpad_scroll_speed = speed;
        });
        f.reporting();
        // Twelve lines of travel in small pieces.
        for i in 0..24u32 {
            f.scroll(Duration::from_millis(u64::from(i) * 10), 0.5, 0.0, true);
        }
        count(&f.written(), UP)
    };
    assert_eq!(reports(3, 1.0), 4);
    assert_eq!(reports(9, 1.0), 4);
    assert_eq!(reports(3, 2.0), 8);
    assert_eq!(reports(9, 2.0), 8);
}

#[test]
fn a_touchpad_scrolls_the_scrollback_by_its_speed() {
    // Broken, this shows `touchpad_scroll_speed` not reaching the shell's
    // own scrollback, or changing a wheel.
    for (speed, want) in [(1.0f32, 12u32), (2.0, 24), (0.5, 6)] {
        let mut f = fixture(|c| c.mouse.touchpad_scroll_speed = speed);
        f.history();
        for i in 0..24u32 {
            f.scroll(Duration::from_millis(u64::from(i) * 10), 0.5, 0.0, true);
        }
        assert_eq!(f.w.scroll_back(), want, "{speed}");
        // The wheel is not changed by it.
        f.scroll(Duration::from_secs(5), 3.0, 0.0, false);
        assert_eq!(f.w.scroll_back(), want + 3, "{speed}");
    }
}

#[test]
fn horizontal_amounts_are_not_accelerated_and_a_touchpad_reports_per_three_columns() {
    // Broken, this shows a sideways wheel notch sending more than one
    // report (multiplied by the steps or by acceleration), or a sideways
    // touchpad tied to `scroll_lines`.
    let mut f = fixture(|c| {
        c.mouse.program_scroll_steps = 5;
        c.mouse.scroll_acceleration = 10.0;
        c.mouse.scroll_lines = 4;
    });
    f.reporting();
    for i in 0..10u32 {
        f.scroll(Duration::from_millis(u64::from(i) * 10), 0.0, 4.0, false);
    }
    assert_eq!(count(&f.written(), LEFT), 10);
    for i in 0..12u32 {
        let t = Duration::from_millis(200 + u64::from(i) * 10);
        f.scroll(t, 0.0, -1.0, true);
    }
    assert_eq!(count(&f.written(), RIGHT), 4);
}

/// How far `n` notches of three lines, `every` apart, move the scrollback,
/// with acceleration `max`.
fn scrolled(max: f32, every: Duration, n: u32) -> u32 {
    let mut f = fixture(|c| c.mouse.scroll_acceleration = max);
    f.history();
    f.notches(n, every, 3.0);
    f.w.scroll_back()
}

#[test]
fn acceleration_moves_the_scrollback_farther_only_when_the_wheel_turns_fast() {
    // Broken, this shows acceleration not reaching the shell's scrollback,
    // or changing slow notches (400 ms apart), or acceleration at 1
    // changing anything.
    let fast = Duration::from_millis(20);
    let slow = Duration::from_millis(400);
    assert_eq!(scrolled(1.0, fast, 10), 30);
    assert_eq!(scrolled(1.0, slow, 10), 30);
    assert_eq!(scrolled(4.0, slow, 10), 30);
    let accelerated = scrolled(4.0, fast, 10);
    assert!(accelerated > 30, "{accelerated}");
    assert!(accelerated <= 120, "at most 4 times: {accelerated}");
}

/// How many arrow keys `n` notches of three lines, `every` apart, send
/// under alternate scroll, with acceleration `max`.
fn arrows(max: f32, every: Duration, n: u32) -> usize {
    let mut f = fixture(|c| c.mouse.scroll_acceleration = max);
    f.alternate_scroll();
    f.written();
    f.notches(n, every, 3.0);
    let w = f.written();
    count(&w, b"\x1b[A") + count(&w, b"\x1bOA")
}

#[test]
fn acceleration_reaches_the_arrow_keys_of_alternate_scroll() {
    // Broken, this shows the arrow-key path (a pager on the alternate
    // screen) left out of acceleration, or slow notches changed.
    let fast = Duration::from_millis(20);
    let slow = Duration::from_millis(400);
    assert_eq!(arrows(1.0, fast, 10), 30);
    assert_eq!(arrows(4.0, slow, 10), 30);
    let accelerated = arrows(4.0, fast, 10);
    assert!(accelerated > 30, "{accelerated}");
}

#[test]
fn acceleration_multiplies_the_reports_of_a_fast_wheel() {
    // Broken, this shows a mouse program left out of acceleration, or
    // slow notches changed in it.
    let reports = |max: f32, every: Duration| {
        let mut f = fixture(|c| {
            c.mouse.scroll_acceleration = max;
            c.mouse.program_scroll_steps = 2;
        });
        f.reporting();
        f.notches(10, every, 3.0);
        count(&f.written(), UP)
    };
    assert_eq!(reports(1.0, Duration::from_millis(20)), 20);
    assert_eq!(reports(4.0, Duration::from_millis(400)), 20);
    assert!(reports(4.0, Duration::from_millis(20)) > 20);
}

#[test]
fn at_most_a_thousand_reports_for_one_event() {
    // Broken, this shows the largest steps and acceleration together
    // flooding a program with more than 1000 reports for one event.
    let mut f = fixture(|c| {
        c.mouse.program_scroll_steps = 20;
        c.mouse.scroll_acceleration = 10.0;
    });
    f.reporting();
    // Fast notches bring the pace up; then a hundred notches in one event.
    f.notches(10, Duration::from_millis(5), 3.0);
    f.written();
    f.scroll(Duration::from_millis(50), 300.0, 0.0, false);
    assert_eq!(count(&f.written(), UP), 1000);
    // The amount over the cap is dropped, not kept for later: a slow notch
    // afterwards sends its 20 (one either way for the fraction kept).
    f.scroll(Duration::from_secs(5), 3.0, 0.0, false);
    let after = count(&f.written(), UP);
    assert!((19..=21).contains(&after), "{after}");
}
