//! What a reload of the configuration changes in a running daemon: new
//! panes run the new shell and know new profiles, running panes tell
//! their programs the new colours, the actor's own settings that may
//! change follow at once, the limits wait for a restart, and a reload the
//! daemon cannot use keeps the settings and is told to the windows that
//! asked. The reload is posted to the actor as the file watcher posts it
//! (`ActorMsg::ConfigReloaded`, `ActorMsg::ConfigRefused`), except in the
//! one test that writes the file itself.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use crabitty_core::{Pane, PaneInput, PaneSource, Waker};
use crabitty_pty::WinSize;
use crabitty_session_proto::ids::{PaneId, SessionId};
use crabitty_session_proto::intent::Launch;
use crabitty_session_proto::msg::{Area, ControlMsg};

use super::{
    Actor, ActorConfig, ActorHandle, CONFIG_UNREADABLE, CONFIG_UNREADABLE_AT_START, DAEMON_KEYS,
    Follows, Ports, actor_config,
};
use crate::conn::StreamServer;
use crate::msg::{ActorMsg, ShutdownReason, TestProbe};
use crate::panes::{ConfigFactory, PaneFactory, SpawnRequest};
use crate::testing::{TestConn, TestDaemon, TestOptions, WAIT, eventually};

// ------------------------------------------------------------------ helpers

/// The keys every test configuration starts with: no idle exit (the
/// default would stop a daemon a test leaves idle), no shells found on the
/// test machine offered as profiles.
const BASE: &str = "sessiond.exit_when_idle = \"0s\"\nprofile_detection.enabled = false\n";

fn parse(toml: &str) -> crabitty_config::Config {
    crabitty_config::parse_str(toml, crabitty_config::Layer::User)
        .unwrap_or_else(|r| panic!("the test config parses: {r:?}\n{toml}"))
        .config
}

/// [`BASE`] and `extra`.
fn config(extra: &str) -> crabitty_config::Config {
    parse(&format!("{BASE}{extra}"))
}

fn startup(config: crabitty_config::Config) -> crabitty_core::Startup {
    crabitty_core::Startup {
        config,
        sources: crabitty_config::Sources::default(),
        fingerprint: 0,
        from_cache: false,
        load_ok: true,
        diagnostics: Vec::new(),
        primary_face: None,
        cache_path: None,
    }
}

fn request(profile: Option<&str>) -> SpawnRequest {
    SpawnRequest {
        pane: PaneId(1),
        session: SessionId(1),
        launch: Launch {
            profile: profile.map(str::to_owned),
            ..Launch::default()
        },
        cwd: None,
        size: (80, 24),
        cell_px: (0, 0),
        session_env: crabitty_core::env::SessionEnv {
            socket: PathBuf::from("/run/test/sessiond.sock"),
            session: 1,
            epoch: 1,
        },
        ring: crabitty_core::stream::RingConfig { bytes: 1 << 16 },
        prelude: Vec::new(),
        env: None,
        remote: None,
    }
}

fn options() -> crate::DaemonOptions {
    crate::DaemonOptions {
        endpoint: crabitty_session_transport::Endpoint {
            path: "/run/test/sessiond.sock".into(),
        },
        dirs: crabitty_config::dirs::AppDirs {
            data: "/d".into(),
            state: "/s".into(),
            cache: "/c".into(),
            config: "/f".into(),
            bundled: None,
            runtime: None,
        },
        config: None,
        foreground: true,
        take_over: false,
        tick: Duration::from_millis(50),
    }
}

/// Runs `f` on the actor's thread, after every message posted before it.
fn probe<R: Send + 'static>(
    h: &ActorHandle,
    f: impl FnOnce(&mut Actor) -> R + Send + 'static,
) -> R {
    let (tx, rx) = mpsc::channel();
    h.post(ActorMsg::TestProbe(TestProbe(Box::new(
        move |a: &mut (dyn std::any::Any + 'static)| {
            let a = a.downcast_mut::<Actor>().expect("the actor");
            let _ = tx.send(f(a));
        },
    ))));
    rx.recv_timeout(WAIT).expect("the actor ran the probe")
}

/// Posts a reload as the watcher does, and waits until the actor took it.
fn reload(h: &ActorHandle, c: crabitty_config::Config) {
    h.post(ActorMsg::ConfigReloaded(Box::new(c)));
    probe(h, |_| ());
}

fn scripted() -> TestDaemon {
    TestDaemon::scripted().expect("a test daemon")
}

