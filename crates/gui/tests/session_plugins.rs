//! GUI plugins on a session window's panes, end to end against a
//! `TestDaemon` (`docs/specs/remote-sessions.md` 6.12, 10.1, 16; the join
//! of WP-GUIB and WP-GUIC): the window's panes are the real
//! `session_client` mirrors, and a plugin reaches them through the
//! process's pane registry and plugin bridge exactly as the GUI's plugin
//! host does. A plugin reads rows, subscribes to output, writes input
//! (refused on a read-only attachment), records across a resize, and opens
//! a daemon plugin's channel through the link, exchanges a message and
//! closes it. The daemon's plugin side is a scripted plugin port.
//! Headless (software renderer); never the user's runtime directory.

#![cfg(target_os = "linux")]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crabitty_config::{ActionRef, Config};
use crabitty_core::layout::PaneId;
use crabitty_core::plugins::{
    BoundedOutput, BridgeError, BridgeStart, ChannelEnd, ChannelOpen, Contributions, CoreEvent,
    Invocation, PaneAccess, PluginBridge, PluginRequest, RecordSink, RemoteRequest, UiEvent,
};
use crabitty_core::render::{Image, Renderer, SoftBackend, SurfaceSize};
use crabitty_core::session::{AttachTarget, Role, SessionConnector, ViewMode};
use crabitty_core::{
    ClipboardKind, ClipboardToken, ExitStatus, Host, PointerShape, PromptId, Scale, TerminalWindow,
    Waker,
};
use crabitty_gui::Connector;
use crabitty_session_proto::msg::PluginMsg as WirePluginMsg;
use crabitty_sessiond::actor::Ports;
use crabitty_sessiond::msg::{ActorMsg, ChannelMsg, HookCall, HookReplyTx, PluginMsg, PluginsPort};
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
struct TestHost;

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
}

// ------------------------------------------------- the daemon's plugin

/// The daemon's plugin side: accepts every channel, echoes each message
/// with an `echo:` prefix, and records what reached it.
#[derive(Default)]
struct DaemonPlugin {
    actor: OnceLock<crabitty_sessiond::actor::ActorHandle>,
    seen: Mutex<Vec<String>>,
}

