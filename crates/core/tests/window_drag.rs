//! `TerminalWindow`: horizontal wheel, selection autoscroll, GPU reset and
//! the spawn-failure pane (renderer spec sections 8.5, 9.4).

mod support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_core::render::{Backend, BackendCaps, BackendError, Frame, FrameStats, Image};
use crabitty_core::{
    CoreError, InputEvent, LaunchOptions, MouseInput, MouseInputKind, ScrollInput, Startup,
    TerminalWindow,
};
use crabitty_vt_core::input::{Modifiers, MouseButton};
use support::{Harness, RecordingHost, TestWaker, config, fonts, surface_for};

fn mouse(h: &mut Harness, kind: MouseInputKind, x: f64, y: f64) {
    h.send(InputEvent::Mouse(MouseInput {
        kind,
        x,
        y,
        mods: Modifiers::NONE,
        clicks: 1,
    }));
}

#[test]
fn horizontal_wheel_reports_buttons_6_and_7_or_is_ignored() {
    let mut h = Harness::new(20, 5);
    for i in 0..10 {
        h.output(format!("line{i}\r\n").as_bytes());
    }
    let (x, y) = h.cell_center(3, 1);
    let hwheel = |columns: f64, mods: Modifiers| {
        InputEvent::Scroll(ScrollInput {
            lines: 0.0,
            columns,
            x,
            y,
            mods,
            precise: false,
        })
    };
    // Without mouse reporting nothing happens.
    h.send(hwheel(3.0, Modifiers::NONE));
    assert!(h.written().is_empty());
    assert_eq!(h.window.scroll_back(), 0);
    // With SGR reporting: one wheel-left (66) per notch of 3 columns, and
    // wheel-right (67) for negative amounts; partial notches accumulate.
    h.output(b"\x1b[?1000h\x1b[?1006h");
    h.send(hwheel(3.0, Modifiers::NONE));
    assert_eq!(h.written(), b"\x1b[<66;4;2M");
    h.send(hwheel(-6.0, Modifiers::NONE));
    assert_eq!(h.written(), b"\x1b[<67;4;2M\x1b[<67;4;2M");
    h.send(hwheel(-1.5, Modifiers::NONE));
    assert!(h.written().is_empty());
    h.send(hwheel(-1.5, Modifiers::NONE));
    assert_eq!(h.written(), b"\x1b[<67;4;2M");
    // Shift bypasses reporting, and nothing scrolls sideways.
    h.send(hwheel(3.0, Modifiers::SHIFT));
    assert!(h.written().is_empty());
    // A diagonal event reports both axes.
    h.send(InputEvent::Scroll(ScrollInput {
        lines: 3.0,
        columns: -3.0,
        x,
        y,
        mods: Modifiers::NONE,
        precise: false,
    }));
    assert_eq!(h.written(), b"\x1b[<67;4;2M\x1b[<64;4;2M");
}

#[test]
fn selection_autoscrolls_past_the_top_and_bottom_edges() {
    let mut h = Harness::new(10, 3);
    for i in 0..20 {
        h.output(format!("line{i}\r\n").as_bytes());
    }
    let (x, y) = h.cell_center(2, 1);
    mouse(&mut h, MouseInputKind::Press(MouseButton::Left), x, y);
    // Drag above the grid: a wake is scheduled, nothing scrolls yet.
    let wakes = h.host.wakes.len();
    mouse(&mut h, MouseInputKind::Motion, x, -1.0);
    assert_eq!(h.window.scroll_back(), 0);
    assert!(h.host.wakes.len() > wakes, "autoscroll schedules a wake");
    // Each due wake scrolls one line up and extends the selection.
    let mut now = *h.host.wakes.last().unwrap();
    for n in 1..=3 {
        h.window.on_wake(&mut h.host, now);
        assert_eq!(h.window.scroll_back(), n);
        now = *h.host.wakes.last().unwrap();
    }
    let sel = h.window.selection_text().unwrap();
    assert!(sel.lines().count() >= 4, "{sel:?}");
    // A wake before the next step is due does nothing.
    h.window
        .on_wake(&mut h.host, now - Duration::from_millis(1));
    assert_eq!(h.window.scroll_back(), 3);
    // Back inside the grid: autoscroll stops.
    mouse(&mut h, MouseInputKind::Motion, x, y);
    h.window.on_wake(&mut h.host, now + Duration::from_secs(1));
    assert_eq!(h.window.scroll_back(), 3);
    // Far below the grid: scrolls towards the bottom, faster, and stops
    // there.
    let last = h.window.geometry().cell_rect(0, 2);
    let below = f64::from(last[1] + last[3]) + 3.0 * f64::from(last[3]);
    mouse(&mut h, MouseInputKind::Motion, x, below);
    let mut now = *h.host.wakes.last().unwrap();
    h.window.on_wake(&mut h.host, now);
    assert_eq!(h.window.scroll_back(), 0, "four lines per step");
    now = *h.host.wakes.last().unwrap();
    // Release ends the drag; later wakes do not scroll or reschedule.
    mouse(&mut h, MouseInputKind::Release(MouseButton::Left), x, below);
    mouse(&mut h, MouseInputKind::Press(MouseButton::Left), x, y);
    mouse(&mut h, MouseInputKind::Release(MouseButton::Left), x, y);
    let n = h.host.wakes.len();
    h.window.on_wake(&mut h.host, now + Duration::from_secs(1));
    assert_eq!(h.window.scroll_back(), 0);
    assert_eq!(h.host.wakes.len(), n);
}

