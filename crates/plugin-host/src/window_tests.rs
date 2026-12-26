//! Tests of the host calls of plugin API 1.2 (`windows`, `sessions2`): each
//! call is refused without its capability, every argument is checked
//! before anything happens, and every rate limit answers `limited`. They
//! drive the same `PluginCtx` methods the component bindings call, with a
//! thread that stands in for the UI thread. Nothing here opens a window or
//! touches a folder outside a private one under the temporary folder.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crabitty_core::ConfirmRequest;
use crabitty_core::layout::{PaneId, TabId, WindowId};
use crabitty_core::plugins::windows::{
    Parts, PlaceSupport, WindowAnswer, WindowCall, WindowError, WindowEvent, WindowShown,
    WindowSnapshot,
};
use crabitty_core::plugins::{PaneAccess, PaneAccessError, PaneSnapshot, PluginRequest};
use crabitty_plugin_api::{Capability, Manifest, TrustLevel};
use crabitty_plugin_package::store::Layout;

use crate::bindings::plugin::crabitty::plugin::sessions2::{self, Host as _};
use crate::bindings::plugin::crabitty::plugin::types::Error;
use crate::bindings::plugin::crabitty::plugin::windows::{self, Host as _};
use crate::bindings::plugin::crabitty::plugin::{profiles, terminal, types};
use crate::bridge::HostMode;
use crate::caps::{Check, GrantSet};
use crate::ctx::PluginCtx;
use crate::env::{HostEnv, HostServices, PluginShared, RequestQueue, lock};
use crate::hostloop::HostMsg;
use crate::pluginlog::PluginLog;
use crate::runtime::Limits;
use crate::window_calls::{
    Delivered, EVENTS_PER_SECOND, Limit, MAX_OPEN_WINDOWS, MAX_QUEUED_EVENTS, OPEN_BURST,
    OPEN_EVERY, PluginWindows, deliver_answer, guest_event, name_ok,
};

const ALL: &[&str] = &[
    "windows.read",
    "windows.manage",
    "sessions.create",
    "pane.open:sh",
];
const PLAIN: &str = "version = 1\n[[window]]\n";
const ONE_PROGRAM: &str =
    "version = 1\n[[window]]\n[[window.tab]]\n[[window.tab.pane]]\nrun = [\"a\"]\n";
const TWO_PROGRAMS: &str = "version = 1\n[[window]]\n[[window.tab]]\n[[window.tab.pane]]\nrun = \
                            [\"a\"]\n[[window.tab.pane]]\nsplit = \"down\"\nrun = [\"a\", \"b\"]\n";

/// A pane with a title and a folder that no answer about windows may
/// carry, in a window with a name.
struct Panes;

impl PaneAccess for Panes {
    fn panes(&self) -> Vec<PaneSnapshot> {
        vec![PaneSnapshot {
            pane: PaneId(7),
            tab: TabId(2),
            window: WindowId(1),
            title: "MARKER-TITLE".into(),
            cwd: Some("/MARKER-FOLDER".into()),
            foreground: Some("sh".into()),
            profile: None,
            rows: 24,
            cols: 80,
            focused: true,
            integrated: true,
        }]
    }
    fn read_rows(
        &self,
        _: PaneId,
        _: u32,
        _: u32,
        _: usize,
    ) -> Result<Vec<String>, PaneAccessError> {
        Ok(Vec::new())
    }
    fn windows(&self) -> Vec<WindowSnapshot> {
        vec![
            WindowSnapshot {
                id: WindowId(1),
                session: false,
                name: "main".into(),
                tabs: 2,
                panes: vec![PaneId(7), PaneId(8)],
                columns: 120,
                rows: 40,
                state: WindowShown::Maximized,
                monitor: Some("DP-1".into()),
                workspace: Some("web".into()),
                focused: true,
            },
            WindowSnapshot {
                id: WindowId(2),
                session: true,
                name: "work\u{1b}[2J".into(),
                tabs: 1,
                panes: vec![PaneId(9)],
                columns: 80,
                rows: 24,
                state: WindowShown::Normal,
                monitor: Some("not a name".into()),
                workspace: None,
                focused: false,
            },
        ]
    }
}

struct Fx {
    ctx: PluginCtx,
    env: Arc<HostEnv>,
    shared: Arc<PluginShared>,
    /// The private folder of this test.
    dir: PathBuf,
    _rx: Receiver<HostMsg>,
}

impl Fx {
    fn layouts(&self) -> PathBuf {
        self.dir.join("config").join("layouts")
    }

    fn layout(&self, name: &str, text: &str) {
        std::fs::create_dir_all(self.layouts()).unwrap();
        std::fs::write(self.layouts().join(format!("{name}.toml")), text).unwrap();
    }

    /// Nothing waits for the UI thread.
    fn nothing_queued(&self) {
        assert!(
            self.env.requests.take_windows().is_empty(),
            "a call about windows was filed"
        );
        assert!(self.env.requests.take().is_empty(), "a request was filed");
    }
}

