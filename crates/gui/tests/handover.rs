//! A plain window handed to a real session daemon (a `TestDaemon` in this
//! process that serves the hand-over endpoint): the programs keep their
//! process ids and get no hang-up, the daemon's panes hold the history the
//! window had, input the window had not written yet arrives once, keys
//! typed meanwhile arrive once and in order, and a failure at any step
//! before the end leaves the window as it was. Also: the frames this side
//! writes are the frames the daemon reads, byte for byte.
//!
//! Every test that starts a program or a daemon runs itself again in a
//! child process whose home and whose configuration, data, state, cache
//! and runtime folders are private ones, with no session bus. Headless
//! (software renderer); never the user's daemon or runtime folder.
//!
//! Linux and macOS run every test (the programs are `/bin/sh` scripts).
//! Windows runs the frame tests and its own hand-over of a window whose
//! pane runs `cmd`, kept by a pane host.

#![cfg(any(target_os = "linux", target_os = "macos", windows))]
// Windows runs the frame tests and one hand-over: the helpers of the Unix
// hand-overs are not used there.
#![cfg_attr(windows, allow(dead_code, unused_imports))]

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_config::{ActionRef, Config};
use crabitty_core::jobs::JobsToken;
use crabitty_core::layout::PaneId;
use crabitty_core::render::{Image, Renderer, SoftBackend, SurfaceSize};
use crabitty_core::session::handover::{
    Bound, HandoverChannel, HandoverConnector, HandoverError, PaneOffer, PaneStart, Query, Reserve,
    Reserved,
};
use crabitty_core::session::{SessionConnector, SessionInfo, SessionLink};
use crabitty_core::{
    ClipboardKind, ClipboardToken, ExitStatus, Host, ImeEvent, InputEvent, Pane, PaneLaunch,
    PaneOptions, PointerShape, PromptId, Scale, TerminalWindow, Waker, WinSize,
};
use crabitty_gui::Connector;
use crabitty_gui::handover::wire as ours;
use crabitty_session_proto::ids::{Instance, PaneId as WirePane, SessionId, TabId as WireTab};
use crabitty_session_proto::intent::SizePolicy;
use crabitty_session_proto::layout::{LayoutDoc, Node, PaneFacts, Progress, TabDoc};
use crabitty_sessiond::testing::{TestDaemon, TestOptions};
use crabitty_sessiond::upgrade::wire as base;
use crabitty_sessiond::upgrade::wire::adopt as theirs;
use crabitty_text::{FontConfig, FontSystem, Hinting};

const T: Duration = Duration::from_secs(20);

/// A job-report secret of the right shape.
const TOKEN: &str = "0123456789abcdef0123456789abcdef";

// ------------------------------------------------------------ private folders

/// Set in the child that runs a test's body.
const PRIVATE: &str = "HANDOVER_TEST_PRIVATE";

/// The folders a desktop session names, each private in the child.
const FOLDERS: [(&str, &str); 6] = [
    ("HOME", "home"),
    ("XDG_CONFIG_HOME", "config"),
    ("XDG_DATA_HOME", "data"),
    ("XDG_STATE_HOME", "state"),
    ("XDG_CACHE_HOME", "cache"),
    ("XDG_RUNTIME_DIR", "run"),
];

/// Windows: the account's folders as the system names them, each private
/// in the child too.
#[cfg(windows)]
const WINDOWS_FOLDERS: [(&str, &str); 3] = [
    ("USERPROFILE", "home"),
    ("APPDATA", "config"),
    ("LOCALAPPDATA", "data"),
];

/// Makes a private folder (only this account may open it, on Unix).
fn make_private(p: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(p)
            .expect("a private folder");
    }
    #[cfg(windows)]
    std::fs::create_dir_all(p).expect("a private folder");
}

/// `true` in the child that runs `test`'s body. Otherwise runs this test
/// again in a child with private folders and nothing else of this
/// process's environment, checks that it passed, and returns `false`.
fn private(test: &str) -> bool {
    if std::env::var_os(PRIVATE).is_some() {
        return true;
    }
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("gui-handover-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    make_private(&dir);
    let mut child = std::process::Command::new(std::env::current_exe().expect("this test"));
    child
        .args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env_clear()
        .env(PRIVATE, "1");
    #[cfg(unix)]
    child.env("PATH", "/usr/local/bin:/usr/bin:/bin").env(
        "DBUS_SESSION_BUS_ADDRESS",
        "unix:path=/nonexistent/session-bus",
    );
    // Windows: what any program needs to start (the system's folders and
    // the search path), nothing of the account's own.
    #[cfg(windows)]
    for var in [
        "PATH",
        "SystemRoot",
        "windir",
        "ComSpec",
        "PATHEXT",
        "SystemDrive",
    ] {
        if let Some(v) = std::env::var_os(var) {
            child.env(var, v);
        }
    }
    for (var, sub) in FOLDERS {
        make_private(&dir.join(sub));
        child.env(var, dir.join(sub));
    }
    #[cfg(windows)]
    {
        for (var, sub) in WINDOWS_FOLDERS {
            child.env(var, dir.join(sub));
        }
        make_private(&dir.join("temp"));
        child
            .env("TEMP", dir.join("temp"))
            .env("TMP", dir.join("temp"));
    }
    let skip_log = crabitty_sessiond::testing::skip_log_variable();
    for var in ["RUST_BACKTRACE", "LD_LIBRARY_PATH", skip_log.as_str()] {
        if let Some(v) = std::env::var_os(var) {
            child.env(var, v);
        }
    }
    let out = child.output().expect("the child runs");
    let _ = std::fs::remove_dir_all(&dir);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "{test} failed in its private folders:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    false
}

/// The child's private home.
fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").expect("a private home"))
}

