//! Panes a window connected with ssh because a plugin asked for it
//! (plugin API 1.6): the connection's fact on every command, the marks
//! mode told to the plugin host, the flood rule, the fast failure and its
//! retry without marks, and the opens of a plugin in ordinary and session
//! windows. A pane over a scripted source; a fake bridge.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_config::{ActionRef, Config};
use crabitty_pty::ExitStatus;
use crabitty_render::{Renderer, SurfaceSize};
use crabitty_session_proto::intent::Intent;
use crabitty_session_proto::msg::{Role, ViewMode};
use crabitty_text::{FontConfig, FontSystem, Hinting, Scale};
use crabitty_vt_core::Terminal;
use crabitty_vt_core::input::{Key, KeyEvent, KeyEventKind, Modifiers, NamedKey};

use super::TerminalWindow;
use super::session_tests::{FakeLink, TestHost, info, layout_update, split_layout, window_with};
use crate::action::ActionError;
use crate::layout::{PaneId, WindowId};
use crate::plugins::{
    BridgeError, BridgeStart, CaptureEvent, Contributions, CoreEvent, Invocation, PaneOpenError,
    PaneVia, PluginBridge, PluginRequest, ProfileContribution, UiEvent,
};
use crate::remote_launch::{RemoteEnv, RemoteLaunch, RemoteMarks, ViaMarks};
use crate::session::ConnectionState;
use crate::{
    ClipboardKind, ClipboardToken, ConfirmRequest, Host, InputEvent, KeyInput, Pane, PaneEvent,
    PaneInput, PaneLaunch, PointerShape, PromptId, Waker,
};

const SOURCE: &str = "dev.example.ssh";

struct NoWake;

impl Waker for NoWake {
    fn wake(&self) {}
}

struct Silent;

impl crate::PaneSource for Silent {
    fn write(&self, _: Vec<u8>) {}
    fn resize(&self, _: crabitty_pty::WinSize) {}
    fn terminate(&self) {}
    fn engine_role(&self) -> crabitty_vt_core::config::EngineRole {
        crabitty_vt_core::config::EngineRole::Owner
    }
}

struct NoSink;

impl crate::plugins::CaptureSink for NoSink {}

/// The answers to the plugins' opens.
type Opened = Arc<Mutex<Vec<(u64, Result<PaneId, PaneOpenError>)>>>;

/// What the window told the plugin host.
#[derive(Clone, Default)]
struct Bridge {
    vias: Arc<Mutex<Vec<PaneVia>>>,
    failed: Arc<Mutex<Vec<(String, PaneId, String)>>>,
    requests: Arc<Mutex<Vec<PluginRequest>>>,
    opened: Opened,
}

impl Bridge {
    fn modes(&self) -> Vec<(PaneId, ViaMarks)> {
        self.vias
            .lock()
            .unwrap()
            .iter()
            .map(|v| (v.pane, v.marks))
            .collect()
    }

    fn open_ssh(&self, token: u64, launch: RemoteLaunch, placement: u8, window: WindowId) {
        self.requests.lock().unwrap().push(PluginRequest::OpenSsh {
            plugin: SOURCE.into(),
            token,
            launch,
            window: Some(window),
            placement,
        });
    }
}

impl PluginBridge for Bridge {
    fn start(&mut self, _: BridgeStart) -> Result<(), BridgeError> {
        Ok(())
    }
    fn contributions(&self) -> Arc<Contributions> {
        Arc::new(Contributions::default())
    }
    fn run_action(&mut self, _: &ActionRef, _: Invocation) -> Result<(), ActionError> {
        Ok(())
    }
    fn ui_event(&mut self, _: &str, _: UiEvent) {}
    fn core_event(&mut self, _: CoreEvent) {}
    fn set_enabled(&mut self, _: &str, _: bool) {}
    fn take_requests(&mut self) -> Vec<PluginRequest> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
    fn shutdown(&mut self) {}
    fn pane_opened(&mut self, _: &str, token: u64, result: Result<PaneId, PaneOpenError>) {
        self.opened.lock().unwrap().push((token, result));
    }
    fn pane_via(&mut self, via: PaneVia) {
        self.vias.lock().unwrap().push(via);
    }
    fn ssh_marks_failed(&mut self, plugin: &str, pane: PaneId, alias: &str) {
        self.failed
            .lock()
            .unwrap()
            .push((plugin.to_owned(), pane, alias.to_owned()));
    }
}

