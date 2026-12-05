//! A plain window's hand-over against a scripted daemon: the steps the
//! window takes, what it does when one of them fails, and what happens to
//! its panes and to the keys typed meanwhile. The programs are real ones
//! on real terminals; the daemon is a recording of what it was sent.
//! (The same against the real daemon: the shell's own tests.) Every Unix:
//! the programs are `/bin/sh` scripts. Windows hands a window over through
//! the same code; its test runs against a real daemon
//! (`crates/gui/tests/handover.rs`).

use std::collections::VecDeque;
use std::ffi::OsString;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crabitty_config::{ActionRef, Config};
use crabitty_pty::WinSize;
use crabitty_render::{Renderer, SurfaceSize};
use crabitty_session_proto::layout::LayoutDoc;
use crabitty_text::{FontConfig, FontSystem, Hinting, Scale};

use super::TerminalWindow;
use super::session_tests::{FakeLink, NoWake, TestHost};
use crate::action::ActionError;
use crate::input::{ImeEvent, InputEvent};
use crate::layout::{PaneId, TabId};
use crate::session::handover::{
    Bound, HandoverChannel, HandoverConnector, HandoverError, PaneOffer, PaneStart, Query, Refusal,
    Reserve, Reserved,
};
use crate::session::{LayoutView, SessionLink, SessionUpdate};
use crate::session_layout::{SessionLayout, WireIds};
use crate::{Pane, PaneOptions, Waker};

#[path = "reach_tests.rs"]
mod reach;

/// A private home for the programs: nothing of the real one is read or
/// written, and none of the session's own folders either.
pub(super) struct Home(pub(super) PathBuf);