/// A backend that records whether each frame asked for an atlas reset.
struct Recording {
    inner: crabitty_core::render::SoftBackend,
    resets: Vec<bool>,
}

impl Backend for Recording {
    type Target<'t> = &'t mut Image;
    fn caps(&self) -> BackendCaps {
        self.inner.caps()
    }
    fn draw(&mut self, frame: &Frame<'_>, target: &mut Image) -> Result<FrameStats, BackendError> {
        self.resets.push(frame.reset_atlas);
        self.inner.draw(frame, target)
    }
    fn reset(&mut self) {
        self.inner.reset();
    }
}

#[test]
fn gpu_reset_uploads_the_atlas_again() {
    let mut h = Harness::new(10, 3);
    h.output(b"abc");
    let mut b = Recording {
        inner: crabitty_core::render::SoftBackend::new(),
        resets: Vec::new(),
    };
    let mut img = Image::new(1, 1);
    for _ in 0..2 {
        h.window.render(&mut b, &mut img, Instant::now()).unwrap();
    }
    let before = img.clone();
    // A new context: a fresh backend with no atlas.
    b.inner = crabitty_core::render::SoftBackend::new();
    h.window.gpu_reset();
    h.window.render(&mut b, &mut img, Instant::now()).unwrap();
    h.window.render(&mut b, &mut img, Instant::now()).unwrap();
    assert_eq!(b.resets[1..], [false, true, false]);
    assert!(img == before, "same picture after the reset");
}

#[test]
fn spawn_failure_shows_the_error_and_closes_on_a_key() {
    let startup = Startup::load_from(Default::default(), None);
    let waker = Arc::new(TestWaker::default());
    let launch = LaunchOptions::default();
    let err = CoreError::Unimplemented("test: no such program");
    let pane = startup.failed_pane(&launch, &err, waker.clone());
    let surface = surface_for(startup.initial_size(), &startup.config);
    let mut w = TerminalWindow::create_with_fonts(startup, pane, fonts(), surface);
    w.disable_discovery();
    let mut host = RecordingHost::default();
    w.on_wake(&mut host, Instant::now());
    let rows: Vec<String> = {
        let t = w.pane().lock();
        (0..4)
            .map(|r| t.grid().active_row(r).unwrap().text().trim_end().to_owned())
            .collect()
    };
    assert_eq!(rows[0], "", "row 0 is left for the banner");
    assert!(rows[1].starts_with("Cannot start "), "{rows:?}");
    assert!(rows[2].contains("test: no such program"), "{rows:?}");
    assert!(w.banner().unwrap().contains("Press a key to close"));
    assert!(w.exit_status().is_some());
    assert!(host.closed.is_none(), "the window stays open");
    // The frame has content, for --exit-after first-content.
    let mut img = Image::new(1, 1);
    let mut b = crabitty_core::render::SoftBackend::new();
    let report = w.render(&mut b, &mut img, Instant::now()).unwrap();
    assert!(report.first_content);
    // A key press closes.
    w.handle_input(
        &mut host,
        InputEvent::Key(crabitty_core::KeyInput {
            event: crabitty_vt_core::input::KeyEvent {
                key: crabitty_vt_core::input::Key::Char('q'),
                mods: Modifiers::NONE,
                kind: crabitty_vt_core::input::KeyEventKind::Press,
                shifted: None,
                base_layout: None,
                text: "q".into(),
            },
            physical: None,
        }),
    );
    assert_eq!(host.closed, Some(None));
    let _ = config();
}