#[derive(Default)]
struct Shell {
    closed: bool,
    windows: Vec<crate::instance::WindowRequest>,
}

impl Host for Shell {
    fn request_redraw(&mut self) {}
    fn set_tooltip(&mut self, _: Option<&str>) {}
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
    fn confirm(&mut self, _: PromptId, _: &ConfirmRequest) -> bool {
        false
    }
    fn open_settings(&mut self) {}
    fn request_window(&mut self, r: crate::instance::WindowRequest) {
        self.windows.push(r);
    }
}

fn connection(marks: RemoteMarks) -> RemoteLaunch {
    RemoteLaunch::new(
        "web",
        RemoteEnv::Native,
        marks,
        Some("me@web.example:22"),
        None,
        Some("Clients"),
        SOURCE,
    )
    .unwrap()
}

/// The panes the window's spawner was asked for.
type Asked = Arc<Mutex<Vec<crate::instance::PaneRequest>>>;

/// An ordinary window whose first pane is over a scripted source.
struct Rig {
    w: TerminalWindow,
    input: PaneInput,
    bridge: Bridge,
    shell: Shell,
    pane: PaneId,
    t0: Instant,
    asked: Asked,
}

fn fonts() -> FontSystem {
    let fc = FontConfig {
        families: vec!["TestMono".into()],
        size_pt: 12.0,
        hinting: Hinting::None,
        ..FontConfig::default()
    };
    FontSystem::new(
        &fc,
        Scale(1.0),
        Some(&crabitty_text::test_fonts::mono_record()),
    )
    .expect("test font loads")
}

/// A pane over a scripted source that says it was started with `remote`,
/// and its capture with `unmarked` when `Some`.
fn pane_with(
    config: &Config,
    remote: Option<RemoteLaunch>,
    unmarked: Option<bool>,
) -> (Pane, PaneInput) {
    let engine = crate::apply::engine_config(config, crabitty_vt_core::Size::new(80, 24));
    let (mut pane, input) =
        Pane::from_source(Terminal::new(engine), Arc::new(Silent), Arc::new(NoWake));
    pane.set_launch(PaneLaunch {
        program: "ssh".into(),
        remote,
        ..PaneLaunch::default()
    });
    if let Some(unmarked) = unmarked {
        let hub = crate::capture::CaptureHub::new(
            crate::capture::CaptureOptions {
                unmarked,
                ..crate::capture::CaptureOptions::default()
            },
            Arc::new(NoSink),
        );
        let _ = pane.set_capture_output(PaneId(1), Some(&hub));
    }
    (pane, input)
}

fn rig_with(remote: Option<RemoteLaunch>, unmarked: Option<bool>) -> Rig {
    let config = Config::default();
    let (pane, input) = pane_with(&config, remote, unmarked);
    let surface = SurfaceSize {
        width: 800,
        height: 400,
        scale: Scale(1.0),
    };
    let renderer = Renderer::new(fonts(), crate::apply::render_options(&config), surface);
    let mut w = TerminalWindow::new(config.clone(), pane, renderer);
    w.disable_discovery();
    let bridge = Bridge::default();
    w.process_state()
        .set_plugin_bridge(Box::new(bridge.clone()));
    w.command_log().attach();
    let asked: Asked = Arc::default();
    let seen = asked.clone();
    w.set_pane_spawner(Box::new(move |req| {
        seen.lock().unwrap().push(req.clone());
        let (p, _) = pane_with(&config, req.remote.as_deref().cloned(), None);
        Ok(p)
    }));
    let pane = w.focused_pane();
    Rig {
        w,
        input,
        bridge,
        shell: Shell::default(),
        pane,
        t0: Instant::now(),
        asked,
    }
}

fn rig(remote: Option<RemoteLaunch>) -> Rig {
    rig_with(remote, None)
}

impl Rig {
    fn wake(&mut self, after: Duration) {
        self.w.on_wake(&mut self.shell, self.t0 + after);
    }

    fn out(&mut self, bytes: &str) {
        self.input.feed(bytes.as_bytes());
        self.wake(Duration::ZERO);
    }