/// A detached session of one pane, with `profile`.
fn new_session(c: &TestConn, name: &str, profile: Option<&str>) -> SessionId {
    c.send(ControlMsg::NewSession {
        name: Some(name.into()),
        launch: Launch {
            profile: profile.map(str::to_owned),
            ..Launch::default()
        },
        size: Some(Area { cols: 80, rows: 24 }),
        attach: None,
    });
    match c.expect("Created", |m| {
        matches!(m, ControlMsg::Created { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Created { session, .. } => session,
        other => panic!("{other:?}"),
    }
}

/// What a program of a recorded pane is sent (engine replies included).
#[derive(Default)]
struct Written(Mutex<Vec<u8>>);

impl PaneSource for Written {
    fn write(&self, bytes: Vec<u8>) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend_from_slice(&bytes);
    }
    fn resize(&self, _: WinSize) {}
    fn terminate(&self) {}
    fn engine_role(&self) -> crabitty_vt_core::config::EngineRole {
        crabitty_vt_core::config::EngineRole::Owner
    }
}

/// One pane the recording factory started.
struct Started {
    pane: PaneId,
    program: String,
    profile: Option<String>,
    warning: Option<String>,
    input: Arc<Mutex<PaneInput>>,
    written: Arc<Written>,
}

#[derive(Clone, Default)]
struct Record(Arc<Mutex<Vec<Arc<Started>>>>);

impl Record {
    fn all(&self) -> Vec<Arc<Started>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn last(&self) -> Arc<Started> {
        self.all().last().cloned().expect("a pane was started")
    }
}

impl Started {
    /// The program prints `bytes`.
    fn output(&self, bytes: &[u8]) {
        self.input
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .feed(bytes);
    }

    /// What the program was sent, as text.
    fn written(&self) -> String {
        String::from_utf8_lossy(
            &self
                .written
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
        .into_owned()
    }
}

/// The daemon's own factory for everything a pane is started with
/// (`ConfigFactory::prepare`, `reconfigure`, `engine`, `profiles`), with
/// a program that only does what the test feeds it.
struct RecordingFactory {
    inner: ConfigFactory,
    record: Record,
}

impl PaneFactory for RecordingFactory {
    fn spawn(&mut self, r: &SpawnRequest, waker: Arc<dyn Waker>) -> Result<Pane, String> {
        let p = self.inner.prepare(r);
        let written = Arc::new(Written::default());
        let (mut pane, input) = Pane::from_source_streamed(
            crabitty_vt_core::Terminal::new(p.engine),
            Arc::clone(&written) as Arc<dyn PaneSource>,
            waker,
            r.ring,
        );
        let started = Started {
            pane: r.pane,
            program: p.command.program.to_string_lossy().into_owned(),
            profile: p.launch.profile.clone(),
            warning: p.launch.warning.clone(),
            input: Arc::new(Mutex::new(input)),
            written,
        };
        pane.set_launch(p.launch);
        self.record
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(Arc::new(started));
        Ok(pane)
    }

    fn engine(&self, profile: Option<&str>, size: (u16, u16)) -> crabitty_vt_core::Config {
        self.inner.engine(profile, size)
    }

    fn profiles(&self) -> Vec<crabitty_session_proto::msg::ProfileInfo> {
        self.inner.profiles()
    }

    fn reconfigure(&mut self, config: &crabitty_config::Config) {
        self.inner.reconfigure(config);
    }
}

/// Puts the recording factory over `start` in the test daemon's actor.
fn record_panes(td: &TestDaemon, start: crabitty_config::Config) -> Record {
    let record = Record::default();
    let factory = RecordingFactory {
        inner: ConfigFactory::new(startup(start)),
        record: record.clone(),
    };
    probe(td.handle(), move |a| a.factory = Box::new(factory));
    record
}

/// The settings of the actor a reload may or may not change.
fn actor_view(a: &ActorConfig) -> String {
    format!(
        "{:?}",
        (
            a.policy,
            a.exit_when_idle,
            a.on_exit,
            a.limits,
            &a.tmux.adopt,
            a.tmux.pause_after_s,
            &a.tmux.path,
            a.resurrect,
            &a.info.host_label,
        )
    )
}

// ------------------------------------------------------------------ new panes

/// Broken, this shows the session daemon starting the shell it read at
/// its start in a new tab after the person chose another one in Settings:
/// the reload never reached the factory the actor starts panes with.
#[test]
fn a_new_pane_after_a_reload_runs_the_new_shell() {
    let td = scripted();
    let record = record_panes(&td, config("shell.program = \"oldshell\"\n"));
    let c = td.connect();
    new_session(&c, "before", None);
    assert_eq!(record.last().program, "oldshell");
    reload(td.handle(), config("shell.program = \"newshell\"\n"));
    new_session(&c, "after", None);
    assert_eq!(record.last().program, "newshell");
    assert_eq!(record.all().len(), 2);
}

/// Broken, this shows a daemon started for live upgrade (the one in use)
/// or the fallback daemon keeping the start's shell: one of the two
/// factories does not take a reload, or takes the limits with it.
#[test]
fn both_factories_take_a_reload_and_keep_the_limits() {
    let start = config("shell.program = \"oldshell\"\n");
    let new = config(
        "shell.program = \"newshell\"\nsessiond.limits.image_budget = \"16MiB\"\nsessiond.resurrect = \"never\"\ntmux.path = \"/nowhere/tmux\"\n",
    );
    let mut f = ConfigFactory::new(startup(start.clone()));
    let images = f
        .prepare(&request(None))
        .engine
        .limits
        .images
        .max_memory_bytes;
    f.reconfigure(&new);
    let p = f.prepare(&request(None));
    assert_eq!(p.command.program.to_string_lossy(), "newshell");
    assert_eq!(p.launch.program, "newshell");
    assert_eq!(
        p.engine.limits.images.max_memory_bytes, images,
        "the image budget waits for a restart"
    );
    assert_eq!(f.config().sessiond.limits, start.sessiond.limits);
    assert_eq!(f.config().sessiond.resurrect, start.sessiond.resurrect);
    assert_eq!(f.config().tmux.path, start.tmux.path);
    assert!(f.config_ok());
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    {
        let mut u = crate::upgrade::pane::UpgradeFactory::new(
            startup(start),
            Arc::new(crate::upgrade::pane::Registry::default()),
            crate::upgrade::pane::Adoptions::default(),
        );
        assert_eq!(
            u.prepare(&request(None)).command.program.to_string_lossy(),
            "oldshell"
        );
        u.reconfigure(&new);
        let p = u.prepare(&request(None));
        assert_eq!(p.command.program.to_string_lossy(), "newshell");
        assert_eq!(p.engine.limits.images.max_memory_bytes, images);
    }
}

/// Broken, this shows a profile added in Settings unknown to the session
/// daemon until it restarts: the next pane falls back to the default with
/// a warning, and the list of profiles lacks it.
#[test]
fn a_new_profile_is_known_to_the_next_pane() {
    let td = scripted();
    let record = record_panes(&td, config(""));
    let c = td.connect();
    new_session(&c, "before", Some("work"));
    let before = record.last();
    assert!(before.warning.is_some(), "an unknown profile is said");
    assert_eq!(before.profile, None);
    reload(td.handle(), config("profile.work.program = \"worksh\"\n"));
    new_session(&c, "after", Some("work"));
    let after = record.last();
    assert_eq!(after.profile.as_deref(), Some("work"));
    assert_eq!(after.warning, None);
    assert_eq!(after.program, "worksh");
    c.send(ControlMsg::ListProfiles);
    match c.expect("Profiles", |m| matches!(m, ControlMsg::Profiles { .. })) {
        ControlMsg::Profiles { profiles } => {
            assert!(profiles.iter().any(|p| p.name == "work"), "{profiles:?}");
        }
        _ => unreachable!(),
    }
}

// ------------------------------------------------------------------ running panes

/// Broken, this shows a program in a session pane (an editor that picks
/// its colours from the terminal's) told the old background after the
/// theme or colours changed, or a colour the program set itself thrown
/// away by the reload.
#[test]
fn a_running_pane_answers_osc_11_with_the_new_background() {
    let td = scripted();
    let record = record_panes(&td, config("colors.background = \"#101010\"\n"));
    let c = td.connect();
    new_session(&c, "colours", None);
    let pane = record.last();
    pane.output(b"\x1b]11;?\x07");
    assert!(
        pane.written().contains("11;rgb:1010/1010/1010"),
        "{:?}",
        pane.written()
    );
    reload(td.handle(), config("colors.background = \"#123456\"\n"));
    pane.output(b"\x1b]11;?\x07");
    assert!(
        pane.written().contains("11;rgb:1212/3434/5656"),
        "{:?}",
        pane.written()
    );
    // The program's own background stays through the next reload.
    pane.output(b"\x1b]11;rgb:ab/cd/ef\x07");
    reload(td.handle(), config("colors.background = \"#654321\"\n"));
    pane.output(b"\x1b]11;?\x07");
    let w = pane.written();
    assert!(w.ends_with("\x1b]11;rgb:abab/cdcd/efef\x07"), "{w:?}");
    // Its pane is the one the daemon knows.
    let id = pane.pane;
    assert!(probe(td.handle(), move |a| a.panes.contains_key(&id)));
}

// ------------------------------------------------------------------ the actor

/// Broken, this shows a daemon that keeps running when the person set it
/// to exit when idle, until it is restarted.
#[test]
fn exit_when_idle_follows_a_reload() {
    let mut td = scripted();
    let mut c = config("");
    c.sessiond.exit_when_idle = crabitty_config::units::Duration::from_secs(1);
    td.handle().post(ActorMsg::ConfigReloaded(Box::new(c)));
    assert_eq!(td.wait_stopped(WAIT), Some(ShutdownReason::Idle));
}

/// Broken, this shows a session pane closed when its program ends after
/// the person chose to keep it (`shell.on_exit = "hold"`), because the
/// daemon still used the value it started with.
#[test]
fn on_exit_follows_a_reload() {
    let td = scripted();
    let c = td.connect();
    let first = new_session(&c, "closes", None);
    let p = *td.scripts().started().last().expect("a pane");
    td.scripts().exit(p, 0);
    eventually("the session closed with its pane", || {
        !probe(td.handle(), move |a| a.sessions.contains_key(&first))
    });
    reload(td.handle(), config("shell.on_exit = \"hold\"\n"));
    let second = new_session(&c, "holds", None);
    let p = *td.scripts().started().last().expect("a pane");
    td.scripts().exit(p, 0);
    eventually("the pane held", || {
        probe(td.handle(), move |a| {
            a.panes.get(&p).is_some_and(|s| s.hold.is_some())
        })
    });
    assert!(probe(td.handle(), move |a| a
        .sessions
        .contains_key(&second)));
}

/// Broken, this shows the session daemon saving (or not) pane contents to
/// disk against the person's choice until it restarts, or keeping a
/// dormant session longer than the days now set.
#[test]
fn persist_scrollback_and_dormant_days_follow_a_reload() {
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        config_toml: "sessiond.persist_scrollback = false\nsessiond.exit_when_idle = \"0s\"\n"
            .into(),
        ..TestOptions::default()
    })
    .expect("a test daemon");
    let saving = |td: &TestDaemon| {
        probe(td.handle(), |a| {
            a.ports
                .files
                .as_ref()
                .expect("the layout files")
                .persists_scrollback()
        })
    };
    assert!(!saving(&td));
    reload(td.handle(), config("sessiond.persist_scrollback = true\n"));
    assert!(saving(&td));
    reload(td.handle(), config("sessiond.persist_scrollback = false\n"));
    assert!(!saving(&td));

    // A dormant session saved three days ago.
    let id = SessionId(9_001);
    probe(td.handle(), move |a| {
        let doc = crabitty_session_proto::layout::LayoutDoc {
            rev: 1,
            daemon_now_ms: 0,
            session: id,
            name: "old".into(),
            cols: 80,
            rows: 24,
            policy: crabitty_session_proto::intent::SizePolicy::Smallest,
            tabs: Vec::new(),
            active_tab: crabitty_session_proto::ids::TabId(1),
            tray: Vec::new(),
            panes: Vec::new(),
        };
        let saved_ms = super::now_ms() - 3 * 24 * 60 * 60 * 1000;
        a.dormant.insert(
            id,
            crate::persist::DormantSession {
                saved: crate::persist::SavedSession {
                    saved_ms,
                    created_ms: saved_ms,
                    doc,
                    launch: Vec::new(),
                    last_active_ms: None,
                    on_exit: None,
                },
                scrollback: Vec::new(),
            },
        );
    });
    reload(td.handle(), config("sessiond.dormant_days = 7\n"));
    assert!(probe(td.handle(), move |a| a.dormant.contains_key(&id)));
    reload(td.handle(), config("sessiond.dormant_days = 1\n"));
    assert!(
        !probe(td.handle(), move |a| a.dormant.contains_key(&id)),
        "older than the new number of days"
    );
}

/// Broken, this shows a limit (sessions, the image budget), the restore
/// rule or the tmux program changed while the daemon runs, which the
/// settings say waits for a restart; or the output ring of new panes
/// (and what the greeting says of it) not following.
#[test]
fn the_limits_stay_until_a_restart() {
    let td = scripted();
    let before = probe(td.handle(), |a| {
        (a.cfg.limits, a.cfg.resurrect, a.cfg.tmux.path.clone())
    });
    reload(
        td.handle(),
        config(
            "sessiond.limits.sessions = 2\nsessiond.limits.image_budget = \"16MiB\"\nsessiond.limits.control = 2\nsessiond.resurrect = \"never\"\ntmux.path = \"/nowhere/tmux\"\nsessiond.output_ring = \"8MiB\"\n",
        ),
    );
    let after = probe(td.handle(), |a| {
        (a.cfg.limits, a.cfg.resurrect, a.cfg.tmux.path.clone())
    });
    assert_eq!(after.0.output_ring, 8 << 20, "new panes get the new ring");
    assert_eq!(td.handle().info().limits.output_ring, 8 << 20);
    let mut kept = after.0;
    kept.output_ring = before.0.output_ring;
    assert_eq!(kept, before.0, "the other limits stay");
    assert_eq!(after.1, before.1);
    assert_eq!(after.2, before.2);
}

/// Broken, this shows a window that connects after the change still sent
/// the old number of history rows with a snapshot.
#[test]
fn the_snapshot_history_rows_reach_new_connections() {
    use crate::actor::ConnServer as _;
    let s = StreamServer::new(16);
    assert_eq!(
        s.snapshot_history_rows
            .load(std::sync::atomic::Ordering::Acquire),
        1000
    );
    s.config_reloaded(&config("session.snapshot_history_rows = 50\n"));
    assert_eq!(
        s.snapshot_history_rows
            .load(std::sync::atomic::Ordering::Acquire),
        50
    );
}

// ------------------------------------------------------------------ problems

/// Broken, this shows a window never told that the session daemon ignores
/// the config file it could not read (so Settings says a change applies
/// when it does not), a problem that stays after the file is fixed, or
/// settings changed by a reload the daemon could not use.
#[test]
fn a_refused_reload_keeps_the_settings_and_sets_the_problem() {
    let td = scripted();
    let c = td.connect();
    c.send(ControlMsg::ConfigWatch);
    assert_eq!(
        c.expect("ConfigState", |m| matches!(
            m,
            ControlMsg::ConfigState { .. }
        )),
        ControlMsg::ConfigState { problem: None }
    );
    let before = probe(td.handle(), |a| actor_view(&a.cfg));
    td.handle()
        .post(ActorMsg::ConfigRefused(CONFIG_UNREADABLE.into()));
    assert_eq!(
        c.expect("ConfigState", |m| matches!(
            m,
            ControlMsg::ConfigState { .. }
        )),
        ControlMsg::ConfigState {
            problem: Some(CONFIG_UNREADABLE.into())
        }
    );
    assert_eq!(probe(td.handle(), |a| actor_view(&a.cfg)), before);
    assert_eq!(
        probe(td.handle(), |a| a.config_problem.clone()).as_deref(),
        Some(CONFIG_UNREADABLE)
    );
    // A window that asks later is told at once.
    let late = td.connect();
    late.send(ControlMsg::ConfigWatch);
    assert_eq!(
        late.expect("ConfigState", |m| matches!(
            m,
            ControlMsg::ConfigState { .. }
        )),
        ControlMsg::ConfigState {
            problem: Some(CONFIG_UNREADABLE.into())
        }
    );
    // The next reload the daemon uses clears it, for both.
    reload(td.handle(), config(""));
    for conn in [&c, &late] {
        assert_eq!(
            conn.expect("ConfigState", |m| matches!(
                m,
                ControlMsg::ConfigState { .. }
            )),
            ControlMsg::ConfigState { problem: None }
        );
    }
}

/// Broken, this shows a broken config file going unnoticed by the windows
/// (the watcher's refusal only logged), or the problem staying after the
/// file was put right.
#[test]
fn a_config_file_that_does_not_parse_is_a_problem_until_fixed() {
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        config_toml: "sessiond.exit_when_idle = \"0s\"\n".into(),
        ..TestOptions::default()
    })
    .expect("a test daemon");
    let c = td.connect();
    c.send(ControlMsg::ConfigWatch);
    assert_eq!(
        c.expect("ConfigState", |m| matches!(
            m,
            ControlMsg::ConfigState { .. }
        )),
        ControlMsg::ConfigState { problem: None }
    );
    let path = td.root.join("config.toml");
    let good = std::fs::read_to_string(&path).expect("the test config");
    std::fs::write(&path, format!("{good}\nthis is = = not toml\n")).expect("a broken file");
    assert_eq!(
        c.expect("ConfigState", |m| matches!(
            m,
            ControlMsg::ConfigState { .. }
        )),
        ControlMsg::ConfigState {
            problem: Some(CONFIG_UNREADABLE.into())
        }
    );
    std::fs::write(&path, &good).expect("the file put right");
    assert_eq!(
        c.expect("ConfigState", |m| matches!(
            m,
            ControlMsg::ConfigState { .. }
        )),
        ControlMsg::ConfigState { problem: None }
    );
}

