//! What real windows report to the window registry: the record written
//! for a window with tabs and splits, what changes it, and what never
//! reaches it. The programs are real ones on real terminals with a home of
//! their own; the registry writes into that home, when the test says so.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_config::{ActionRef, Config};
use crabitty_pty::WinSize;
use crabitty_render::{Renderer, SurfaceSize};
use crabitty_text::{FontConfig, FontSystem, Hinting, Scale};

use super::TerminalWindow;
use super::session_tests::{FakeLink, NoWake, TestHost};
use crate::input::{ImeEvent, InputEvent};
use crate::instance::ProcessState;
use crate::layout::PaneId;
use crate::window_registry::{
    Desktop, Document, MonitorRecord, PaneRecord, Recorder, WindowKind, WindowRecord, WindowState,
    WorkspaceRecord, decode, name_ok,
};
use crate::{Pane, PaneOptions};

mod applied;
mod restored;

/// What the program says about itself in every way it can.
const SAID: &str = "zq7-said-by-the-program";

/// A private home: the programs' folders and the registry's.
struct Home(PathBuf);

impl Home {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("window-record-{}-{n}", std::process::id()));
        for sub in ["config", "data", "state", "cache", "run", "work"] {
            std::fs::create_dir_all(dir.join(sub)).expect("private home");
        }
        Self(dir.canonicalize().expect("private home"))
    }

    fn work(&self) -> String {
        self.0.join("work").to_str().expect("a plain path").into()
    }

    fn options(&self, script: &str) -> PaneOptions {
        let var = |k: &str, v: PathBuf| (OsString::from(k), Some(v.into_os_string()));
        PaneOptions {
            command: crabitty_pty::Command {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
                cwd: Some(self.0.join("work")),
                inherit_env: false,
                env: vec![
                    var("PATH", "/usr/local/bin:/usr/bin:/bin".into()),
                    var("HOME", self.0.clone()),
                    var("XDG_CONFIG_HOME", self.0.join("config")),
                    var("XDG_DATA_HOME", self.0.join("data")),
                    var("XDG_STATE_HOME", self.0.join("state")),
                    var("XDG_CACHE_HOME", self.0.join("cache")),
                    var("XDG_RUNTIME_DIR", self.0.join("run")),
                ],
                ..Default::default()
            },
            size: WinSize {
                cols: 80,
                rows: 24,
                pixel_width: 0,
                pixel_height: 0,
            },
            engine: Default::default(),
        }
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn renderer(config: &Config) -> Renderer {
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
    Renderer::new(
        fonts,
        crate::apply::render_options(config),
        surface(1000, 700),
    )
}

fn surface(width: u32, height: u32) -> SurfaceSize {
    SurfaceSize {
        width,
        height,
        scale: Scale(1.0),
    }
}

/// A window of a process whose registry records into the window's home.
struct Rig {
    home: Home,
    w: TerminalWindow,
    host: TestHost,
}

impl Rig {
    /// The first pane runs `scripts[0]`; the further scripts run in the
    /// panes the test opens, in order.
    fn new(scripts: &[String]) -> Self {
        let home = Home::new();
        let mut config = Config::default();
        config.window.padding = 0;
        let pane = Pane::spawn_local(home.options(&scripts[0]), Arc::new(NoWake)).expect("spawn");
        let renderer = renderer(&config);
        let w = TerminalWindow::new(config, pane, renderer);
        let rest: Mutex<VecDeque<PaneOptions>> =
            Mutex::new(scripts[1..].iter().map(|s| home.options(s)).collect());
        let mut rig = Self::around(home, w);
        rig.w.set_pane_spawner(Box::new(move |_| {
            let options = rest.lock().unwrap().pop_front().expect("a script");
            Pane::spawn_local(options, Arc::new(NoWake))
        }));
        rig
    }

    /// `w` as a process shows it: recording is on and the window has
    /// reported, as it does when it is opened.
    fn around(home: Home, mut w: TerminalWindow) -> Self {
        w.disable_discovery();
        let process = ProcessState::with_manual_registry();
        process
            .window_registry()
            .enable(&home.0.join("state"))
            .expect("recording starts");
        w.share_process_state(process);
        w.record_window();
        Self {
            home,
            w,
            host: TestHost::default(),
        }
    }

    fn rec(&self) -> &Recorder {
        self.w.process_state().window_registry()
    }

    fn run(&mut self, action: &str) {
        self.w
            .perform(&mut self.host, &ActionRef::parse(action).unwrap())
            .expect(action);
    }

    fn until(&mut self, what: &str, mut f: impl FnMut(&mut Self) -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            self.w.on_wake(&mut self.host, Instant::now());
            if f(self) {
                return;
            }
            assert!(Instant::now() < end, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn text(&self, pane: PaneId) -> String {
        let t = self.w.pane_by_id(pane).expect("pane").lock();
        (0..t.size().rows)
            .filter_map(|r| {
                t.grid()
                    .active_row(r)
                    .map(|row| row.text().trim_end().to_owned())
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn ready(&mut self, pane: PaneId, word: &str) {
        self.until(word, |r| r.text(pane).contains(word));
    }

    fn file(&self) -> PathBuf {
        let id = self.rec().instance_id().expect("recording is on");
        self.home
            .0
            .join("state/windows")
            .join(format!("{}.reg", id.to_hex()))
    }

    /// Whether a write is due.
    fn due(&self) -> bool {
        self.rec().next_deadline().is_some()
    }

    /// Runs what is due, however far off, and reads the record.
    fn written(&self) -> Document {
        self.rec()
            .run_due_at(
                Instant::now() + Duration::from_secs(600),
                crate::window_registry::now_ms(),
            )
            .expect("the write");
        decode(&std::fs::read(self.file()).expect("a record")).expect("a valid record")
    }

    fn only(&self) -> WindowRecord {
        let mut doc = self.written();
        assert_eq!(doc.windows.len(), 1);
        doc.windows.remove(0)
    }
}

fn panes(w: &WindowRecord) -> &[PaneRecord] {
    match &w.kind {
        WindowKind::Plain { panes, .. } => panes,
        other => panic!("not a plain window: {other:?}"),
    }
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

fn names_in(dir: &Path) -> usize {
    std::fs::read_dir(dir).map_or(0, Iterator::count)
}

#[test]
fn a_name_the_record_takes_is_a_name_a_window_can_have() {
    for name in [
        "",
        "a",
        "work",
        "work-2",
        "a.b_c",
        ".hidden",
        "-dash",
        "with space",
        "sl/ash",
        "tmux:main",
        "caf\u{e9}",
        &"n".repeat(64),
        &"n".repeat(65),
    ] {
        assert_eq!(name_ok(name), super::promote::valid_name(name), "{name:?}");
    }
}

#[test]
fn the_record_holds_the_tabs_the_splits_and_the_folders_and_nothing_a_program_said() {
    // A title, a folder report for another place, a line of output, and
    // the command line itself all carry the same words.
    let said = format!(
        "printf '\\033]0;{SAID}\\007\\033]7;file://localhost/{SAID}\\007'; echo {SAID}; echo ready; exec cat"
    );
    let mut r = Rig::new(&[said.clone(), said.clone(), said]);
    let first = r.w.focused_pane();
    r.ready(first, "ready");
    r.until("the title", |r| r.w.title.contains(SAID));
    r.until("the folder report", |r| r.w.panes[&first].cwd.is_some());
    assert_eq!(panes(&r.only()).len(), 1);
    assert!(!r.due());
    r.run("new_tab");
    assert!(r.due(), "a new tab is written");
    assert_eq!(panes(&r.only()).len(), 2);
    r.run("split_right");
    assert!(r.due(), "a new split is written");
    for pane in r.w.pane_ids() {
        r.ready(pane, "ready");
        r.until("the folder report", |r| r.w.panes[&pane].cwd.is_some());
    }

    let w = r.only();
    let bytes = std::fs::read(r.file()).unwrap();
    assert!(!contains(&bytes, SAID.as_bytes()));
    assert!(!contains(&bytes, b"/bin/sh"));
    assert!(!contains(&bytes, b"exec cat"));
    let WindowKind::Plain {
        name,
        layout,
        panes,
    } = &w.kind
    else {
        panic!("not a plain window: {:?}", w.kind);
    };
    assert_eq!(name, r.w.window_name());
    assert_eq!(layout.tabs.len(), 2);
    assert_eq!(panes.len(), 3);
    let mut recorded: Vec<u64> = panes.iter().map(|p| p.pane).collect();
    recorded.sort_unstable();
    let mut shown: Vec<u64> = r.w.pane_ids().iter().map(|p| p.0).collect();
    shown.sort_unstable();
    assert_eq!(recorded, shown);
    // Where each program is, read from the program and not from what it
    // reported.
    let work = r.home.work();
    for p in panes {
        assert_eq!(p.folder.as_deref(), Some(work.as_str()));
        assert!(!p.custom_program);
    }
    assert_eq!((w.cols, w.rows), r.w.available_cells());
    assert_eq!(w.state, WindowState::Normal);
    assert!(!r.due(), "nothing more to write");
}

#[test]
fn a_pane_started_with_its_own_command_is_marked_and_keeps_its_folder() {
    let home = Home::new();
    let mut config = Config::default();
    config.window.padding = 0;
    let mut pane =
        Pane::spawn_local(home.options("echo ready; exec cat"), Arc::new(NoWake)).expect("spawn");
    pane.set_custom_program(true);
    let renderer = renderer(&config);
    let mut r = Rig::around(home, TerminalWindow::new(config, pane, renderer));
    let first = r.w.focused_pane();
    r.ready(first, "ready");
    let w = r.only();
    let work = r.home.work();
    assert_eq!(panes(&w).len(), 1);
    assert!(panes(&w)[0].custom_program);
    assert_eq!(panes(&w)[0].folder.as_deref(), Some(work.as_str()));
}

#[test]
fn a_new_size_is_written_once_it_has_settled_and_a_new_state_at_once() {
    let mut r = Rig::new(&["echo ready; exec cat".into()]);
    let first = r.w.focused_pane();
    r.ready(first, "ready");
    let before = r.only();
    assert!(!r.due());

    let mut backend = crabitty_render::SoftBackend::new();
    let mut img = crabitty_render::Image::new(1, 1);
    // The size is held back while the window is still being dragged.
    r.w.set_pty_resize_debounce(Duration::from_secs(60));
    r.w.surface_changed(&mut r.host, surface(800, 600));
    r.w.render(&mut backend, &mut img, Instant::now()).unwrap();
    assert!(!r.due(), "a size that may still change is not written");
    r.w.render(
        &mut backend,
        &mut img,
        Instant::now() + Duration::from_secs(61),
    )
    .unwrap();
    assert!(r.due());
    let after = r.only();
    assert_ne!((after.cols, after.rows), (before.cols, before.rows));
    assert_eq!((after.cols, after.rows), r.w.available_cells());
    r.w.render(
        &mut backend,
        &mut img,
        Instant::now() + Duration::from_secs(62),
    )
    .unwrap();
    assert!(!r.due(), "a frame of the same size is not a change");

    r.w.set_maximized(&mut r.host, true);
    assert!(r.due());
    assert_eq!(r.only().state, WindowState::Maximized);
    r.w.set_maximized(&mut r.host, true);
    assert!(!r.due());
    r.w.set_fullscreen(&mut r.host, true);
    assert_eq!(r.only().state, WindowState::Fullscreen);
    r.w.set_fullscreen(&mut r.host, false);
    assert_eq!(r.only().state, WindowState::Maximized);
}

#[test]
fn typing_has_the_folders_read_again_and_a_report_is_written_soon() {
    let mut r = Rig::new(&[
        "stty raw -echo; echo ready; head -c 1 >/dev/null; cd ../data; printf '\\033]7;file://localhost/elsewhere\\007'; echo moved; exec cat".into(),
    ]);
    let first = r.w.focused_pane();
    r.ready(first, "ready");
    let work = r.home.work();
    assert_eq!(panes(&r.only())[0].folder.as_deref(), Some(work.as_str()));
    assert!(!r.due(), "an idle window is never written again");

    r.w.handle_input(&mut r.host, InputEvent::Ime(ImeEvent::Commit("g".into())));
    assert!(r.due(), "typing arms the look at the folders");
    r.ready(first, "moved");
    let data = r.home.0.join("data");
    assert_eq!(
        panes(&r.only())[0].folder.as_deref(),
        Some(data.to_str().unwrap())
    );
}

fn monitor(connector: &str, description: &str) -> MonitorRecord {
    MonitorRecord {
        connector: connector.into(),
        description: description.into(),
    }
}

fn on_workspace(name: &str, number: Option<i32>) -> super::DesktopPlace {
    super::DesktopPlace {
        desktop: Desktop::Hyprland,
        workspace: Some(WorkspaceRecord {
            name: name.into(),
            number,
        }),
        floating: Some(true),
        position: Some((40, -20)),
        pixel_size: Some((800, 600)),
        state: None,
    }
}

#[test]
fn the_place_a_shell_tells_is_recorded_and_a_change_of_it_is_written() {
    let mut r = Rig::new(&["echo ready; exec cat".into()]);
    let first = r.w.focused_pane();
    r.ready(first, "ready");
    let before = r.only();
    assert_eq!(before.monitor, None);
    assert_eq!(before.desktop, None);

    r.w.set_monitor(Some(monitor("DP-1", "A monitor")));
    assert!(r.due());
    assert_eq!(r.only().monitor, Some(monitor("DP-1", "A monitor")));
    r.w.set_monitor(Some(monitor("DP-1", "A monitor")));
    assert!(!r.due(), "the same monitor is not a change");

    r.w.set_desktop_place(Some(on_workspace("3", Some(3))));
    assert!(r.due());
    let w = r.only();
    assert_eq!(w.desktop, Some(Desktop::Hyprland));
    assert_eq!(
        w.workspace,
        Some(WorkspaceRecord {
            name: "3".into(),
            number: Some(3)
        })
    );
    assert_eq!(w.floating, Some(true));
    assert_eq!(w.position, Some((40, -20)));
    assert_eq!(w.pixel_size, Some((800, 600)));
    assert_eq!(w.monitor, Some(monitor("DP-1", "A monitor")));
    r.w.set_desktop_place(Some(on_workspace("3", Some(3))));
    assert!(!r.due(), "the same place is not a change");

    r.w.set_desktop_place(None);
    r.w.set_monitor(None);
    assert!(r.due());
    let w = r.only();
    assert_eq!((w.monitor, w.workspace, w.desktop), (None, None, None));
    assert_eq!((w.floating, w.position, w.pixel_size), (None, None, None));
}

#[test]
fn the_state_a_desktop_reads_is_recorded_in_place_of_the_toolkits() {
    let mut r = Rig::new(&["echo ready; exec cat".into()]);
    let first = r.w.focused_pane();
    r.ready(first, "ready");
    // Hyprland tells the toolkit that every window is maximised.
    r.w.set_maximized(&mut r.host, true);
    assert!(r.due());
    assert_eq!(r.only().state, WindowState::Maximized);
    // Its adapter says the window is neither: that is recorded.
    r.w.set_desktop_place(Some(super::DesktopPlace {
        state: Some(WindowState::Normal),
        ..on_workspace("3", Some(3))
    }));
    assert!(r.due());
    assert_eq!(r.only().state, WindowState::Normal);
    r.w.set_desktop_place(Some(super::DesktopPlace {
        state: Some(WindowState::Maximized),
        ..on_workspace("3", Some(3))
    }));
    assert!(r.due());
    assert_eq!(r.only().state, WindowState::Maximized);
    // An adapter that reads no state leaves the toolkit's word.
    r.w.set_maximized(&mut r.host, false);
    r.w.set_desktop_place(Some(on_workspace("3", Some(3))));
    assert!(r.due());
    assert_eq!(r.only().state, WindowState::Normal);
}

/// What a desktop says goes into a record a later start reads and sends
/// back to a desktop. Whatever it says, the record stays one the store
/// accepts, and holds no name that could not be sent.
#[test]
fn a_place_that_breaks_the_record_s_rules_is_left_out() {
    let mut r = Rig::new(&["echo ready; exec cat".into()]);
    let first = r.w.focused_pane();
    r.ready(first, "ready");

    let long = "n".repeat(129);
    for connector in ["", "two words", "a\"b", "x\ny", long.as_str()] {
        r.w.set_monitor(Some(monitor(connector, "A monitor")));
        assert_eq!(r.only().monitor, None, "{connector:?}");
    }
    // A description is only shown: one that is not plain is dropped, the
    // monitor is kept.
    for description in ["a\u{1b}[31m", "b\nc", long.as_str()] {
        r.w.set_monitor(Some(monitor("DP-1", description)));
        assert_eq!(
            r.only().monitor,
            Some(monitor("DP-1", "")),
            "{description:?}"
        );
    }

    for (name, number) in [
        ("", Some(3)),
        ("two words", None),
        ("a\"b", None),
        (long.as_str(), None),
        ("3", Some(0)),
        ("3", Some(-4)),
    ] {
        r.w.set_desktop_place(Some(on_workspace(name, number)));
        let w = r.only();
        assert_eq!(w.workspace, None, "{name:?} {number:?}");
        // The rest of what the desktop told is kept.
        assert_eq!(w.desktop, Some(Desktop::Hyprland));
        assert_eq!(w.floating, Some(true));
    }
    for size in [(0, 600), (800, 0), (70_000, 600), (800, u32::MAX)] {
        let mut place = on_workspace("3", Some(3));
        place.pixel_size = Some(size);
        r.w.set_desktop_place(Some(place));
        let w = r.only();
        assert_eq!(w.pixel_size, None, "{size:?}");
        assert_eq!(w.position, Some((40, -20)));
    }
}

#[test]
fn a_window_on_a_session_is_recorded_by_the_session_s_name_only() {
    let home = Home::new();
    let mut config = Config::default();
    config.window.padding = 0;
    let pane = TerminalWindow::session_placeholder(&config, "Connecting", Arc::new(NoWake));
    let renderer = renderer(&config);
    let mut r = Rig::around(home, TerminalWindow::new(config, pane, renderer));
    assert!(matches!(r.only().kind, WindowKind::Plain { .. }));
    let link = FakeLink::default();
    r.w.attach_session(&mut r.host, Box::new(link));
    assert!(r.due());
    assert_eq!(
        r.only().kind,
        WindowKind::Session {
            name: "work".into(),
            read_only: false,
            independent: false,
        }
    );
    // Typing in it reads no folder: its programs are not this process's.
    r.w.handle_input(&mut r.host, InputEvent::Ime(ImeEvent::Commit("x".into())));
    assert!(!r.due());
}

#[test]
fn a_window_that_is_closed_leaves_the_record() {
    let mut r = Rig::new(&["echo ready; exec cat".into()]);
    let first = r.w.focused_pane();
    r.ready(first, "ready");
    assert_eq!(r.written().windows.len(), 1);
    r.w.shutdown();
    assert!(r.due());
    assert!(r.written().windows.is_empty());
    // The process ends with no window left: nothing is kept.
    r.rec().shutdown();
    assert_eq!(names_in(&r.home.0.join("state/windows")), 0);
}

#[test]
fn a_window_reports_nothing_while_recording_is_off() {
    let home = Home::new();
    let mut config = Config::default();
    config.window.padding = 0;
    let pane =
        Pane::spawn_local(home.options("echo ready; exec cat"), Arc::new(NoWake)).expect("spawn");
    let renderer = renderer(&config);
    let mut w = TerminalWindow::new(config, pane, renderer);
    w.disable_discovery();
    let process = ProcessState::with_manual_registry();
    w.share_process_state(process.clone());
    let rec = process.window_registry();
    let mut host = TestHost::default();
    w.record_window();
    w.set_maximized(&mut host, true);
    w.handle_input(&mut host, InputEvent::Ime(ImeEvent::Commit("x".into())));
    w.shutdown();
    assert!(rec.next_deadline().is_none());
    assert_eq!(rec.writes(), 0);
    assert_eq!(names_in(&home.0.join("state")), 0);
}