    fn exit(&mut self, code: i32, after: Duration) {
        self.input.post(PaneEvent::Exited(Some(ExitStatus {
            code: Some(code),
            signal: None,
        })));
        self.wake(after);
    }

    fn begins(&self) -> Vec<crate::plugins::CommandStart> {
        self.w
            .command_log()
            .drain_capture()
            .events
            .into_iter()
            .filter_map(|e| match e {
                CaptureEvent::Begin(s) => Some(*s),
                _ => None,
            })
            .collect()
    }

    fn key(&mut self, key: Key, text: &str) {
        for kind in [KeyEventKind::Press, KeyEventKind::Release] {
            self.w.handle_input(
                &mut self.shell,
                InputEvent::Key(KeyInput {
                    event: KeyEvent {
                        key,
                        kind,
                        mods: Modifiers::NONE,
                        shifted: None,
                        base_layout: None,
                        text: if kind == KeyEventKind::Press {
                            text.into()
                        } else {
                            String::new()
                        },
                    },
                    physical: None,
                }),
            );
        }
    }
}

const A: &str = "\x1b]133;A\x07";
const B: &str = "\x1b]133;B\x07";
const C: &str = "\x1b]133;C\x07";
const D0: &str = "\x1b]133;D;0\x07";

fn command(line: &str) -> String {
    format!("{A}$ {B}{line}\r\n{C}out\r\n{D0}")
}

/// Broken, this shows a connected pane's commands without the
/// connection's label, the label made from what the host printed (OSC 7
/// names another host here) instead of the launch, or an ordinary pane
/// given a label because its output names a host.
#[test]
fn the_fact_labels_commands_and_never_comes_from_output() {
    let mut r = rig(Some(connection(RemoteMarks::Posix)));
    r.out("\x1b]7;file://elsewhere/srv\x07");
    r.out(&command("make"));
    let b = r.begins();
    assert_eq!(b.len(), 1);
    assert_eq!(b[0].facts.host.as_deref(), Some("elsewhere"), "the claim");
    let via = b[0].facts.via.as_ref().expect("the terminal's own fact");
    assert_eq!(via.launch.alias, "web");
    assert_eq!(via.launch.group.as_deref(), Some("Clients"));
    assert_eq!(via.marks, ViaMarks::Injected);
    // It stays with every later command.
    r.out(&command("ls"));
    let b = r.begins();
    assert_eq!(
        b[0].facts.via.as_ref().map(|v| v.launch.alias.as_str()),
        Some("web")
    );

    let mut o = rig(None);
    o.out("\x1b]7;file://web/srv\x07");
    o.out(&command("ls"));
    let b = o.begins();
    assert_eq!(b[0].facts.host.as_deref(), Some("web"));
    assert!(b[0].facts.via.is_none(), "{:?}", b[0].facts);
    assert!(
        o.bridge.modes().is_empty(),
        "nothing told for an ordinary pane"
    );
}

/// Broken, this shows the marks mode not told when the pane opens, told
/// again although it did not change, `injected` for a launch without
/// marks, or `fallback-enter` where the capture keeps no pane without
/// marks.
#[test]
fn the_marks_mode_is_told_when_it_changes() {
    let mut r = rig(Some(connection(RemoteMarks::Posix)));
    r.wake(Duration::ZERO);
    assert_eq!(r.bridge.modes(), [(r.pane, ViaMarks::FallbackEnter)]);
    r.out(&command("make"));
    r.out(&command("ls"));
    assert_eq!(
        r.bridge.modes(),
        [
            (r.pane, ViaMarks::FallbackEnter),
            (r.pane, ViaMarks::Injected)
        ]
    );
    assert_eq!(r.bridge.vias.lock().unwrap()[1].launch.alias, "web");

    // Without marks asked for: marks the host prints itself change nothing.
    let mut p = rig(Some(connection(RemoteMarks::Plain)));
    p.out(&command("ls"));
    assert_eq!(p.bridge.modes(), [(p.pane, ViaMarks::FallbackEnter)]);

    // A capture that keeps no pane without marks: `plain` until a mark.
    let mut q = rig_with(Some(connection(RemoteMarks::Posix)), Some(false));
    q.wake(Duration::ZERO);
    assert_eq!(q.bridge.modes(), [(q.pane, ViaMarks::Plain)]);
    q.out(&command("ls"));
    assert_eq!(q.bridge.modes()[1], (q.pane, ViaMarks::Injected));
}