/// A program on a terminal of its own that sees the private folders only.
#[cfg(unix)]
fn options(script: &str) -> PaneOptions {
    let mut env: Vec<(OsString, Option<OsString>)> =
        vec![("PATH".into(), Some("/usr/local/bin:/usr/bin:/bin".into()))];
    for (var, _) in FOLDERS {
        env.push((var.into(), Some(std::env::var_os(var).expect("private"))));
    }
    PaneOptions {
        command: crabitty_pty::Command {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            cwd: Some(home()),
            inherit_env: false,
            env,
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

/// Windows: `cmd` running `line` and then waiting at its prompt, in the
/// private home, with the private environment this child has.
#[cfg(windows)]
fn options(line: &str) -> PaneOptions {
    PaneOptions {
        command: crabitty_pty::Command {
            program: "cmd.exe".into(),
            args: vec!["/d".into(), "/q".into(), "/k".into(), line.into()],
            cwd: Some(home()),
            inherit_env: true,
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

// ------------------------------------------------------------------- programs

/// Prints two hundred lines and then waits; says when a hang-up arrives.
fn quiet(tag: &str) -> String {
    format!(
        "trap 'echo hup >> \"$HOME/hup-{tag}\"; exit 0' HUP; echo ready-{tag}; seq 1 200; \
         echo done-{tag}; while :; do sleep 600; done"
    )
}

/// Reads nothing until `go` exists in the home, then writes all it is
/// sent to `got`.
const SINK: &str = "stty raw -echo; echo sink-ready; \
                    while [ ! -e \"$HOME/go\" ]; do sleep 0.05; done; exec cat > \"$HOME/got\"";

/// Echoes what is typed, byte for byte; says when a hang-up arrives.
fn echo(tag: &str) -> String {
    format!("trap 'echo hup >> \"$HOME/hup-{tag}\"; exit 0' HUP; stty raw -echo; echo ready; cat")
}

/// Counts on, twenty times a second.
const TICK: &str = "i=0; while :; do i=$((i+1)); echo tick $i; sleep 0.05; done";

/// How many lines the flood prints.
const FLOOD: usize = 3000;

/// Waits for `go-<tag>` in the home, then prints `n1` to `n3000` as fast
/// as it can; says when a hang-up arrives.
fn flood(tag: &str) -> String {
    format!(
        "trap 'echo hup >> \"$HOME/hup-{tag}\"; exit 0' HUP; echo flood-ready; \
         while [ ! -e \"$HOME/go-{tag}\" ]; do sleep 0.05; done; \
         i=0; while [ $i -lt {FLOOD} ]; do i=$((i+1)); echo n$i; done; echo flood-done; \
         while :; do sleep 600; done"
    )
}

// --------------------------------------------------------------------- the tap

/// What the test said to the daemon in place of the window.
const STOP: &str = "The test stopped the hand-over.";

/// Where the tap breaks a hand-over.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Fault {
    #[default]
    None,
    /// The reservation fails.
    Reserve,
    /// The layout cannot be sent.
    Session,
    /// The pane at this place cannot be sent.
    Pane(usize),
    /// The window stops in place of saying that every pane was sent.
    End,
    /// The daemon takes the session, and its answer is lost.
    LoseBound,
    /// The daemon is told to stop, and the window hears nothing.
    LoseRefused,
}

#[derive(Default)]
struct Log {
    /// Every name asked for.
    names: Vec<String>,
    /// Each pane sent: its id at the daemon and its program's process id.
    panes: Vec<(u64, u32)>,
    /// How often the window looked whether the daemon still runs.
    asked: u32,
}

#[derive(Default)]
struct TapState {
    fault: Mutex<Fault>,
    /// The transfer waits at its next waiting place while this is set.
    hold: AtomicBool,
    /// The transfer waits now.
    waiting: AtomicBool,
    /// Questions about a lost answer fail while this is set.
    hold_query: AtomicBool,
    log: Mutex<Log>,
}

impl TapState {
    fn fault(&self) -> Fault {
        *self.fault.lock().unwrap()
    }

    fn set_fault(&self, f: Fault) {
        *self.fault.lock().unwrap() = f;
    }

    fn asked(&self) -> u32 {
        self.log.lock().unwrap().asked
    }

    fn panes(&self) -> Vec<(u64, u32)> {
        self.log.lock().unwrap().panes.clone()
    }

    fn pause(&self) {
        if !self.hold.load(Ordering::SeqCst) {
            return;
        }
        self.waiting.store(true, Ordering::SeqCst);
        let end = Instant::now() + Duration::from_secs(30);
        while self.hold.load(Ordering::SeqCst) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(2));
        }
        self.waiting.store(false, Ordering::SeqCst);
    }
}

/// The shell's own way to the daemon, with a test's hand on it.
struct Tap {
    inner: Connector,
    state: Arc<TapState>,
}

impl HandoverConnector for Tap {
    fn connect(&self) -> Result<Box<dyn HandoverChannel>, HandoverError> {
        let inner = HandoverConnector::connect(&self.inner)?;
        Ok(Box::new(TapLine {
            inner,
            state: self.state.clone(),
            sent: 0,
        }))
    }

    fn attach(&self, name: &str, waker: Arc<dyn Waker>) -> Result<Box<dyn SessionLink>, String> {
        HandoverConnector::attach(&self.inner, name, waker)
    }
}

struct TapLine {
    inner: Box<dyn HandoverChannel>,
    state: Arc<TapState>,
    sent: usize,
}

fn stop() -> HandoverError {
    HandoverError::Failed(STOP.into())
}

fn lost() -> HandoverError {
    HandoverError::Channel("The test lost the answer.".into())
}

impl HandoverChannel for TapLine {
    fn reserve(&mut self, r: &Reserve) -> Result<Reserved, HandoverError> {
        if self.state.fault() == Fault::Reserve {
            // Nothing is paused yet: the window reads on while it waits.
            self.state.pause();
            return Err(stop());
        }
        self.state.log.lock().unwrap().names.push(r.name.clone());
        self.inner.reserve(r)
    }

    fn send_session(&mut self, doc: LayoutDoc, facts: Vec<PaneStart>) -> Result<(), HandoverError> {
        // Every pane is paused here.
        self.state.pause();
        if self.state.fault() == Fault::Session {
            return Err(stop());
        }
        self.inner.send_session(doc, facts)
    }

    fn send_pane(&mut self, p: &PaneOffer<'_>) -> Result<(), HandoverError> {
        if self.state.fault() == Fault::Pane(self.sent) {
            return Err(stop());
        }
        self.inner.send_pane(p)?;
        let pid = p.quiet.fds.as_ref().map_or(0, |f| f.pid);
        self.state.log.lock().unwrap().panes.push((p.pane, pid));
        self.sent += 1;
        Ok(())
    }

    fn end(&mut self) -> Result<Bound, HandoverError> {
        match self.state.fault() {
            Fault::End => {
                self.inner.abandon(STOP);
                Err(stop())
            }
            Fault::LoseBound => {
                self.inner.end()?;
                Err(lost())
            }
            Fault::LoseRefused => {
                self.inner.abandon(STOP);
                Err(lost())
            }
            _ => self.inner.end(),
        }
    }

    fn abandon(&mut self, why: &str) {
        self.inner.abandon(why);
    }

    fn query(&mut self, session: u64) -> Result<Query, HandoverError> {
        if self.state.hold_query.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(10));
            return Err(lost());
        }
        self.inner.query(session)
    }

    fn daemon_exited(&mut self, wait: Duration) -> bool {
        self.state.log.lock().unwrap().asked += 1;
        self.inner
            .daemon_exited(wait.min(Duration::from_millis(50)))
    }
}

// ------------------------------------------------------------------ the window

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
    fn request_window(&mut self, _: crabitty_core::instance::WindowRequest) {}
}

/// A daemon that takes windows, in this process, in a private folder.
fn daemon() -> TestDaemon {
    TestDaemon::start_with(TestOptions {
        handover: true,
        ..TestOptions::default()
    })
    .expect("a test daemon")
}

/// The shell's way to `td`.
fn door(td: &TestDaemon) -> Connector {
    Connector::new(&Config::default()).with_endpoint(td.endpoint())
}

fn sessions(td: &TestDaemon) -> Vec<SessionInfo> {
    SessionConnector::list(&door(td), None).expect("the daemon lists its sessions")
}

struct Win {
    window: TerminalWindow,
    host: TestHost,
    backend: SoftBackend,
    tap: Arc<TapState>,
}