/// Broken, this shows a daemon that started with the defaults because its
/// file could not be read saying nothing about it.
#[test]
fn a_start_without_the_file_is_a_problem() {
    let mut s = startup(crabitty_config::Config::default());
    s.load_ok = false;
    let factory = ConfigFactory::new(s);
    assert!(!factory.config_ok());
    let cfg = actor_config(&crabitty_config::Config::default(), &options(), 1);
    let running = super::start(
        cfg,
        Ports::default(),
        Box::new(factory),
        None,
        Arc::new(StreamServer::new(16)),
    )
    .expect("a daemon");
    assert_eq!(
        probe(&running.handle, |a| a.config_problem.clone()).as_deref(),
        Some(CONFIG_UNREADABLE_AT_START)
    );
    running.stop();
}

// ------------------------------------------------------------------ the greeting

/// Broken, this shows a window unable to tell a daemon that an install
/// left running from the program installed since: the greeting says the
/// package version, the same for every build.
#[test]
fn the_greeting_says_the_build_stamp() {
    let cfg = actor_config(&crabitty_config::Config::default(), &options(), 1);
    assert_eq!(cfg.info.app_version, crabitty_brand::VERSION_TEXT);
    assert_eq!(
        StreamServer::server_info(&cfg.info).app_version,
        crabitty_brand::VERSION_TEXT
    );
    assert_eq!(
        crate::conn::ServerInfo::new(1, String::new(), cfg.info.limits).app_version,
        crabitty_brand::VERSION_TEXT
    );
    assert!(crabitty_brand::VERSION_TEXT.len() <= crabitty_session_proto::text::NAME_MAX);
}

