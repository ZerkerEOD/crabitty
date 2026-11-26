//! A program's request to type into a session pane, answered at a session
//! window (session-control 6.3) end to end against a `TestDaemon`: the
//! GUI's connector attaches over the daemon's private socket, a control
//! attachment asks to write, the window shows the prompt, and the
//! person's two clicks with their pause write exactly the bytes shown. A
//! window of a process without the prompt is never asked. Headless
//! (software renderer); never the user's runtime directory or daemon.

#![cfg(target_os = "linux")]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_config::Config;
use crabitty_core::render::{Image, Renderer, SoftBackend, SurfaceSize};
use crabitty_core::session::approval::{Allow, ApprovalModel, Control, Fit};
use crabitty_core::session::{AttachTarget, Role, SessionConnector, ViewMode};
use crabitty_core::{
    ClipboardKind, ClipboardToken, ExitStatus, Host, PointerShape, PromptId, Scale, TerminalWindow,
    Waker,
};
use crabitty_gui::Connector;
use crabitty_session_proto::command::Refusal;
use crabitty_session_proto::control::{Approval, Rights, SendMode};
use crabitty_session_proto::ids::PaneId;
use crabitty_session_proto::ids::SessionId;
use crabitty_session_proto::layout::LayoutDoc;
use crabitty_session_proto::msg::{ControlMsg, SessionTarget};
use crabitty_sessiond::actor::Ports;
use crabitty_sessiond::msg::{AccessRecord, LaunchFacts, Persist};
use crabitty_sessiond::testing::{TestConn, TestDaemon, TestOptions};
use crabitty_text::{FontConfig, FontSystem, Hinting};

const T: Duration = Duration::from_secs(20);

struct NoWake;

/// The access log: a write by a program is written only once its record
/// was taken.
#[derive(Default)]
struct Log(Mutex<Vec<AccessRecord>>);

impl Persist for Log {
    fn layout_changed(&self, _: SessionId, _: &LayoutDoc, _: &[LaunchFacts]) {}
    fn access(&self, r: AccessRecord) {
        self.0.lock().unwrap().push(r);
    }
}

impl Waker for NoWake {
    fn wake(&self) {}
}

#[derive(Default)]
struct TestHost {
    shown: Vec<ApprovalModel>,
    closed: u32,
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
    fn close(&mut self, _: Option<ExitStatus>) {}
    fn show_approval(&mut self, m: &ApprovalModel) -> bool {
        self.shown.push(m.clone());
        true
    }
    fn close_approval(&mut self) {
        self.closed += 1;
    }
}

struct Gui {
    window: TerminalWindow,
    host: TestHost,
    backend: SoftBackend,
}