impl Win {
    /// A plain window whose first pane runs `scripts[0]`; each pane made
    /// later runs the next script. Its way to a daemon leads to `td`.
    fn open(td: &TestDaemon, scripts: &[String], launch: Option<PaneLaunch>) -> Self {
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
        .expect("the test font");
        let surface = SurfaceSize {
            width: 1000,
            height: 700,
            scale: Scale(1.0),
        };
        let waker: Arc<dyn Waker> = Arc::new(CountWaker::default());
        let mut pane =
            Pane::spawn_local(options(&scripts[0]), waker.clone()).expect("the first program");
        if let Some(l) = launch {
            pane.set_launch(l);
        }
        let renderer = Renderer::new(
            fonts,
            crabitty_core::apply::render_options(&config),
            surface,
        );
        let mut window = TerminalWindow::new(config, pane, renderer);
        window.disable_discovery();
        let tap = Arc::new(TapState::default());
        window.set_handover_connector(Some(Arc::new(Tap {
            inner: door(td),
            state: tap.clone(),
        })));
        let mut rest: VecDeque<PaneOptions> = scripts[1..].iter().map(|s| options(s)).collect();
        window.set_pane_spawner(Box::new(move |_| {
            let o = rest.pop_front().expect("a script for the new pane");
            Pane::spawn_local(o, waker.clone())
        }));
        Self {
            window,
            host: TestHost::default(),
            backend: SoftBackend::new(),
            tap,
        }
    }

    fn run(&mut self, action: &str) {
        self.window
            .perform(&mut self.host, &ActionRef::parse(action).unwrap())
            .unwrap_or_else(|e| panic!("{action}: {e:?}"));
    }

    fn wake(&mut self) {
        self.window.on_wake(&mut self.host, Instant::now());
    }

    fn frame(&mut self) -> Image {
        self.wake();
        let mut img = Image::new(1, 1);
        self.window
            .render(&mut self.backend, &mut img, Instant::now())
            .expect("the software backend draws");
        img
    }