/// Broken, this shows a host's flood of command starts made into one
/// record each, or the starts not followed never counted as a gap.
#[test]
fn a_flood_of_marks_is_not_followed_and_is_counted() {
    let mut r = rig(Some(connection(RemoteMarks::Posix)));
    let n = crate::capture::MAX_MARKS_PER_SECOND as usize + 5;
    let all: String = (0..n).map(|i| command(&format!("c{i}"))).collect();
    r.out(&all);
    assert_eq!(
        r.begins().len(),
        crate::capture::MAX_MARKS_PER_SECOND as usize
    );
    // Told once the second is over.
    r.wake(Duration::from_secs(2));
    let d = r.w.command_log().drain_capture();
    assert_eq!(d.flood, 5);
    r.wake(Duration::from_secs(3));
    assert_eq!(r.w.command_log().drain_capture().flood, 0, "once");
    // An ordinary pane follows every mark.
    let mut o = rig(None);
    o.out(&all);
    assert_eq!(o.begins().len(), n);
}

/// Broken, this shows a connected pane's command looked at for elevated
/// rights (the foreground program is the local ssh), or the line's own
/// `requested` mark lost there.
#[test]
fn a_connected_panes_command_keeps_only_its_requested_mark() {
    let mut r = rig(Some(connection(RemoteMarks::Posix)));
    r.out(&format!("{A}$ {B}sudo -i\r\n{C}"));
    let events = r.w.command_log().drain_capture().events;
    let marks: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            CaptureEvent::Elevated(m) => Some(m.how.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(marks, ["requested"]);
}

fn refused(w: &TerminalWindow) -> bool {
    w.banner() == Some(crate::instance::marks_refused_banner().as_str())
}

/// Broken, this shows the banner of a host that refused the marks not
/// shown (or the pane closed under it), the plugin not told, or one of
/// the conditions alone taken for such a refusal: a launch without marks,
/// a status of 0, a mark seen, an end after three seconds, or ssh failing
/// itself (status 255: a host that is down, a refused key), which says
/// nothing about the marks and must not set the host to connect without
/// them.
#[test]
fn a_fast_failure_needs_all_its_conditions() {
    let mut r = rig(Some(connection(RemoteMarks::Posix)));
    r.exit(127, Duration::from_millis(500));
    assert!(refused(&r.w), "{:?}", r.w.banner());
    assert!(!r.shell.closed, "held");
    assert_eq!(
        *r.bridge.failed.lock().unwrap(),
        [(SOURCE.to_owned(), r.pane, "web".to_owned())]
    );

    for (what, remote, code, mark, after) in [
        ("no marks asked", RemoteMarks::Plain, 127, false, 0),
        ("status 0", RemoteMarks::Posix, 0, false, 0),
        ("a mark came", RemoteMarks::Posix, 127, true, 0),
        ("after three seconds", RemoteMarks::Posix, 127, false, 4),
        ("ssh failed itself", RemoteMarks::Posix, 255, false, 0),
    ] {
        let mut r = rig(Some(connection(remote)));
        if mark {
            r.out(A);
        }
        r.exit(code, Duration::from_secs(after));
        assert!(!refused(&r.w), "{what}");
        assert!(r.bridge.failed.lock().unwrap().is_empty(), "{what}");
    }
}

/// Broken, this shows Enter on the banner of a refused connection closing
/// the pane (or connecting with the marks again) instead of connecting
/// to the same host without them in the same place, or another key not
/// closing it.
#[test]
fn enter_connects_again_without_marks() {
    let mut r = rig(Some(connection(RemoteMarks::Posix)));
    r.exit(127, Duration::ZERO);
    assert!(refused(&r.w));
    r.key(Key::Named(NamedKey::Enter), "\r");
    let asked = r.asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 1, "one pane started again");
    let again = asked[0].remote.as_deref().expect("the same connection");
    assert_eq!(again.alias, "web");
    assert_eq!(again.marks, RemoteMarks::Plain);
    assert_eq!(r.w.focused_pane(), r.pane, "in the same place");
    assert!(r.w.banner().is_none(), "the new pane runs");
    assert!(!r.shell.closed);
    assert_eq!(
        r.bridge.modes().last(),
        Some(&(r.pane, ViaMarks::FallbackEnter))
    );

    let mut q = rig(Some(connection(RemoteMarks::Posix)));
    q.exit(127, Duration::ZERO);
    q.key(Key::Char('q'), "q");
    assert!(q.asked.lock().unwrap().is_empty());
    assert!(q.shell.closed, "another key closes");
}