// ------------------------------------------------------------------ the list

/// Who reads a key of [`DAEMON_KEYS`], for the check below.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reads {
    /// [`ActorConfig`] keeps it.
    Actor,
    /// The pane factories start panes with it.
    Panes,
    /// Read elsewhere (the files, the connection server, the control
    /// settings, the status commands, the event bus): its own tests.
    Elsewhere,
}

/// A change of each key of [`DAEMON_KEYS`], and who reads it.
fn changes() -> Vec<(&'static str, Reads, crabitty_config::Config)> {
    let mut theme = config("");
    theme.theme = crabitty_config::model::ThemeSetting::Name("sand-dollar".into());
    let mut palette = config("");
    palette.colors.palette = vec![crabitty_config::ColorValue::default(); 2];
    // [`BASE`] turns the found shells off.
    let mut detect = config("");
    detect.profile_detection.enabled = true;
    vec![
        ("theme", Reads::Panes, theme),
        (
            "colors.foreground",
            Reads::Panes,
            config("colors.foreground = \"#010203\"\n"),
        ),
        (
            "colors.background",
            Reads::Panes,
            config("colors.background = \"#040506\"\n"),
        ),
        (
            "colors.cursor",
            Reads::Panes,
            config("colors.cursor = \"#070809\"\n"),
        ),
        ("colors.palette", Reads::Panes, palette),
        (
            "shell.on_exit",
            Reads::Actor,
            config("shell.on_exit = \"hold\"\n"),
        ),
        (
            "sessiond.size_policy",
            Reads::Actor,
            config("sessiond.size_policy = \"largest\"\n"),
        ),
        (
            "sessiond.exit_when_idle",
            Reads::Actor,
            parse("sessiond.exit_when_idle = \"120s\"\nprofile_detection.enabled = false\n"),
        ),
        (
            "sessiond.persist_scrollback",
            Reads::Elsewhere,
            config("sessiond.persist_scrollback = true\n"),
        ),
        (
            "sessiond.dormant_days",
            Reads::Elsewhere,
            config("sessiond.dormant_days = 3\n"),
        ),
        (
            "tmux.adopt",
            Reads::Actor,
            config("tmux.adopt = [\"main\"]\n"),
        ),
        (
            "tmux.pause_after",
            Reads::Actor,
            config("tmux.pause_after = \"9s\"\n"),
        ),
        (
            "session.snapshot_history_rows",
            Reads::Elsewhere,
            config("session.snapshot_history_rows = 50\n"),
        ),
        (
            "sessiond.control.enabled",
            Reads::Elsewhere,
            config("sessiond.control.enabled = false\n"),
        ),
        (
            "sessiond.control.default_rights",
            Reads::Elsewhere,
            config("sessiond.control.default_rights = [\"read_screen\"]\n"),
        ),
        (
            "sessiond.control.log_text",
            Reads::Elsewhere,
            config("sessiond.control.log_text = true\n"),
        ),
        (
            "sessiond.status_command",
            Reads::Elsewhere,
            config("sessiond.status_command.builds = { argv = [\"/bin/true\"] }\n"),
        ),
        (
            "shell.program",
            Reads::Panes,
            config("shell.program = \"newshell\"\n"),
        ),
        (
            "shell.args",
            Reads::Panes,
            config("shell.args = [\"-x\"]\n"),
        ),
        ("shell.login", Reads::Panes, config("shell.login = true\n")),
        (
            "shell.working_directory",
            Reads::Panes,
            config("shell.working_directory = \"/srv\"\n"),
        ),
        (
            "shell.env",
            Reads::Panes,
            config("shell.env = { A = \"1\" }\n"),
        ),
        (
            "shell.term",
            Reads::Panes,
            config("shell.term = \"xterm\"\n"),
        ),
        (
            "scrollback.lines",
            Reads::Panes,
            config("scrollback.lines = 500\n"),
        ),
        (
            "scrollback.max_memory",
            Reads::Panes,
            config("scrollback.max_memory = \"64MiB\"\n"),
        ),
        (
            "shell_integration.enabled",
            Reads::Panes,
            config("shell_integration.enabled = false\n"),
        ),
        (
            "jobs.enabled",
            Reads::Panes,
            config("jobs.enabled = false\n"),
        ),
        (
            "profile",
            Reads::Panes,
            config("profile.work.program = \"worksh\"\n"),
        ),
        (
            "default_profile",
            Reads::Panes,
            config("profile.work.program = \"worksh\"\ndefault_profile = \"work\"\n"),
        ),
        ("profile_detection.enabled", Reads::Panes, detect),
        (
            "profile_detection.hidden",
            Reads::Panes,
            config("profile_detection.hidden = [\"auto:cmd\"]\n"),
        ),
        (
            "sessiond.output_ring",
            Reads::Actor,
            config("sessiond.output_ring = \"8MiB\"\n"),
        ),
        (
            "sessiond.limits.sessions",
            Reads::Actor,
            config("sessiond.limits.sessions = 63\n"),
        ),
        (
            "sessiond.limits.panes_per_session",
            Reads::Actor,
            config("sessiond.limits.panes_per_session = 255\n"),
        ),
        (
            "sessiond.limits.panes",
            Reads::Actor,
            config("sessiond.limits.panes = 1023\n"),
        ),
        (
            "sessiond.limits.tabs_per_session",
            Reads::Actor,
            config("sessiond.limits.tabs_per_session = 127\n"),
        ),
        (
            "sessiond.limits.clients_per_session",
            Reads::Actor,
            config("sessiond.limits.clients_per_session = 15\n"),
        ),
        (
            "sessiond.limits.clients",
            Reads::Actor,
            config("sessiond.limits.clients = 63\n"),
        ),
        (
            "sessiond.limits.pending_connections",
            Reads::Actor,
            config("sessiond.limits.pending_connections = 15\n"),
        ),
        (
            "sessiond.limits.image_budget",
            Reads::Panes,
            config("sessiond.limits.image_budget = \"16MiB\"\n"),
        ),
        (
            "sessiond.limits.event_rate",
            Reads::Actor,
            config("sessiond.limits.event_rate = 99\n"),
        ),
        (
            "sessiond.limits.control_per_session",
            Reads::Actor,
            config("sessiond.limits.control_per_session = 7\n"),
        ),
        (
            "sessiond.limits.control",
            Reads::Actor,
            config("sessiond.limits.control = 15\n"),
        ),
        (
            "sessiond.limits.screen_watch.connections",
            Reads::Actor,
            config("sessiond.limits.screen_watch.connections = 3\n"),
        ),
        (
            "sessiond.limits.screen_watch.panes",
            Reads::Actor,
            config("sessiond.limits.screen_watch.panes = 63\n"),
        ),
        (
            "sessiond.resurrect",
            Reads::Actor,
            config("sessiond.resurrect = \"never\"\n"),
        ),
        (
            "sessiond.host_label",
            Reads::Actor,
            config("sessiond.host_label = \"box\"\n"),
        ),
        (
            "sessiond.host_tags",
            Reads::Elsewhere,
            config("sessiond.host_tags = [\"t\"]\n"),
        ),
        (
            "tmux.path",
            Reads::Actor,
            config("tmux.path = \"/nowhere/tmux\"\n"),
        ),
    ]
}