    fn until(&mut self, what: &str, mut f: impl FnMut(&mut Self) -> bool) {
        let end = Instant::now() + T;
        loop {
            self.wake();
            if f(self) {
                return;
            }
            if Instant::now() >= end {
                // What the focused pane shows, so that a wait for text
                // that never came says what came instead.
                let shown = self.text(self.window.focused_pane());
                panic!(
                    "timed out waiting for {what}; banner: {:?}; the focused pane shows: {shown:?}",
                    self.window.banner()
                );
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Lets the window work for a while.
    fn idle(&mut self, d: Duration) {
        let end = Instant::now() + d;
        while Instant::now() < end {
            self.wake();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn text(&self, pane: PaneId) -> String {
        self.window
            .pane_by_id(pane)
            .map_or_else(String::new, pane_text)
    }

    fn ready(&mut self, pane: PaneId, word: &str) {
        self.until(word, |w| w.text(pane).contains(word));
    }

    /// Types into the focused pane, as the keyboard does. The text goes in
    /// as an input method's commit, and the window drops every control
    /// character of a commit (a line break or an escape never comes from
    /// one): Enter is a key press ([`Win::press_enter`]).
    fn type_text(&mut self, text: &str) {
        assert!(
            !text.chars().any(char::is_control),
            "a commit never carries a control character: press the key instead"
        );
        self.window.handle_input(
            &mut self.host,
            InputEvent::Ime(ImeEvent::Commit(text.into())),
        );
    }

    /// Windows: presses and releases Enter in the focused pane, as the
    /// keyboard does.
    #[cfg(windows)]
    fn press_enter(&mut self) {
        use crabitty_core::KeyInput;
        use crabitty_vt_core::input::{Key, KeyEvent, KeyEventKind, Modifiers, NamedKey};
        for kind in [KeyEventKind::Press, KeyEventKind::Release] {
            self.window.handle_input(
                &mut self.host,
                InputEvent::Key(KeyInput {
                    event: KeyEvent {
                        key: Key::Named(NamedKey::Enter),
                        mods: Modifiers::NONE,
                        kind,
                        shifted: None,
                        base_layout: None,
                        text: String::new(),
                    },
                    physical: None,
                }),
            );
        }
    }

    /// Every pane: the ones in tabs, then the parked ones.
    fn all(&self) -> Vec<PaneId> {
        let mut ids = self.window.pane_ids();
        ids.extend(self.window.parked_panes());
        ids
    }

    fn pid(&self, pane: PaneId) -> u32 {
        self.window
            .pane_by_id(pane)
            .and_then(Pane::process_id)
            .expect("the pane's program")
    }

    fn pids(&self) -> Vec<u32> {
        self.all().into_iter().map(|p| self.pid(p)).collect()
    }

    /// What every pane holds, by its program's process id, once nothing
    /// changes any more.
    fn settled(&mut self) -> HashMap<u32, Held> {
        let mut last = self.held();
        let mut same = 0;
        let end = Instant::now() + T;
        while same < 3 {
            assert!(Instant::now() < end, "the panes never came to rest");
            self.idle(Duration::from_millis(150));
            let now = self.held();
            same = if now == last { same + 1 } else { 0 };
            last = now;
        }
        last
    }

    fn held(&self) -> HashMap<u32, Held> {
        self.all()
            .into_iter()
            .map(|id| {
                let p = self.window.pane_by_id(id).expect("pane");
                let (digest, size) = {
                    let t = p.lock();
                    (t.digest(), (t.size().cols, t.size().rows))
                };
                let held = Held {
                    digest,
                    size,
                    text: pane_text(p),
                    queued: p.queued_input_bytes(),
                };
                (self.pid(id), held)
            })
            .collect()
    }
}

/// What a pane holds.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Held {
    digest: u64,
    size: (u16, u16),
    text: String,
    queued: usize,
}

/// The pane's history and screen, oldest line first, without the empty
/// lines at the end.
fn pane_text(p: &Pane) -> String {
    let t = p.lock();
    let g = t.grid();
    let mut lines: Vec<String> = (0..g.history_len())
        .filter_map(|i| g.history_row(i))
        .map(|r| r.text().trim_end().to_owned())
        .collect();
    lines.extend(
        (0..t.size().rows)
            .filter_map(|r| g.active_row(r))
            .map(|r| r.text().trim_end().to_owned()),
    );
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines.join("\n")
}

/// The numbers of the `tick` lines of `text`, without the last one (it
/// may be half written).
fn ticks(text: &str) -> Vec<u64> {
    let mut t: Vec<u64> = text
        .lines()
        .filter_map(|l| l.strip_prefix("tick "))
        .filter_map(|n| n.parse().ok())
        .collect();
    t.pop();
    t
}

fn counts_from_one(t: &[u64]) -> bool {
    t.iter().copied().eq(1..=t.len() as u64)
}

/// How much of a frame is not its most common colour (every third pixel
/// of every third row).
fn ink(img: &Image) -> usize {
    let mut seen: HashMap<[u8; 4], usize> = HashMap::new();
    let mut n = 0;
    for y in (0..img.height as usize).step_by(3) {
        for x in (0..img.width as usize).step_by(3) {
            let at = (y * img.width as usize + x) * 4;
            let px: [u8; 4] = img.pixels[at..at + 4].try_into().unwrap();
            *seen.entry(px).or_default() += 1;
            n += 1;
        }
    }
    n - seen.values().copied().max().unwrap_or(0)
}

/// Whether process `pid` runs: Linux reads `/proc` (a process that ended
/// and was not collected yet is listed as a zombie), macOS its process
/// table, Windows whether the system still names the process's image.
fn runs(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|s| s.rsplit(") ").next().map(|r| !r.starts_with('Z')))
            .unwrap_or(false)
    }
    #[cfg(target_os = "macos")]
    {
        crabitty_pty::process::facts(pid).is_ok_and(|f| f.is_some_and(|f| !f.ended))
    }
    #[cfg(windows)]
    {
        crabitty_pty::winprocess::image_name(pid).is_some()
    }
}

fn eventually(what: &str, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + T;
    while !f() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn hung_up(tag: &str) -> bool {
    home().join(format!("hup-{tag}")).exists()
}

/// What the daemon's pane `wire` holds, once the daemon runs it.
fn daemon_text(td: &TestDaemon, wire: u64) -> String {
    let h = td
        .handle()
        .panes()
        .get(WirePane(wire))
        .expect("the daemon runs the pane");
    let p = h.pane();
    pane_text(&p)
}

/// The daemon runs every pane the window sent, each with the process the
/// window had.
fn same_processes(td: &TestDaemon, sent: &[(u64, u32)], pids: &[u32]) {
    let theirs: HashSet<u32> = sent.iter().map(|(_, pid)| *pid).collect();
    let ours: HashSet<u32> = pids.iter().copied().collect();
    assert_eq!(theirs, ours, "every program was sent, once");
    assert_eq!(sent.len(), pids.len());
    for (wire, pid) in sent {
        let h = td
            .handle()
            .panes()
            .get(WirePane(*wire))
            .expect("the daemon runs the pane");
        assert_eq!(h.pid(), Some(*pid), "pane {wire}");
        assert!(runs(*pid), "pane {wire}");
    }
}

/// The end of a test: the daemon goes, and with it every program it ran.
fn finish(td: TestDaemon, pids: &[u32]) {
    drop(td);
    eventually("the programs to end with their daemon", || {
        pids.iter().all(|p| !runs(*p))
    });
}

// ------------------------------------------------------------------- the wire

fn layout() -> LayoutDoc {
    LayoutDoc {
        rev: 1,
        daemon_now_ms: 0,
        session: SessionId(9),
        name: "work-7".into(),
        cols: 120,
        rows: 40,
        policy: SizePolicy::Smallest,
        tabs: vec![TabDoc {
            id: WireTab(21),
            name: None,
            root: Node::Leaf(WirePane(31)),
            focused: WirePane(31),
            zoomed: None,
            history: Vec::new(),
            bell: false,
            activity: false,
            progress: Progress::None,
        }],
        active_tab: WireTab(21),
        tray: Vec::new(),
        panes: vec![PaneFacts {
            pane: WirePane(31),
            instance: Instance(1),
            profile: None,
            program: "sh".into(),
            integrated: false,
            exited: None,
            command_since_ms: None,
            program_running: None,
            monitor_activity: false,
            monitor_silence_s: 0,
        }],
    }
}

fn pane_frame(live: bool) -> ours::PaneMsg {
    ours::PaneMsg {
        session: 9,
        pane: 31,
        size: [120, 40, 960, 800],
        launch: ours::LaunchMsg {
            profile: Some("dev".into()),
            integrated: true,
            integration_error: None,
            warning: Some("a warning".into()),
            program: "sh".into(),
            jobs_token: live.then(|| TOKEN.to_owned()),
        },
        pid: if live { 4243 } else { 0 },
        live,
        exited: (!live).then_some((Some(0), None)),
        pending_input: b"typed and not yet written".to_vec(),
        snapshot: vec![7; 300],
    }
}

/// One of every kind the window sends.
fn to_daemon() -> Vec<ours::Msg> {
    vec![
        ours::Msg::Hello(ours::Hello {
            magic: ours::MAGIC,
            version: ours::VERSION,
            pid: 4242,
            app_version: "1.2.3".into(),
            conformance_rev: 7,
            saved_state_version: 3,
        }),
        ours::Msg::Reserve(ours::Reserve {
            name: "work-7".into(),
            cols: 120,
            rows: 40,
            tabs: 1,
            panes: 1,
            parked: 0,
        }),
        ours::Msg::Session(Box::new(ours::SessionDoc {
            doc: layout(),
            facts: vec![ours::PaneStart {
                pane: 31,
                profile: Some("dev".into()),
                argv: Vec::new(),
                cwd: Some("/tmp".into()),
                title: "sh".into(),
            }],
        })),
        ours::Msg::Pane(pane_frame(true)),
        ours::Msg::Pane(pane_frame(false)),
        ours::Msg::PaneAt(pane_frame(true), 1_733_000_000_000_000),
        ours::Msg::PaneHosted(
            pane_frame(true),
            crabitty_pty::hostwire::HostClaim {
                host_pid: 77,
                pipe: crabitty_pty::hostwire::control_pipe_name("d", "S-1-5-21-1-2-3-1001", "0a1b"),
                token: crabitty_pty::hostwire::Token([5; crabitty_pty::hostwire::TOKEN_LEN]),
                child_pid: 4243,
            },
        ),
        ours::Msg::End,
        ours::Msg::Query { session: 9 },
        ours::Msg::Failed("stopped".into()),
        ours::Msg::ReserveFree(ours::Reserve {
            name: "work".into(),
            cols: 120,
            rows: 40,
            tabs: 1,
            panes: 1,
            parked: 0,
        }),
        ours::Msg::PaneRemote(ours::PaneRemoteMsg {
            session: 9,
            pane: 31,
            remote: crabitty_session_proto::remote::RemoteSpawn {
                alias: "web".into(),
                wsl_distro: None,
                marks: crabitty_session_proto::remote::SshMarks::Posix,
                target: Some("me@web:22".into()),
                jump: None,
                group: Some("Clients".into()),
                source: "dev.example.ssh".into(),
            },
            marked: true,
        }),
    ]
}

/// One of every kind the daemon sends.
fn from_daemon() -> Vec<theirs::Msg> {
    let mut all = vec![
        theirs::Msg::Welcome(theirs::Welcome {
            version: theirs::VERSION,
            conformance_rev: 7,
            saved_state_version: 3,
        }),
        theirs::Msg::Reserved(theirs::Reserved {
            session: 9,
            tab_ids: vec![21, 22],
            pane_ids: vec![31, 32, 33],
        }),
        theirs::Msg::Bound {
            session: 9,
            not_started: vec![33],
        },
        theirs::Msg::Failed("no".into()),
        theirs::Msg::Unknown,
        theirs::Msg::ReservedAs {
            name: "work-2".into(),
            reserved: theirs::Reserved {
                session: 9,
                tab_ids: vec![21],
                pane_ids: vec![31],
            },
        },
    ];
    for reason in [
        theirs::RefuseReason::NameTaken,
        theirs::RefuseReason::Limits,
        theirs::RefuseReason::Busy,
        theirs::RefuseReason::Version,
        theirs::RefuseReason::Other,
    ] {
        all.push(theirs::Msg::Refused {
            reason,
            text: "why".into(),
        });
    }
    all
}

/// Who sends a kind. Without a catch-all arm: a kind added to the daemon's
/// side stops this file from building until this side has it too.
fn window_sends(m: &theirs::Msg) -> bool {
    match m {
        theirs::Msg::Hello(_)
        | theirs::Msg::Reserve(_)
        | theirs::Msg::ReserveFree(_)
        | theirs::Msg::Session(_)
        | theirs::Msg::Pane(_)
        | theirs::Msg::PaneAt(..)
        | theirs::Msg::PaneHosted(..)
        | theirs::Msg::PaneRemote(_)
        | theirs::Msg::End
        | theirs::Msg::Query { .. }
        | theirs::Msg::Failed(_) => true,
        theirs::Msg::Welcome(_)
        | theirs::Msg::Refused { .. }
        | theirs::Msg::Reserved(_)
        | theirs::Msg::ReservedAs { .. }
        | theirs::Msg::Bound { .. }
        | theirs::Msg::Unknown => false,
    }
}

#[test]
fn both_sides_agree_on_the_endpoints_numbers() {
    assert_eq!(ours::MAGIC, theirs::MAGIC);
    assert_eq!(ours::VERSION, theirs::VERSION);
    assert_eq!(ours::MAX_FRAME, base::MAX_FRAME);
    assert_eq!(ours::MAX_SMALL_FRAME, base::MAX_SMALL_FRAME);
    assert_eq!(ours::MAX_SESSION_FRAME, theirs::MAX_SESSION_FRAME);
    assert_eq!(ours::MAX_PENDING_INPUT, base::MAX_PENDING_INPUT);
    assert_eq!(ours::MAX_TEXT, base::MAX_TEXT);
    assert_eq!(ours::MAX_TABS, theirs::MAX_TABS as usize);
    assert_eq!(ours::MAX_NAME, theirs::MAX_NAME);
    assert_eq!(ours::MAX_WINDOW_PANES, theirs::MAX_WINDOW_PANES as usize);
}

#[test]
fn the_daemon_reads_every_frame_the_window_writes() {
    let mut kinds = HashSet::new();
    for m in to_daemon() {
        let frame = ours::encode(&m).expect("the frame fits");
        let len = u32::from_le_bytes(frame[..4].try_into().unwrap()) as usize;
        assert_eq!(len, frame.len() - 4, "{m:?}");
        let seen = theirs::decode(&frame[4..], m.fds())
            .unwrap_or_else(|e| panic!("the daemon does not read {m:?}: {e:?}"));
        assert!(window_sends(&seen), "{seen:?}");
        assert_eq!(format!("{seen:?}"), format!("{m:?}"));
        let back = theirs::encode(&seen).expect("the frame fits");
        assert_eq!(back[..], frame[..], "{m:?}");
        kinds.insert(std::mem::discriminant(&seen));
    }
    assert_eq!(kinds.len(), 11, "one of every kind the window sends");
}

#[test]
fn the_window_reads_every_frame_the_daemon_writes() {
    let mut kinds = HashSet::new();
    for m in from_daemon() {
        assert!(
            !window_sends(&m) || matches!(m, theirs::Msg::Failed(_)),
            "{m:?}"
        );
        let frame = theirs::encode(&m).expect("the frame fits");
        let seen = ours::decode(&frame[4..])
            .unwrap_or_else(|e| panic!("the window does not read {m:?}: {e:?}"));
        assert_eq!(seen.fds(), 0);
        assert_eq!(format!("{seen:?}"), format!("{m:?}"));
        let back = ours::encode(&seen).expect("the frame fits");
        assert_eq!(back[..], frame[..], "{m:?}");
        kinds.insert(std::mem::discriminant(&m));
    }
    assert_eq!(kinds.len(), 7, "one of every kind the daemon sends");
}

#[test]
fn a_panes_job_report_secret_is_in_the_frame_the_daemon_reads() {
    let m = ours::Msg::Pane(pane_frame(true));
    let frame = ours::encode(&m).expect("the frame fits");
    let theirs::Msg::Pane(p) = theirs::decode(&frame[4..], 2).expect("the daemon reads it") else {
        panic!("not a pane");
    };
    assert_eq!(p.launch.jobs_token.as_deref(), Some(TOKEN));
    assert!(p.live);
    assert_eq!(p.pid, 4243);
    assert_eq!(p.pending_input, b"typed and not yet written");

    // A pane without one says so.
    let m = ours::Msg::Pane(pane_frame(false));
    let frame = ours::encode(&m).expect("the frame fits");
    let theirs::Msg::Pane(p) = theirs::decode(&frame[4..], 0).expect("the daemon reads it") else {
        panic!("not a pane");
    };
    assert_eq!(p.launch.jobs_token, None);
}

// ---------------------------------------------------------------- end to end

#[cfg(unix)]
#[test]
fn detaching_hands_every_program_to_the_daemon_untouched() {
    if !private("detaching_hands_every_program_to_the_daemon_untouched") {
        return;
    }
    let td = daemon();
    // Two tabs, three splits in the second, and a parked pane (its slot
    // closes: the other panes of the tab take its space).
    let scripts = [
        SINK.to_owned(),
        quiet("a"),
        quiet("b"),
        quiet("c"),
        quiet("d"),
    ];
    let launch = PaneLaunch {
        program: "sh".into(),
        jobs_token: JobsToken::from_text(TOKEN),
        ..PaneLaunch::default()
    };
    assert!(launch.jobs_token.is_some());
    let mut w = Win::open(&td, &scripts, Some(launch));
    let sink = w.window.focused_pane();
    w.ready(sink, "sink-ready");
    let sink_pid = w.pid(sink);

    // More input than the terminal takes while its program reads nothing:
    // the rest waits in the window.
    let mut typed = Vec::new();
    let mut n = 0u32;
    while typed.len() < (2 << 20) {
        n += 1;
        typed.extend_from_slice(format!("line {n:07} of the input nobody read yet\n").as_bytes());
    }
    w.window
        .pane_by_id(sink)
        .expect("the sink")
        .write(typed.clone());

    w.run("new_tab");
    w.run("split_right");
    w.run("split_down");
    w.run("split_right");
    w.run("park_pane");
    assert_eq!(w.window.tabs().len(), 2);
    assert_eq!(w.window.pane_ids().len(), 4);
    assert_eq!(w.window.parked_panes().len(), 1);
    // Each tab is shown once more, so that every pane has the size the
    // window gives it now that the tab strip and the tray are there.
    w.run("next_tab");
    w.frame();
    w.run("next_tab");
    w.frame();
    w.until("every program to be ready", |w| {
        w.all()
            .into_iter()
            .filter(|p| *p != sink)
            .all(|p| w.text(p).contains("done-"))
    });
    let before = w.settled();
    assert_eq!(before.len(), 5);
    assert!(
        before[&sink_pid].queued > 0,
        "input waits in the window for the program to read"
    );
    let pids = w.pids();
    let name = w.window.window_name().to_owned();

    w.run("session_detach");
    assert!(w.window.handover_active());
    w.until("the window to close", |w| w.host.closed);

    let listed = sessions(&td);
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0].name, name);
    assert_eq!(listed[0].tabs, 2);
    assert_eq!(listed[0].clients, 0);

    let sent = w.tap.panes();
    same_processes(&td, &sent, &pids);
    // The history is the window's in every pane. The whole state is the
    // window's wherever the daemon kept the pane's size: it lays a session
    // out in cells, so the second half of a split can be a cell smaller
    // than it was between the window's thin dividers, and a parked pane
    // gets the whole area.
    let mut table = Vec::new();
    let mut kept = 0;
    for (wire, pid) in &sent {
        let h = td
            .handle()
            .panes()
            .get(WirePane(*wire))
            .expect("the daemon runs the pane");
        let p = h.pane();
        let was = &before[pid];
        let (digest, size) = {
            let t = p.lock();
            (t.digest(), (t.size().cols, t.size().rows))
        };
        table.push(format!(
            "pane {wire}: window {:?}, daemon {size:?}, state {}",
            was.size,
            digest == was.digest
        ));
        assert!(pane_text(&p) == was.text, "pane {wire}: its history");
        if size == was.size {
            assert_eq!(digest, was.digest, "pane {wire}: its state");
            kept += 1;
        }
        // The secret its shell reports jobs with came along, and only
        // where there was one.
        let token = p.launch().jobs_token.as_ref().map(JobsToken::as_str);
        if *pid == sink_pid {
            assert_eq!(token, Some(TOKEN), "pane {wire}");
        } else {
            assert_eq!(token, None, "pane {wire}");
        }
    }
    assert!(kept >= 3, "{}", table.join("\n"));

    // The window side goes away; the programs live, and none was told
    // that its terminal went.
    drop(w);
    std::thread::sleep(Duration::from_millis(300));
    for pid in &pids {
        assert!(runs(*pid), "process {pid}");
    }
    for tag in ["a", "b", "c", "d"] {
        assert!(!hung_up(tag), "program {tag} got a hang-up");
    }

    // The input the window had not written arrives, once and whole.
    std::fs::write(home().join("go"), b"").expect("the sign to read");
    let got = home().join("got");
    eventually("the unwritten input to arrive", || {
        std::fs::metadata(&got).is_ok_and(|m| m.len() >= typed.len() as u64)
    });
    std::thread::sleep(Duration::from_millis(300));
    let arrived = std::fs::read(&got).expect("what the program read");
    assert_eq!(arrived.len(), typed.len());
    assert!(arrived == typed, "the input arrived changed");

    finish(td, &pids);
}

#[cfg(unix)]
#[test]
fn promoting_in_place_shows_no_blank_frame_and_loses_no_key() {
    if !private("promoting_in_place_shows_no_blank_frame_and_loses_no_key") {
        return;
    }
    let td = daemon();
    let scripts = [quiet("a"), echo("b")];
    let mut w = Win::open(&td, &scripts, None);
    let left = w.window.focused_pane();
    w.run("split_right");
    let right = w.window.focused_pane();
    assert_ne!(left, right);
    w.ready(left, "done-a");
    w.ready(right, "ready");
    let base_ink = ink(&w.frame());
    assert!(base_ink > 0);
    let pids = w.pids();
    let name = w.window.window_name().to_owned();

    // Every frame from here to the end shows both panes' text.
    let shown = |w: &mut Win| {
        let now = ink(&w.frame());
        assert!(
            now * 2 >= base_ink,
            "a frame lost its text: {now} of {base_ink}"
        );
        let texts: Vec<String> = w.window.pane_ids().into_iter().map(|p| w.text(p)).collect();
        assert_eq!(texts.len(), 2);
        assert!(texts.iter().any(|t| t.contains("done-a")), "{texts:?}");
        assert!(texts.iter().any(|t| t.contains("ready")), "{texts:?}");
    };

    w.tap.hold.store(true, Ordering::SeqCst);
    w.run("session_promote");
    w.until("the transfer to pause the panes", |w| {
        w.tap.waiting.load(Ordering::SeqCst)
    });
    // Typed while the panes are paused.
    w.type_text("one ");
    w.type_text("two ");
    shown(&mut w);
    assert!(!w.text(right).contains("one"));
    w.tap.hold.store(false, Ordering::SeqCst);
    w.type_text("three");
    let end = Instant::now() + T;
    loop {
        shown(&mut w);
        if w.window.is_session() && !w.window.handover_active() {
            break;
        }
        assert!(
            Instant::now() < end,
            "the window never became the session; banner: {:?}",
            w.window.banner()
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    shown(&mut w);
    assert!(!w.host.closed);
    assert_eq!(w.window.window_name(), name);

    // The keys arrive once, in the order typed, and later ones follow.
    let focused = w.window.focused_pane();
    assert!(w.text(focused).contains("ready"), "the focus stayed");
    w.until("the keys typed meanwhile", |w| {
        w.text(focused).contains("one two three")
    });
    w.type_text(" four");
    w.until("a key typed afterwards", |w| {
        w.text(focused).contains("one two three four")
    });
    w.idle(Duration::from_millis(300));
    let t = w.text(focused);
    for word in ["one", "two", "three", "four"] {
        assert_eq!(t.matches(word).count(), 1, "{word} in {t:?}");
    }

    let sent = w.tap.panes();
    same_processes(&td, &sent, &pids);
    assert!(!hung_up("a") && !hung_up("b"));

    // Closing a session window detaches: the programs stay.
    assert!(w.window.close_requested(&mut w.host));
    drop(w);
    eventually("the session to have no window", || {
        let s = sessions(&td);
        s.len() == 1 && s[0].name == name && s[0].clients == 0
    });
    for pid in &pids {
        assert!(runs(*pid), "process {pid}");
    }
    assert!(!hung_up("a") && !hung_up("b"));
    finish(td, &pids);
}

#[cfg(unix)]
#[test]
fn a_failure_before_the_end_leaves_the_window_reading_as_before() {
    if !private("a_failure_before_the_end_leaves_the_window_reading_as_before") {
        return;
    }
    let faults = [
        Fault::Reserve,
        Fault::Session,
        Fault::Pane(0),
        Fault::Pane(1),
        Fault::End,
    ];
    for (n, fault) in faults.into_iter().enumerate() {
        let tag = format!("f{n}");
        let td = daemon();
        let scripts = [flood(&tag), echo(&tag)];
        let mut w = Win::open(&td, &scripts, None);
        let flood_pane = w.window.focused_pane();
        w.run("new_tab");
        let echo_pane = w.window.focused_pane();
        assert_ne!(flood_pane, echo_pane);
        w.ready(flood_pane, "flood-ready");
        w.ready(echo_pane, "ready");
        let pids = w.pids();
        let panes = w.window.pane_ids();
        let tabs = w.window.tabs();
        let name = w.window.window_name().to_owned();

        w.tap.set_fault(fault);
        w.tap.hold.store(true, Ordering::SeqCst);
        w.run("session_promote");
        w.until("the transfer to wait", |w| {
            w.tap.waiting.load(Ordering::SeqCst)
        });
        // Keys typed and output written while the transfer is under way.
        w.type_text("one ");
        w.type_text("two ");
        std::fs::write(home().join(format!("go-{tag}")), b"").expect("the sign to flood");
        w.idle(Duration::from_millis(500));
        assert!(w.window.handover_active(), "{fault:?}");
        assert!(
            !w.text(echo_pane).contains("one"),
            "{fault:?}: keys are held"
        );
        if fault != Fault::Reserve {
            assert!(
                !w.text(flood_pane).lines().any(|l| l == "n1"),
                "{fault:?}: the window read a paused pane"
            );
        }
        w.type_text("three");
        w.tap.hold.store(false, Ordering::SeqCst);
        w.until("the transfer to stop", |w| !w.window.handover_active());

        // The window is as it was, and says why.
        assert_eq!(w.window.banner(), Some(STOP), "{fault:?}");
        assert!(!w.window.is_session(), "{fault:?}");
        assert!(!w.host.closed, "{fault:?}");
        assert_eq!(w.window.pane_ids(), panes, "{fault:?}");
        assert_eq!(w.window.tabs(), tabs, "{fault:?}");
        assert_eq!(w.window.window_name(), name, "{fault:?}");
        assert_eq!(w.pids(), pids, "{fault:?}");

        // Every line of the flood is there once, in order: nothing the
        // program wrote went anywhere else.
        w.until("the flood to finish", |w| {
            w.text(flood_pane).contains("flood-done")
        });
        let text = w.text(flood_pane);
        let seen: Vec<&str> = text
            .lines()
            .filter(|l| {
                l.strip_prefix('n')
                    .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
            })
            .collect();
        let want: Vec<String> = (1..=FLOOD).map(|i| format!("n{i}")).collect();
        assert_eq!(seen.len(), want.len(), "{fault:?}: lines of the flood");
        assert!(
            seen.iter().zip(&want).all(|(a, b)| a == b),
            "{fault:?}: the flood's lines changed"
        );

        // The keys arrive once, in order.
        w.until("the keys typed meanwhile", |w| {
            w.text(echo_pane).contains("one two three")
        });
        w.type_text(" four");
        w.until("a key typed afterwards", |w| {
            w.text(echo_pane).contains("one two three four")
        });
        w.idle(Duration::from_millis(200));
        let t = w.text(echo_pane);
        for word in ["one", "two", "three", "four"] {
            assert_eq!(t.matches(word).count(), 1, "{fault:?}: {word} in {t:?}");
        }
        assert!(!hung_up(&tag), "{fault:?}: a program got a hang-up");
        for pid in &pids {
            assert!(runs(*pid), "{fault:?}: process {pid}");
        }
        eventually("the daemon to hold nothing", || sessions(&td).is_empty());

        // Nothing is left over at the daemon: the same window can be
        // handed over right afterwards.
        let flood_text = w.text(flood_pane);
        let flood_pid = w.pid(flood_pane);
        w.tap.set_fault(Fault::None);
        w.tap.log.lock().unwrap().panes.clear();
        w.run("session_detach");
        w.until("the window to close", |w| w.host.closed);
        let listed = sessions(&td);
        assert_eq!(listed.len(), 1, "{fault:?}: {listed:?}");
        assert_eq!(listed[0].name, name, "{fault:?}");
        let sent = w.tap.panes();
        same_processes(&td, &sent, &pids);
        let (wire, _) = sent
            .iter()
            .find(|(_, pid)| *pid == flood_pid)
            .expect("the flood's pane");
        assert!(
            daemon_text(&td, *wire) == flood_text,
            "{fault:?}: the daemon's history is the window's"
        );
        drop(w);
        assert!(!hung_up(&tag), "{fault:?}: a program got a hang-up");
        finish(td, &pids);
    }
}

#[cfg(unix)]
#[test]
fn an_answer_lost_after_the_end_never_gives_a_pane_two_readers() {
    if !private("an_answer_lost_after_the_end_never_gives_a_pane_two_readers") {
        return;
    }
    let td = daemon();
    let mut w = Win::open(&td, &[TICK.to_owned()], None);
    let pane = w.window.focused_pane();
    w.ready(pane, "tick 5");
    let pids = w.pids();

    w.tap.set_fault(Fault::LoseBound);
    w.tap.hold_query.store(true, Ordering::SeqCst);
    w.run("session_promote");
    w.until("the answer to be lost", |w| {
        w.window
            .banner()
            .is_some_and(|b| b.starts_with("The session daemon has not answered"))
    });

    // The daemon holds the session; the window does not know, and reads
    // nothing while it asks.
    let frozen = w.text(pane);
    let asked = w.tap.asked();
    w.until("the window to ask again and again", |w| {
        w.tap.asked() >= asked + 3
    });
    assert_eq!(w.text(pane), frozen, "the window read a pane it gave away");
    assert!(w.window.handover_active());
    assert!(!w.window.is_session());
    assert!(!w.host.closed);
    let listed = sessions(&td);
    assert_eq!(listed.len(), 1, "{listed:?}");

    // The question gets through: the window becomes the session.
    w.tap.hold_query.store(false, Ordering::SeqCst);
    w.until("the window to become the session", |w| {
        w.window.is_session() && !w.window.handover_active()
    });
    let sent = w.tap.panes();
    same_processes(&td, &sent, &pids);

    // Every tick is in the daemon's pane once: none went to the window
    // after the hand-over, and none was lost on the way.
    // The daemon reads the pane from this moment: what the program wrote
    // while nobody read is still on its way to it (a slow machine showed
    // the daemon's pane with the first five ticks only).
    eventually(
        "the daemon to read what the program wrote meanwhile",
        || ticks(&daemon_text(&td, sent[0].0)).len() > 5,
    );
    let seen = ticks(&daemon_text(&td, sent[0].0));
    assert!(counts_from_one(&seen), "{seen:?}");
    let later = format!("tick {}", seen.len() + 20);
    let shown = w.window.focused_pane();
    w.until("the window to show the session's output", |w| {
        w.text(shown).contains(&later)
    });
    let mirrored = ticks(&w.text(shown));
    assert!(counts_from_one(&mirrored), "{mirrored:?}");

    drop(w);
    finish(td, &pids);
}

#[cfg(unix)]
#[test]
fn a_session_the_daemon_did_not_take_gives_the_panes_back() {
    if !private("a_session_the_daemon_did_not_take_gives_the_panes_back") {
        return;
    }
    let td = daemon();
    let scripts = [TICK.to_owned(), echo("r")];
    let mut w = Win::open(&td, &scripts, None);
    let tick_pane = w.window.focused_pane();
    w.run("new_tab");
    let echo_pane = w.window.focused_pane();
    w.ready(tick_pane, "tick 5");
    w.ready(echo_pane, "ready");
    let pids = w.pids();

    w.tap.set_fault(Fault::LoseRefused);
    w.run("session_promote");
    w.until("the outcome", |w| !w.window.handover_active());
    assert_eq!(
        w.window.banner(),
        Some("The session daemon did not take the session. The window is as it was.")
    );
    assert!(!w.window.is_session());
    assert!(!w.host.closed);
    assert_eq!(w.pids(), pids);

    // The window reads again: the count goes on without a gap, and keys
    // arrive.
    let had = ticks(&w.text(tick_pane)).len();
    w.until("the count to go on", |w| {
        ticks(&w.text(tick_pane)).len() > had + 10
    });
    let seen = ticks(&w.text(tick_pane));
    assert!(counts_from_one(&seen), "{seen:?}");
    w.type_text("still here");
    w.until("a key to arrive", |w| {
        w.text(echo_pane).contains("still here")
    });
    assert!(!hung_up("r"));
    assert!(sessions(&td).is_empty());
    for pid in &pids {
        assert!(runs(*pid), "process {pid}");
    }

    // With the window gone its programs end, as a plain window's do.
    drop(w);
    eventually("the programs to end with their window", || {
        pids.iter().all(|p| !runs(*p))
    });
    drop(td);
}

#[cfg(unix)]
#[test]
fn a_name_the_daemon_has_is_replaced_by_the_daemons_next_free_one() {
    if !private("a_name_the_daemon_has_is_replaced_by_the_daemons_next_free_one") {
        return;
    }
    let td = daemon();
    let mut a = Win::open(&td, &[quiet("a")], None);
    assert!(a.window.set_window_name("work-7"));
    let first = a.window.focused_pane();
    a.ready(first, "done-a");
    let mut pids = a.pids();
    a.run("session_detach");
    a.until("the first window to close", |w| w.host.closed);
    drop(a);

    let mut b = Win::open(&td, &[quiet("b")], None);
    assert!(b.window.set_window_name("work-7"));
    let second = b.window.focused_pane();
    b.ready(second, "done-b");
    pids.extend(b.pids());
    b.run("session_promote");
    b.until("the second window to become a session", |w| {
        w.window.is_session() && !w.window.handover_active()
    });
    // The daemon picked the free name: one question.
    assert_eq!(b.window.window_name(), "work-8");
    assert_eq!(b.tap.log.lock().unwrap().names, ["work-7"]);
    let mut names: Vec<String> = sessions(&td).into_iter().map(|s| s.name).collect();
    names.sort();
    assert_eq!(names, ["work-7", "work-8"]);
    assert!(!hung_up("a") && !hung_up("b"));

    drop(b);
    finish(td, &pids);
}

// ------------------------------------------------------------------ Windows

/// Windows: whether the pane host program is beside this test, where the
/// window looks for it (the build puts it one folder up, beside the
/// product's programs: it is copied down once).
#[cfg(windows)]
fn host_beside_this_test() -> bool {
    let exe = std::env::current_exe().expect("this test");
    let Some(deps) = exe.parent() else {
        return false;
    };
    let name = format!("{}.exe", crabitty_brand::PANE_HOST_BINARY_NAME);
    let here = deps.join(&name);
    if !here.is_file()
        && let Some(built) = deps.parent().map(|t| t.join(&name)).filter(|p| p.is_file())
    {
        let _ = std::fs::copy(&built, &here);
    }
    here.is_file()
}

/// Windows: a plain window whose pane runs `cmd`, kept by a pane host,
/// becomes a session of a real daemon in place, with keys typed during the
/// transfer and after it. What this shows when it is broken: the pane is
/// not kept by a host (the host program is missing, or the window starts
/// panes in its own process), the hand-over fails or never ends, the
/// daemon runs another process than the window had, keys typed during or
/// after the transfer are lost or doubled, or the program ends with the
/// window although the daemon holds it.
#[cfg(windows)]
#[test]
fn a_window_whose_pane_runs_cmd_becomes_a_session_on_windows() {
    if !private("a_window_whose_pane_runs_cmd_becomes_a_session_on_windows") {
        return;
    }
    let host = host_beside_this_test();
    println!("OBSERVED: the pane host program is beside the test: {host}");
    let td = daemon();
    let mut w = Win::open(&td, &["echo ready-hosted".to_owned()], None);
    let pane = w.window.focused_pane();
    w.ready(pane, "ready-hosted");
    let pid = w.pid(pane);
    let movable = w
        .window
        .pane_by_id(pane)
        .expect("the pane")
        .handover_handle()
        .expect("a local pane")
        .movable();
    println!("OBSERVED: cmd runs as pid {pid}; kept by a pane host: {movable}");
    if !movable {
        // Without a host the window says why and stays as it was.
        let r = w
            .window
            .perform(&mut w.host, &ActionRef::parse("session_promote").unwrap());
        println!("OBSERVED: a hand-over without a pane host: {r:?}");
        assert!(r.is_err(), "a pane without a host was handed over");
        assert!(!w.window.handover_active());
        assert!(sessions(&td).is_empty());
        drop(w);
        drop(td);
        panic!(
            "the pane was not kept by a pane host, so nothing could be handed over \
             (is the pane host program built beside the test?)"
        );
    }
    let pids = w.pids();
    let started = Instant::now();
    w.tap.hold.store(true, Ordering::SeqCst);
    w.run("session_promote");
    w.until("the transfer to pause the pane", |w| {
        w.tap.waiting.load(Ordering::SeqCst)
    });
    // Typed while the pane is paused, and as it moves. Enter is a key
    // press: the window drops every control character from committed
    // text, so a line break typed as text never reaches `cmd` and the
    // line never runs.
    w.type_text("echo typed-");
    w.tap.hold.store(false, Ordering::SeqCst);
    w.type_text("during");
    w.press_enter();
    w.until("the window to become the session", |w| {
        w.window.is_session() && !w.window.handover_active()
    });
    println!(
        "OBSERVED: the window became a session after {:?}; banner {:?}",
        started.elapsed(),
        w.window.banner()
    );
    let sent = w.tap.panes();
    println!("OBSERVED: panes sent (daemon id, pid): {sent:?}");
    same_processes(&td, &sent, &pids);
    assert!(!w.host.closed);

    // `cmd` echoes the typed line after its prompt; the line that is only
    // the word is the command's output.
    let shown = w.window.focused_pane();
    let alone = |text: &str, word: &str| text.lines().filter(|l| l.trim() == word).count();
    // On a time-out both sides are shown: the word missing from the
    // daemon's own pane too means the keys never reached `cmd`; there
    // once and missing (or twice) in the window means the window does
    // not show the session's pane as it is.
    let wire = sent[0].0;
    let shows_once = |w: &mut Win, what: &str, word: &str| {
        let end = Instant::now() + T;
        loop {
            w.wake();
            if alone(&w.text(shown), word) == 1 {
                return;
            }
            if Instant::now() >= end {
                panic!(
                    "timed out waiting for {what}; banner: {:?}; the window's pane shows: {:?}; \
                     the daemon's pane holds: {:?}",
                    w.window.banner(),
                    w.text(shown),
                    daemon_text(&td, wire)
                );
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    shows_once(&mut w, "the keys typed during the transfer", "typed-during");
    // `af^ter` is typed; `cmd` prints `after`.
    w.type_text("echo af^ter");
    w.press_enter();
    shows_once(&mut w, "a key typed afterwards", "after");
    w.idle(Duration::from_millis(300));
    let text = w.text(shown);
    println!(
        "OBSERVED: the session's pane shows {} lines, the last: {:?}",
        text.lines().count(),
        text.lines().last()
    );
    assert_eq!(alone(&text, "typed-during"), 1, "{text:?}");
    assert_eq!(alone(&text, "after"), 1, "{text:?}");

    // The window goes; the daemon keeps the program.
    drop(w);
    std::thread::sleep(Duration::from_millis(500));
    assert!(runs(pid), "the program ended with the window");
    println!("OBSERVED: pid {pid} runs on after the window closed");
    finish(td, &pids);
}