/// Broken, this shows a plugin's ssh open in an ordinary window started
/// with the plugin's argv instead of the connection (the facts lost), or
/// a new window asked for without them.
#[test]
fn an_ordinary_window_opens_the_connection_everywhere() {
    let mut r = rig(None);
    r.wake(Duration::ZERO);
    let id = r.w.id;
    r.bridge.open_ssh(1, connection(RemoteMarks::Posix), 0, id);
    r.bridge.open_ssh(2, connection(RemoteMarks::Posix), 1, id);
    r.bridge
        .open_ssh(3, connection(RemoteMarks::PowerShell), 3, id);
    r.wake(Duration::ZERO);
    let asked = r.asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 2, "a tab and a split");
    for req in &asked {
        assert_eq!(req.remote.as_deref(), Some(&connection(RemoteMarks::Posix)));
    }
    let opened = r.bridge.opened.lock().unwrap().clone();
    let tab = opened[0].1.clone().expect("a tab");
    let split = opened[1].1.clone().expect("a split");
    // Both are told as connections.
    let told: Vec<PaneId> = r.bridge.modes().iter().map(|m| m.0).collect();
    assert!(told.contains(&tab) && told.contains(&split), "{told:?}");
    assert_eq!(r.shell.windows.len(), 1);
    assert_eq!(
        r.shell.windows[0].remote.as_deref(),
        Some(&connection(RemoteMarks::PowerShell))
    );
}

/// Broken, this shows a profile a plugin contributed with ssh facts opened
/// as its plain program (the new-tab menu, the palette and a restored
/// layout would make panes without the fact), or the facts given to a
/// request that names its own program.
#[test]
fn a_contributed_profile_opens_as_its_connection() {
    let r = rig(None);
    let mut w = r.w;
    let mut c = Contributions::default();
    c.profiles.push(ProfileContribution {
        id: format!("{SOURCE}/web"),
        title: "SSH: web".into(),
        argv: vec!["ssh".into(), "--".into(), "web".into()],
        cwd: None,
        env: Vec::new(),
        theme: None,
        keywords: String::new(),
        ssh: Some(connection(RemoteMarks::Posix)),
    });
    w.plugin.contributions = Arc::new(c);
    let req = |profile: &str, command: Vec<std::ffi::OsString>| crate::instance::PaneRequest {
        profile: Some(profile.into()),
        config: Config::default(),
        command,
        working_directory: None,
        size: crabitty_pty::WinSize::default(),
        notes: Vec::new(),
        restored_text: Vec::new(),
        remote: None,
    };
    assert_eq!(
        w.contributed_remote(&req(&format!("{SOURCE}/web"), Vec::new()))
            .as_deref(),
        Some(&connection(RemoteMarks::Posix))
    );
    assert_eq!(
        w.contributed_remote(&req(&format!("{SOURCE}/web"), vec!["vim".into()])),
        None
    );
    assert_eq!(w.contributed_remote(&req("other", Vec::new())), None);
}

fn session_link(alias: Option<&str>, features: u64) -> FakeLink {
    let link = FakeLink::default();
    let mut i = info(
        Role::ReadWrite,
        ViewMode::Follow,
        ConnectionState::Connected { screen_mode: false },
    );
    i.alias = alias.map(str::to_owned);
    link.with(|s| {
        s.info = Some(i);
        s.features = features;
    });
    link
}

fn session_window(link: &FakeLink) -> (TerminalWindow, TestHost, Bridge) {
    let (mut w, mut host) = window_with(Config::default(), link);
    let (l, _, _) = split_layout();
    link.push(layout_update(l, 1));
    let bridge = Bridge::default();
    w.process_state()
        .set_plugin_bridge(Box::new(bridge.clone()));
    w.on_wake(&mut host, Instant::now());
    (w, host, bridge)
}