/// Broken, this shows a key the daemon reads that is not a setting at
/// all, a key in the list without a check here (or a check without its
/// key), a key whose change the daemon takes at once although the list
/// says it waits for a restart (a limit, the restore rule, the tmux
/// program), or one the list says follows a reload that the actor or the
/// pane factory never takes.
#[test]
fn every_key_the_daemon_reads_is_declared() {
    the_list_and_the_settings_table_agree();
    let changes = changes();
    let listed: Vec<&str> = DAEMON_KEYS.iter().map(|(k, _)| *k).collect();
    let checked: Vec<&str> = changes.iter().map(|(k, _, _)| *k).collect();
    assert_eq!(listed, checked, "DAEMON_KEYS and the checks here, in order");
    let base = config("");
    let o = options();
    let view_of = |c: &crabitty_config::Config| {
        let mut a = actor_config(&base, &o, 1);
        a.reloadable_from(c);
        actor_view(&a)
    };
    let actor_before = view_of(&base);
    for ((key, follows), (_, reads, changed)) in DAEMON_KEYS.iter().zip(&changes) {
        assert!(
            crabitty_config::scope_of(key).is_some(),
            "{key} is not a setting"
        );
        assert_ne!(*changed, base, "{key}: the change changes nothing");
        let actor_took = view_of(changed) != actor_before;
        let mut f = ConfigFactory::new(startup(base.clone()));
        f.reconfigure(changed);
        let panes_took = *f.config() != base;
        let restart = *follows == Follows::Restart;
        if restart {
            assert!(
                !actor_took,
                "{key}: the actor took a key that waits for a restart"
            );
        }
        match reads {
            Reads::Actor => assert_eq!(actor_took, !restart, "{key}: the actor"),
            Reads::Panes => assert_eq!(panes_took, !restart, "{key}: the pane factory"),
            Reads::Elsewhere => {}
        }
    }
}

