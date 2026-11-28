//! Channels to a host without an attached session
//! (`channels3.open-host`), end to end against a `TestDaemon`: a window
//! that shows no session takes the plugin host's request, the GUI's real
//! connector opens the daemon plugin's channel on a connection of its own
//! (one per host, closed with its last channel), messages go both ways,
//! and every failure reaches the plugin host as a sentence for the
//! plugin's log. The GUI's plugin host and the daemon's plugin are
//! scripted. Headless (software renderer); never the user's runtime
//! directory.

#![cfg(target_os = "linux")]

use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crabitty_config::{ActionRef, Config};
use crabitty_core::plugins::{
    BridgeError, BridgeStart, ChannelEnd, ChannelOpen, Contributions, CoreEvent, Invocation,
    PluginBridge, PluginRequest, RemoteRequest, UiEvent,
};
use crabitty_core::render::{Renderer, SurfaceSize};
use crabitty_core::session::SessionConnector;
use crabitty_core::{
    ClipboardKind, ClipboardToken, ExitStatus, Host, PointerShape, PromptId, Scale, TerminalWindow,
    Waker,
};
use crabitty_gui::Connector;
use crabitty_session_proto::msg::PluginMsg as WirePluginMsg;
use crabitty_sessiond::actor::Ports;
use crabitty_sessiond::msg::{
    ActorMsg, ChannelMsg, ConnId, HookCall, HookReplyTx, PluginMsg, PluginsPort,
};
use crabitty_sessiond::testing::{TestDaemon, TestOptions};
use crabitty_text::{FontConfig, FontSystem, Hinting};

const T: Duration = Duration::from_secs(20);

/// Counts wakes of the window (and so of everything the process's
/// plugin routing wakes: channel updates, `ssh`'s questions).
#[derive(Default)]
struct CountWaker(std::sync::atomic::AtomicU64);