impl DaemonPlugin {
    fn to_client(&self, conn: crabitty_sessiond::msg::ConnId, msg: WirePluginMsg) {
        if let Some(a) = self.actor.get() {
            a.post(ActorMsg::Plugin(PluginMsg::ToClient { conn, msg }));
        }
    }
    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

impl PluginsPort for DaemonPlugin {
    fn hook(&self, _: HookCall, _: HookReplyTx) {}
    fn channel(&self, m: ChannelMsg) {
        match m {
            ChannelMsg::Open {
                conn,
                chan,
                plugin,
                name,
                ..
            } => {
                self.seen
                    .lock()
                    .unwrap()
                    .push(format!("open {plugin}/{name}"));
                self.to_client(conn, WirePluginMsg::ChannelOpened { chan });
            }
            ChannelMsg::Data { conn, chan, bytes } => {
                self.seen
                    .lock()
                    .unwrap()
                    .push(format!("data {}", String::from_utf8_lossy(&bytes)));
                let mut echo = b"echo:".to_vec();
                echo.extend_from_slice(&bytes);
                self.to_client(conn, WirePluginMsg::ChannelData { chan, bytes: echo });
            }
            ChannelMsg::Close { .. } => self.seen.lock().unwrap().push("close".into()),
        }
    }
    fn bus_events(&self, _: &[crabitty_notify::Event]) {}
}

// ------------------------------------------------- the GUI's plugin host

/// What the GUI's plugin host would do, scripted: requests the test
/// queues go to the window; what the window tells the host is recorded.
#[derive(Default)]
struct Script {
    requests: Vec<PluginRequest>,
    remote: Vec<RemoteRequest>,
    opened: Vec<ChannelOpen>,
    data: Vec<(u64, Vec<u8>)>,
    closed: Vec<u64>,
}

#[derive(Clone, Default)]
struct FakeHost(Arc<Mutex<Script>>);

impl FakeHost {
    fn with<R>(&self, f: impl FnOnce(&mut Script) -> R) -> R {
        f(&mut self.0.lock().unwrap())
    }
}

impl PluginBridge for FakeHost {
    fn start(&mut self, _: BridgeStart) -> Result<(), BridgeError> {
        Ok(())
    }
    fn contributions(&self) -> Arc<Contributions> {
        Arc::new(Contributions::default())
    }
    fn run_action(
        &mut self,
        _: &ActionRef,
        _: Invocation,
    ) -> Result<(), crabitty_core::action::ActionError> {
        Ok(())
    }
    fn ui_event(&mut self, _: &str, _: UiEvent) {}
    fn core_event(&mut self, _: CoreEvent) {}
    fn set_enabled(&mut self, _: &str, _: bool) {}
    fn take_requests(&mut self) -> Vec<PluginRequest> {
        self.with(|s| std::mem::take(&mut s.requests))
    }
    fn shutdown(&mut self) {}
    fn channel_open(&mut self, open: ChannelOpen) -> Result<(), String> {
        self.with(|s| s.opened.push(open));
        Ok(())
    }
    fn channel_data(&mut self, chan: u64, bytes: Vec<u8>) {
        self.with(|s| s.data.push((chan, bytes)));
    }
    fn channel_close(&mut self, chan: u64) {
        self.with(|s| s.closed.push(chan));
    }
    fn take_remote_requests(&mut self) -> Vec<RemoteRequest> {
        self.with(|s| std::mem::take(&mut s.remote))
    }
}

/// A recording sink: bytes and resizes in arrival order.
#[derive(Default)]
struct Rec(Mutex<Vec<String>>);

impl RecordSink for Rec {
    fn bytes(&self, _: PaneId, _: u64, data: &[u8]) {
        self.0
            .lock()
            .unwrap()
            .push(format!("bytes {}", String::from_utf8_lossy(data)));
    }
    fn resized(&self, _: PaneId, rows: u16, cols: u16) {
        self.0
            .lock()
            .unwrap()
            .push(format!("resized {cols}x{rows}"));
    }
}

// ------------------------------------------------------------ fixture

struct Gui {
    window: TerminalWindow,
    host: TestHost,
    backend: SoftBackend,
    plugins: FakeHost,
}

impl Gui {
    fn open(td: &TestDaemon, name: &str, role: Role) -> Self {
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
        let target = AttachTarget::Local {
            session: Some(name.into()),
            new: role == Role::ReadWrite,
            launch: None,
        };
        let link = connector
            .attach(target, role, ViewMode::Follow, waker)
            .expect("attach starts");
        let mut window = TerminalWindow::new(config, pane, renderer);
        window.disable_discovery();
        let plugins = FakeHost::default();
        window
            .process_state()
            .set_plugin_bridge(Box::new(plugins.clone()));
        let mut host = TestHost;
        window.attach_session(&mut host, link);
        Self {
            window,
            host,
            backend: SoftBackend::new(),
            plugins,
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

    fn until(&mut self, what: &str, f: impl Fn(&mut Self) -> bool) {
        let deadline = Instant::now() + T;
        loop {
            self.frame();
            if f(self) {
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

    fn panes(&self) -> Arc<crabitty_core::pane_access::PaneRegistry> {
        self.window.process_state().plugin_panes()
    }
}

fn eventually(what: &str, f: impl Fn() -> bool) {
    let deadline = Instant::now() + T;
    while !f() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn daemon() -> (TestDaemon, Arc<DaemonPlugin>) {
    let plugin = Arc::new(DaemonPlugin::default());
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        ports: Ports {
            plugins: Some(plugin.clone()),
            ..Ports::default()
        },
        ..TestOptions::default()
    })
    .expect("test daemon");
    let _ = plugin.actor.set(td.handle().clone());
    (td, plugin)
}

// -------------------------------------------------------------- tests

#[test]
fn a_plugin_reads_subscribes_writes_and_records_a_session_pane() {
    let (td, _) = daemon();
    let mut gui = Gui::open(&td, "plugged", Role::ReadWrite);
    gui.until("attached", |g| g.window.session_size().is_some());
    eventually("a pane", || !td.scripts().started().is_empty());
    let first = td.scripts().started()[0];
    // Plugins list the session with the daemon's pane (not the window's
    // first placeholder, which the layout replaces).
    gui.until("plugins see the session", |g| {
        let focused = g.window.focused_pane();
        g.panes()
            .sessions()
            .first()
            .is_some_and(|s| s.name == "plugged" && s.panes.contains(&focused))
            && g.window.session_pane_facts(focused).is_some()
    });
    let pane = gui.window.focused_pane();
    assert!(gui.panes().is_session_pane(pane));
    assert!(gui.panes().writable(pane));

    // Output subscription and recording before the output.
    let out = Arc::new(BoundedOutput::new());
    assert!(gui.panes().subscribe_output(pane, Some(out.clone())));
    let rec = Arc::new(Rec::default());
    assert!(gui.panes().record_output(pane, Some(rec.clone())));
    td.scripts().output(first, b"one plugin line\r\n");
    let deadline = Instant::now() + T;
    loop {
        gui.frame();
        let rows = gui.panes().read_rows(pane, 0, 200, 1 << 16);
        if rows
            .as_ref()
            .is_ok_and(|rows| rows.iter().any(|r| r.contains("one plugin line")))
        {
            break;
        }
        let shown: Vec<String> = {
            let t = gui.window.pane().lock();
            (0..t.size().rows)
                .filter_map(|r| t.grid().active_row(r).map(|row| row.text()))
                .filter(|r| !r.trim().is_empty())
                .collect()
        };
        assert!(
            Instant::now() < deadline,
            "DIAG plugin rows {rows:?}; window shows {shown:?}; focused {:?} pane {pane:?}",
            gui.window.focused_pane()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    eventually("the subscriber got the line", || {
        let (lines, _) = out.drain(16);
        lines
            .iter()
            .any(|(p, l)| *p == pane && l.contains("one plugin line"))
    });
    eventually("the recording got the bytes", || {
        rec.0
            .lock()
            .unwrap()
            .iter()
            .any(|e| e.contains("one plugin line"))
    });

    // A plugin types into the pane: it reaches the daemon's pane.
    gui.plugins.with(|s| {
        s.requests.push(PluginRequest::SendText {
            plugin: "dev.example.p".into(),
            pane,
            text: "plugin-typed".into(),
            paste: false,
            reply: None,
        });
    });
    gui.until("the write went out", |_| {
        String::from_utf8_lossy(&td.scripts().written(first)).contains("plugin-typed")
    });
    assert_eq!(gui.window.plugin_writes_refused(), 0);

    // A split halves the pane: the recording reports the new size in
    // order with the next output.
    // (The size before the split is taken before it runs: the daemon's
    // resize may land before the split's layout reaches the window.)
    let before = td.scripts().sizes(first).last().copied();
    gui.run("split_right");
    gui.until("the split arrives", |g| {
        g.window.tab_panes(g.window.active_tab()).len() == 2
    });
    eventually("the daemon resized the pane", || {
        let now = td.scripts().sizes(first).last().copied();
        now.is_some() && now != before
    });
    td.scripts().output(first, b"after the split\r\n");
    eventually("the recording saw the resize, then the bytes", || {
        let ev = rec.0.lock().unwrap().clone();
        let r = ev.iter().rposition(|e| e.starts_with("resized"));
        let b = ev.iter().rposition(|e| e.contains("after the split"));
        matches!((r, b), (Some(r), Some(b)) if r < b)
    });
    let ev = rec.0.lock().unwrap().clone();
    let (cols, rows) = *td.scripts().sizes(first).last().unwrap();
    assert!(
        ev.iter().any(|e| *e == format!("resized {cols}x{rows}")),
        "{ev:?} (pane now {cols}x{rows})"
    );
    assert!(gui.panes().record_output(pane, None));
}

#[test]
fn a_read_only_attachment_refuses_plugin_input() {
    let (td, _) = daemon();
    // The session exists first (a read-write window made it).
    let mut owner = Gui::open(&td, "watched", Role::ReadWrite);
    owner.until("attached", |g| g.window.session_size().is_some());
    eventually("a pane", || !td.scripts().started().is_empty());
    let first = td.scripts().started()[0];
    let mut gui = Gui::open(&td, "watched", Role::ReadOnly);
    gui.until("attached read-only, the daemon's pane listed", |g| {
        let focused = g.window.focused_pane();
        g.window.plugin_session().is_some_and(|s| s.read_only)
            && g.panes()
                .sessions()
                .first()
                .is_some_and(|s| s.panes.contains(&focused))
            && g.window.session_pane_facts(focused).is_some()
    });
    let pane = gui.window.focused_pane();
    assert!(gui.panes().is_session_pane(pane));
    // The host learns before it asks the core (`pty.write` answers
    // `denied` to the plugin), and the window refuses what gets through.
    assert!(!gui.panes().writable(pane));
    gui.plugins.with(|s| {
        s.requests.push(PluginRequest::SendText {
            plugin: "dev.example.p".into(),
            pane,
            text: "must-not-arrive".into(),
            paste: false,
            reply: None,
        });
    });
    gui.until("the write is refused", |g| {
        g.window.plugin_writes_refused() == 1
    });
    std::thread::sleep(Duration::from_millis(200));
    owner.frame();
    assert!(
        !String::from_utf8_lossy(&td.scripts().written(first)).contains("must-not-arrive"),
        "a read-only attachment's plugin input reached the pane"
    );
    // Reading still works.
    td.scripts().output(first, b"visible to readers\r\n");
    let deadline = Instant::now() + T;
    loop {
        owner.frame();
        gui.frame();
        let rows = gui.panes().read_rows(pane, 0, 200, 1 << 16);
        if rows
            .as_ref()
            .is_ok_and(|rows| rows.iter().any(|r| r.contains("visible to readers")))
        {
            break;
        }
        let shown: Vec<String> = {
            let t = gui.window.pane().lock();
            (0..t.size().rows)
                .filter_map(|r| t.grid().active_row(r).map(|row| row.text()))
                .filter(|r| !r.trim().is_empty())
                .collect()
        };
        assert!(
            Instant::now() < deadline,
            "the reader sees output: plugin rows {:?}; window shows {shown:?}; focused {:?} pane {pane:?}",
            rows.map(|r| r.into_iter().filter(|l| !l.is_empty()).collect::<Vec<_>>()),
            gui.window.focused_pane()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_gui_plugin_opens_a_daemon_plugins_channel_and_closes_it() {
    let (td, daemon_plugin) = daemon();
    let mut gui = Gui::open(&td, "chan", Role::ReadWrite);
    gui.until("attached and listed", |g| {
        g.window.session_size().is_some() && !g.panes().sessions().is_empty()
    });
    let session = gui.panes().sessions()[0].id;
    gui.plugins.with(|s| {
        s.remote.push(RemoteRequest::OpenRemoteChannel {
            chan: 77,
            opener: "dev.example.gui".into(),
            session,
            plugin: "dev.example.daemon".into(),
            name: "agents".into(),
        });
    });
    gui.until("the GUI plugin's channel opened", |g| {
        g.plugins.with(|s| s.opened.iter().any(|o| o.chan == 77))
    });
    let open = gui.plugins.with(|s| s.opened[0].clone());
    assert_eq!(
        (open.plugin.as_str(), open.name.as_str(), open.read_only),
        ("dev.example.daemon", "agents", false)
    );
    assert_eq!(
        daemon_plugin.seen(),
        vec!["open dev.example.daemon/agents".to_owned()]
    );
    // A message there and the daemon plugin's answer back.
    gui.plugins.with(|s| {
        s.remote.push(RemoteRequest::ChannelData {
            chan: 77,
            bytes: b"ping".to_vec(),
        });
    });
    gui.until("the answer arrived", |g| {
        g.plugins
            .with(|s| s.data.iter().any(|(c, b)| *c == 77 && b == b"echo:ping"))
    });
    // An oversized message never leaves the window (spec 6.12: 64 KiB).
    gui.plugins.with(|s| {
        s.remote.push(RemoteRequest::ChannelData {
            chan: 77,
            bytes: vec![b'x'; 64 * 1024 + 1],
        });
    });
    gui.frame();
    // The GUI plugin closes it: the daemon's plugin is told.
    gui.plugins.with(|s| {
        s.remote.push(RemoteRequest::ChannelClosed {
            chan: 77,
            reason: ChannelEnd::Normal,
        });
    });
    gui.until("the daemon plugin saw the close", |_| {
        daemon_plugin.seen().iter().any(|e| e == "close")
    });
    let seen = daemon_plugin.seen();
    assert_eq!(
        seen.iter().filter(|e| e.starts_with("data")).count(),
        1,
        "the oversized message was dropped: {seen:?}"
    );
}

#[test]
fn a_channel_refused_by_the_daemon_tells_the_gui_plugin() {
    // No plugin port: the daemon refuses every channel.
    let td = TestDaemon::scripted().expect("test daemon");
    let mut gui = Gui::open(&td, "nochan", Role::ReadWrite);
    gui.until("attached and listed", |g| {
        g.window.session_size().is_some() && !g.panes().sessions().is_empty()
    });
    let session = gui.panes().sessions()[0].id;
    gui.plugins.with(|s| {
        s.remote.push(RemoteRequest::OpenRemoteChannel {
            chan: 5,
            opener: "dev.example.gui".into(),
            session,
            plugin: "dev.example.daemon".into(),
            name: "agents".into(),
        });
    });
    gui.until("the host is told it closed", |g| {
        g.plugins.with(|s| s.closed.contains(&5))
    });
    assert!(gui.plugins.with(|s| s.opened.is_empty()));
}