/// The settings the daemon reads that [`DAEMON_KEYS`] leaves out, because
/// the service that uses each takes a changed value itself when the
/// config file is read again (`watch_config`), with that service; and the
/// file's format, which every loader reads.
const TAKEN_BY_THEIR_SERVICE: &[(&str, &str)] = &[
    ("version", "every loader: the file's format"),
    ("notifications.enabled", "the event bus"),
    ("notifications.when", "the event bus"),
    ("notifications.osc", "the event bus"),
    ("notifications.bell", "the event bus"),
    ("notifications.command_finished_seconds", "the event bus"),
    ("plugins.enabled", "the plugin host"),
    ("plugins.allow_untrusted", "the plugin host"),
    ("plugins.disabled", "the plugin host"),
    ("plugins.developer_mode", "the plugin host"),
    ("plugins.memory_limit_mb", "the plugin host"),
    ("plugins.call_timeout_ms", "the plugin host"),
    ("plugins.hide_typed_echo", "the plugin host"),
    ("plugin", "the plugin host"),
    ("sessiond.plugins", "the plugin host"),
    ("sessiond.listen.enabled", "the listener"),
    ("sessiond.listen.address", "the listener"),
    ("sessiond.listen.allow_public_bind", "the listener"),
    ("notify.long_command", "the event bus"),
    ("notify.default_rules", "the event bus"),
    ("notify.log_text", "the event bus"),
    ("notify.accept_managed", "the event bus"),
    ("notify.rule", "the event bus"),
    ("notify.channel", "the event bus"),
    ("notify.trigger", "the event bus"),
    ("relay.url", "the relay agent"),
    ("relay.interval", "the relay agent"),
    ("relay.deadline", "the relay agent"),
    ("relay.alert_on_clean_stop", "the relay agent"),
    ("relay.allow_http_private", "the relay agent"),
    ("broker.enabled", "the broker link"),
    ("broker.allow_plain_private", "the broker link"),
    ("services.sync", "the grant agent and the sync agent"),
    ("services.tunnel", "the grant agent and the broker link"),
    ("sync.enabled", "the sync agent"),
    ("sync.interval", "the sync agent"),
    ("sharing.accounts", "the sharing list"),
];