impl Waker for CountWaker {
    fn wake(&self) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

impl CountWaker {
    fn count(&self) -> u64 {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// A stand-in for `ssh` (no test reaches a real host): it writes its
/// arguments to `args` beside it and fails as `ssh` does. For the alias
/// `bare1` as a shell that has no such program (exit 127), for any other
/// as refused authentication (exit 255), which is also what a cancelled
/// password question gives.
fn stand_in_ssh(dir: &std::path::Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let p = dir.join("ssh");
    std::fs::write(
        &p,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\ncase \" $* \" in\n  *' bare1 '*) echo 'sh: 1: program: not found' >&2; exit 127;;\nesac\necho 'user@prox1: Permission denied (publickey,password).' >&2\nexit 255\n",
            dir.join("args").display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
    p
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

/// The daemon's plugin side: accepts channel `audit` of
/// `dev.example.daemon`, refuses anything else with the host's sentence,
/// echoes each message with an `echo:` prefix, and records what reached
/// it with the connection it came on.
#[derive(Default)]
struct DaemonPlugin {
    actor: OnceLock<crabitty_sessiond::actor::ActorHandle>,
    seen: Mutex<Vec<(ConnId, String)>>,
}

impl DaemonPlugin {
    fn to_client(&self, conn: ConnId, msg: WirePluginMsg) {
        if let Some(a) = self.actor.get() {
            a.post(ActorMsg::Plugin(PluginMsg::ToClient { conn, msg }));
        }
    }
    fn seen(&self) -> Vec<(ConnId, String)> {
        self.seen.lock().unwrap().clone()
    }
    fn saw(&self, what: &str) -> bool {
        self.seen().iter().any(|(_, s)| s == what)
    }
    fn record(&self, conn: ConnId, what: String) {
        self.seen.lock().unwrap().push((conn, what));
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
                self.record(conn, format!("open {plugin}/{name}"));
                if plugin == "dev.example.daemon" && name == "audit" {
                    self.to_client(conn, WirePluginMsg::ChannelOpened { chan });
                } else {
                    self.to_client(
                        conn,
                        WirePluginMsg::ChannelRefused {
                            chan,
                            message: "the plugin serves no such channel".into(),
                        },
                    );
                }
            }
            ChannelMsg::Data { conn, chan, bytes } => {
                self.record(conn, format!("data {}", String::from_utf8_lossy(&bytes)));
                let mut echo = b"echo:".to_vec();
                echo.extend_from_slice(&bytes);
                self.to_client(conn, WirePluginMsg::ChannelData { chan, bytes: echo });
            }
            ChannelMsg::Close { conn, .. } => self.record(conn, "close".into()),
        }
    }
    fn bus_events(&self, _: &[crabitty_notify::Event]) {}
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

// ------------------------------------------------- the GUI's plugin host

/// What the GUI's plugin host would do, scripted: remote requests the
/// test queues go to the window; what the window tells the host is
/// recorded.
#[derive(Default)]
struct Script {
    remote: Vec<RemoteRequest>,
    opened: Vec<ChannelOpen>,
    data: Vec<(u64, Vec<u8>)>,
    /// Ends: channel, reason, the sentence for the plugin's log.
    ended: Vec<(u64, ChannelEnd, Option<String>)>,
}

#[derive(Clone, Default)]
struct FakeHost(Arc<Mutex<Script>>);

impl FakeHost {
    fn with<R>(&self, f: impl FnOnce(&mut Script) -> R) -> R {
        f(&mut self.0.lock().unwrap())
    }
    fn ended(&self, chan: u64) -> Option<(ChannelEnd, Option<String>)> {
        self.with(|s| {
            s.ended
                .iter()
                .find(|e| e.0 == chan)
                .map(|e| (e.1, e.2.clone()))
        })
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
        Vec::new()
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
        self.with(|s| s.ended.push((chan, ChannelEnd::Normal, None)));
    }
    fn channel_ended(&mut self, chan: u64, reason: ChannelEnd) {
        self.with(|s| s.ended.push((chan, reason, None)));
    }
    fn channel_failed(&mut self, chan: u64, reason: ChannelEnd, why: &str) {
        self.with(|s| s.ended.push((chan, reason, Some(why.to_owned()))));
    }
    fn take_remote_requests(&mut self) -> Vec<RemoteRequest> {
        self.with(|s| std::mem::take(&mut s.remote))
    }
}

// ------------------------------------------------------------ fixture

/// A window that shows no session, with the scripted plugin host and its
/// own connector to `endpoint`.
struct Gui {
    window: TerminalWindow,
    host: TestHost,
    plugins: FakeHost,
    connector: Arc<Connector>,
    waker: Arc<CountWaker>,
    /// The stand-in `ssh`'s folder (its `args`).
    ssh_dir: std::path::PathBuf,
}

impl Gui {
    fn open(endpoint: crabitty_session_transport::Endpoint) -> Self {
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
        let waker = Arc::new(CountWaker::default());
        let pane = TerminalWindow::session_placeholder(&config, "", waker.clone());
        let renderer = Renderer::new(
            fonts,
            crabitty_core::apply::render_options(&config),
            surface,
        );
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let ssh_dir = empty_folder(&format!(
            "ssh{}",
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let connector = Arc::new(
            Connector::new(&config)
                .with_endpoint(endpoint)
                .with_ssh_program(stand_in_ssh(&ssh_dir)),
        );
        let mut window = TerminalWindow::new(config, pane, renderer);
        window.disable_discovery();
        let plugins = FakeHost::default();
        window
            .process_state()
            .set_plugin_bridge(Box::new(plugins.clone()));
        window
            .process_state()
            .set_host_channel_connector(connector.clone());
        Self {
            window,
            host: TestHost,
            plugins,
            connector,
            waker,
            ssh_dir,
        }
    }

    fn until(&mut self, what: &str, f: impl Fn(&mut Self) -> bool) {
        let deadline = Instant::now() + T;
        loop {
            self.window.on_wake(&mut self.host, Instant::now());
            if f(self) {
                return;
            }
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn remote(&self, r: RemoteRequest) {
        self.plugins.with(|s| s.remote.push(r));
    }

    fn open_host(&self, chan: u64, host: Option<&str>, plugin: &str, name: &str) {
        self.remote(RemoteRequest::OpenHostChannel {
            chan,
            opener: "dev.example.gui".into(),
            host: host.map(str::to_owned),
            plugin: plugin.into(),
            name: name.into(),
        });
    }

    fn send(&self, chan: u64, bytes: &[u8]) {
        self.remote(RemoteRequest::ChannelData {
            chan,
            bytes: bytes.to_vec(),
        });
    }

    fn close(&self, chan: u64) {
        self.remote(RemoteRequest::ChannelClosed {
            chan,
            reason: ChannelEnd::Normal,
        });
    }

    fn got(&self, chan: u64, bytes: &[u8]) -> bool {
        self.plugins
            .with(|s| s.data.iter().any(|(c, b)| *c == chan && b == bytes))
    }
}

fn eventually(what: &str, f: impl Fn() -> bool) {
    let deadline = Instant::now() + T;
    while !f() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A private, empty folder (0700) with a private `app` folder in it (the
/// transport checks both) for an endpoint no daemon serves.
fn empty_folder(tag: &str) -> std::path::PathBuf {
    use std::os::unix::fs::DirBuilderExt as _;
    let p = std::env::temp_dir().join(format!("hostch-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::DirBuilder::new().mode(0o700).create(&p).unwrap();
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(p.join("app"))
        .unwrap();
    p
}

// -------------------------------------------------------------- tests

#[test]
fn open_host_reaches_the_local_daemon_without_a_session() {
    let (td, daemon_plugin) = daemon();
    let mut gui = Gui::open(td.endpoint());
    gui.open_host(41, None, "dev.example.daemon", "audit");
    gui.until("the plugin's channel opened", |g| {
        g.plugins.with(|s| s.opened.iter().any(|o| o.chan == 41))
    });
    let open = gui.plugins.with(|s| s.opened[0].clone());
    assert_eq!(
        (
            open.plugin.as_str(),
            open.name.as_str(),
            open.read_only,
            open.admin
        ),
        ("dev.example.daemon", "audit", false, true)
    );
    assert!(daemon_plugin.saw("open dev.example.daemon/audit"));
    // A message there and the daemon plugin's answer back.
    gui.send(41, b"ping");
    gui.until("the answer arrived", |g| g.got(41, b"echo:ping"));
    // An oversized message never leaves the window (64 KiB).
    gui.send(41, &vec![b'x'; 64 * 1024 + 1]);
    gui.send(41, b"after");
    gui.until("the next answer arrived", |g| g.got(41, b"echo:after"));
    let datas = daemon_plugin
        .seen()
        .iter()
        .filter(|(_, s)| s.starts_with("data"))
        .count();
    assert_eq!(datas, 2, "the oversized message was dropped");
    // The window shows no session, and none was made for the channel.
    assert!(gui.window.session_info().is_none());
    assert!(
        gui.connector.list(None).unwrap().is_empty(),
        "a session exists"
    );
    // The plugin closes it: the daemon's plugin is told; the plugin hears
    // nothing more of it.
    gui.close(41);
    gui.until("the daemon plugin saw the close", |_| {
        daemon_plugin.saw("close")
    });
    assert!(gui.plugins.ended(41).is_none());
    // A channel the daemon refuses: the plugin's log gets its reason.
    gui.open_host(42, None, "dev.example.daemon", "nope");
    gui.until("the refusal arrived", |g| g.plugins.ended(42).is_some());
    let (end, why) = gui.plugins.ended(42).unwrap();
    assert_eq!(end, ChannelEnd::Refused);
    assert_eq!(
        why.as_deref(),
        Some(
            "The background session service did not accept the connection: the plugin serves no such channel."
        )
    );
}

#[test]
fn open_host_without_a_running_daemon_says_so_and_starts_none() {
    let dir = empty_folder("nodaemon");
    let socket = dir.join("app").join("sessiond.sock");
    let mut gui = Gui::open(crabitty_session_transport::Endpoint {
        path: socket.clone(),
    });
    gui.open_host(7, None, "dev.example.daemon", "audit");
    gui.until("the plugin is told", |g| g.plugins.ended(7).is_some());
    let (end, why) = gui.plugins.ended(7).unwrap();
    assert_eq!(end, ChannelEnd::Refused);
    assert_eq!(
        why.as_deref(),
        Some("The background session service is not running.")
    );
    assert!(gui.plugins.with(|s| s.opened.is_empty()));
    assert!(!socket.exists(), "a daemon was started");
    eventually("the connection's thread left", || {
        gui.connector.host_connections() == 0
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn open_host_refuses_a_bad_alias() {
    let dir = empty_folder("alias");
    let mut gui = Gui::open(crabitty_session_transport::Endpoint {
        path: dir.join("app").join("sessiond.sock"),
    });
    gui.open_host(1, Some("-oProxyCommand=sh"), "dev.example.daemon", "audit");
    gui.open_host(2, Some("bad\nalias"), "dev.example.daemon", "audit");
    gui.until("both refused", |g| {
        g.plugins.ended(1).is_some() && g.plugins.ended(2).is_some()
    });
    for chan in [1, 2] {
        let (end, why) = gui.plugins.ended(chan).unwrap();
        assert_eq!(end, ChannelEnd::Refused);
        let why = why.unwrap();
        assert_eq!(why, "This is not an SSH alias.");
    }
    // Nothing ran: no connection, no `ssh`.
    assert_eq!(gui.connector.host_connections(), 0);
    assert!(!gui.ssh_dir.join("args").exists(), "ssh ran");
    assert_eq!(gui.window.process_state().host_channels(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_connection_closes_with_its_last_channel() {
    let (td, daemon_plugin) = daemon();
    let mut gui = Gui::open(td.endpoint());
    gui.open_host(10, None, "dev.example.daemon", "audit");
    gui.open_host(11, None, "dev.example.daemon", "audit");
    gui.until("both opened", |g| g.plugins.with(|s| s.opened.len() == 2));
    // One connection carries both.
    let opens: Vec<ConnId> = daemon_plugin
        .seen()
        .iter()
        .filter(|(_, s)| s.starts_with("open"))
        .map(|(c, _)| *c)
        .collect();
    assert_eq!(opens.len(), 2);
    assert_eq!(opens[0], opens[1], "one connection per host");
    assert_eq!(gui.connector.host_connections(), 1);
    // The first closes: the other still works on the same connection.
    gui.close(10);
    gui.until("the first closed", |_| daemon_plugin.saw("close"));
    gui.send(11, b"still");
    gui.until("the second still answers", |g| g.got(11, b"echo:still"));
    assert_eq!(gui.connector.host_connections(), 1);
    // The last closes: the connection goes.
    gui.close(11);
    gui.until("the connection closed", |g| {
        g.connector.host_connections() == 0
    });
    assert_eq!(gui.window.process_state().host_channels(), 0);
    // A new channel gets a new connection.
    gui.open_host(12, None, "dev.example.daemon", "audit");
    gui.until("the third opened", |g| {
        g.plugins.with(|s| s.opened.iter().any(|o| o.chan == 12))
    });
    let last = daemon_plugin
        .seen()
        .iter()
        .filter(|(_, s)| s.starts_with("open"))
        .map(|(c, _)| *c)
        .next_back()
        .unwrap();
    assert_ne!(last, opens[0], "the old connection was reused");
}

/// An alias is reached as listing its sessions reaches it: `ssh` with
/// the alias after `--` and the bridge's words. Its questions are asked
/// through the windows (the channel's thread points the askpass broker at
/// them), and a refused or cancelled `ssh` gives the session picker's
/// sentence; a host without the program gives its own. The stand-in
/// fails, so the channel never opens and the connection's thread leaves.
#[test]
fn open_host_over_ssh_runs_the_listings_bridge_and_says_why_it_failed() {
    let dir = empty_folder("viassh");
    let mut gui = Gui::open(crabitty_session_transport::Endpoint {
        path: dir.join("app").join("sessiond.sock"),
    });
    gui.open_host(21, Some("prox1"), "dev.example.daemon", "audit");
    gui.until("the plugin is told", |g| g.plugins.ended(21).is_some());
    let (end, why) = gui.plugins.ended(21).unwrap();
    assert_eq!(end, ChannelEnd::Refused);
    let why = why.unwrap();
    // The picker's words for a refused `ssh` (the connector's error text
    // for that dial), as one sentence.
    assert_eq!(
        why,
        "ssh failed: permission denied (no usable key in the agent; passwords cannot be asked here)."
    );
    assert!(why.ends_with('.'), "{why:?}");
    let args = std::fs::read_to_string(gui.ssh_dir.join("args")).unwrap();
    let words: Vec<&str> = args.lines().collect();
    let at = words
        .iter()
        .position(|w| *w == "--")
        .unwrap_or_else(|| panic!("no -- before the alias: {words:?}"));
    assert_eq!(words[at + 1], "prox1", "{words:?}");
    assert_eq!(
        &words[words.len() - 2..],
        ["sessiond", "--stdio"],
        "the bridge's words: {words:?}"
    );
    gui.until("the connection's thread left", |g| {
        g.connector.host_connections() == 0
    });

    // The program is missing on the host.
    gui.open_host(22, Some("bare1"), "dev.example.daemon", "audit");
    gui.until("the plugin is told", |g| g.plugins.ended(22).is_some());
    assert_eq!(
        gui.plugins.ended(22).unwrap().1.as_deref(),
        Some(
            format!(
                "bare1 has no {} session service.",
                crabitty_brand::PRODUCT_NAME
            )
            .as_str()
        )
    );

    // `ssh`'s questions go to the windows: the channel's thread pointed
    // the askpass broker at this process's windows before it dialled.
    let before = gui.waker.count();
    std::thread::spawn(|| {
        // Never answered: the test ends first (a question waits 300 s).
        let _ = crabitty_core::instance::askpass_ask(
            "Password:",
            crabitty_core::instance::AskpassKind::Text { secret: true },
        );
    });
    eventually("the window was woken for the question", || {
        gui.waker.count() > before
    });
    let _ = std::fs::remove_dir_all(&dir);
}