/// Broken, this shows a session of this computer's own daemon with the
/// bit sent the plugin's plain program (the daemon would keep no fact),
/// or a daemon without the bit, or a session on another computer, sent
/// `IntentSsh` (an older daemon closes the connection on it; a far one
/// would run this computer's ssh alias there), or `IntentSsh` without the
/// plain program (the daemon would save no program for the pane).
#[test]
fn a_session_window_sends_the_connection_only_to_its_own_daemon_with_the_bit() {
    use crabitty_session_proto::features::{OFFERED, REMOTE_MARKS};
    let plain_argv = connection(RemoteMarks::Posix).plain_argv();
    for (alias, features, ssh) in [
        (None, OFFERED, true),
        (None, OFFERED & !REMOTE_MARKS, false),
        (Some("me@far"), OFFERED, false),
    ] {
        let link = session_link(alias, features);
        let (mut w, mut host, bridge) = session_window(&link);
        let id = w.id;
        bridge.open_ssh(1, connection(RemoteMarks::Posix), 0, id);
        w.on_wake(&mut host, Instant::now());
        let sent = link.with(|s| s.ssh.clone());
        if ssh {
            assert_eq!(sent.len(), 1, "{alias:?} {features:#x}");
            // The plain program goes with it: what the daemon saves as
            // the pane's program, never the marks.
            match &sent[0].1 {
                Intent::NewTab(l) => {
                    assert_eq!(l.argv.as_deref(), Some(plain_argv.as_slice()));
                }
                other => panic!("{other:?}"),
            }
            assert_eq!(sent[0].2.alias, "web");
            assert_eq!(
                sent[0].2.marks,
                crabitty_session_proto::remote::SshMarks::Posix
            );
        } else {
            assert!(sent.is_empty(), "{alias:?} {features:#x}");
            match link.intents().last() {
                Some(Intent::NewTab(l)) => {
                    assert_eq!(l.argv.as_deref(), Some(plain_argv.as_slice()));
                }
                other => panic!("{other:?}"),
            }
        }
    }
}