impl Gui {
    /// A session window on `td`'s socket for the new session `name`.
    fn open(td: &TestDaemon, name: &str) -> Self {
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
        let waker: Arc<dyn Waker> = Arc::new(NoWake);
        let pane = TerminalWindow::session_placeholder(&config, "", waker.clone());
        let renderer = Renderer::new(
            fonts,
            crabitty_core::apply::render_options(&config),
            surface,
        );
        let connector = Connector::new(&config).with_endpoint(td.endpoint());
        let link = connector
            .attach(
                AttachTarget::Local {
                    session: Some(name.into()),
                    new: true,
                    launch: None,
                },
                Role::ReadWrite,
                ViewMode::Follow,
                waker,
            )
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

    fn frame(&mut self) {
        self.window.on_wake(&mut self.host, Instant::now());
        let mut img = Image::new(1, 1);
        self.window
            .render(&mut self.backend, &mut img, Instant::now())
            .expect("soft backend draws");
    }

    fn until(&mut self, what: &str, f: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + T;
        loop {
            self.frame();
            if f(self) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{what}: banner {:?}",
                self.window.banner()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

fn eventually(what: &str, f: impl Fn() -> bool) {
    let deadline = Instant::now() + T;
    while !f() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A control attachment on session `name` that holds `write_ask`.
fn control(td: &TestDaemon, name: &str) -> TestConn {
    let c = td.connect();
    c.send(ControlMsg::ControlOpen {
        session: SessionTarget::Name(name.into()),
        token: None,
        want: Rights::ALL,
        label: "a helper".into(),
    });
    match c.expect("the open's answer", |m| {
        matches!(
            m,
            ControlMsg::ControlOpened { .. } | ControlMsg::Error { .. }
        )
    }) {
        ControlMsg::ControlOpened { rights, .. } => {
            assert!(rights.has(Rights::WRITE_ASK) && !rights.has(Rights::WRITE));
        }
        other => panic!("{other:?}"),
    }
    c
}

fn send(c: &TestConn, call: u32, pane: PaneId, bytes: &[u8]) {
    c.send(ControlMsg::PaneSend {
        call,
        pane,
        mode: SendMode::Raw,
        bytes: bytes.to_vec(),
    });
}

fn answered(c: &TestConn, call: u32) -> ControlMsg {
    c.expect("the write's answer", |m| {
        matches!(
            m,
            ControlMsg::PaneSent { call: n, .. } | ControlMsg::CallError { call: n, .. } if *n == call
        )
    })
}

#[test]
fn a_session_window_is_asked_and_its_two_clicks_write_the_bytes() {
    let log = Arc::new(Log::default());
    let persist: Arc<dyn Persist> = log.clone();
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        ports: Ports {
            persist: Some(persist),
            ..Ports::default()
        },
        ..TestOptions::default()
    })
    .expect("test daemon");

    // A process whose shell has no prompt: its window never offers the
    // control calls, so it is never asked.
    crabitty_gui::connector::set_approval_prompt(false);
    let mut plain = Gui::open(&td, "plain");
    plain.until("the layout arrives", |g| g.window.session_size().is_some());
    eventually("the daemon started a pane", || {
        !td.scripts().started().is_empty()
    });
    let first = td.scripts().started()[0];
    let c = control(&td, "plain");
    send(&c, 1, first, b"ls\r");
    match answered(&c, 1) {
        ControlMsg::CallError { name, .. } => assert_eq!(name, Refusal::NoApprover),
        other => panic!("{other:?}"),
    }
    plain.frame();
    assert!(plain.host.shown.is_empty());
    assert!(td.scripts().written(first).is_empty());

    // The GTK shell's process: its window offers them and is asked.
    crabitty_gui::connector::set_approval_prompt(true);
    let mut gui = Gui::open(&td, "work");
    gui.until("the layout arrives", |g| g.window.session_size().is_some());
    eventually("the daemon started the second pane", || {
        td.scripts().started().len() == 2
    });
    let pane = td.scripts().started()[1];
    let c = control(&td, "work");
    send(&c, 2, pane, b"make test\r");
    gui.until("the prompt shows", |g| g.window.approval().is_some());
    let m = gui.host.shown.last().expect("drawn").clone();
    assert!(m.who.contains("a helper"));
    assert!(m.what.contains(&format!("pane {}", pane.0)));
    assert_eq!(m.text, "make test\\r");
    let id = m.id;
    // The shell's view shows the whole text; then the two clicks with
    // their pause.
    let t = Instant::now();
    gui.window.approval_view(&mut gui.host, id, Fit::Whole, t);
    let t = t + Duration::from_millis(600);
    gui.window
        .approval_click(&mut gui.host, id, Control::Choose(Allow::Once), t);
    assert!(td.scripts().written(pane).is_empty());
    gui.window.approval_click(
        &mut gui.host,
        id,
        Control::Confirm,
        t + Duration::from_millis(500),
    );
    assert!(gui.window.approval().is_none());
    match answered(&c, 2) {
        ControlMsg::PaneSent { approval, .. } => assert_eq!(approval, Approval::Once),
        other => panic!("{other:?}"),
    }
    eventually("exactly the bytes shown are written", || {
        td.scripts().written(pane) == b"make test\r"
    });
    assert_eq!(gui.host.closed, 1);
    assert!(
        !log.0.lock().unwrap().is_empty(),
        "the write is on the record"
    );

    // A second request, denied by closing the window: nothing is written.
    send(&c, 3, pane, b"rm -rf ~\r");
    gui.until("the second prompt shows", |g| g.window.approval().is_some());
    assert!(gui.window.close_requested(&mut gui.host));
    match answered(&c, 3) {
        ControlMsg::CallError { name, .. } => assert_eq!(name, Refusal::Denied),
        other => panic!("{other:?}"),
    }
    assert_eq!(td.scripts().written(pane), b"make test\r");
}
