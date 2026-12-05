//! A session window end to end against a `TestDaemon`
//! (`docs/specs/remote-sessions.md` 10, 23.3; WP-GUIB): the GUI's
//! connector attaches over the daemon's private socket, the window shows
//! the daemon's panes through their mirrors, reports its area, sends
//! layout actions as intents, letterboxes a fixed-size session, detaches
//! on close, and says so when the session ends. Headless (software
//! renderer); never the user's runtime directory or daemon.

#![cfg(target_os = "linux")]

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crabitty_config::{ActionRef, Config};
use crabitty_core::render::{Image, Renderer, SoftBackend, SurfaceSize};
use crabitty_core::session::{AttachTarget, Role, SessionConnector, ViewMode};
use crabitty_core::{
    ClipboardKind, ClipboardToken, CloseAnswer, CloseChoice, ClosePrompt, ExitStatus, Host,
    PointerShape, PromptId, Scale, TerminalWindow, Waker,
};
use crabitty_gui::Connector;
use crabitty_session_proto::intent::SizePolicy;
use crabitty_sessiond::testing::{TestDaemon, TestOptions};
use crabitty_text::{FontConfig, FontSystem, Hinting};

const T: Duration = Duration::from_secs(20);

#[derive(Default)]
struct CountWaker(AtomicU64);

impl Waker for CountWaker {
    fn wake(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Default)]
struct TestHost {
    closed: bool,
    windows: Vec<crabitty_core::instance::WindowRequest>,
    /// The shell has the close question.
    close_dialog: bool,
    /// The close questions asked.
    asked: Vec<PromptId>,
}

impl Host for TestHost {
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
    fn close(&mut self, _: Option<ExitStatus>) {
        self.closed = true;
    }
    fn request_window(&mut self, r: crabitty_core::instance::WindowRequest) {
        self.windows.push(r);
    }
    fn ask_close(&mut self, id: PromptId, _: &ClosePrompt) -> bool {
        if self.close_dialog {
            self.asked.push(id);
        }
        self.close_dialog
    }
}

struct Gui {
    window: TerminalWindow,
    host: TestHost,
    backend: SoftBackend,
}

impl Gui {
    /// A session window on `td`'s socket for `target`.
    fn open(td: &TestDaemon, target: AttachTarget) -> Self {
        let mut config = Config::default();
        config.window.padding = 0;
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
        .expect("test font");
        let surface = SurfaceSize {
            width: 900,
            height: 600,
            scale: Scale(1.0),
        };
        let waker: Arc<dyn Waker> = Arc::new(CountWaker::default());
        let pane = TerminalWindow::session_placeholder(&config, "", waker.clone());
        let renderer = Renderer::new(
            fonts,
            crabitty_core::apply::render_options(&config),
            surface,
        );
        let connector = Connector::new(&config).with_endpoint(td.endpoint());
        let link = connector
            .attach(target, Role::ReadWrite, ViewMode::Follow, waker)
            .expect("attach starts");
        let mut window = TerminalWindow::new(config, pane, renderer);
        window.disable_discovery();
        let mut host = TestHost::default();
        window.attach_session(&mut host, link);
        Self {
            window,
            host,
            backend: SoftBackend::new(),
        }
    }

    fn frame(&mut self) -> Image {
        self.window.on_wake(&mut self.host, Instant::now());
        let mut img = Image::new(1, 1);
        self.window
            .render(&mut self.backend, &mut img, Instant::now())
            .expect("soft backend draws");
        img
    }