/// Broken, this shows the settings table (and so the hint a person reads
/// under a setting) saying another time than the daemon takes a key: a
/// key the table gives to the daemon that the daemon's list does not
/// have, a key of the list the table does not give to the daemon, or the
/// two at different times (at once against new panes or a restart). A key
/// the daemon takes at its reload for what is made after it (sessions,
/// connections) is "at once" in the list and says so in the table.
fn the_list_and_the_settings_table_agree() {
    use crabitty_config::DaemonScope;
    let mut wrong = Vec::new();
    for (key, follows) in DAEMON_KEYS {
        let Some(row) = crabitty_config::setting(key) else {
            wrong.push(format!("{key}: not in the settings table"));
            continue;
        };
        let agree = matches!(
            (follows, row.reader.daemon_scope()),
            (
                Follows::AtOnce,
                Some(DaemonScope::Live | DaemonScope::NewSessions | DaemonScope::NewConnections),
            ) | (Follows::NewPanes, Some(DaemonScope::NewPanes))
                | (Follows::Restart, Some(DaemonScope::Restart))
        );
        if !agree {
            wrong.push(format!(
                "{key}: the daemon {follows:?}, the table {:?}",
                row.reader
            ));
        }
        if TAKEN_BY_THEIR_SERVICE.iter().any(|(k, _)| k == key) {
            wrong.push(format!("{key}: listed twice"));
        }
    }
    for (key, _) in TAKEN_BY_THEIR_SERVICE {
        let read = crabitty_config::setting(key).and_then(|s| s.reader.daemon_scope());
        if read.is_none() {
            wrong.push(format!("{key}: the table does not give it to the daemon"));
        }
    }
    for s in crabitty_config::SETTINGS {
        if s.reader.daemon_scope().is_some()
            && !DAEMON_KEYS.iter().any(|(k, _)| *k == s.path)
            && !TAKEN_BY_THEIR_SERVICE.iter().any(|(k, _)| *k == s.path)
        {
            wrong.push(format!(
                "{}: the table gives it to the daemon, the daemon's list does not have it",
                s.path
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Broken, this shows a connection's command marks kept although the
/// person switched shell integration off in the daemon's configuration,
/// or lowered by something other than that setting.
#[test]
fn only_the_persons_setting_lowers_a_connections_marks() {
    use crabitty_core::remote_launch::{RemoteEnv, RemoteLaunch, RemoteMarks};
    let r = RemoteLaunch::new(
        "web",
        RemoteEnv::Native,
        RemoteMarks::Posix,
        None,
        None,
        None,
        "dev.example.ssh",
    )
    .unwrap();
    let asked = SpawnRequest {
        remote: Some(Box::new(r.clone())),
        ..request(None)
    };
    let argv = |p: &crate::panes::Prepared| -> Vec<String> {
        std::iter::once(&p.command.program)
            .chain(&p.command.args)
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    };
    let on = ConfigFactory::new(startup(config(""))).prepare(&asked);
    assert_eq!(
        on.launch.remote.as_ref().map(|r| r.marks),
        Some(RemoteMarks::Posix)
    );
    assert!(
        crabitty_core::env::holds_marks(&argv(&on)),
        "{:?}",
        argv(&on)
    );
    let off =
        ConfigFactory::new(startup(config("shell_integration.enabled = false\n"))).prepare(&asked);
    assert_eq!(
        off.launch.remote.as_ref().map(|r| r.marks),
        Some(RemoteMarks::Plain)
    );
    assert!(
        !crabitty_core::env::holds_marks(&argv(&off)),
        "{:?}",
        argv(&off)
    );
}