/// Broken, this shows a pane started again from saved state (a window
/// record or a layout file that names a profile the plugin contributed,
/// or a layout file's plain program of one of its connections) sending
/// the command marks, starting without the connection's fact, or an
/// unrelated pane given one.
#[test]
fn a_restored_connection_starts_plain_with_its_fact() {
    use super::restored::{Rebuild, RebuildPane};
    let id = format!("{SOURCE}/web");
    let mut r = rig(None);
    let mut c = Contributions::default();
    c.profiles.push(ProfileContribution {
        id: id.clone(),
        title: "SSH: web".into(),
        argv: vec!["ssh".into(), "--".into(), "web".into()],
        cwd: None,
        env: Vec::new(),
        theme: None,
        keywords: String::new(),
        ssh: Some(connection(RemoteMarks::Posix)),
    });
    let profiles = c
        .profiles
        .iter()
        .filter_map(crate::profile::from_plugin)
        .collect();
    r.w.process.set_plugin_profiles(profiles);
    r.w.plugin.contributions = Arc::new(c);

    // The two ways saved state names a connection; never with marks.
    let plain: Vec<std::ffi::OsString> = connection(RemoteMarks::Posix)
        .plain_argv()
        .into_iter()
        .map(Into::into)
        .collect();
    let mut want = connection(RemoteMarks::Posix);
    want.marks = RemoteMarks::Plain;
    assert_eq!(r.w.restored_remote(Some(&id), &[]).as_deref(), Some(&want));
    assert_eq!(r.w.restored_remote(None, &plain).as_deref(), Some(&want));
    assert_eq!(r.w.restored_remote(Some(&id), &["vim".into()]), None);
    assert_eq!(r.w.restored_remote(Some("other/x"), &[]), None);
    let other: Vec<std::ffi::OsString> = vec!["ssh".into(), "--".into(), "db".into()];
    assert_eq!(r.w.restored_remote(None, &other), None);

    // A window rebuilt from a record that names the profile.
    let inputs: Arc<Mutex<Vec<PaneInput>>> = Arc::default();
    let (asked, keep) = (r.asked.clone(), inputs.clone());
    let config = Config::default();
    r.w.set_pane_spawner(Box::new(move |req| {
        asked.lock().unwrap().push(req.clone());
        let remote = req.remote.as_deref().cloned();
        let (mut p, input) = pane_with(&config, remote.clone(), None);
        p.set_launch(PaneLaunch {
            program: "ssh".into(),
            profile: req.profile.clone(),
            remote,
            ..PaneLaunch::default()
        });
        keep.lock().unwrap().push(input);
        Ok(p)
    }));
    let pane = PaneId::next();
    r.w.rebuild(
        &mut r.shell,
        Rebuild {
            layout: crate::session_layout::SessionLayout::new(pane, crate::layout::TabId::next()),
            panes: vec![RebuildPane {
                id: pane,
                start: crate::window_restore::PaneStart {
                    profile: Some(id.clone()),
                    ..crate::window_restore::PaneStart::default()
                },
                program: None,
                text: Vec::new(),
            }],
            name: None,
        },
    );
    let req = r.asked.lock().unwrap().last().cloned().expect("asked for");
    assert!(req.command.is_empty());
    assert_eq!(req.remote.as_deref(), Some(&want));
    // What it runs is the plain program.
    let pc = crate::env::pane_command(
        &req.config,
        &crate::LaunchOptions {
            remote: req.remote.clone(),
            ..crate::LaunchOptions::default()
        },
        &[],
    );
    let mut argv = vec![pc.command.program.to_string_lossy().into_owned()];
    argv.extend(
        pc.command
            .args
            .iter()
            .map(|a| a.to_string_lossy().into_owned()),
    );
    assert!(!crate::env::holds_marks(&argv), "{argv:?}");
    assert!(
        argv.ends_with(&["--".to_owned(), "web".to_owned()]),
        "{argv:?}"
    );
    assert!(!argv.iter().any(|a| a == "-t"), "{argv:?}");
    // Its mode, and the fact on its commands.
    assert_eq!(
        r.bridge.modes().last(),
        Some(&(pane, ViaMarks::FallbackEnter))
    );
    let mut input = inputs.lock().unwrap().pop().expect("its input");
    input.feed(command("make").as_bytes());
    r.wake(Duration::ZERO);
    let b = r.begins();
    let mine = b.iter().find(|s| s.pane == pane).expect("its command");
    let via = mine.facts.via.as_ref().expect("the fact");
    assert_eq!(via.launch, want);
    assert_eq!(via.marks, ViaMarks::FallbackEnter);
    // A layout file written from it names the profile, never the marks.
    let open = r.w.open_window(true);
    let saved = crate::instance::layouts::saved(
        &[open],
        &crabitty_ipc::SaveLayout {
            window: None,
            with_commands: true,
        },
    )
    .expect("written");
    let crabitty_ipc::LayoutSaved::Text(t) = saved else {
        panic!("a text");
    };
    assert!(t.text.contains(&id), "{}", t.text);
    let word = crate::remote_marks::posix_command();
    assert!(
        !t.text.contains(word.get(..64).unwrap_or(word)),
        "{}",
        t.text
    );
}

/// The contributions with one profile of the plugin's whose facts ask for
/// `marks`, known to the window's profiles too.
fn contribute(w: &mut TerminalWindow, marks: RemoteMarks) -> String {
    let id = format!("{SOURCE}/web");
    let mut c = Contributions::default();
    c.profiles.push(ProfileContribution {
        id: id.clone(),
        title: "SSH: web".into(),
        argv: vec!["ssh".into(), "--".into(), "web".into()],
        cwd: None,
        env: Vec::new(),
        theme: None,
        keywords: String::new(),
        ssh: Some(connection(marks)),
    });
    let profiles = c
        .profiles
        .iter()
        .filter_map(crate::profile::from_plugin)
        .collect();
    w.process.set_plugin_profiles(profiles);
    w.plugin.contributions = Arc::new(c);
    id
}