    fn until(&mut self, what: &str, f: impl Fn(&TerminalWindow) -> bool) {
        let deadline = Instant::now() + T;
        loop {
            self.frame();
            if f(&self.window) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{what}: banner {:?}, info {:?}",
                self.window.banner(),
                self.window.session_info()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn run(&mut self, a: &str) {
        self.window
            .perform(&mut self.host, &ActionRef::parse(a).unwrap())
            .unwrap();
    }

    fn focused_text(&self) -> String {
        let t = self.window.pane().lock();
        (0..t.size().rows)
            .filter_map(|r| t.grid().active_row(r).map(|row| row.text()))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn eventually(what: &str, f: impl Fn() -> bool) {
    let deadline = Instant::now() + T;
    while !f() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn new_session(name: &str) -> AttachTarget {
    AttachTarget::Local {
        session: Some(name.into()),
        new: true,
        launch: None,
    }
}

#[test]
fn a_session_window_shows_the_daemons_panes_and_sends_intents() {
    let td = TestDaemon::scripted().expect("test daemon");
    let mut gui = Gui::open(&td, new_session("gui"));
    gui.until("the layout arrives", |w| w.session_size().is_some());
    eventually("the daemon started a pane", || {
        !td.scripts().started().is_empty()
    });
    let first = td.scripts().started()[0];
    td.scripts().output(first, b"hello from the daemon\r\n");
    gui.until("the mirror shows the output", |w| {
        let t = w.pane().lock();
        t.grid()
            .active_row(0)
            .is_some_and(|r| r.text().contains("hello from the daemon"))
    });
    assert!(gui.focused_text().contains("hello from the daemon"));
    // The only client under `smallest`: the session takes the window's
    // area in cells, and the pane its size (spec 5.3, 5.4).
    let (cols, rows, _) = gui.window.session_reported_area().expect("reported");
    gui.until("the session takes the window's size", |w| {
        w.session_size() == Some((cols, rows))
    });
    // The pane's size is its last resize or, when the window's area was
    // known before the session was made (the attach carried it, which a
    // loaded host makes likely), the size it was started with: then the
    // policy finds nothing to change and no resize follows.
    eventually("the pane was sized", || {
        let s = td.scripts();
        s.sizes(first)
            .last()
            .copied()
            .unwrap_or(s.request(first).size)
            == (cols, rows)
    });
    // Typing reaches the daemon's pane (input lane).
    gui.window.handle_input(
        &mut gui.host,
        crabitty_core::InputEvent::Ime(crabitty_core::ImeEvent::Commit("ls".into())),
    );
    eventually("input reaches the pane", || {
        String::from_utf8_lossy(&td.scripts().written(first)).contains("ls")
    });
    // A split is an intent: the daemon starts the pane and the layout
    // follows.
    gui.run("split_right");
    gui.until("the split arrives", |w| {
        w.tab_panes(w.active_tab()).len() == 2
    });
    eventually("the daemon started the split's pane", || {
        td.scripts().started().len() == 2
    });
    gui.run("new_tab");
    gui.until("the new tab arrives", |w| w.tabs().len() == 2);
    // Closing the window detaches; the session lives on.
    assert!(gui.window.close_requested(&mut gui.host));
    let c = Connector::new(&Config::default()).with_endpoint(td.endpoint());
    eventually("the session lives on without clients", || {
        c.list(None)
            .ok()
            .and_then(|l| l.into_iter().find(|s| s.name == "gui"))
            .is_some_and(|s| s.clients == 0 && s.tabs == 2)
    });
    assert!(
        td.scripts()
            .started()
            .iter()
            .all(|p| !td.scripts().terminated(*p))
    );
}

#[test]
fn a_fixed_size_session_is_letterboxed() {
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        policy: Some(SizePolicy::Fixed { cols: 30, rows: 8 }),
        ..TestOptions::default()
    })
    .expect("test daemon");
    let mut gui = Gui::open(&td, new_session("boxed"));
    gui.until("the fixed size arrives", |w| {
        w.session_size() == Some((30, 8))
    });
    let img = gui.frame();
    let lb = gui.window.session_letterbox();
    assert_eq!(lb.len(), 2, "right and bottom: {lb:?}");
    // The letterbox colour (background mixed 8 % towards the foreground)
    // differs from the background the panes clear to.
    let c = Config::default().colors;
    let mix = |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * 0.08).round() as u8;
    let want = [
        mix(c.background.r, c.foreground.r),
        mix(c.background.g, c.foreground.g),
        mix(c.background.b, c.foreground.b),
    ];
    let r = lb[0];
    let (x, y) = (r[0] + r[2] / 2, r[1] + r[3] / 2);
    let i = ((y * img.width + x) * 4) as usize;
    assert_eq!(
        &img.pixels[i..i + 3],
        &want,
        "letterbox pixel at ({x}, {y})"
    );
}

#[test]
fn the_window_says_when_the_session_ends_and_when_another_client_detaches_it() {
    let td = TestDaemon::scripted().expect("test daemon");
    let mut gui = Gui::open(&td, new_session("ending"));
    gui.until("attached", |w| w.session_size().is_some());
    eventually("a pane", || !td.scripts().started().is_empty());
    let p = td.scripts().started()[0];
    td.scripts().exit(p, 3);
    gui.until("the end is shown", |w| {
        w.banner().is_some_and(|b| b.contains("ended"))
    });
    let chip = gui.window.chrome_model().status[0].text.clone();
    assert!(chip.contains("ended"), "{chip}");

    let mut a = Gui::open(&td, new_session("shared"));
    a.until("attached", |w| w.session_size().is_some());
    // A second window attaching with detach-others is what `attach -d`
    // does; here a control client detaches every client of the session.
    let c = td.connect();
    c.send(crabitty_session_proto::msg::ControlMsg::DetachClients {
        target: crabitty_session_proto::msg::SessionTarget::Name("shared".into()),
        all_but_me: false,
    });
    a.until("detached by another client", |w| {
        w.banner()
            .is_some_and(|b| b.contains("Detached by another client"))
    });
}

#[test]
fn attaching_a_missing_session_is_shown_as_a_refusal() {
    let td = TestDaemon::scripted().expect("test daemon");
    let mut gui = Gui::open(
        &td,
        AttachTarget::Local {
            session: Some("nope".into()),
            new: false,
            launch: None,
        },
    );
    gui.until("the refusal is shown", |w| {
        w.banner().is_some_and(|b| b.starts_with("Disconnected"))
    });
}

/// Closing a session window asks whether or not something runs in it.
/// Broken, the window would let go of an idle session without a word, and
/// the person would not learn that it keeps running.
#[test]
fn closing_a_session_window_asks_whether_or_not_something_runs() {
    let td = TestDaemon::scripted().expect("test daemon");
    let mut gui = Gui::open(&td, new_session("quiet"));
    gui.host.close_dialog = true;
    gui.until("attached", |w| w.session_size().is_some());
    eventually("a pane", || !td.scripts().started().is_empty());
    let p = td.scripts().started()[0];
    let fact = |w: &TerminalWindow| {
        w.session_pane_facts(w.pane_ids()[0])
            .and_then(|f| f.program_running)
    };
    let cancel = |gui: &mut Gui| {
        let id = *gui.host.asked.last().expect("a question");
        gui.window.answer_close(
            &mut gui.host,
            id,
            CloseAnswer {
                choice: CloseChoice::Cancel,
                remember: false,
                name: None,
            },
        );
    };
    // The daemon cannot tell whether a program runs: the window asks.
    assert_eq!(fact(&gui.window), None);
    assert!(!gui.window.close_requested(&mut gui.host));
    assert_eq!(gui.host.asked.len(), 1);
    cancel(&mut gui);
    // A program starts with no change to the layout: the window learns
    // it and asks.
    td.scripts().set_program_running(p, Some(true));
    td.scripts().output(p, b"working\r\n");
    gui.until("the running program", |w| fact(w) == Some(true));
    assert!(!gui.window.close_requested(&mut gui.host));
    assert_eq!(gui.host.asked.len(), 2);
    cancel(&mut gui);
    // It ended: the window still asks; Detach lets go, and the session
    // and its program stay.
    td.scripts().set_program_running(p, Some(false));
    td.scripts().output(p, b"$ ");
    gui.until("the idle shell", |w| fact(w) == Some(false));
    assert!(!gui.window.close_requested(&mut gui.host));
    assert_eq!(gui.host.asked.len(), 3, "asked again");
    let id = *gui.host.asked.last().expect("a question");
    gui.window.answer_close(
        &mut gui.host,
        id,
        CloseAnswer {
            choice: CloseChoice::Detach,
            remember: false,
            name: None,
        },
    );
    let c = Connector::new(&Config::default()).with_endpoint(td.endpoint());
    eventually("the session lives on without clients", || {
        c.list(None)
            .ok()
            .and_then(|l| l.into_iter().find(|s| s.name == "quiet"))
            .is_some_and(|s| s.clients == 0)
    });
    assert!(!td.scripts().terminated(p));
}