impl Drop for Fx {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn manifest(caps: &[&str]) -> Manifest {
    let list: Vec<String> = caps.iter().map(|c| format!("\"{c}\"")).collect();
    let text = format!(
        "manifest = 1\nid = \"dev.example.windows\"\nname = \"Tiler\"\nversion = \"1.0.0\"\n\
         api = \"1.0.0-draft.1\"\nkind = \"component\"\nhosts = [\"gui\", \"daemon\"]\n\
         capabilities = [{}]\n[entry]\ncomponent = \"x.wasm\"\n",
        list.join(",")
    );
    Manifest::parse(text.as_bytes()).unwrap_or_else(|e| panic!("{e}\n{text}"))
}

fn fx(tag: &str, caps: &[&str]) -> Fx {
    fx_as(tag, HostMode::Gui, TrustLevel::Bundled, caps)
}

fn fx_as(tag: &str, mode: HostMode, trust: TrustLevel, caps: &[&str]) -> Fx {
    let m = Arc::new(manifest(caps));
    let (tx, rx) = channel();
    let dir = std::env::temp_dir().join(format!("plugin-windows-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("home")).unwrap();
    let mut env = HostEnv::new(
        Arc::new(RequestQueue::default()),
        Arc::new(Panes),
        HostServices::default(),
        tx,
        Layout {
            data: dir.join("d"),
            state: dir.join("s"),
            cache: dir.join("c"),
            config: dir.join("cfg"),
            bundled: None,
        },
    );
    env.mode = mode;
    *lock(&env.layout_folders) = Some((dir.join("config"), dir.join("home")));
    let env = Arc::new(env);
    // Everything the manifest names is granted, as after a yes at install.
    let grants = Arc::new(GrantSet::compute(&m, trust, &m.capabilities));
    let shared = Arc::new(PluginShared::new(
        m,
        trust,
        grants,
        Arc::new(PluginLog::default()),
        Limits::default(),
        1,
        env.clone(),
    ));
    Fx {
        ctx: PluginCtx::new(shared.clone()),
        env,
        shared,
        dir,
        _rx: rx,
    }
}

/// Stands in for the UI thread: answers calls about windows and
/// questions, and keeps what it was asked.
struct Shell {
    stop: Arc<AtomicBool>,
    calls: Arc<Mutex<Vec<WindowCall>>>,
    questions: Arc<Mutex<Vec<ConfirmRequest>>>,
    thread: Option<JoinHandle<()>>,
}

impl Shell {
    fn calls(&self) -> Vec<WindowCall> {
        lock(&self.calls).clone()
    }

    fn questions(&self) -> Vec<ConfirmRequest> {
        lock(&self.questions).clone()
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// A shell that says `yes` to every question and gives `text` as the
/// open windows' layout.
fn shell(f: &Fx, yes: bool, text: &str) -> Shell {
    let stop = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let questions = Arc::new(Mutex::new(Vec::new()));
    let (env, shared) = (f.env.clone(), f.shared.clone());
    let (stop2, calls2, questions2) = (stop.clone(), calls.clone(), questions.clone());
    let text = text.to_owned();
    let thread = std::thread::spawn(move || {
        let mut next = 100u64;
        while !stop2.load(Ordering::SeqCst) {
            for (_, token, call) in env.requests.take_windows() {
                let answer = match &call {
                    WindowCall::Open { .. } => {
                        next += 1;
                        Ok(WindowAnswer::Opened {
                            window: WindowId(next),
                            pane: PaneId(next + 1000),
                            placed: Parts(Parts::ALL),
                        })
                    }
                    WindowCall::Place { .. } => Ok(WindowAnswer::Placed(Parts(Parts::ALL))),
                    WindowCall::Support => Ok(WindowAnswer::Support(PlaceSupport {
                        desktop: "Test\u{7}".into(),
                        read: Parts(Parts::STATE | Parts::SIZE),
                        before_show: Parts(Parts::ALL),
                        after_show: Parts(Parts::STATE),
                        note: String::new(),
                    })),
                    WindowCall::RestorePending | WindowCall::Restore => Ok(WindowAnswer::Count(2)),
                    WindowCall::ApplyLayout { .. } => Ok(WindowAnswer::Count(1)),
                    WindowCall::LayoutText => Ok(WindowAnswer::LayoutText(text.clone())),
                };
                lock(&calls2).push(call);
                let _ = deliver_answer(&env, token, answer);
            }
            for r in env.requests.take() {
                match r {
                    PluginRequest::Confirm {
                        prompt, request, ..
                    } => {
                        lock(&questions2).push(request);
                        if let Some(tx) = lock(&shared.pending_confirms).remove(&prompt) {
                            let _ = tx.send(yes);
                        }
                    }
                    PluginRequest::OpenPane {
                        token,
                        placement: 3,
                        ..
                    } => {
                        let _ = deliver_answer(
                            &env,
                            token,
                            Ok(WindowAnswer::Opened {
                                window: WindowId(50),
                                pane: PaneId(77),
                                placed: Parts(0),
                            }),
                        );
                    }
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    });
    Shell {
        stop,
        calls,
        questions,
        thread: Some(thread),
    }
}

fn no_place() -> windows::Placement {
    windows::Placement {
        workspace: None,
        monitor: None,
        state: None,
        columns: None,
        rows: None,
        floating: None,
        position: None,
    }
}

fn plain_window() -> windows::OpenWindowRequest {
    windows::OpenWindowRequest {
        session: None,
        launch: None,
        cwd: None,
        want: None,
    }
}

fn session_request(name: &str) -> sessions2::CreateRequest {
    sessions2::CreateRequest {
        name: name.into(),
        profile: "default".into(),
        cwd: None,
    }
}

fn denied<T: std::fmt::Debug>(r: Result<T, Error>) {
    assert!(matches!(r, Err(Error::Denied(_))), "{r:?}");
}

fn invalid<T: std::fmt::Debug>(r: Result<T, Error>) {
    assert!(matches!(r, Err(Error::Invalid(_))), "{r:?}");
}

fn limited<T: std::fmt::Debug>(r: Result<T, Error>) {
    assert!(matches!(r, Err(Error::Limited)), "{r:?}");
}

fn unsupported<T: std::fmt::Debug>(r: Result<T, Error>) {
    assert!(matches!(r, Err(Error::Unsupported(_))), "{r:?}");
}

// ------------------------------------------------------------ capabilities

#[test]
fn every_call_is_refused_without_its_capability() {
    // A plugin with other capabilities, none of the three.
    let mut f = fx("denied", &["terminal.info", "pane.open:sh"]);
    denied(f.ctx.list_windows());
    denied(f.ctx.can_place());
    denied(f.ctx.open_window(plain_window()));
    denied(f.ctx.place(1, no_place()));
    denied(f.ctx.restore_pending());
    denied(f.ctx.restore());
    denied(f.ctx.list_layouts());
    denied(f.ctx.apply_layout("work".into()));
    denied(f.ctx.save_layout("work".into(), true));
    denied(f.ctx.create_session(session_request("build")));
    f.nothing_queued();
    assert!(!f.layouts().exists(), "nothing was written");
}

#[test]
fn seeing_windows_does_not_allow_changing_them() {
    let mut f = fx("read-only", &["windows.read"]);
    f.layout("work", PLAIN);
    assert!(f.ctx.list_windows().is_ok());
    assert!(f.ctx.list_layouts().is_ok());
    denied(f.ctx.open_window(plain_window()));
    denied(f.ctx.place(1, no_place()));
    denied(f.ctx.restore());
    denied(f.ctx.apply_layout("work".into()));
    denied(f.ctx.save_layout("other".into(), false));
    denied(f.ctx.create_session(session_request("build")));
    f.nothing_queued();
}

#[test]
fn changing_windows_does_not_allow_seeing_them_or_starting_sessions() {
    let mut f = fx("manage-only", &["windows.manage"]);
    denied(f.ctx.list_windows());
    denied(f.ctx.can_place());
    denied(f.ctx.restore_pending());
    denied(f.ctx.list_layouts());
    denied(f.ctx.create_session(session_request("build")));
    f.nothing_queued();
}

#[test]
fn a_program_in_a_new_window_needs_the_right_to_start_it() {
    // `windows.manage` and `pane.open:sh`: `sh` may start, nothing else.
    let mut f = fx("argv", ALL);
    let s = shell(&f, true, PLAIN);
    let mut r = plain_window();
    r.launch = Some(windows::Launch::Argv(vec!["/usr/bin/evil".into()]));
    denied(f.ctx.open_window(r));
    assert!(s.calls().is_empty(), "nothing was opened");

    let mut r = plain_window();
    r.launch = Some(windows::Launch::Argv(vec![
        "/bin/sh".into(),
        "-c".into(),
        "true".into(),
    ]));
    let opened = f.ctx.open_window(r).unwrap();
    match &s.calls()[..] {
        [
            WindowCall::Open {
                argv,
                profile,
                session,
                ..
            },
        ] => {
            assert_eq!(argv, &["/bin/sh", "-c", "true"]);
            assert!(profile.is_none() && session.is_none());
        }
        other => panic!("{other:?}"),
    }
    assert!(lock(&f.shared.owned_panes).contains(&opened.pane));

    // Without any `pane.open`, no program at all.
    let mut g = fx("argv-none", &["windows.manage"]);
    let mut r = plain_window();
    r.launch = Some(windows::Launch::Argv(vec!["sh".into()]));
    denied(g.ctx.open_window(r));
    g.nothing_queued();
}

#[test]
fn the_session_daemon_has_no_windows() {
    let mut f = fx_as("headless", HostMode::Headless, TrustLevel::Bundled, ALL);
    unsupported(f.ctx.list_windows());
    unsupported(f.ctx.can_place());
    unsupported(f.ctx.open_window(plain_window()));
    unsupported(f.ctx.place(1, no_place()));
    unsupported(f.ctx.restore_pending());
    unsupported(f.ctx.restore());
    unsupported(f.ctx.list_layouts());
    unsupported(f.ctx.apply_layout("work".into()));
    unsupported(f.ctx.save_layout("work".into(), true));
    f.nothing_queued();
}

// ------------------------------------------------------------------ limits

#[test]
fn list_windows_is_limited_to_ten_a_second() {
    let mut f = fx("limit-list", ALL);
    for n in 0..10 {
        assert!(f.ctx.list_windows().is_ok(), "call {n}");
    }
    limited(f.ctx.list_windows());
    // Each call has its own count.
    assert!(f.ctx.list_layouts().is_ok());
}

#[test]
fn list_layouts_is_limited_to_ten_a_second() {
    let mut f = fx("limit-layouts", ALL);
    for n in 0..10 {
        assert!(f.ctx.list_layouts().is_ok(), "call {n}");
    }
    limited(f.ctx.list_layouts());
}

#[test]
fn can_place_and_restore_pending_are_limited_to_ten_a_second() {
    let mut f = fx("limit-support", ALL);
    let s = shell(&f, true, PLAIN);
    for n in 0..10 {
        assert!(f.ctx.can_place().is_ok(), "call {n}");
    }
    limited(f.ctx.can_place());
    for n in 0..10 {
        assert_eq!(f.ctx.restore_pending().unwrap(), 2, "call {n}");
    }
    limited(f.ctx.restore_pending());
    assert_eq!(s.calls().len(), 20, "a refused call reaches nobody");
}

#[test]
fn place_is_limited_to_thirty_two_in_ten_seconds() {
    let mut f = fx("limit-place", ALL);
    let s = shell(&f, true, PLAIN);
    let mut want = no_place();
    want.state = Some(windows::WindowState::Maximized);
    for n in 0..32 {
        assert!(f.ctx.place(1, want.clone()).is_ok(), "call {n}");
    }
    limited(f.ctx.place(1, want));
    assert_eq!(s.calls().len(), 32);
}

#[test]
fn restore_is_limited_to_one_in_ten_seconds() {
    let mut f = fx("limit-restore", ALL);
    let s = shell(&f, true, PLAIN);
    assert_eq!(f.ctx.restore().unwrap(), 2);
    limited(f.ctx.restore());
    assert_eq!(s.calls(), vec![WindowCall::Restore]);
}

#[test]
fn apply_layout_is_limited_to_one_in_ten_seconds() {
    let mut f = fx("limit-apply", ALL);
    f.layout("work", PLAIN);
    let s = shell(&f, true, PLAIN);
    assert_eq!(f.ctx.apply_layout("work".into()).unwrap(), 1);
    limited(f.ctx.apply_layout("work".into()));
    assert_eq!(s.calls().len(), 1);
}

#[test]
fn save_layout_is_limited_to_one_in_ten_seconds() {
    let mut f = fx("limit-save", ALL);
    let s = shell(&f, true, PLAIN);
    assert!(f.ctx.save_layout("one".into(), false).is_ok());
    limited(f.ctx.save_layout("two".into(), false));
    assert!(!f.layouts().join("two.toml").exists());
    assert_eq!(s.calls().len(), 1);
}

#[test]
fn open_window_is_limited_to_eight_at_once() {
    let mut f = fx("limit-open", ALL);
    let s = shell(&f, true, PLAIN);
    for n in 0..OPEN_BURST {
        assert!(f.ctx.open_window(plain_window()).is_ok(), "call {n}");
    }
    limited(f.ctx.open_window(plain_window()));
    assert_eq!(s.calls().len(), 8);
    assert_eq!(f.shared.ext.windows.open_count(), 8);
}

#[test]
fn create_session_is_limited_to_eight_a_minute() {
    let mut f = fx("limit-create", ALL);
    for n in 0..8 {
        // The checks pass; this version cannot start one yet.
        unsupported(f.ctx.create_session(session_request(&format!("build{n}"))));
    }
    limited(f.ctx.create_session(session_request("build9")));
    f.nothing_queued();
}

#[test]
fn one_window_comes_back_every_five_seconds() {
    let w = PluginWindows::default();
    let t0 = Instant::now();
    for _ in 0..OPEN_BURST {
        assert!(w.begin_open(t0));
        w.end_open(None);
    }
    assert!(!w.begin_open(t0));
    assert!(!w.begin_open(t0 + OPEN_EVERY - Duration::from_millis(1)));
    assert!(w.begin_open(t0 + OPEN_EVERY));
    w.end_open(None);
    assert!(!w.begin_open(t0 + OPEN_EVERY + Duration::from_millis(1)));
    // Never more than eight, however long it waited.
    let later = t0 + OPEN_EVERY * 1000;
    for n in 0..OPEN_BURST {
        assert!(w.begin_open(later), "window {n}");
        w.end_open(None);
    }
    assert!(!w.begin_open(later));
}

#[test]
fn at_most_sixteen_windows_of_a_plugin_are_open_at_once() {
    let w = PluginWindows::default();
    let t0 = Instant::now();
    let mut id = 0u64;
    for round in 0..2u32 {
        let now = t0 + OPEN_EVERY * 100 * round;
        for _ in 0..OPEN_BURST {
            assert!(w.begin_open(now));
            id += 1;
            w.end_open(Some(id));
        }
    }
    assert_eq!(w.open_count(), MAX_OPEN_WINDOWS);
    // The bucket is full again; the count of open windows refuses.
    let later = t0 + OPEN_EVERY * 1000;
    assert!(!w.begin_open(later));
    // A window that failed to open does not count.
    w.closed(3);
    assert!(w.begin_open(later));
    w.end_open(None);
    assert!(w.begin_open(later));
    // One that is on its way does.
    assert!(!w.begin_open(later));
    w.end_open(Some(99));
    assert!(!w.begin_open(later));
}

#[test]
fn a_window_that_opens_after_the_call_gave_up_still_counts() {
    let w = PluginWindows::default();
    let now = Instant::now();
    assert!(w.begin_open(now));
    w.open_late(5);
    assert_eq!(w.open_count(), 1);
    assert!(!w.late_reply(6, Some(1)), "another call's token");
    assert!(w.late_reply(5, Some(40)));
    assert_eq!(w.open_count(), 1);
    assert!(!w.late_reply(5, Some(41)), "only once");
    w.closed(40);
    assert_eq!(w.open_count(), 0);
}

#[test]
fn the_other_limits_come_back_with_time() {
    let w = PluginWindows::default();
    let t0 = Instant::now();
    assert!(w.allow(Limit::Restore, t0));
    assert!(!w.allow(Limit::Restore, t0 + Duration::from_millis(9_999)));
    assert!(w.allow(Limit::Restore, t0 + Duration::from_secs(10)));
    for _ in 0..8 {
        assert!(w.allow(Limit::Create, t0));
    }
    assert!(!w.allow(Limit::Create, t0 + Duration::from_secs(59)));
    assert!(w.allow(Limit::Create, t0 + Duration::from_secs(60)));
    for _ in 0..32 {
        assert!(w.allow(Limit::Place, t0));
    }
    assert!(!w.allow(Limit::Place, t0 + Duration::from_secs(9)));
    assert!(w.allow(Limit::Place, t0 + Duration::from_secs(10)));
    for limit in [Limit::List, Limit::Support, Limit::Layouts, Limit::Pending] {
        for _ in 0..10 {
            assert!(w.allow(limit, t0), "{limit:?}");
        }
        assert!(
            !w.allow(limit, t0 + Duration::from_millis(999)),
            "{limit:?}"
        );
        assert!(w.allow(limit, t0 + Duration::from_secs(1)), "{limit:?}");
    }
    for limit in [Limit::Apply, Limit::Save] {
        assert!(w.allow(limit, t0), "{limit:?}");
        assert!(!w.allow(limit, t0 + Duration::from_secs(9)), "{limit:?}");
        assert!(w.allow(limit, t0 + Duration::from_secs(10)), "{limit:?}");
    }
}

// ------------------------------------------------------------------ events

#[test]
fn at_most_twenty_window_events_a_second() {
    let w = PluginWindows::default();
    let t0 = Instant::now();
    for n in 0..30 {
        assert!(w.push(WindowEvent::Opened(WindowId(n))));
    }
    let mut got = 0;
    while w.next_event(t0).is_some() {
        got += 1;
    }
    assert_eq!(got, EVENTS_PER_SECOND);
    assert!(w.waiting());
    assert!(w.next_event(t0 + Duration::from_millis(999)).is_none());
    let mut rest = 0;
    while w.next_event(t0 + Duration::from_secs(1)).is_some() {
        rest += 1;
    }
    assert_eq!(rest, 10);
    assert!(!w.waiting());
}

#[test]
fn changes_of_one_window_arrive_as_one() {
    let w = PluginWindows::default();
    let t0 = Instant::now();
    assert!(w.push(WindowEvent::Opened(WindowId(1))));
    assert!(w.push(WindowEvent::Changed(WindowId(1))));
    assert!(!w.push(WindowEvent::Changed(WindowId(1))));
    assert!(!w.push(WindowEvent::Changed(WindowId(1))));
    assert!(w.push(WindowEvent::Changed(WindowId(2))));
    assert!(w.push(WindowEvent::Focused(WindowId(1))));
    // What waits about a window that closes goes, but that it opened.
    assert!(w.push(WindowEvent::Closed(WindowId(1))));
    let mut got = Vec::new();
    while let Some(e) = w.next_event(t0) {
        got.push(e);
    }
    assert_eq!(
        got,
        vec![
            WindowEvent::Opened(WindowId(1)),
            WindowEvent::Changed(WindowId(2)),
            WindowEvent::Closed(WindowId(1)),
        ]
    );
    // Delivered: the next change is a new event.
    assert!(w.push(WindowEvent::Changed(WindowId(2))));
}

#[test]
fn the_queue_of_window_events_is_bounded() {
    let w = PluginWindows::default();
    let mut queued = 0;
    for n in 0..1000 {
        if w.push(WindowEvent::Opened(WindowId(n))) {
            queued += 1;
        }
    }
    assert_eq!(queued, MAX_QUEUED_EVENTS);
}

#[test]
fn a_plugin_without_a_handler_gets_no_queue() {
    let w = PluginWindows::default();
    assert!(w.push(WindowEvent::Opened(WindowId(1))));
    w.no_export();
    assert!(!w.waiting());
    assert!(!w.push(WindowEvent::Opened(WindowId(2))));
    assert!(w.next_event(Instant::now()).is_none());
}

#[test]
fn events_keep_their_window() {
    for (event, shown) in [
        (WindowEvent::Opened(WindowId(3)), "Opened(3)"),
        (WindowEvent::Closed(WindowId(4)), "Closed(4)"),
        (WindowEvent::Changed(WindowId(5)), "Changed(5)"),
        (WindowEvent::Focused(WindowId(6)), "Focused(6)"),
        (WindowEvent::RestoreAvailable(2), "RestoreAvailable(2)"),
    ] {
        let text = format!("{:?}", guest_event(event));
        assert!(text.ends_with(shown), "{text}");
    }
}

// ----------------------------------------------------------------- windows

#[test]
fn a_window_tells_no_title_and_no_folder() {
    let mut f = fx("info", ALL);
    let list = f.ctx.list_windows().unwrap();
    let text = format!("{list:?}");
    assert!(!text.contains("MARKER"), "{text}");
    assert_eq!(list.len(), 2);
    let w = &list[0];
    assert_eq!((w.id, w.tabs, w.columns, w.rows), (1, 2, 120, 40));
    assert_eq!(w.name, "main");
    assert_eq!(w.panes, vec![7, 8]);
    assert!(matches!(w.kind, windows::WindowKind::Plain));
    assert!(matches!(w.state, windows::WindowState::Maximized));
    assert_eq!(w.monitor.as_deref(), Some("DP-1"));
    assert_eq!(w.workspace.as_deref(), Some("web"));
    assert!(w.focused);
    let s = &list[1];
    assert!(matches!(s.kind, windows::WindowKind::Session));
    assert!(
        !s.name.contains('\u{1b}'),
        "control characters are taken out"
    );
    assert!(
        s.monitor.is_none(),
        "a monitor name that is not plain is not told"
    );
}

#[test]
fn can_place_tells_what_the_shell_said() {
    let mut f = fx("support", ALL);
    let _s = shell(&f, true, PLAIN);
    let c = f.ctx.can_place().unwrap();
    assert!(!c.desktop.contains('\u{7}'));
    assert!(c.read == (windows::Parts::STATE | windows::Parts::SIZE));
    assert!(
        c.set_before_show
            == (windows::Parts::WORKSPACE
                | windows::Parts::MONITOR
                | windows::Parts::STATE
                | windows::Parts::SIZE
                | windows::Parts::FLOATING
                | windows::Parts::POSITION)
    );
    assert!(c.set_after_show == windows::Parts::STATE);
}

#[test]
fn open_window_checks_every_argument_first() {
    let mut f = fx("open-checks", ALL);
    let file = f.dir.join("a-file");
    std::fs::write(&file, b"x").unwrap();
    let folder = f.dir.join("home");

    let mut r = plain_window();
    r.session = Some("work".into());
    r.launch = Some(windows::Launch::Profile("default".into()));
    invalid(f.ctx.open_window(r));

    let mut r = plain_window();
    r.session = Some("work".into());
    r.cwd = Some(folder.to_string_lossy().into_owned());
    invalid(f.ctx.open_window(r));

    let long = "n".repeat(65);
    for name in ["", "a/b", "a b", "../x", "host:work", long.as_str()] {
        let mut r = plain_window();
        r.session = Some(name.into());
        invalid(f.ctx.open_window(r));
    }

    let a_file = file.to_string_lossy().into_owned();
    for cwd in [
        "relative",
        "",
        "/nonexistent-folder-for-this-test",
        a_file.as_str(),
    ] {
        let mut r = plain_window();
        r.cwd = Some(cwd.into());
        invalid(f.ctx.open_window(r));
    }

    let mut r = plain_window();
    r.launch = Some(windows::Launch::Argv(Vec::new()));
    invalid(f.ctx.open_window(r));
    let mut r = plain_window();
    r.launch = Some(windows::Launch::Argv(vec!["sh".into(), "a\0b".into()]));
    invalid(f.ctx.open_window(r));
    let mut r = plain_window();
    r.launch = Some(windows::Launch::Profile("bad\nname".into()));
    invalid(f.ctx.open_window(r));

    for (workspace, monitor) in [
        (Some("a b"), None),
        (Some("x/y"), None),
        (None, Some("")),
        (None, Some("DP 1")),
    ] {
        let mut want = no_place();
        want.workspace = workspace.map(str::to_owned);
        want.monitor = monitor.map(str::to_owned);
        let mut r = plain_window();
        r.want = Some(want);
        invalid(f.ctx.open_window(r));
    }
    for (columns, rows) in [
        (Some(1), Some(1)),
        (Some(2), Some(0)),
        (Some(80), None),
        (None, Some(24)),
        (Some(1001), Some(24)),
        (Some(80), Some(501)),
    ] {
        let mut want = no_place();
        want.columns = columns;
        want.rows = rows;
        let mut r = plain_window();
        r.want = Some(want);
        invalid(f.ctx.open_window(r));
    }
    let mut want = no_place();
    want.position = Some((100_001, 0));
    let mut r = plain_window();
    r.want = Some(want);
    invalid(f.ctx.open_window(r));

    f.nothing_queued();
    assert_eq!(f.shared.ext.windows.open_count(), 0);
    // A refused call does not count against the limit.
    let _s = shell(&f, true, PLAIN);
    for n in 0..OPEN_BURST {
        assert!(f.ctx.open_window(plain_window()).is_ok(), "call {n}");
    }
}

#[test]
fn open_window_answers_only_the_parts_it_asked_for() {
    let mut f = fx("open-parts", ALL);
    let s = shell(&f, true, PLAIN);
    let folder = f.dir.join("home");
    let mut want = no_place();
    want.workspace = Some("web".into());
    want.columns = Some(2);
    want.rows = Some(1);
    let mut r = plain_window();
    r.launch = Some(windows::Launch::Profile("default".into()));
    r.cwd = Some(folder.to_string_lossy().into_owned());
    r.want = Some(want);
    // The shell says it did everything; the plugin asked for two parts.
    let opened = f.ctx.open_window(r).unwrap();
    assert!(opened.placed == (windows::Parts::WORKSPACE | windows::Parts::SIZE));
    match &s.calls()[..] {
        [
            WindowCall::Open {
                profile,
                argv,
                cwd,
                want,
                ..
            },
        ] => {
            assert_eq!(profile.as_deref(), Some("default"));
            assert!(argv.is_empty());
            assert_eq!(cwd.as_deref(), Some(folder.as_path()));
            assert_eq!(want.workspace.as_deref(), Some("web"));
            assert_eq!(want.size, Some((2, 1)));
        }
        other => panic!("{other:?}"),
    }
    assert!(lock(&f.shared.owned_panes).contains(&opened.pane));

    // A window that shows a session: its pane is not the plugin's own.
    let mut r = plain_window();
    r.session = Some("work".into());
    let shown = f.ctx.open_window(r).unwrap();
    assert!(!lock(&f.shared.owned_panes).contains(&shown.pane));
    assert!(shown.placed == windows::Parts::default());
    assert!(matches!(
        &s.calls()[1],
        WindowCall::Open { session: Some(name), argv, profile: None, cwd: None, .. }
            if name == "work" && argv.is_empty()
    ));
}

#[test]
fn place_reaches_only_windows_that_exist() {
    let mut f = fx("place", ALL);
    let s = shell(&f, true, PLAIN);
    let mut want = no_place();
    want.monitor = Some("DP-2".into());
    assert!(matches!(f.ctx.place(99, want.clone()), Err(Error::Gone)));
    assert!(s.calls().is_empty());

    let done = f.ctx.place(1, want).unwrap();
    assert!(done == windows::Parts::MONITOR);
    assert!(matches!(
        &s.calls()[..],
        [WindowCall::Place { window: WindowId(1), want }] if want.monitor.as_deref() == Some("DP-2")
    ));

    // Nothing asked: nothing done, and the shell is not asked.
    let none = f.ctx.place(1, no_place()).unwrap();
    assert!(none == windows::Parts::default());
    assert_eq!(s.calls().len(), 1);

    // Never smaller than 2 by 1 cells.
    let mut small = no_place();
    small.columns = Some(1);
    small.rows = Some(1);
    invalid(f.ctx.place(1, small));
    let mut bad = no_place();
    bad.workspace = Some("../1".into());
    invalid(f.ctx.place(1, bad));
    assert_eq!(s.calls().len(), 1);
}

#[test]
fn terminal_open_with_a_new_window_answers_the_pane() {
    let mut f = fx("terminal-open", &["pane.open"]);
    let _s = shell(&f, true, PLAIN);
    let pane = terminal::Host::open(
        &mut f.ctx,
        terminal::OpenRequest {
            profile: Some("default".into()),
            argv: None,
            cwd: None,
            placement: terminal::Placement::NewWindow,
            window: None,
        },
    );
    assert!(matches!(pane, Ok(77)), "{pane:?}");
    assert!(lock(&f.shared.owned_panes).contains(&77));
}

#[test]
fn an_answer_nobody_waits_for_is_handed_back() {
    let f = fx("nobody", ALL);
    let answer = Ok(WindowAnswer::Count(1));
    assert_eq!(
        deliver_answer(&f.env, 12345, answer.clone()),
        Delivered::Nobody(answer)
    );
    let failed = Err(WindowError::Gone);
    assert_eq!(
        deliver_answer(&f.env, 12345, failed.clone()),
        Delivered::Nobody(failed)
    );
}

#[test]
fn a_shell_that_cannot_do_it_is_an_honest_error() {
    let mut f = fx("unsupported", ALL);
    let env = f.env.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    let t = std::thread::spawn(move || {
        while !stop2.load(Ordering::SeqCst) {
            for (_, token, _) in env.requests.take_windows() {
                let why = WindowError::Unsupported("not here".into());
                let _ = deliver_answer(&env, token, Err(why));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    });
    unsupported(f.ctx.open_window(plain_window()));
    assert_eq!(
        f.shared.ext.windows.open_count(),
        0,
        "a window that did not open does not count"
    );
    unsupported(f.ctx.can_place());
    unsupported(f.ctx.restore());
    stop.store(true, Ordering::SeqCst);
    let _ = t.join();
}

// ----------------------------------------------------------------- layouts

#[test]
fn a_layout_is_named_never_given_as_a_path() {
    let mut f = fx("names", ALL);
    f.layout("work", ONE_PROGRAM);
    let outside = f.dir.join("outside.toml");
    std::fs::write(&outside, ONE_PROGRAM).unwrap();
    let long = "n".repeat(65);
    let bad = [
        outside.to_string_lossy().into_owned(),
        "/etc/passwd".to_owned(),
        "..".to_owned(),
        "../outside".to_owned(),
        "../layouts/work".to_owned(),
        "layouts/work".to_owned(),
        "work/".to_owned(),
        "a\\b".to_owned(),
        "a b".to_owned(),
        "work\0".to_owned(),
        "work\n".to_owned(),
        ".work".to_owned(),
        "-work".to_owned(),
        "~".to_owned(),
        "wörk".to_owned(),
        String::new(),
        long,
    ];
    for name in &bad {
        assert!(!name_ok(name), "{name:?}");
        invalid(f.ctx.apply_layout(name.clone()));
        invalid(f.ctx.save_layout(name.clone(), true));
        invalid(f.ctx.create_session(session_request(name)));
    }
    f.nothing_queued();
    let longest = "n".repeat(64);
    for name in ["work", "a.b_c-d", "9", longest.as_str()] {
        assert!(name_ok(name), "{name}");
    }
    // The refused calls did not count: the next one is served.
    let s = shell(&f, true, PLAIN);
    assert_eq!(f.ctx.apply_layout("work".into()).unwrap(), 1);
    assert_eq!(s.calls().len(), 1);
}

#[test]
fn a_layout_that_is_not_there_is_gone() {
    let mut f = fx("missing", ALL);
    assert!(matches!(
        f.ctx.apply_layout("nothing".into()),
        Err(Error::Gone)
    ));
    f.nothing_queued();

    let mut g = fx("unreadable", ALL);
    g.layout("broken", "this is not a layout\n");
    assert!(matches!(
        g.ctx.apply_layout("broken".into()),
        Err(Error::Other(_))
    ));
    g.nothing_queued();
}

#[test]
fn the_user_is_asked_before_a_plugin_opens_a_layout_with_programs() {
    // No: nothing starts.
    let mut f = fx_as("ask-no", HostMode::Gui, TrustLevel::Unsigned, ALL);
    assert!(matches!(
        f.shared.grants.check(&Capability::WindowsManage),
        Check::Granted
    ));
    f.layout("work", TWO_PROGRAMS);
    let s = shell(&f, false, PLAIN);
    let r = f.ctx.apply_layout("work".into());
    assert!(matches!(r, Err(Error::Cancelled)), "{r:?}");
    assert!(s.calls().is_empty(), "nothing was opened");
    let asked = s.questions();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].title, "Open the layout work?");
    assert_eq!(
        asked[0].detail,
        "The plugin Tiler asks to open your saved layout work. It starts 2 programs on this \
         computer."
    );
    assert_eq!(asked[0].accept, "Open");
    drop(s);

    // Yes: the shell gets the file under the layouts folder and the hash
    // of the bytes the question was about.
    let mut f = fx_as("ask-yes", HostMode::Gui, TrustLevel::Unsigned, ALL);
    f.layout("work", ONE_PROGRAM);
    let s = shell(&f, true, PLAIN);
    assert_eq!(f.ctx.apply_layout("work".into()).unwrap(), 1);
    let asked = s.questions();
    assert_eq!(asked.len(), 1);
    assert!(
        asked[0]
            .detail
            .ends_with("It starts 1 program on this computer."),
        "{}",
        asked[0].detail
    );
    match &s.calls()[..] {
        [WindowCall::ApplyLayout { path, file_hash }] => {
            assert_eq!(path, &f.layouts().join("work.toml"));
            assert_eq!(
                *file_hash,
                crabitty_config::layout_trust::sha256(ONE_PROGRAM.as_bytes())
            );
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_layout_without_programs_and_a_bundled_plugin_are_not_asked_about() {
    let mut f = fx_as("ask-plain", HostMode::Gui, TrustLevel::Unsigned, ALL);
    f.layout("work", PLAIN);
    let s = shell(&f, false, PLAIN);
    assert_eq!(f.ctx.apply_layout("work".into()).unwrap(), 1);
    assert!(s.questions().is_empty());
    drop(s);

    let mut f = fx("ask-bundled", ALL);
    f.layout("work", TWO_PROGRAMS);
    let s = shell(&f, false, PLAIN);
    assert_eq!(f.ctx.apply_layout("work".into()).unwrap(), 1);
    assert!(s.questions().is_empty());
}

#[test]
fn no_answer_to_the_question_starts_nothing() {
    // Nobody answers: the question is filed and the call would wait. The
    // sender is dropped instead, which is what a closed dialog does.
    let mut f = fx_as("ask-silent", HostMode::Gui, TrustLevel::Signed, ALL);
    f.layout("work", ONE_PROGRAM);
    let (env, shared) = (f.env.clone(), f.shared.clone());
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    let t = std::thread::spawn(move || {
        while !stop2.load(Ordering::SeqCst) {
            for r in env.requests.take() {
                if let PluginRequest::Confirm { prompt, .. } = r {
                    drop(lock(&shared.pending_confirms).remove(&prompt));
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    });
    let r = f.ctx.apply_layout("work".into());
    stop.store(true, Ordering::SeqCst);
    let _ = t.join();
    assert!(matches!(r, Err(Error::Cancelled)), "{r:?}");
    assert!(
        f.env.requests.take_windows().is_empty(),
        "nothing was opened"
    );
}

#[test]
fn list_layouts_tells_names_and_counts_only() {
    let mut f = fx("list", ALL);
    f.layout("plain", PLAIN);
    f.layout("two", TWO_PROGRAMS);
    f.layout("broken", "MARKER not a layout\n");
    f.layout(".hidden", PLAIN);
    f.layout("-dash", PLAIN);
    std::fs::write(f.layouts().join("notes.txt"), "MARKER").unwrap();
    let list = f.ctx.list_layouts().unwrap();
    let names: Vec<&str> = list.iter().map(|l| l.name.as_str()).collect();
    assert_eq!(names, ["plain", "two"]);
    assert_eq!((list[0].windows, list[0].programs), (1, 0));
    assert_eq!(
        (list[1].windows, list[1].panes, list[1].programs),
        (1, 2, 2)
    );
    assert!(!format!("{list:?}").contains("MARKER"));
    f.nothing_queued();
}

#[test]
fn save_layout_writes_a_private_file_that_starts_nothing() {
    let mut f = fx("save", ALL);
    let s = shell(&f, true, PLAIN);
    assert!(f.ctx.save_layout("mine".into(), false).is_ok());
    let file = f.layouts().join("mine.toml");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), PLAIN);
    assert_eq!(s.calls(), vec![WindowCall::LayoutText]);
    private(&file);
    let left: Vec<_> = std::fs::read_dir(f.layouts())
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name())
        .collect();
    assert_eq!(left.len(), 1, "no temporary file stays: {left:?}");
}

#[cfg(unix)]
fn private(file: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    let mode = std::fs::metadata(file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[cfg(not(unix))]
fn private(file: &Path) {
    assert!(file.exists());
}

#[test]
fn save_layout_keeps_a_file_that_exists_unless_told() {
    let mut f = fx("save-exists", ALL);
    f.layout("mine", ONE_PROGRAM);
    let s = shell(&f, true, PLAIN);
    invalid(f.ctx.save_layout("mine".into(), false));
    assert!(s.calls().is_empty(), "refused before the shell was asked");
    assert_eq!(
        std::fs::read_to_string(f.layouts().join("mine.toml")).unwrap(),
        ONE_PROGRAM
    );
    drop(s);

    let mut f = fx("save-over", ALL);
    f.layout("mine", ONE_PROGRAM);
    let _s = shell(&f, true, PLAIN);
    assert!(f.ctx.save_layout("mine".into(), true).is_ok());
    assert_eq!(
        std::fs::read_to_string(f.layouts().join("mine.toml")).unwrap(),
        PLAIN
    );
}

#[test]
fn save_layout_never_writes_a_program_to_start() {
    // Whatever the shell hands over: a text that starts a program, or one
    // that is no layout, or one with a control character, is not written.
    for (tag, text) in [
        ("save-run", ONE_PROGRAM.to_owned()),
        ("save-junk", "not a layout".to_owned()),
        ("save-esc", format!("{PLAIN}# \u{1b}[2J\n")),
        ("save-big", format!("{PLAIN}{}", "# x\n".repeat(70_000))),
    ] {
        let mut f = fx(tag, ALL);
        let _s = shell(&f, true, &text);
        let r = f.ctx.save_layout("mine".into(), true);
        assert!(matches!(r, Err(Error::Other(_))), "{tag}: {r:?}");
        assert!(!f.layouts().join("mine.toml").exists(), "{tag}");
    }
}

// ---------------------------------------------------------------- sessions

#[test]
fn create_session_checks_its_arguments() {
    let mut f = fx("create", ALL);
    let mut r = session_request("build");
    r.profile = "bad\nprofile".into();
    invalid(f.ctx.create_session(r));
    let mut r = session_request("build");
    r.cwd = Some("relative".into());
    invalid(f.ctx.create_session(r));
    let mut r = session_request("build");
    r.cwd = Some(f.dir.join("home").to_string_lossy().into_owned());
    unsupported(f.ctx.create_session(r));
    f.nothing_queued();
}

// ------------------------------------------------- terminal.open's answer

/// Stands in for a window that answers every `OpenPane` with the next of
/// `answers` (as the host thread hands the window's answer on), and keeps
/// the folder each one asked for.
struct Window {
    stop: Arc<AtomicBool>,
    folders: Arc<Mutex<Vec<Option<String>>>>,
    thread: Option<JoinHandle<()>>,
}

impl Window {
    fn new(f: &Fx, answers: Vec<crate::env::OpenReply>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let folders = Arc::new(Mutex::new(Vec::new()));
        let (env, stop2, folders2) = (f.env.clone(), stop.clone(), folders.clone());
        let thread = std::thread::spawn(move || {
            let mut answers = answers.into_iter();
            while !stop2.load(Ordering::SeqCst) {
                for r in env.requests.take() {
                    if let PluginRequest::OpenPane { token, cwd, .. } = r {
                        lock(&folders2).push(cwd);
                        let answer = answers.next().expect("an answer for every open");
                        if let Some(tx) = lock(&env.open_replies).remove(&token) {
                            let _ = tx.send(answer);
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        Self {
            stop,
            folders,
            thread: Some(thread),
        }
    }

    fn folders(&self) -> Vec<Option<String>> {
        lock(&self.folders).clone()
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn open_in(f: &mut Fx, cwd: Option<&str>, placement: terminal::Placement) -> Result<u64, Error> {
    terminal::Host::open(
        &mut f.ctx,
        terminal::OpenRequest {
            profile: None,
            argv: Some(vec!["sh".into()]),
            cwd: cwd.map(str::to_owned),
            placement,
            window: None,
        },
    )
}

/// Broken, a plugin would hear "the pane could not be opened" whatever
/// happened: a folder that is gone would not read as `invalid` naming the
/// folder (the agents window part could not say which folder is gone),
/// and the window's own reason would be lost or reach the plugin with
/// escape sequences in it.
#[test]
fn terminal_open_tells_why_no_pane_opened() {
    use crabitty_core::plugins::{PANE_FOLDER_RULE, PaneOpenError};
    let mut f = fx("open-why", &["pane.open:sh"]);
    let w = Window::new(
        &f,
        vec![
            Err(PaneOpenError::folder("/gone/x")),
            Err(PaneOpenError::Other(
                "Cannot open a tab: no such program\u{1b}[2J".into(),
            )),
            Err(PaneOpenError::Other("  ".into())),
            Ok(42),
        ],
    );
    match open_in(&mut f, Some("/gone/x"), terminal::Placement::NewTab) {
        Err(Error::Invalid(m)) => {
            assert!(m.starts_with(PANE_FOLDER_RULE), "{m}");
            assert!(m.ends_with("/gone/x"), "the folder is named: {m}");
        }
        other => panic!("{other:?}"),
    }
    match open_in(&mut f, None, terminal::Placement::SplitRight) {
        Err(Error::Other(m)) => {
            assert!(m.starts_with("Cannot open a tab: no such program"), "{m}");
            assert!(!m.contains('\u{1b}'), "cleaned: {m:?}");
        }
        other => panic!("{other:?}"),
    }
    // A window with no reason: what the call always said.
    match open_in(&mut f, None, terminal::Placement::SplitDown) {
        Err(Error::Other(m)) => assert_eq!(m, crate::ctx::OPEN_FAILED),
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        open_in(&mut f, None, terminal::Placement::NewTab),
        Ok(42)
    ));
    // A window's host passes a folder it cannot check on to the window
    // (its panes may run on another computer): the window decided above.
    assert_eq!(w.folders(), [Some("/gone/x".to_owned()), None, None, None]);
    assert!(lock(&f.shared.owned_panes).contains(&42));
}

/// Broken, the session daemon's plugins would start an agent in a folder
/// that is gone: the daemon would show a pane that failed to start and
/// tell the plugin a pane opened. A relative or empty folder would reach
/// a window at all.
#[test]
fn the_daemons_host_refuses_a_folder_that_is_not_there_before_anything_starts() {
    use crabitty_core::plugins::PANE_FOLDER_RULE;
    let mut f = fx_as(
        "open-headless",
        HostMode::Headless,
        TrustLevel::Bundled,
        &["pane.open:sh"],
    );
    for cwd in ["/nonexistent-folder-for-this-test", "relative", ""] {
        match open_in(&mut f, Some(cwd), terminal::Placement::NewTab) {
            Err(Error::Invalid(m)) => {
                assert!(m.starts_with(PANE_FOLDER_RULE), "{cwd}: {m}");
                assert!(m.ends_with(cwd), "{cwd}: {m}");
            }
            other => panic!("{cwd}: {other:?}"),
        }
    }
    f.nothing_queued();
    // A folder that exists goes to the daemon as asked.
    let home = f.dir.join("home").to_string_lossy().into_owned();
    let w = Window::new(&f, vec![Ok(5)]);
    assert!(matches!(
        open_in(&mut f, Some(&home), terminal::Placement::NewTab),
        Ok(5)
    ));
    assert_eq!(w.folders(), [Some(home)]);
    drop(w);
    // A window's host refuses what is no absolute path on any system.
    let mut g = fx("open-relative", &["pane.open:sh"]);
    for cwd in ["relative", "", "a\nb"] {
        assert!(
            matches!(
                open_in(&mut g, Some(cwd), terminal::Placement::NewTab),
                Err(Error::Invalid(_))
            ),
            "{cwd:?}"
        );
    }
    g.nothing_queued();
}

/// Broken, a shell's refusal of a new window would reach the plugin as
/// "the pane could not be opened" and its reason would be lost.
#[test]
fn a_new_windows_refusal_reaches_terminal_open_with_its_reason() {
    let f = fx("open-window-why", &["pane.open:sh"]);
    for (answer, want) in [
        (
            Err(WindowError::Other("the window could not be opened".into())),
            Error::Other("the window could not be opened".into()),
        ),
        (
            Err(WindowError::Invalid("bad".into())),
            Error::Invalid("bad".into()),
        ),
        (
            Err(WindowError::Gone),
            Error::Other(crate::ctx::OPEN_FAILED.into()),
        ),
        (
            Ok(WindowAnswer::Count(1)),
            Error::Other(crate::ctx::OPEN_FAILED.into()),
        ),
    ] {
        let (tx, rx) = channel();
        lock(&f.env.open_replies).insert(9, tx);
        assert_eq!(deliver_answer(&f.env, 9, answer), Delivered::Waiter);
        let got = rx.recv().unwrap();
        let err = got.expect_err("no pane");
        assert_eq!(
            format!("{:?}", crate::ctx::open_error(&err)),
            format!("{want:?}")
        );
    }
}

// ------------------------------------------------- names, not paths

/// Broken, a plugin that does not come with the terminal could name its
/// own file, or one it wrote into its data folder, by a path whose base
/// name it was granted, and have it run outside its box; a bundled plugin
/// could no longer pass a path; or the log would show the base name only.
#[test]
fn a_path_is_refused_as_a_program_unless_the_plugin_is_bundled() {
    /// Uses and refusals (a refusal starts with `!`).
    #[derive(Default)]
    struct Log(Mutex<Vec<String>>);
    impl crate::seams::CapabilityLog for Log {
        fn record(&self, _: &str, capability: &str, target: &str) {
            lock(&self.0).push(format!("{capability} {target}"));
        }
        fn denied(&self, _: &str, capability: &str, target: &str) {
            lock(&self.0).push(format!("!{capability} {target}"));
        }
    }
    let profile = |argv0: &str, env: &[(&str, &str)]| {
        vec![profiles::Profile {
            name: "p".into(),
            argv: vec![argv0.into()],
            cwd: None,
            env: env
                .iter()
                .map(|(k, v)| types::KeyValue {
                    key: (*k).into(),
                    value: (*v).into(),
                })
                .collect(),
            keywords: String::new(),
            theme: None,
        }]
    };
    let caps = &["pane.open:sh", "windows.manage", "profiles"];
    let paths = [
        "/tmp/data/sh",
        "./sh",
        "../sh",
        "bin/sh",
        r"C:\data\sh",
        "C:sh",
        ".sh",
        ".",
        "..",
    ];
    for trust in [
        TrustLevel::Trusted,
        TrustLevel::Signed,
        TrustLevel::Unsigned,
    ] {
        let mut f = fx_as(&format!("path-{trust:?}"), HostMode::Gui, trust, caps);
        for p in paths {
            let r = terminal::Host::open(
                &mut f.ctx,
                terminal::OpenRequest {
                    profile: None,
                    argv: Some(vec![p.into()]),
                    cwd: None,
                    placement: terminal::Placement::NewTab,
                    window: None,
                },
            );
            assert!(matches!(r, Err(Error::Invalid(_))), "{trust:?} {p}: {r:?}");
            let mut w = plain_window();
            w.launch = Some(windows::Launch::Argv(vec![p.into()]));
            invalid(f.ctx.open_window(w));
            invalid(profiles::Host::set_profiles(&mut f.ctx, profile(p, &[])));
        }
        // A name, but variables that make it another file.
        for k in ["PATH", "LD_PRELOAD", "DYLD_INSERT_LIBRARIES"] {
            invalid(profiles::Host::set_profiles(
                &mut f.ctx,
                profile("sh", &[(k, "/tmp/data")]),
            ));
        }
        profiles::Host::set_profiles(&mut f.ctx, profile("sh", &[("TERM", "x")])).unwrap();
        f.nothing_queued();
        let w = Window::new(&f, vec![Ok(3)]);
        assert!(matches!(
            open_in(&mut f, None, terminal::Placement::NewTab),
            Ok(3)
        ));
        drop(w);
    }

    // A bundled plugin passes a path, and the log keeps it as given.
    let mut f = fx("path-bundled", caps);
    let log = Arc::new(Log::default());
    f.env = Arc::new(HostEnv::new(
        Arc::new(RequestQueue::default()),
        Arc::new(Panes),
        HostServices {
            capability_log: log.clone(),
            ..HostServices::default()
        },
        channel().0,
        f.env.layout.clone(),
    ));
    let logged = |trust: TrustLevel, env: &Arc<HostEnv>| {
        let m = Arc::new(manifest(caps));
        let grants = Arc::new(GrantSet::compute(&m, trust, &m.capabilities));
        PluginCtx::new(Arc::new(PluginShared::new(
            m,
            trust,
            grants,
            Arc::new(PluginLog::default()),
            Limits::default(),
            1,
            env.clone(),
        )))
    };
    let ask = || terminal::OpenRequest {
        profile: None,
        argv: Some(vec!["/bin/sh".into()]),
        cwd: None,
        placement: terminal::Placement::NewTab,
        window: None,
    };
    let w = Window::new(&f, vec![Ok(4)]);
    let mut c = logged(TrustLevel::Bundled, &f.env);
    assert!(matches!(terminal::Host::open(&mut c, ask()), Ok(4)));
    drop(w);
    let mut c = logged(TrustLevel::Trusted, &f.env);
    assert!(matches!(
        terminal::Host::open(&mut c, ask()),
        Err(Error::Invalid(_))
    ));
    assert_eq!(*lock(&log.0), ["pane.open /bin/sh", "!pane.open /bin/sh"]);
}