/// Broken, this shows a tab opened from a profile the plugin contributed
/// with marks losing them because that profile's own configuration has
/// integration off for its local program (opening the host from the
/// new-tab menu must behave as the plugin's Connect), or keeping them
/// although the person switched shell integration off.
#[test]
fn a_contributed_profile_sends_marks_unless_the_person_switched_them_off() {
    for person_on in [true, false] {
        let mut r = rig(None);
        r.w.config.shell_integration.enabled = person_on;
        let id = contribute(&mut r.w, RemoteMarks::Posix);
        let (profile, config) = r.w.profile_config(Some(&id)).expect("the profile");
        assert!(!config.shell_integration.enabled, "the profile's own");
        let req = crate::instance::PaneRequest {
            profile,
            config,
            command: Vec::new(),
            working_directory: None,
            size: crabitty_pty::WinSize::default(),
            notes: Vec::new(),
            restored_text: Vec::new(),
            remote: None,
        };
        r.w.spawn(&req).expect("started");
        let asked = r.asked.lock().unwrap().last().cloned().expect("asked for");
        let remote = asked.remote.clone().expect("the connection");
        let want = if person_on {
            RemoteMarks::Posix
        } else {
            RemoteMarks::Plain
        };
        assert_eq!(remote.marks, want, "{person_on}");
        // What runs, built with the profile's configuration.
        let pc = crate::env::pane_command(
            &asked.config,
            &crate::LaunchOptions {
                remote: asked.remote.clone(),
                ..crate::LaunchOptions::default()
            },
            &[],
        );
        let mut argv = vec![pc.command.program.to_string_lossy().into_owned()];
        argv.extend(
            pc.command
                .args
                .iter()
                .map(|a| a.to_string_lossy().into_owned()),
        );
        assert_eq!(crate::env::holds_marks(&argv), person_on, "{argv:?}");
    }
}

/// Broken, this shows a session window sending a tab of a contributed
/// profile without the marks its facts ask for, or with them although the
/// person switched shell integration off: the same as an ordinary window.
#[test]
fn a_session_windows_contributed_profile_sends_marks_as_an_ordinary_one() {
    use crabitty_session_proto::features::OFFERED;
    use crabitty_session_proto::remote::SshMarks;
    for person_on in [true, false] {
        let link = session_link(None, OFFERED);
        let mut config = Config::default();
        config.shell_integration.enabled = person_on;
        let (mut w, mut host) = window_with(config, &link);
        let (l, _, _) = split_layout();
        link.push(layout_update(l, 1));
        w.on_wake(&mut host, Instant::now());
        let id = contribute(&mut w, RemoteMarks::Posix);
        let (profile, config) = w.profile_config(Some(&id)).expect("the profile");
        let req = crate::instance::PaneRequest {
            profile,
            config,
            command: Vec::new(),
            working_directory: None,
            size: crabitty_pty::WinSize::default(),
            notes: Vec::new(),
            restored_text: Vec::new(),
            remote: None,
        };
        let _ = w.open_tab(&mut host, req);
        let sent = link.with(|s| s.ssh.clone());
        assert_eq!(sent.len(), 1, "{person_on}");
        let want = if person_on {
            SshMarks::Posix
        } else {
            SshMarks::Plain
        };
        assert_eq!(sent[0].2.marks, want, "{person_on}");
    }
}

/// Broken, this shows a session layout's pane that is a contributed
/// connection (by its profile or its exact plain program) not named to
/// the daemon, named with command marks, or another pane named.
#[test]
fn a_session_layouts_connections_are_named_without_marks() {
    use crabitty_session_proto::intent::Launch;
    use crabitty_session_proto::remote::SshMarks;
    let mut r = rig(None);
    let id = contribute(&mut r.w, RemoteMarks::Posix);
    let launches = vec![
        Launch {
            profile: Some(id),
            ..Launch::default()
        },
        Launch::default(),
        Launch {
            argv: Some(vec!["ssh".into(), "--".into(), "web".into()]),
            ..Launch::default()
        },
        Launch {
            argv: Some(vec!["ssh".into(), "--".into(), "db".into()]),
            ..Launch::default()
        },
    ];
    let got = r.w.layout_remotes(&launches);
    let indices: Vec<u32> = got.iter().map(|(i, _)| *i).collect();
    assert_eq!(indices, [0, 2]);
    for (_, s) in &got {
        assert_eq!(s.alias, "web");
        assert_eq!(s.marks, SshMarks::Plain);
        assert_eq!(s.group.as_deref(), Some("Clients"));
    }
}