impl Home {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("handover-{}-{n}", std::process::id()));
        for sub in ["config", "data", "state", "cache", "run"] {
            std::fs::create_dir_all(dir.join(sub)).expect("private home");
        }
        Self(dir)
    }

    fn options(&self, script: &str) -> PaneOptions {
        let var = |k: &str, v: PathBuf| (OsString::from(k), Some(v.into_os_string()));
        PaneOptions {
            command: crabitty_pty::Command {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
                cwd: Some(self.0.clone()),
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

/// Echoes what is typed, byte for byte, and says when a hang-up arrives.
pub(super) const ECHO: &str = "trap 'echo hung-up > hup' HUP; stty raw -echo; echo ready; exec cat";

/// As [`ECHO`], but `cat` runs as a job of its own in the foreground of
/// the terminal, as a program started at a shell's prompt does: the
/// window counts it as running.
// Used by the close tests, which run on Linux.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) const BUSY: &str =
    "trap 'echo hung-up > hup' HUP; set -m; stty raw -echo; echo ready; cat; exit 0";

/// Counts on, twenty times a second.
pub(super) const TICK: &str = "i=0; while :; do i=$((i+1)); echo tick $i; sleep 0.05; done";

/// How the scripted daemon answers the end of a transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum End {
    Bound,
    /// Bound, but this pane (its place in the reserved ids) did not start.
    NotStarted(usize),
    Failed,
    /// The connection breaks: no answer.
    Lost,
}

pub(super) struct Plan {
    pub(super) connect: Option<&'static str>,
    pub(super) names_taken: u32,
    pub(super) limits: bool,
    pub(super) session_fails: bool,
    pub(super) pane_fails: Option<usize>,
    pub(super) end: End,
    /// Answers to questions about a lost end, in order; none left: the
    /// question's connection fails.
    pub(super) queries: VecDeque<Query>,
    /// So many questions are answered with a failure first.
    pub(super) failed_queries: u32,
    pub(super) daemon_gone: bool,
    /// The answer of the daemon that took the place of the one that is
    /// gone (it runs what the first one ran).
    pub(super) after_exit: Option<Query>,
    /// The transfer waits at its first step while this is set.
    pub(super) wait: bool,
    /// The daemon picks a free name itself and holds this one.
    pub(super) held_name: Option<String>,
}

impl Default for Plan {
    fn default() -> Self {
        Self {
            connect: None,
            names_taken: 0,
            held_name: None,
            limits: false,
            session_fails: false,
            pane_fails: None,
            end: End::Bound,
            queries: VecDeque::new(),
            failed_queries: 0,
            daemon_gone: false,
            after_exit: None,
            wait: false,
        }
    }
}

pub(super) struct SeenPane {
    pane: u64,
    live: bool,
    /// The program's terminal, kept open as the daemon would.
    _master: Option<OwnedFd>,
}

#[derive(Default)]
pub(super) struct Seen {
    pub(super) connects: u32,
    pub(super) reserves: Vec<Reserve>,
    pub(super) reserved: Option<Reserved>,
    pub(super) session: Option<(LayoutDoc, Vec<PaneStart>)>,
    pub(super) panes: Vec<SeenPane>,
    /// The terminal size sent with each pane, in order.
    pub(super) sizes: Vec<WinSize>,
    /// The window saw the daemon's process end.
    pub(super) exit_seen: bool,
    pub(super) ended: bool,
    pub(super) abandoned: Vec<String>,
    pub(super) queries: u32,
}

#[derive(Default)]
pub(super) struct Daemon {
    plan: Mutex<Plan>,
    go: Condvar,
    seen: Mutex<Seen>,
    link: FakeLink,
}

impl Daemon {
    pub(super) fn with(plan: Plan) -> Arc<Self> {
        Arc::new(Self {
            plan: Mutex::new(plan),
            ..Self::default()
        })
    }

    pub(super) fn plan(&self, f: impl FnOnce(&mut Plan)) {
        f(&mut self.plan.lock().unwrap());
        self.go.notify_all();
    }

    pub(super) fn seen<R>(&self, f: impl FnOnce(&Seen) -> R) -> R {
        f(&self.seen.lock().unwrap())
    }
}

pub(super) struct Door(pub(super) Arc<Daemon>);
struct Line(Arc<Daemon>);

impl HandoverConnector for Door {
    fn connect(&self) -> Result<Box<dyn HandoverChannel>, HandoverError> {
        self.0.seen.lock().unwrap().connects += 1;
        match self.0.plan.lock().unwrap().connect {
            Some(why) => Err(HandoverError::Unsupported(why.into())),
            None => Ok(Box::new(Line(self.0.clone()))),
        }
    }

    fn attach(&self, _: &str, _: Arc<dyn Waker>) -> Result<Box<dyn SessionLink>, String> {
        Ok(Box::new(self.0.link.clone()))
    }
}

impl HandoverChannel for Line {
    fn reserve(&mut self, r: &Reserve) -> Result<Reserved, HandoverError> {
        let d = &self.0;
        let plan = d.plan.lock().unwrap();
        let (mut plan, _) =
            d.go.wait_timeout_while(plan, Duration::from_secs(20), |p| p.wait)
                .unwrap();
        d.seen.lock().unwrap().reserves.push(r.clone());
        if plan.names_taken > 0 {
            plan.names_taken -= 1;
            return Err(HandoverError::Refused {
                reason: Refusal::NameTaken,
                text: "A session of that name exists.".into(),
            });
        }
        if plan.limits {
            return Err(HandoverError::Refused {
                reason: Refusal::Limits,
                text: "There are too many sessions.".into(),
            });
        }
        let ids = Reserved {
            session: 7,
            tab_ids: (0..u64::from(r.tabs)).map(|i| 100 + i).collect(),
            pane_ids: (0..u64::from(r.panes + r.parked))
                .map(|i| 200 + i)
                .collect(),
            // A daemon that picks names gives the one it held.
            name: plan.held_name.clone().filter(|_| r.free_name),
        };
        d.seen.lock().unwrap().reserved = Some(ids.clone());
        Ok(ids)
    }

    fn send_session(&mut self, doc: LayoutDoc, facts: Vec<PaneStart>) -> Result<(), HandoverError> {
        if self.0.plan.lock().unwrap().session_fails {
            return Err(HandoverError::Failed("The layout was refused.".into()));
        }
        doc.validate(&crabitty_session_proto::Limits::default())
            .expect("a layout the daemon accepts");
        self.0.seen.lock().unwrap().session = Some((doc, facts));
        Ok(())
    }

    fn send_pane(&mut self, p: &PaneOffer<'_>) -> Result<(), HandoverError> {
        let mut seen = self.0.seen.lock().unwrap();
        if self.0.plan.lock().unwrap().pane_fails == Some(seen.panes.len()) {
            return Err(HandoverError::Channel("The connection broke.".into()));
        }
        seen.sizes.push(p.size);
        seen.panes.push(SeenPane {
            pane: p.pane,
            live: p.quiet.fds.is_some(),
            _master: p
                .quiet
                .fds
                .as_ref()
                .map(|f| f.master.try_clone().expect("a copy of the terminal")),
        });
        Ok(())
    }

    fn end(&mut self) -> Result<Bound, HandoverError> {
        let mut seen = self.0.seen.lock().unwrap();
        seen.ended = true;
        let ids = seen.reserved.clone().expect("reserved");
        match self.0.plan.lock().unwrap().end {
            End::Bound => Ok(Bound {
                session: ids.session,
                not_started: Vec::new(),
            }),
            End::NotStarted(i) => {
                // The daemon let the pane go: its copy of the terminal is
                // closed.
                let pane = ids.pane_ids[i];
                seen.panes.retain(|p| p.pane != pane);
                Ok(Bound {
                    session: ids.session,
                    not_started: vec![pane],
                })
            }
            End::Failed => {
                seen.panes.clear();
                Err(HandoverError::Failed(
                    "The session could not be started.".into(),
                ))
            }
            End::Lost => Err(HandoverError::Channel("The connection broke.".into())),
        }
    }

    fn abandon(&mut self, why: &str) {
        let mut seen = self.0.seen.lock().unwrap();
        seen.abandoned.push(why.to_owned());
        seen.panes.clear();
    }

    fn query(&mut self, _: u64) -> Result<Query, HandoverError> {
        let mut seen = self.0.seen.lock().unwrap();
        seen.queries += 1;
        let mut plan = self.0.plan.lock().unwrap();
        if seen.exit_seen
            && let Some(q) = plan.after_exit.take()
        {
            return Ok(q);
        }
        if plan.failed_queries > 0 {
            plan.failed_queries -= 1;
            return Err(HandoverError::Failed(
                "The question could not be read.".into(),
            ));
        }
        match plan.queries.pop_front() {
            Some(q) => {
                if q == Query::Unknown {
                    seen.panes.clear();
                }
                Ok(q)
            }
            None => Err(HandoverError::Channel("no answer".into())),
        }
    }

    fn daemon_exited(&mut self, _: Duration) -> bool {
        std::thread::sleep(Duration::from_millis(10));
        let (gone, replaced) = {
            let plan = self.0.plan.lock().unwrap();
            (plan.daemon_gone, plan.after_exit.is_some())
        };
        if gone {
            let mut seen = self.0.seen.lock().unwrap();
            seen.exit_seen = true;
            if !replaced {
                seen.panes.clear();
            }
        }
        gone
    }
}

pub(super) struct Rig {
    pub(super) home: Home,
    pub(super) daemon: Arc<Daemon>,
    pub(super) w: TerminalWindow,
    pub(super) host: TestHost,
}

impl Rig {
    /// A window whose first pane runs `scripts[0]`; the further scripts
    /// run in the panes the test opens, in order.
    pub(super) fn bare(plan: Plan, scripts: &[&str]) -> Self {
        let mut config = Config::default();
        config.window.padding = 0;
        Self::with_config(plan, scripts, config)
    }

    /// The same with this configuration.
    pub(super) fn with_config(plan: Plan, scripts: &[&str], config: Config) -> Self {
        let home = Home::new();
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
            width: 1000,
            height: 700,
            scale: Scale(1.0),
        };
        let pane = Pane::spawn_local(home.options(scripts[0]), Arc::new(NoWake)).expect("spawn");
        let renderer = Renderer::new(fonts, crate::apply::render_options(&config), surface);
        let mut w = TerminalWindow::new(config, pane, renderer);
        w.disable_discovery();
        let daemon = Daemon::with(plan);
        w.set_handover_connector(Some(Arc::new(Door(daemon.clone()))));
        let rest: Mutex<VecDeque<PaneOptions>> =
            Mutex::new(scripts[1..].iter().map(|s| home.options(s)).collect());
        w.set_pane_spawner(Box::new(move |_| {
            let options = rest.lock().unwrap().pop_front().expect("a script");
            Pane::spawn_local(options, Arc::new(NoWake))
        }));
        Self {
            home,
            daemon,
            w,
            host: TestHost::default(),
        }
    }

    /// A window whose first pane runs `scripts[0]`; each further script
    /// runs in a tab of its own.
    pub(super) fn new(plan: Plan, scripts: &[&str]) -> Self {
        let mut rig = Self::bare(plan, scripts);
        for _ in 1..scripts.len() {
            rig.run("new_tab").expect("a new tab");
        }
        rig
    }

    pub(super) fn run(&mut self, action: &str) -> Result<(), ActionError> {
        self.w
            .perform(&mut self.host, &ActionRef::parse(action).unwrap())
    }

    pub(super) fn wake(&mut self) {
        self.w.on_wake(&mut self.host, Instant::now());
    }

    pub(super) fn until(&mut self, what: &str, mut f: impl FnMut(&mut Self) -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            self.wake();
            if f(self) {
                return;
            }
            assert!(
                Instant::now() < end,
                "timed out waiting for {what}; banner: {:?}",
                self.w.banner()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    pub(super) fn text(&self, pane: PaneId) -> String {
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

    pub(super) fn ready(&mut self, pane: PaneId, word: &str) {
        self.until(word, |r| r.text(pane).contains(word));
    }

    /// Types into the focused pane, as the keyboard does.
    pub(super) fn type_text(&mut self, text: &str) {
        self.w.handle_input(
            &mut self.host,
            InputEvent::Ime(ImeEvent::Commit(text.into())),
        );
    }

    pub(super) fn pids(&self) -> Vec<u32> {
        let mut ids = self.w.pane_ids();
        ids.extend(self.w.parked_panes());
        ids.iter()
            .map(|p| self.w.pane_by_id(*p).unwrap().process_id().expect("pid"))
            .collect()
    }

    pub(super) fn settled(&mut self) {
        self.until("the outcome", |r| !r.w.handover_active());
    }

    pub(super) fn hung_up(&self) -> bool {
        self.home.0.join("hup").exists()
    }
}

/// Whether process `pid` runs: it exists and has not ended (a process
/// that ended and was not collected yet is still listed, as ended). Linux
/// reads `/proc`, macOS its process table.
pub(super) fn runs(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|s| s.rsplit(") ").next().map(|r| !r.starts_with('Z')))
            .unwrap_or(false)
    }
    #[cfg(not(target_os = "linux"))]
    {
        crabitty_pty::process::facts(pid).is_ok_and(|f| f.is_some_and(|f| !f.ended))
    }
}

fn unavailable(r: Result<(), ActionError>) -> bool {
    matches!(r, Err(ActionError::Unavailable(_)))
}

#[test]
fn a_folder_gives_a_session_name_cut_to_the_rule() {
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::Path;

    use super::promote::folder_name;
    let home = Some(Path::new("/home/me"));
    let n = |p: &str| folder_name(Path::new(p), home);
    assert_eq!(n("/home/me/src/api").as_deref(), Some("api"));
    assert_eq!(n("/srv/api/").as_deref(), Some("api"));
    assert_eq!(n("/srv/v1.2_beta-x").as_deref(), Some("v1.2_beta-x"));
    // Characters outside the rule become one dash each, runs of dashes
    // one, and leading dots and dashes and trailing dashes go.
    assert_eq!(
        n("/srv/my project (old)").as_deref(),
        Some("my-project-old")
    );
    assert_eq!(n("/srv/a\u{1b}[31mb\nc").as_deref(), Some("a-31mb-c"));
    assert_eq!(n("/srv/.config").as_deref(), Some("config"));
    assert_eq!(n("/srv/..-.x").as_deref(), Some("x"));
    assert_eq!(n("/srv/caf\u{e9} cr\u{e8}me").as_deref(), Some("caf-cr-me"));
    // At most 48 bytes, with no dash left at the cut.
    let long = "x".repeat(100);
    assert_eq!(n(&format!("/srv/{long}")), Some("x".repeat(48)));
    let cut = format!("/srv/{}-tail", "y".repeat(47));
    assert_eq!(n(&cut), Some("y".repeat(47)));
    // Bytes that are not UTF-8.
    let raw = std::ffi::OsStr::from_bytes(b"/srv/caf\xe9");
    assert_eq!(folder_name(Path::new(raw), home).as_deref(), Some("caf"));
    // Nothing to name it after: the window's own name is used.
    for none in [
        "/home/me",
        "/home/me/",
        "/",
        "/srv/...",
        "/srv/---",
        "/srv/\u{e4}",
        "/srv/a/..",
    ] {
        assert_eq!(n(none), None, "{none}");
    }
    // The home folder only counts as itself.
    assert_eq!(
        folder_name(Path::new("/home/me"), None).as_deref(),
        Some("me")
    );
}

#[test]
fn a_window_has_a_name_from_its_first_moment() {
    let a = Rig::new(Plan::default(), &[ECHO]);
    let b = Rig::new(Plan::default(), &[ECHO]);
    for w in [&a.w, &b.w] {
        let name = w.window_name();
        assert!(super::promote::valid_name(name), "{name}");
        assert!(name.starts_with("default-"), "{name}");
    }
    assert_ne!(a.w.window_name(), b.w.window_name());
    let mut a = a;
    assert!(!a.w.set_window_name(b.w.window_name()), "taken");
    assert!(!a.w.set_window_name("two words"), "not a session name");
    assert!(!a.w.set_window_name(""), "empty");
    assert!(a.w.set_window_name("notes.2"));
    assert_eq!(a.w.window_name(), "notes.2");
    // A name is free again once its window is gone.
    let name = b.w.window_name().to_owned();
    drop(b);
    assert!(a.w.set_window_name(&name));
}

#[test]
fn detaching_gives_every_pane_to_the_daemon_and_closes_the_window() {
    // Two tabs, three splits in the second, and a parked pane (its slot
    // closes: the other panes of the tab take its space).
    let mut r = Rig::bare(Plan::default(), &[ECHO, TICK, TICK, TICK, TICK]);
    let first = r.w.focused_pane();
    r.ready(first, "ready");
    r.run("new_tab").expect("a tab");
    r.run("split_right").expect("a split");
    r.run("split_down").expect("a split");
    r.run("split_right").expect("a split");
    r.run("park_pane").expect("parks the focused pane");
    assert_eq!(r.w.tabs().len(), 2);
    assert_eq!(r.w.pane_ids().len(), 4);
    assert_eq!(r.w.parked_panes().len(), 1);
    let pids = r.pids();
    // Started from the window: the session is named after the folder.
    let name = r.home.0.file_name().unwrap().to_str().unwrap().to_owned();
    assert_eq!(r.w.proposed_session_name(), name);
    r.run("session_detach").expect("starts");
    assert!(r.w.handover_active());
    assert!(r.w.banner().is_some_and(|b| b.starts_with("Detaching")));
    r.until("the window to close", |r| r.host.closed);
    r.daemon.seen(|s| {
        assert_eq!(s.connects, 1);
        assert_eq!(s.reserves.len(), 1);
        let res = &s.reserves[0];
        assert_eq!(
            (res.name.as_str(), res.tabs, res.panes, res.parked),
            (name.as_str(), 2, 4, 1)
        );
        let (doc, facts) = s.session.as_ref().expect("the layout");
        assert_eq!(doc.session.0, 7);
        assert_eq!(doc.name, name);
        assert_eq!((doc.cols, doc.rows), (res.cols, res.rows));
        assert_eq!(doc.tabs.len(), 2);
        assert_eq!(doc.tray.len(), 1);
        let mut tabs: Vec<u64> = doc.tabs.iter().map(|t| t.id.0).collect();
        tabs.sort_unstable();
        assert_eq!(tabs, [100, 101]);
        let mut ids: Vec<u64> = doc.panes.iter().map(|p| p.pane.0).collect();
        ids.sort_unstable();
        assert_eq!(ids, [200, 201, 202, 203, 204]);
        assert_eq!(facts.len(), 5);
        assert!(facts.iter().all(|f| f.argv.is_empty()));
        assert_eq!(s.panes.len(), 5);
        assert!(s.panes.iter().all(|p| p.live));
        assert!(s.ended);
        assert!(s.abandoned.is_empty());
    });
    // The window goes away; the programs do not notice.
    let Rig {
        home, daemon, w, ..
    } = r;
    drop(w);
    std::thread::sleep(Duration::from_millis(300));
    for pid in &pids {
        assert!(runs(*pid), "pid {pid} lives on");
    }
    assert!(!home.0.join("hup").exists(), "no hang-up was delivered");
    // The daemon's copies close: now the terminals are gone.
    daemon.seen.lock().unwrap().panes.clear();
    let end = Instant::now() + Duration::from_secs(10);
    while pids.iter().any(|p| runs(*p)) {
        assert!(
            Instant::now() < end,
            "the programs end with their terminals"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// What the window registry holds of a window that is handed over: a
/// window on its session from the moment the daemon has it, and nothing
/// once the window has closed.
// The registry's manual recorder exists for Linux tests only.
#[cfg(target_os = "linux")]
#[test]
fn a_detached_window_is_recorded_as_its_session_until_it_closes() {
    use crate::window_registry::{WindowKind, decode, now_ms};
    let mut r = Rig::new(Plan::default(), &[ECHO]);
    let process = crate::instance::ProcessState::with_manual_registry();
    let rec = process.window_registry();
    rec.enable(&r.home.0.join("state"))
        .expect("recording starts");
    r.w.share_process_state(process.clone());
    r.w.record_window();
    let echo = r.w.focused_pane();
    r.ready(echo, "ready");
    let file = r.home.0.join("state/windows").join(format!(
        "{}.reg",
        rec.instance_id().expect("recording is on").to_hex()
    ));
    let written = || {
        rec.run_due_at(Instant::now() + Duration::from_secs(600), now_ms())
            .expect("the write");
        decode(&std::fs::read(&file).expect("a record")).expect("a valid record")
    };
    let before = written();
    assert!(matches!(before.windows[0].kind, WindowKind::Plain { .. }));
    let name = r.w.proposed_session_name();
    r.run("session_detach").expect("starts");
    r.until("the window to close", |r| r.host.closed);
    let handed = written();
    assert_eq!(handed.windows.len(), 1);
    assert_eq!(
        handed.windows[0].kind,
        WindowKind::Session {
            name,
            read_only: false,
            independent: false,
        }
    );
    // The shell closes the window it was asked to close.
    r.w.shutdown();
    assert!(written().windows.is_empty());
}

/// A quit keeps its windows in the record. A window that cannot hand its
/// programs over stays open: the quit is over, and the window is recorded
/// again as any open window is, so that closing it later removes it.
// The registry's manual recorder exists for Linux tests only.
#[cfg(target_os = "linux")]
#[test]
fn a_quit_the_window_cannot_follow_is_over_and_recording_goes_on() {
    use crate::window_registry::{WindowKind, decode, now_ms};
    let plan = Plan {
        end: End::Failed,
        ..Plan::default()
    };
    // A program runs: the quit question was about this window.
    let mut r = Rig::new(plan, &[BUSY]);
    let process = crate::instance::ProcessState::with_manual_registry();
    let rec = process.window_registry();
    rec.enable(&r.home.0.join("state"))
        .expect("recording starts");
    r.w.share_process_state(process.clone());
    r.w.record_window();
    let echo = r.w.focused_pane();
    r.ready(echo, "ready");
    r.until("the program in the foreground", move |r| {
        r.w.pane_by_id(echo)
            .is_some_and(|p| p.program_running() == Some(true))
    });
    let file = r.home.0.join("state/windows").join(format!(
        "{}.reg",
        rec.instance_id().expect("recording is on").to_hex()
    ));
    let read = || decode(&std::fs::read(&file).expect("a record")).expect("a valid record");
    let written = || {
        rec.run_due_at(Instant::now() + Duration::from_secs(600), now_ms())
            .expect("the write");
        read()
    };
    assert_eq!(written().windows.len(), 1);

    // The answer to the quit question is Detach; the daemon refuses.
    r.w.quit_close(&mut r.host, Some(crate::CloseChoice::Detach));
    assert_eq!(rec.next_deadline(), None, "a quit arms no write");
    r.settled();
    assert_eq!(r.w.banner(), Some("The session could not be started."));
    assert!(!r.host.closed);
    assert!(!r.w.is_session());
    // The window stayed: a write is due again and the window is in it.
    assert!(rec.next_deadline().is_some());
    let after = written();
    assert_eq!(after.windows.len(), 1);
    assert!(matches!(after.windows[0].kind, WindowKind::Plain { .. }));
    // Closed on its own later, it leaves the record.
    r.w.shutdown();
    assert!(written().windows.is_empty());
}

/// Every step before the end fails once: the window is as it was, says
/// why, and the keys typed meanwhile reach the program once, in order.
#[test]
fn a_failure_before_the_end_leaves_the_window_as_it_was() {
    /// A step's name, what makes it fail, and what the window then says.
    type Case = (&'static str, fn(&mut Plan), &'static str);
    let cases: [Case; 6] = [
        (
            "connecting",
            |p| p.connect = Some("The background session service is not running."),
            "The background session service is not running.",
        ),
        (
            "reserving",
            |p| p.limits = true,
            "There are too many sessions.",
        ),
        (
            "the layout",
            |p| p.session_fails = true,
            "The layout was refused.",
        ),
        (
            "the first pane",
            |p| p.pane_fails = Some(0),
            "The connection broke.",
        ),
        (
            "the second pane",
            |p| p.pane_fails = Some(1),
            "The connection broke.",
        ),
        (
            "the daemon's answer",
            |p| p.end = End::Failed,
            "The session could not be started.",
        ),
    ];
    for (step, set, why) in cases {
        let mut plan = Plan {
            wait: true,
            ..Plan::default()
        };
        set(&mut plan);
        let connect_fails = plan.connect.is_some();
        let mut r = Rig::new(plan, &[TICK, ECHO]);
        let panes = r.w.pane_ids();
        let tabs = r.w.tabs();
        let echo = r.w.focused_pane();
        r.ready(echo, "ready");
        let pids = r.pids();
        let name = r.w.window_name().to_owned();
        r.run("session_promote").expect("starts");
        // Typed while the transfer runs.
        r.type_text("one ");
        r.type_text("two ");
        if !connect_fails {
            std::thread::sleep(Duration::from_millis(50));
            r.wake();
            assert!(r.w.handover_active(), "{step}: still waiting");
            assert!(!r.text(echo).contains("one"), "{step}: keys are kept");
        }
        r.type_text("three");
        r.daemon.plan(|p| p.wait = false);
        r.settled();
        assert_eq!(r.w.banner(), Some(why), "{step}");
        assert!(!r.w.is_session(), "{step}");
        assert!(!r.host.closed, "{step}");
        assert_eq!(r.w.pane_ids(), panes, "{step}");
        assert_eq!(r.w.tabs(), tabs, "{step}");
        assert_eq!(r.w.window_name(), name, "{step}");
        assert_eq!(r.pids(), pids, "{step}");
        r.until("the typed keys", |r| r.text(echo).contains("one two three"));
        r.type_text(" four");
        r.until("later keys", |r| {
            r.text(echo).contains("one two three four")
        });
        let text = r.text(echo);
        assert_eq!(text.matches("one").count(), 1, "{step}: {text}");
        assert_eq!(text.matches("three").count(), 1, "{step}: {text}");
        // The other pane reads again too.
        let other = panes[0];
        let before = r.text(other);
        r.until("more output", |r| r.text(other) != before);
        assert!(!r.hung_up(), "{step}");
        r.daemon.seen(|s| {
            if !connect_fails && step != "the daemon's answer" {
                assert_eq!(s.abandoned.len(), 1, "{step}: the daemon was told");
            }
            assert!(s.panes.is_empty(), "{step}: the daemon holds nothing");
        });
        // And the window can try again.
        r.daemon.plan(|p| *p = Plan::default());
        r.run("session_detach").expect("starts again");
        r.until("the window to close", |r| r.host.closed);
    }
}

#[test]
fn running_the_command_again_stops_a_transfer_that_is_not_final() {
    let mut r = Rig::new(
        Plan {
            wait: true,
            ..Plan::default()
        },
        &[ECHO],
    );
    let echo = r.w.focused_pane();
    r.ready(echo, "ready");
    r.run("session_detach").expect("starts");
    r.type_text("kept");
    // Nothing else runs meanwhile.
    assert!(unavailable(r.run("new_tab")));
    assert!(unavailable(r.run("close_pane")));
    assert_eq!(r.w.tabs().len(), 1);
    r.run("session_promote").expect("either command stops it");
    assert_eq!(r.w.banner(), Some("Stopping…"));
    r.daemon.plan(|p| p.wait = false);
    r.settled();
    assert_eq!(r.w.banner(), Some("Stopped. The window is as it was."));
    assert!(!r.host.closed);
    assert!(!r.w.is_session());
    r.until("the kept keys", |r| r.text(echo).contains("kept"));
    r.daemon.seen(|s| {
        assert!(!s.ended, "the end was never sent");
        assert_eq!(s.abandoned.len(), 1);
    });
}

#[test]
fn the_daemon_picks_a_free_name_and_the_window_takes_it() {
    let mut r = Rig::new(
        Plan {
            held_name: Some("work-12".into()),
            ..Plan::default()
        },
        &[ECHO],
    );
    assert!(r.w.set_window_name("work-7"));
    r.run("session_promote").expect("starts");
    r.until("the session", |r| r.w.is_session());
    // One question, which lets the daemon pick: no loop on this side.
    let asked: Vec<(String, bool)> = r.daemon.seen(|s| {
        s.reserves
            .iter()
            .map(|r| (r.name.clone(), r.free_name))
            .collect()
    });
    assert_eq!(asked, [("work-7".to_owned(), true)]);
    assert_eq!(r.w.window_name(), "work-12");
}

/// A daemon that cannot pick a name refuses a taken one: the window asks
/// for the next counter itself, as before.
#[test]
fn a_taken_name_moves_on_to_the_next_counter() {
    let mut r = Rig::new(
        Plan {
            names_taken: 2,
            ..Plan::default()
        },
        &[ECHO],
    );
    assert!(r.w.set_window_name("work-7"));
    r.run("session_promote").expect("starts");
    r.until("the session", |r| r.w.is_session());
    let names: Vec<String> = r
        .daemon
        .seen(|s| s.reserves.iter().map(|r| r.name.clone()).collect());
    assert_eq!(names, ["work-7", "work-8", "work-9"]);
    assert_eq!(r.w.window_name(), "work-9");

    // The daemon never has a free name: the window gives up after 64.
    let mut r = Rig::new(
        Plan {
            names_taken: u32::MAX,
            ..Plan::default()
        },
        &[ECHO],
    );
    let name = r.w.window_name().to_owned();
    r.run("session_promote").expect("starts");
    r.settled();
    assert_eq!(
        r.daemon.seen(|s| s.reserves.len()),
        super::promote::NAME_TRIES as usize
    );
    assert_eq!(r.w.banner(), Some("A session of that name exists."));
    assert_eq!(r.w.window_name(), name);
    assert!(!r.w.is_session());
}

/// The reserved ids as this process's: far from the window's own.
struct Far;

impl WireIds for Far {
    fn pane(&mut self, w: u64) -> PaneId {
        PaneId(1 << 40 | w)
    }
    fn tab(&mut self, w: u64) -> TabId {
        TabId(1 << 40 | w)
    }
    fn wire_pane(&self, p: PaneId) -> u64 {
        p.0 & 0xffff
    }
    fn wire_tab(&self, t: TabId) -> u64 {
        t.0 & 0xffff
    }
}

/// What the window wrote to a session pane.
#[derive(Debug, Default)]
struct Mirror(Mutex<Vec<u8>>);

impl crate::PaneSource for Mirror {
    fn write(&self, b: Vec<u8>) {
        self.0.lock().unwrap().extend(b);
    }
    fn resize(&self, _: WinSize) {}
    fn terminate(&self) {}
    fn engine_role(&self) -> crabitty_vt_core::config::EngineRole {
        crabitty_vt_core::config::EngineRole::Mirror
    }
    fn owns_geometry(&self) -> bool {
        false
    }
}

#[test]
fn promoting_keeps_each_panes_last_frame_until_its_mirror_arrives() {
    let mut r = Rig::new(
        Plan {
            wait: true,
            ..Plan::default()
        },
        &[TICK, ECHO],
    );
    let old = r.w.pane_ids();
    let echo = r.w.focused_pane();
    r.ready(echo, "ready");
    r.ready(old[0], "tick 3");
    let pids = r.pids();
    r.run("session_promote").expect("starts");
    r.type_text("typed meanwhile");
    r.daemon.plan(|p| p.wait = false);
    r.until("the session", |r| r.w.is_session());
    assert!(!r.host.closed);
    assert!(r.w.handover_active(), "its panes have not arrived");
    // Bound, and nothing from the session yet: the panes show what they
    // showed.
    assert_eq!(r.w.pane_ids(), old);
    assert!(r.text(echo).contains("ready"));
    let ticks = r.text(old[0]);
    assert!(ticks.contains("tick 3"));

    // The session's layout: the same panes under the session's ids.
    let (doc, _) = r.daemon.seen(|s| s.session.clone()).expect("the layout");
    let layout = SessionLayout::from_doc(&doc, &mut Far).expect("a valid layout");
    let facts: Vec<_> = doc
        .panes
        .iter()
        .map(|f| (Far.pane(f.pane.0), f.clone()))
        .collect();
    r.daemon
        .link
        .push(SessionUpdate::Layout(Box::new(LayoutView {
            name: doc.name.clone(),
            layout,
            rev: 1,
            facts,
            daemon_now_ms: 0,
            received: Instant::now(),
        })));
    r.wake();
    let new = r.w.pane_ids();
    assert_eq!(new.len(), 2);
    assert!(new.iter().all(|p| !old.contains(p)), "{new:?}");
    let new_echo = r.w.focused_pane();
    assert!(r.text(new_echo).contains("ready"), "not a blank pane");
    assert!(new.iter().any(|p| r.text(*p) == ticks), "not a blank pane");
    assert!(r.w.handover_active());

    // The mirrors arrive: the kept keys go to the session, once.
    let mut sinks = Vec::new();
    for p in &new {
        let sink = Arc::new(Mirror::default());
        let (pane, _input) = Pane::from_source(
            crabitty_vt_core::Terminal::new(Default::default()),
            sink.clone(),
            Arc::new(NoWake),
        );
        r.daemon.link.push(SessionUpdate::PaneAdded {
            pane: *p,
            handle: Box::new(pane),
        });
        sinks.push((*p, sink));
    }
    r.wake();
    r.wake();
    assert!(!r.w.handover_active());
    assert!(r.w.is_session());
    for (p, sink) in &sinks {
        let got = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
        if *p == new_echo {
            assert_eq!(got, "typed meanwhile");
        } else {
            assert_eq!(got, "");
        }
    }
    r.type_text(" and after");
    let got = sinks.iter().find(|(p, _)| *p == new_echo).unwrap();
    assert_eq!(
        String::from_utf8(got.1.0.lock().unwrap().clone()).unwrap(),
        "typed meanwhile and after"
    );
    // Nothing was signalled when the local panes went.
    std::thread::sleep(Duration::from_millis(200));
    for pid in &pids {
        assert!(runs(*pid));
    }
    assert!(!r.hung_up());
}

#[test]
fn detaching_with_keys_typed_delivers_them_before_the_window_closes() {
    let mut r = Rig::new(
        Plan {
            wait: true,
            ..Plan::default()
        },
        &[ECHO],
    );
    let echo = r.w.focused_pane();
    r.ready(echo, "ready");
    r.run("session_detach").expect("starts");
    r.type_text("last words");
    r.daemon.plan(|p| p.wait = false);
    r.until("the session", |r| r.w.is_session());
    assert!(!r.host.closed, "the keys are not delivered yet");
    let (doc, _) = r.daemon.seen(|s| s.session.clone()).expect("the layout");
    let layout = SessionLayout::from_doc(&doc, &mut Far).expect("a valid layout");
    let facts: Vec<_> = doc
        .panes
        .iter()
        .map(|f| (Far.pane(f.pane.0), f.clone()))
        .collect();
    r.daemon
        .link
        .push(SessionUpdate::Layout(Box::new(LayoutView {
            name: doc.name.clone(),
            layout,
            rev: 1,
            facts,
            daemon_now_ms: 0,
            received: Instant::now(),
        })));
    r.wake();
    let sink = Arc::new(Mirror::default());
    let (pane, _input) = Pane::from_source(
        crabitty_vt_core::Terminal::new(Default::default()),
        sink.clone(),
        Arc::new(NoWake),
    );
    r.daemon.link.push(SessionUpdate::PaneAdded {
        pane: r.w.focused_pane(),
        handle: Box::new(pane),
    });
    r.until("the window to close", |r| r.host.closed);
    assert_eq!(sink.0.lock().unwrap().as_slice(), b"last words");
    assert!(r.daemon.link.detached(), "the window detached");
}

#[test]
fn an_end_without_an_answer_keeps_the_panes_paused_until_it_is_known() {
    // The daemon turns out not to have the session: the window reads
    // again.
    let mut r = Rig::new(
        Plan {
            end: End::Lost,
            ..Plan::default()
        },
        &[TICK],
    );
    let pane = r.w.focused_pane();
    r.ready(pane, "tick 3");
    r.run("session_detach").expect("starts");
    r.until("the unknown outcome", |r| {
        r.w.banner()
            .is_some_and(|b| b.starts_with("The background session service has not answered"))
    });
    r.until("questions", |r| r.daemon.seen(|s| s.queries) >= 3);
    let frozen = r.text(pane);
    std::thread::sleep(Duration::from_millis(300));
    r.wake();
    assert_eq!(r.text(pane), frozen, "nothing reads the terminal meanwhile");
    assert!(r.w.handover_active());
    assert!(
        unavailable(r.run("session_detach")),
        "it can no longer be stopped"
    );
    assert!(unavailable(r.run("new_tab")));
    r.daemon.plan(|p| p.queries.push_back(Query::Unknown));
    r.settled();
    assert!(!r.host.closed);
    assert!(r.w.banner().is_some_and(|b| b.contains("did not take")));
    r.until("more output", |r| r.text(pane) != frozen);

    // The daemon's process ends: it holds nothing either.
    let mut r = Rig::new(
        Plan {
            end: End::Lost,
            ..Plan::default()
        },
        &[TICK],
    );
    let pane = r.w.focused_pane();
    r.ready(pane, "tick 3");
    r.run("session_promote").expect("starts");
    r.until("questions", |r| r.daemon.seen(|s| s.queries) >= 2);
    assert!(r.w.handover_active());
    r.daemon.plan(|p| p.daemon_gone = true);
    r.settled();
    assert!(!r.w.is_session());
    // One sentence pair, no run of spaces between them.
    assert_eq!(
        r.w.banner(),
        Some(
            "The background session service stopped before it took the session. The window \
             is as it was."
        )
    );
    let frozen = r.text(pane);
    r.until("more output", |r| r.text(pane) != frozen);

    // The daemon has the session after all: the window goes on from
    // there and never reads again.
    let mut r = Rig::new(
        Plan {
            end: End::Lost,
            ..Plan::default()
        },
        &[TICK],
    );
    let pane = r.w.focused_pane();
    r.ready(pane, "tick 3");
    let pids = r.pids();
    r.run("session_detach").expect("starts");
    r.until("questions", |r| r.daemon.seen(|s| s.queries) >= 2);
    let frozen = r.text(pane);
    r.daemon.plan(|p| {
        p.queries.push_back(Query::Bound(Bound {
            session: 7,
            not_started: Vec::new(),
        }));
    });
    r.until("the window to close", |r| r.host.closed);
    assert_eq!(r.text(pane), frozen);
    assert!(runs(pids[0]));
}

/// A failure on the question's own connection says nothing about the
/// session: the panes stay paused until a plain answer comes.
#[test]
fn a_question_that_fails_leaves_the_outcome_open() {
    let mut r = Rig::new(
        Plan {
            end: End::Lost,
            failed_queries: 3,
            ..Plan::default()
        },
        &[TICK],
    );
    let pane = r.w.focused_pane();
    r.ready(pane, "tick 3");
    let pids = r.pids();
    r.run("session_detach").expect("starts");
    r.until("questions", |r| r.daemon.seen(|s| s.queries) >= 5);
    let frozen = r.text(pane);
    std::thread::sleep(Duration::from_millis(300));
    r.wake();
    assert!(r.w.handover_active());
    assert_eq!(r.text(pane), frozen, "nothing reads the terminal meanwhile");
    r.daemon.plan(|p| {
        p.queries.push_back(Query::Bound(Bound {
            session: 7,
            not_started: Vec::new(),
        }));
    });
    r.until("the window to close", |r| r.host.closed);
    assert_eq!(r.text(pane), frozen);
    assert!(runs(pids[0]));
}

/// The daemon's process ends because another took its place (an update):
/// that one runs the session, and the window must not read.
#[test]
fn a_daemon_that_was_replaced_is_asked_before_the_window_reads() {
    let mut r = Rig::new(
        Plan {
            end: End::Lost,
            ..Plan::default()
        },
        &[TICK],
    );
    let pane = r.w.focused_pane();
    r.ready(pane, "tick 3");
    let pids = r.pids();
    r.run("session_detach").expect("starts");
    r.until("questions", |r| r.daemon.seen(|s| s.queries) >= 2);
    let frozen = r.text(pane);
    r.daemon.plan(|p| {
        p.after_exit = Some(Query::Bound(Bound {
            session: 7,
            not_started: Vec::new(),
        }));
        p.daemon_gone = true;
    });
    r.until("the window to close", |r| r.host.closed);
    assert!(r.daemon.seen(|s| s.exit_seen));
    assert_eq!(r.text(pane), frozen);
    assert!(runs(pids[0]));
}

/// The daemon gets each pane's screen and its terminal at one size: a
/// size still held back is applied before the state is taken, and a
/// window resized while the transfer runs changes no pane.
#[test]
fn the_panes_keep_one_size_from_the_start_to_the_outcome() {
    fn surface(width: u32, height: u32) -> SurfaceSize {
        SurfaceSize {
            width,
            height,
            scale: Scale(1.0),
        }
    }
    let mut r = Rig::new(
        Plan {
            wait: true,
            end: End::Failed,
            ..Plan::default()
        },
        &[ECHO],
    );
    let pane = r.w.focused_pane();
    r.ready(pane, "ready");
    let cells = |r: &Rig| {
        let t = r.w.pane_by_id(pane).unwrap().lock();
        (t.size().cols, t.size().rows)
    };
    r.w.set_pty_resize_debounce(Duration::from_secs(60));
    r.w.surface_changed(&mut r.host, surface(800, 600));
    assert!(r.w.panes[&pane].pty_pending.is_some());
    let before = cells(&r);
    r.run("session_promote").expect("starts");
    let st = &r.w.panes[&pane];
    assert!(st.pty_pending.is_none());
    assert_eq!(st.pty_sent.map(|s| (s.cols, s.rows)), Some(before));
    r.w.surface_changed(&mut r.host, surface(1200, 900));
    assert_eq!(cells(&r), before);
    assert!(r.w.panes[&pane].pty_pending.is_none());
    r.daemon.plan(|p| p.wait = false);
    r.settled();
    let sent: Vec<(u16, u16)> = r
        .daemon
        .seen(|s| s.sizes.iter().map(|s| (s.cols, s.rows)).collect());
    assert_eq!(sent, vec![before]);
    // The window is as it was and follows its own size again.
    r.w.sync_grid();
    assert_ne!(cells(&r), before);
}

#[test]
fn a_window_that_goes_away_while_the_outcome_is_unknown_signals_nothing() {
    let mut r = Rig::new(
        Plan {
            end: End::Lost,
            ..Plan::default()
        },
        &[ECHO],
    );
    let pane = r.w.focused_pane();
    r.ready(pane, "ready");
    let pids = r.pids();
    r.run("session_detach").expect("starts");
    r.until("questions", |r| r.daemon.seen(|s| s.queries) >= 2);
    r.run("close_window").expect("the window may always close");
    let Rig {
        home, daemon, w, ..
    } = r;
    drop(w);
    std::thread::sleep(Duration::from_millis(300));
    assert!(runs(pids[0]), "the daemon may run it");
    assert!(!home.0.join("hup").exists());
    daemon.seen.lock().unwrap().panes.clear();
}

#[test]
fn a_pane_the_daemon_could_not_start_stays_in_the_window() {
    let mut r = Rig::new(
        Plan {
            end: End::NotStarted(1),
            wait: true,
            ..Plan::default()
        },
        &[TICK, ECHO],
    );
    let panes = r.w.pane_ids();
    let echo = r.w.focused_pane();
    assert_eq!(panes[1], echo);
    r.ready(echo, "ready");
    r.run("session_promote").expect("starts");
    r.type_text("still here");
    r.daemon.plan(|p| p.wait = false);
    r.settled();
    assert!(!r.w.is_session(), "the window stays an ordinary one");
    assert!(!r.host.closed);
    assert_eq!(r.w.pane_ids(), panes);
    let name = r.w.window_name().to_owned();
    assert_eq!(
        r.w.banner().map(str::to_owned),
        Some(format!(
            "1 pane could not move and stays in this window. The others now run in the session {name}."
        ))
    );
    r.until("the kept keys", |r| r.text(echo).contains("still here"));
    assert!(!r.hung_up());
}

#[test]
fn a_window_without_a_way_to_the_daemon_says_so() {
    let mut r = Rig::new(Plan::default(), &[ECHO]);
    r.w.set_handover_connector(None);
    if crate::instance::handover_connector().is_none() {
        for a in ["session_detach", "session_promote"] {
            assert!(unavailable(r.run(a)), "{a}");
        }
    }
    assert!(!r.w.handover_active());
}
