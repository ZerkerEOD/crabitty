//! WP-EVENTS tests (spec 26.3): every daemon-raised type of 12.2 from
//! scripted panes; monitors; presence facts; triggers on completed lines
//! off the lock; outbox delivery workers; the desktop channel to clients
//! and through the helper; `test` and `log` channels; `events tail`; hot
//! reload. Private temporary directories only; never the user's bus (the
//! helper is a fake script or a fake runner).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crabitty_config::model::{Notifications, Notify};
use crabitty_notify::{
    ChannelSink, Delivery, DeliveryError, Event, EventKind, EventLimits, HostRef, Origin, Outbox,
    SessionRef, Settlement,
};
use crabitty_session_proto::ids::{PaneId, SessionId, TabId};
use crabitty_session_proto::msg::{ClientKind, Role};
use crabitty_session_transport::PeerKind;
use crabitty_vt_core::grid::PromptKind;

use super::*;
use crate::commands::{Quiet, QuietEvent};
use crate::msg::{Bus, EventsMsg, FactsUpdate};
use crabitty_session_proto::command::CommandState;

// ------------------------------------------------------------- fixtures

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "sessiond-events-{tag}-{}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&p).expect("temp dir");
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn notify(toml: &str) -> Notify {
    crabitty_config::parse_str(toml, crabitty_config::Layer::User)
        .expect("config parses")
        .config
        .notify
}

fn host() -> HostRef {
    HostRef {
        id: "0123456789abcdef".into(),
        label: "box".into(),
        tags: vec!["prod".into()],
    }
}

fn t(ms: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(ms)
}

/// Base clock of the scripted tests (2026-11-17, a plain weekday).
const T0: u64 = 1_795_000_000_000;

/// Everything a test channel receives, for every event.
const ALL_TO_TEST: &str = r#"
[notify]
default_rules = false
[[notify.channel]]
name = "t"
kind = "test"
rate_limit = "10000/s"
burst = 1000
[[notify.rule]]
name = "all"
events = ["*"]
channels = ["t"]
"#;

type Sent = Arc<Mutex<Vec<EventsMsg>>>;

struct Rig {
    dir: TempDir,
    engine: Engine,
    router: Arc<Router>,
    work: Arc<Work>,
    sent: Sent,
    app_running: Arc<AtomicBool>,
    /// The engine's plugin port: `None` until a test puts one there.
    plugins: Arc<RwLock<Option<Arc<dyn crate::msg::PluginsPort>>>>,
    /// Whether the actor finds a GUI client for a desktop delivery.
    // Read only by a Unix-only test (the helper fallback).
    #[cfg_attr(not(unix), allow(dead_code))]
    client_takes: Arc<AtomicBool>,
}

fn rig(toml: &str) -> Rig {
    rig_with(toml, None, Notifications::default())
}

fn rig_with(toml: &str, helper: Option<Box<dyn HelperRunner>>, policy: Notifications) -> Rig {
    let dir = TempDir::new("rig");
    let n = notify(toml);
    let (rules, diags) = load_rules(&n);
    assert_eq!(rules.rejected(), 0, "{diags:?}");
    let outbox = Outbox::open_with(&dir.0.join("outbox"), Default::default(), t(T0)).unwrap();
    let work = Work::new(outbox);
    let log = Arc::new(Mutex::new(EventLog::open(
        &dir.0.join("events.log"),
        n.log_text,
    )));
    let sent: Sent = Arc::default();
    let s2 = sent.clone();
    // The actor's answer: a client takes the desktop delivery (unless the
    // test says none is there).
    let client_takes = Arc::new(AtomicBool::new(true));
    let takes = client_takes.clone();
    let to_actor: Arc<dyn Fn(EventsMsg) + Send + Sync> = Arc::new(move |m| {
        if let EventsMsg::Desktop { taken, .. } = &m {
            taken.answer(takes.load(Ordering::Acquire));
        }
        s2.lock().unwrap().push(m);
    });
    let facts = FactStore::new();
    let app_running = facts.app_running_flag();
    let plugins: Arc<RwLock<Option<Arc<dyn crate::msg::PluginsPort>>>> =
        Arc::new(RwLock::new(None));
    let engine = Engine::new(
        host(),
        rules,
        LongCommand(n.long_command.as_std()),
        1000,
        log.clone(),
        work.clone(),
        Outputs {
            to_actor: to_actor.clone(),
            plugins: plugins.clone(),
        },
        facts,
    );
    let router = Arc::new(Router {
        desktop: DesktopChannel {
            app_running: app_running.clone(),
            to_actor,
            policy: Mutex::new(policy),
            limiter: Mutex::default(),
            helper,
            bus: Box::new(|| true),
            now_ms: Box::new(|| T0 + 1000),
        },
        log,
        test_channels: true,
        test_dir: dir.0.join("test-channels"),
        rules: engine.rules_handle(),
        plugins: RwLock::new(None),
        push: RwLock::new(None),
    });
    Rig {
        dir,
        engine,
        router,
        work,
        sent,
        app_running,
        plugins,
        client_takes,
    }
}

impl Rig {
    fn pane(&mut self, id: u64, f: impl FnOnce(&mut PaneInfo)) {
        let mut p = PaneInfo {
            pane: PaneId(id),
            session: SessionId(7),
            session_name: "deploy".into(),
            tab: Some((TabId(12), "make".into())),
            title: "make release".into(),
            cwd: Some("/srv/app".into()),
            parked: false,
            monitor_activity: false,
            monitor_silence_s: 0,
        };
        f(&mut p);
        self.engine.set_pane(p, t(T0));
    }

    /// Delivers every due delivery at `now` and returns the settlements.
    fn deliver(&self, now: u64) -> Vec<(Delivery, Settlement)> {
        let leases = self.work.lock().take_due(t(now), usize::MAX);
        leases
            .into_iter()
            .map(|l| {
                let r = self.router.deliver(&l.delivery);
                let s =
                    workers::settle(&self.work, &self.router.log, l.seq, &l.delivery, &r, t(now));
                (l.delivery, s)
            })
            .collect()
    }

    /// The test channel's events.
    fn received(&self, channel: &str) -> Vec<Event> {
        let p = self
            .dir
            .0
            .join("test-channels")
            .join(format!("{channel}.jsonl"));
        std::fs::read_to_string(p)
            .unwrap_or_default()
            .lines()
            .map(|l| Event::from_json(l, &EventLimits::default()).expect("valid event JSON"))
            .collect()
    }

    fn types(&self, channel: &str) -> Vec<String> {
        self.received(channel)
            .iter()
            .map(|e| e.kind.as_type())
            .collect()
    }

    fn notices(&self) -> Vec<String> {
        self.sent
            .lock()
            .unwrap()
            .iter()
            .filter_map(|m| match m {
                EventsMsg::Notice { kind, .. } => Some(kind.clone()),
                EventsMsg::Desktop { .. } => None,
            })
            .collect()
    }

    fn log_text(&self) -> String {
        std::fs::read_to_string(self.dir.0.join("events.log")).unwrap_or_default()
    }
}

fn mark(kind: PromptKind, exit_code: Option<i32>) -> PaneSignal {
    PaneSignal::PromptMark {
        kind,
        exit_code,
        command: Some("make release".into()),
    }
}

// ------------------------------------------------- every type of 12.2

#[test]
fn every_daemon_raised_type_from_scripted_panes() {
    let mut r = rig(ALL_TO_TEST);
    r.pane(31, |p| {
        p.monitor_activity = true;
        p.monitor_silence_s = 30;
    });
    let s = SessionRef {
        id: 7,
        name: "deploy".into(),
    };
    let h = r.engine.host().clone();
    r.engine.raise(session_created(&h, &s, false, T0), t(T0));
    r.engine.raise(
        client_reattached(&h, &s, ClientKind::Gui, Role::ReadWrite, PeerKind::Ssh, T0),
        t(T0),
    );
    r.engine.raise(
        client_detached(&h, &s, ClientKind::Tui, DetachReason::Lost, T0),
        t(T0),
    );
    r.engine.signal(PaneId(31), PaneSignal::Bell, t(T0 + 10));
    r.engine.signal(
        PaneId(31),
        PaneSignal::Notification {
            title: "Deploy".into(),
            body: "done".into(),
        },
        t(T0 + 20),
    );
    r.engine
        .signal(PaneId(31), mark(PromptKind::OutputStart, None), t(T0 + 100));
    r.engine.signal(
        PaneId(31),
        mark(PromptKind::CommandEnd, Some(2)),
        t(T0 + 100 + 734_012),
    );
    // Silence: nothing printed for 30 s after the pane started.
    r.engine.tick(t(T0 + 31_000));
    // Activity: output after 40 s of quiet.
    r.engine.clock(PaneId(31), t(T0)).touch_at(T0 + 71_000);
    r.engine.tick(t(T0 + 71_500));
    // A trigger on a completed line.
    let mut r2 = r;
    reload_ok(
        &mut r2,
        &format!(
            "{ALL_TO_TEST}\n[[notify.trigger]]\nname = \"deploy-done\"\nregex = 'Deployment (succeeded|failed)'\n"
        ),
    );
    r2.engine.lines(
        PaneId(31),
        &["Deployment failed: see log".to_string()],
        t(T0 + 80_000),
    );
    r2.engine.signal(
        PaneId(31),
        PaneSignal::Exited {
            code: Some(1),
            signal: None,
        },
        t(T0 + 90_000),
    );
    r2.engine.raise(
        session_exited(&h, &s, SessionExitReason::Exited, T0 + 90_001),
        t(T0 + 90_001),
    );
    let mut plugin = Event::new(
        EventKind::Plugin {
            id: "io.example.agents".into(),
            name: "waiting".into(),
        },
        Origin::Plugin("io.example.agents".into()),
        h.clone(),
        T0 + 90_002,
    );
    plugin.data.insert("agent".into(), "claude".into());
    r2.engine.raise(plugin, t(T0 + 90_002));
    // The command ended at T0 + 734 s: its delivery is due from then.
    let settled = r2.deliver(T0 + 800_000);
    assert!(
        settled
            .iter()
            .all(|(_, s)| matches!(s, Settlement::Delivered))
    );
    let want = [
        "session.created",
        "client.reattached",
        "client.detached",
        "bell",
        "osc.notify",
        "command.finished",
        "silence",
        "activity",
        "output.matched",
        "pane.exited",
        "session.exited",
        "plugin:io.example.agents/waiting",
    ];
    let mut got = r2.types("t");
    let mut want_sorted: Vec<String> = want.iter().map(ToString::to_string).collect();
    got.sort();
    want_sorted.sort();
    assert_eq!(got, want_sorted);
    // Every event also went to the actor for `events tail`.
    let mut notices = r2.notices();
    notices.sort();
    assert_eq!(notices, want_sorted);

    let ev = r2.received("t");
    let by = |ty: &str| ev.iter().find(|e| e.kind.as_type() == ty).unwrap().clone();
    let cf = by("command.finished");
    assert_eq!(cf.data["exit_code"], 2);
    assert_eq!(cf.data["duration_ms"], 734_012);
    assert_eq!(cf.data["parked"], false);
    assert!(
        !cf.data.contains_key("command"),
        "command text only with include_command"
    );
    assert_eq!(cf.session.as_ref().unwrap().name, "deploy");
    assert_eq!(cf.tab.as_ref().unwrap().id, 12);
    assert_eq!(cf.pane.as_ref().unwrap().cwd.as_deref(), Some("/srv/app"));
    assert!(cf.untrusted.contains(&"pane.title".to_string()));
    assert_eq!(by("silence").data["seconds"], 30);
    assert_eq!(by("activity").data["quiet_ms"], 71_000);
    assert_eq!(by("output.matched").data["trigger"], "deploy-done");
    assert_eq!(
        by("output.matched").data["excerpt"],
        "Deployment failed: see log"
    );
    assert_eq!(by("pane.exited").data["exit_code"], 1);
    assert!(by("pane.exited").data["signal"].is_null());
    assert_eq!(by("client.reattached").data["transport"], "ssh");
    assert_eq!(by("client.reattached").data["role"], "read-write");
    assert_eq!(by("client.detached").data["reason"], "lost");
    assert_eq!(by("session.exited").data["reason"], "exited");
    assert_eq!(by("session.created").data["resurrected"], false);
    assert_eq!(by("osc.notify").data["title"], "Deploy");
    assert_eq!(by("bell").host.tags, vec!["prod".to_string()]);
}

fn reload_ok(r: &mut Rig, toml: &str) {
    let (set, diags) = load_rules(&notify(toml));
    let out = r
        .engine
        .reload(set, diags, LongCommand(Duration::from_secs(10)), false);
    assert!(out.applied, "{out:?}");
}

#[test]
fn include_command_sends_the_command_text() {
    let mut r = rig(r#"
[notify]
default_rules = false
[[notify.channel]]
name = "t"
kind = "test"
[[notify.rule]]
name = "cmd"
events = ["command.*"]
channels = ["t"]
include_command = true
"#);
    r.pane(1, |_| {});
    r.engine
        .signal(PaneId(1), mark(PromptKind::OutputStart, None), t(T0));
    r.engine.signal(
        PaneId(1),
        mark(PromptKind::CommandEnd, Some(0)),
        t(T0 + 20_000),
    );
    r.deliver(T0 + 20_001);
    let ev = r.received("t");
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0].data["command"], "make release");
    assert!(ev[0].untrusted.contains(&"data.command".to_string()));
}

#[test]
fn command_finished_needs_long_command_and_a_start() {
    let mut r = rig(ALL_TO_TEST);
    r.pane(1, |_| {});
    // Shorter than the default 10 s.
    r.engine
        .signal(PaneId(1), mark(PromptKind::OutputStart, None), t(T0));
    r.engine.signal(
        PaneId(1),
        mark(PromptKind::CommandEnd, Some(0)),
        t(T0 + 9_999),
    );
    // D without C (an empty command line).
    r.engine.signal(
        PaneId(1),
        mark(PromptKind::CommandEnd, Some(0)),
        t(T0 + 60_000),
    );
    // A after C: the shell lost its D.
    r.engine.signal(
        PaneId(1),
        mark(PromptKind::OutputStart, None),
        t(T0 + 61_000),
    );
    r.engine.signal(
        PaneId(1),
        mark(PromptKind::PromptStart, None),
        t(T0 + 90_000),
    );
    r.engine.signal(
        PaneId(1),
        mark(PromptKind::CommandEnd, Some(0)),
        t(T0 + 99_000),
    );
    assert!(r.notices().is_empty());
    // `long_command = "0s"` turns it off.
    let (set, d) = load_rules(&notify(ALL_TO_TEST));
    r.engine.reload(set, d, LongCommand(Duration::ZERO), false);
    r.engine.signal(
        PaneId(1),
        mark(PromptKind::OutputStart, None),
        t(T0 + 100_000),
    );
    r.engine.signal(
        PaneId(1),
        mark(PromptKind::CommandEnd, Some(0)),
        t(T0 + 200_000),
    );
    assert!(r.notices().is_empty());
}

#[test]
fn bell_is_rate_limited_per_pane() {
    let mut r = rig(ALL_TO_TEST);
    r.pane(1, |_| {});
    r.pane(2, |_| {});
    for ms in [0, 100, 4_999] {
        r.engine.signal(PaneId(1), PaneSignal::Bell, t(T0 + ms));
    }
    r.engine.signal(PaneId(2), PaneSignal::Bell, t(T0 + 200));
    r.engine.signal(PaneId(1), PaneSignal::Bell, t(T0 + 5_000));
    assert_eq!(r.notices(), vec!["bell", "bell", "bell"]);
}

#[test]
fn signals_from_unknown_panes_raise_nothing() {
    let mut r = rig(ALL_TO_TEST);
    r.engine.signal(PaneId(99), PaneSignal::Bell, t(T0));
    r.pane(1, |_| {});
    r.engine.pane_gone(PaneId(1));
    r.engine.signal(PaneId(1), PaneSignal::Bell, t(T0));
    assert!(r.notices().is_empty());
}

#[test]
fn pane_events_map_to_signals() {
    use crabitty_core::PaneEvent;
    use crabitty_vt_core::Event as V;
    assert_eq!(
        PaneSignal::from_pane_event(&PaneEvent::Engine(V::Bell)),
        Some(PaneSignal::Bell)
    );
    assert_eq!(
        PaneSignal::from_pane_event(&PaneEvent::Engine(V::TitleChanged)),
        None
    );
    assert_eq!(
        PaneSignal::from_pane_event(&PaneEvent::Exited(None)),
        Some(PaneSignal::Exited {
            code: None,
            signal: None
        })
    );
    assert_eq!(
        PaneSignal::from_pane_event(&PaneEvent::Failed("x".into())),
        None
    );
}

// ------------------------------------------------------------- monitors

#[test]
fn unmonitored_panes_raise_neither_activity_nor_silence() {
    let mut r = rig(ALL_TO_TEST);
    r.pane(1, |_| {});
    r.engine.clock(PaneId(1), t(T0)).touch_at(T0 + 60_000);
    r.engine.tick(t(T0 + 600_000));
    assert!(r.notices().is_empty());
}

#[test]
fn activity_needs_a_quiet_stretch_first() {
    let mut r = rig(ALL_TO_TEST);
    r.pane(1, |p| p.monitor_activity = true);
    let c = r.engine.clock(PaneId(1), t(T0));
    // Continuous output: never 10 s apart.
    for i in 1..20 {
        c.touch_at(T0 + i * 5_000);
        r.engine.tick(t(T0 + i * 5_000 + 1));
    }
    assert!(r.notices().is_empty());
    c.touch_at(T0 + 19 * 5_000 + QUIET_FOR.as_millis() as u64);
    r.engine.tick(t(T0 + 200_000));
    assert_eq!(r.notices(), vec!["activity"]);
    // Pending activity is consumed once.
    r.engine.tick(t(T0 + 201_000));
    assert_eq!(r.notices().len(), 1);
}

#[test]
fn silence_fires_once_per_quiet_stretch() {
    let mut r = rig(ALL_TO_TEST);
    r.pane(1, |p| p.monitor_silence_s = 5);
    let c = r.engine.clock(PaneId(1), t(T0));
    r.engine.tick(t(T0 + 4_999));
    assert!(r.notices().is_empty());
    r.engine.tick(t(T0 + 5_000));
    r.engine.tick(t(T0 + 50_000));
    assert_eq!(r.notices(), vec!["silence"]);
    c.touch_at(T0 + 60_000);
    r.engine.tick(t(T0 + 64_000));
    r.engine.tick(t(T0 + 65_000));
    assert_eq!(r.notices(), vec!["silence", "silence"]);
    // A monitor switched off by an intent stops it.
    r.pane(1, |p| p.monitor_silence_s = 0);
    c.touch_at(T0 + 70_000);
    r.engine.tick(t(T0 + 200_000));
    assert_eq!(r.notices().len(), 2);
}

#[test]
fn a_clock_that_went_back_makes_no_activity() {
    let mut r = rig(ALL_TO_TEST);
    r.pane(1, |p| p.monitor_activity = true);
    let c = r.engine.clock(PaneId(1), t(T0));
    c.touch_at(T0 + 1);
    c.touch_at(T0 - 60_000);
    r.engine.tick(t(T0 + 2));
    assert!(r.notices().is_empty());
    // The output clock the bus hands out is the tracker's.
    let mut tr = PaneTracker::new();
    let a = tr.clock(PaneId(9), T0);
    let b = tr.clock(PaneId(9), T0 + 5);
    assert!(Arc::ptr_eq(&a, &b));
}

// ------------------------------------------------------- presence facts

const AWAY_RULE: &str = r#"
[notify]
default_rules = false
[[notify.channel]]
name = "t"
kind = "test"
[[notify.rule]]
name = "away"
events = ["bell"]
when.any = [{ session_focused = false }, { app_running = false }]
channels = ["t"]
[[notify.rule]]
name = "lazy"
events = ["bell"]
when.all = [{ idle_minutes_gte = 10 }, { client_attached = true }]
channels = ["t2"]
[[notify.channel]]
name = "t2"
kind = "test"
"#;

#[test]
fn presence_facts_decide_rules() {
    let mut r = rig(AWAY_RULE);
    r.pane(1, |_| {});
    let focused = |idle: Option<u32>| FactsUpdate {
        session: Some(SessionId(7)),
        focused_panes: vec![PaneId(1)],
        visible_panes: vec![PaneId(1)],
        client_attached: true,
        app_running: true,
        idle_minutes: idle,
    };
    // Looking at the pane: nothing.
    r.engine.facts(focused(Some(0)));
    r.engine.signal(PaneId(1), PaneSignal::Bell, t(T0));
    r.deliver(T0 + 1);
    assert!(r.received("t").is_empty());
    assert!(r.received("t2").is_empty());
    // Focused but idle for 15 minutes: the idle rule.
    r.engine.facts(focused(Some(15)));
    r.engine.signal(PaneId(1), PaneSignal::Bell, t(T0 + 10_000));
    r.deliver(T0 + 10_001);
    assert!(r.received("t").is_empty());
    assert_eq!(r.received("t2").len(), 1);
    // The client looks at another pane.
    r.engine.facts(FactsUpdate {
        focused_panes: vec![PaneId(2)],
        ..focused(Some(0))
    });
    r.engine.signal(PaneId(1), PaneSignal::Bell, t(T0 + 20_000));
    r.deliver(T0 + 20_001);
    assert_eq!(r.received("t").len(), 1);
    // Everyone detached: no session facts, app not running.
    r.engine.facts(FactsUpdate {
        session: Some(SessionId(7)),
        app_running: false,
        ..FactsUpdate::default()
    });
    r.engine.signal(PaneId(1), PaneSignal::Bell, t(T0 + 30_000));
    r.deliver(T0 + 30_001);
    assert_eq!(r.received("t").len(), 2);
    assert_eq!(r.received("t2").len(), 1);
    // Presence is never logged.
    assert!(!r.log_text().contains("idle"));
    assert!(!r.log_text().contains("focused"));
}

#[test]
fn fact_store_derivation() {
    let mut f = FactStore::new();
    let mut e = Event::new(EventKind::Bell, Origin::Daemon, host(), T0);
    assert_eq!(f.for_event(&e), crabitty_notify::Facts::default());
    f.update(FactsUpdate {
        session: Some(SessionId(3)),
        focused_panes: vec![],
        visible_panes: vec![PaneId(4)],
        client_attached: true,
        app_running: true,
        idle_minutes: Some(2),
    });
    e.session = Some(SessionRef {
        id: 3,
        name: "s".into(),
    });
    e.pane = Some(crabitty_notify::PaneRef {
        id: 4,
        title: String::new(),
        cwd: None,
        parked: false,
    });
    let x = f.for_event(&e);
    assert!(x.pane_visible && !x.session_focused && x.client_attached && x.app_running);
    assert_eq!(x.idle_minutes, Some(2));
    f.forget_session(3);
    let x = f.for_event(&e);
    assert!(!x.client_attached && x.app_running && x.idle_minutes.is_none());
}

// ------------------------------------------------------------- triggers

const TRIGGER: &str = r#"
[notify]
default_rules = false
[[notify.channel]]
name = "t"
kind = "test"
rate_limit = "10000/s"
burst = 1000
[[notify.rule]]
name = "m"
events = ["output.matched"]
channels = ["t"]
[[notify.trigger]]
name = "err"
regex = 'ERROR (\w+)'
cooldown = "30s"
panes = { session_name = "dep*" }
"#;

#[test]
fn triggers_match_completed_lines_with_cooldown_and_filter() {
    let mut r = rig(TRIGGER);
    r.pane(1, |_| {});
    r.pane(2, |p| p.session_name = "other".into());
    let lines: Vec<String> = vec!["ok".into(), "ERROR disk".into(), "ERROR net".into()];
    r.engine.lines(PaneId(1), &lines, t(T0));
    r.engine.lines(PaneId(2), &lines, t(T0));
    assert_eq!(r.notices(), vec!["output.matched"]);
    r.engine
        .lines(PaneId(1), &["ERROR again".into()], t(T0 + 29_999));
    assert_eq!(r.notices().len(), 1);
    r.engine
        .lines(PaneId(1), &["ERROR again".into()], t(T0 + 30_000));
    assert_eq!(r.notices().len(), 2);
    r.deliver(T0 + 30_001);
    let ev = r.received("t");
    assert_eq!(ev[0].data["excerpt"], "ERROR disk");
    assert!(ev[0].untrusted.contains(&"data.excerpt".to_string()));
}

#[test]
fn hostile_line_text_is_sanitised_and_clipped() {
    let mut r = rig(TRIGGER);
    r.pane(1, |p| p.title = "evil\u{1b}]0;x\u{7}\u{202e}title".into());
    let long = format!("ERROR red\u{1b}[31m\u{0}{}", "x".repeat(10_000));
    r.engine.lines(PaneId(1), &[long], t(T0));
    r.deliver(T0 + 1);
    let raw = std::fs::read_to_string(r.dir.0.join("test-channels/t.jsonl")).unwrap();
    assert!(!raw.contains('\u{1b}') && !raw.contains("\\u001b"));
    assert!(!raw.contains('\u{202e}'));
    let ev = r.received("t");
    assert!(ev[0].data["excerpt"].as_str().unwrap().len() <= 256);
    assert!(ev[0].pane.as_ref().unwrap().title.len() <= 256);
}

#[test]
fn line_sink_is_bounded_and_runs_triggers_on_the_bus_thread() {
    let dir = TempDir::new("lines");
    let (ev, sent) = start(&dir, TRIGGER, None);
    ev.set_pane(PaneInfo {
        pane: PaneId(5),
        session: SessionId(1),
        session_name: "deploy".into(),
        tab: None,
        title: "t".into(),
        cwd: None,
        parked: false,
        monitor_activity: false,
        monitor_silence_s: 0,
    });
    assert!(ev.sync(Duration::from_secs(10)));
    assert!(ev.wants_lines("deploy"));
    assert!(!ev.wants_lines("other"));
    let sink = ev.line_sink();
    // A burst larger than the queue: the excess is dropped and counted.
    let burst: Vec<String> = (0..LINE_QUEUE + 10).map(|i| format!("line {i}")).collect();
    // One call pushes under one lock: the queue takes 1024, 10 are lost.
    sink.lines(crabitty_core::layout::PaneId(5), &burst);
    assert_eq!(ev.lines_lost(), 10);
    // The bus drains the queue (the wake-up was sent before the sync).
    assert!(ev.sync(Duration::from_secs(10)));
    sink.lines(
        crabitty_core::layout::PaneId(5),
        &["ERROR boom".to_string()],
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !sent
        .lock()
        .unwrap()
        .iter()
        .any(|m| matches!(m, EventsMsg::Notice { kind, .. } if kind == "output.matched"))
    {
        assert!(std::time::Instant::now() < deadline, "no output.matched");
        std::thread::sleep(Duration::from_millis(10));
    }
    ev.shutdown();
}

// -------------------------------------------------- outbox and workers

fn start(dir: &TempDir, toml: &str, helper: Option<Box<dyn HelperRunner>>) -> (Arc<Events>, Sent) {
    let sent: Sent = Arc::default();
    let s2 = sent.clone();
    let cfg = EventsConfig {
        state_dir: dir.0.join("sessiond"),
        host: host(),
        notify: notify(toml),
        notifications: Notifications::default(),
        event_rate: 1000,
        helper: None,
        test_channels: true,
        workers: WORKERS,
        tick: Duration::from_millis(20),
    };
    let ev = Events::start_with(
        cfg,
        Arc::new(move |m| s2.lock().unwrap().push(m)),
        helper,
        Box::new(|| true),
    )
    .expect("bus starts");
    (ev, sent)
}

fn wait_for(p: &Path, lines: usize) -> Vec<String> {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let got: Vec<String> = std::fs::read_to_string(p)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect();
        if got.len() >= lines {
            return got;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "{} of {lines} lines",
            got.len()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn workers_deliver_and_dedupe_through_the_bus() {
    let dir = TempDir::new("workers");
    let (ev, _) = start(&dir, ALL_TO_TEST, None);
    let mut ids = Vec::new();
    for i in 0..20 {
        let e = session_created(
            ev.host(),
            &SessionRef {
                id: i,
                name: format!("s{i}"),
            },
            false,
            log::now_ms(),
        );
        ids.push(e.id.clone());
        ev.raise(e.clone());
        // The same event again is never delivered twice.
        ev.raise(e);
    }
    let file = dir.0.join("sessiond/test-channels/t.jsonl");
    let got = wait_for(&file, 20);
    std::thread::sleep(Duration::from_millis(200));
    let got2 = std::fs::read_to_string(&file).unwrap();
    assert_eq!(got2.lines().count(), 20, "{got:?}");
    for id in ids {
        assert_eq!(got2.matches(&id).count(), 1);
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while ev.pending() > 0 {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    ev.shutdown();
    let log = std::fs::read_to_string(dir.0.join("sessiond/events.log")).unwrap();
    assert_eq!(log.matches("\"outcome\":\"delivered\"").count(), 20);
}

#[test]
fn unsettled_deliveries_resume_after_a_restart() {
    let dir = TempDir::new("resume");
    // Journal a delivery without delivering it.
    {
        let state = dir.0.join("sessiond");
        std::fs::create_dir_all(&state).unwrap();
        let work = Work::new(Outbox::open(&state.join("outbox")).unwrap());
        let (rules, _) = load_rules(&notify(ALL_TO_TEST));
        let mut e = Engine::new(
            host(),
            rules,
            LongCommand(Duration::from_secs(10)),
            100,
            Arc::new(Mutex::new(EventLog::open(&state.join("events.log"), false))),
            work.clone(),
            Outputs {
                to_actor: Arc::new(|_| {}),
                plugins: Arc::new(RwLock::new(None)),
            },
            FactStore::new(),
        );
        e.raise(
            session_created(
                &host(),
                &SessionRef {
                    id: 1,
                    name: "a".into(),
                },
                true,
                log::now_ms(),
            ),
            SystemTime::now(),
        );
        assert_eq!(work.lock().stats().pending, 1);
    }
    let (ev, _) = start(&dir, ALL_TO_TEST, None);
    let got = wait_for(&dir.0.join("sessiond/test-channels/t.jsonl"), 1);
    assert!(got[0].contains("\"resurrected\":true"));
    ev.shutdown();
}

#[test]
fn failed_attempts_retry_with_backoff_then_settle() {
    let mut r = rig(r#"
[notify]
default_rules = false
[[notify.channel]]
name = "flaky"
kind = "test"
options = { fail_first = 2 }
[[notify.rule]]
name = "r"
events = ["bell"]
channels = ["flaky"]
"#);
    r.pane(1, |_| {});
    r.engine.signal(PaneId(1), PaneSignal::Bell, t(T0));
    let a = r.deliver(T0);
    assert!(matches!(a[0].1, Settlement::Retry { at } if at == t(T0 + 5_000)));
    assert!(r.deliver(T0 + 4_999).is_empty());
    let b = r.deliver(T0 + 5_000);
    assert!(matches!(b[0].1, Settlement::Retry { at } if at == t(T0 + 15_000)));
    let c = r.deliver(T0 + 15_000);
    assert!(matches!(c[0].1, Settlement::Delivered));
    assert_eq!(r.received("flaky").len(), 1);
    let log = r.log_text();
    assert_eq!(log.matches("\"outcome\":\"retry\"").count(), 2);
}

#[test]
fn plugin_kinds_without_a_plugin_fail_once_and_are_logged() {
    let mut r = rig(r#"
[notify]
default_rules = false
[[notify.channel]]
name = "slack-ops"
kind = "slack"
secret = "slack-ops-webhook"
[[notify.rule]]
name = "r"
events = ["bell"]
channels = ["slack-ops"]
"#);
    r.pane(1, |_| {});
    r.engine.signal(PaneId(1), PaneSignal::Bell, t(T0));
    let s = r.deliver(T0);
    assert!(matches!(s[0].1, Settlement::Failed { gave_up: false }));
    let log = r.log_text();
    assert!(log.contains("delivery.failed"));
    assert!(
        !log.contains("slack-ops-webhook"),
        "no secret names in outcomes"
    );
    // A plugin sink, once installed, receives the delivery.
    struct Fake(Mutex<Vec<String>>);
    impl ChannelSink for Fake {
        fn deliver(&self, d: &Delivery) -> Result<(), DeliveryError> {
            self.0.lock().unwrap().push(d.render());
            Ok(())
        }
    }
    let fake = Arc::new(Fake(Mutex::default()));
    *r.router.plugins.write().unwrap() = Some(fake.clone());
    r.engine.signal(PaneId(1), PaneSignal::Bell, t(T0 + 6_000));
    r.deliver(T0 + 6_000);
    assert_eq!(fake.0.lock().unwrap().len(), 1);
}

// ------------------------------------------------------------- channels

#[test]
fn test_channel_needs_the_environment_switch() {
    assert!(test_channels_enabled(&|k| {
        (k == format!("{}_TEST_CHANNELS", crabitty_brand::ENV_PREFIX)).then(|| "1".into())
    }));
    assert!(!test_channels_enabled(&|_| None));
    assert!(!test_channels_enabled(&|_| Some("yes".into())));
    let r = rig(ALL_TO_TEST);
    let router = Router {
        desktop: DesktopChannel {
            app_running: Arc::default(),
            to_actor: Arc::new(|_| {}),
            policy: Mutex::default(),
            limiter: Mutex::default(),
            helper: None,
            bus: Box::new(|| false),
            now_ms: Box::new(|| T0),
        },
        log: Arc::new(Mutex::new(EventLog::open(&r.dir.0.join("x.log"), false))),
        test_channels: false,
        test_dir: r.dir.0.join("tc"),
        rules: r.engine.rules_handle(),
        plugins: RwLock::new(None),
        push: RwLock::new(None),
    };
    let d = delivery(
        Event::new(EventKind::Bell, Origin::Daemon, host(), T0),
        "t",
        "test",
    );
    let err = router.deliver(&d).unwrap_err();
    assert!(!err.retryable);
    assert!(!r.dir.0.join("tc").exists());
}

/// `notify test` for the built-in `push` channel and for a leftover email
/// channel: `push` exists without a declaration; with no push channel in
/// the daemon it fails with one sentence; with one, the test delivery
/// reaches it marked as a test; a channel of the removed kind `email`
/// answers that email notifications were removed, and so does a journalled
/// `email` delivery. If `push` were not built in, the first answer would
/// be "no channel named `push`"; if the email channel were silently
/// dropped, the answer would name no removal.
#[test]
fn notify_test_reaches_the_built_in_push_and_names_the_removed_email() {
    struct FakePush(Mutex<Vec<Delivery>>);
    impl crate::msg::PushPort for FakePush {
        fn deliver(&self, d: &Delivery) -> Result<(), DeliveryError> {
            self.0.lock().unwrap().push(d.clone());
            Ok(())
        }
    }
    let dir = TempDir::new("builtin-push");
    let (ev, _) = start(
        &dir,
        r#"
[notify]
default_rules = false
[[notify.channel]]
name = "mail"
kind = "email"
[notify.channel.options]
host = "smtp.example.org"
"#,
        None,
    );
    // The sentence is in the event log from the first start, not only
    // after a reload.
    let log = std::fs::read_to_string(dir.0.join("sessiond/events.log")).unwrap();
    assert!(
        log.contains(&format!(
            "config: [notify] mail: {}",
            crabitty_notify::REMOVED_EMAIL
        )),
        "{log}"
    );
    assert_eq!(
        ev.test_channel("push").unwrap_err(),
        super::channels::PUSH_UNAVAILABLE
    );
    let fake = Arc::new(FakePush(Mutex::default()));
    ev.set_push(fake.clone());
    ev.test_channel("push").expect("the built-in push channel");
    let sent = fake.0.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].kind, "push");
    assert_eq!(sent[0].channel, "push");
    assert_eq!(sent[0].rule, NOTIFY_TEST_RULE);
    assert_eq!(
        ev.test_channel("mail").unwrap_err(),
        crabitty_notify::REMOVED_EMAIL
    );
    assert_eq!(
        ev.test_channel("nowhere").unwrap_err(),
        "no channel named `nowhere` in [notify]"
    );
    let journalled = delivery(
        Event::new(EventKind::Bell, Origin::Daemon, host(), T0),
        "mail",
        crabitty_notify::REMOVED_EMAIL_KIND,
    );
    let err = ev.router.deliver(&journalled).unwrap_err();
    assert!(!err.retryable);
    assert_eq!(err.message, crabitty_notify::REMOVED_EMAIL);
    ev.shutdown();
}

fn delivery(e: Event, channel: &str, kind: &str) -> Delivery {
    Delivery {
        event: e,
        channel: channel.into(),
        kind: kind.into(),
        rule: "r".into(),
        template: crabitty_notify::Template::Short,
        include_command: false,
        attempt: 0,
    }
}

#[test]
fn log_channel_and_log_text() {
    let toml = r#"
[notify]
default_rules = false
[[notify.rule]]
name = "r"
events = ["osc.notify"]
channels = ["log"]
"#;
    let mut r = rig(toml);
    r.pane(1, |p| p.title = "SECRET-TITLE".into());
    r.engine.signal(
        PaneId(1),
        PaneSignal::Notification {
            title: "SECRET-T".into(),
            body: "SECRET-B".into(),
        },
        t(T0),
    );
    r.deliver(T0);
    let log = r.log_text();
    assert!(log.contains("\"t\":\"log-channel\""));
    assert!(log.contains("\"rules\":[\"r\"]"));
    assert!(!log.contains("SECRET"), "no text without log_text: {log}");
    // With log_text.
    let mut r = rig(&toml.replace(
        "default_rules = false\n",
        "default_rules = false\nlog_text = true\n",
    ));
    r.pane(1, |p| p.title = "SECRET-TITLE".into());
    r.engine.signal(
        PaneId(1),
        PaneSignal::Notification {
            title: "SECRET-T".into(),
            body: "SECRET-B".into(),
        },
        t(T0),
    );
    r.deliver(T0);
    assert!(r.log_text().contains("SECRET-B"));
}

#[test]
fn event_log_rotates_and_is_private() {
    let dir = TempDir::new("log");
    let p = dir.0.join("events.log");
    let mut l = EventLog::open(&p, false);
    let note = "x".repeat(1000);
    for _ in 0..(ROTATE_BYTES as usize / 1000) * (KEEP_FILES + 1) {
        l.note("n", &note);
    }
    assert!(std::fs::metadata(&p).unwrap().len() <= ROTATE_BYTES);
    for n in 1..KEEP_FILES {
        assert!(l.rotated(n).exists(), "rotated file {n}");
    }
    assert!(!l.rotated(KEEP_FILES).exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert_eq!(l.failures(), 0);
}

// ------------------------------------------------------------- desktop

fn desktop_rig(
    app_running: bool,
    helper: Option<Box<dyn HelperRunner>>,
    policy: Notifications,
) -> Rig {
    let r = rig_with(
        r#"
[notify]
default_rules = true
"#,
        helper,
        policy,
    );
    r.app_running.store(app_running, Ordering::Release);
    r
}

#[test]
fn desktop_goes_to_clients_when_one_is_connected() {
    let mut r = desktop_rig(true, None, Notifications::default());
    r.pane(4, |_| {});
    r.engine.signal(
        PaneId(4),
        PaneSignal::Notification {
            title: "Build".into(),
            body: "done\u{1b}[2J".into(),
        },
        t(T0),
    );
    let s = r.deliver(T0 + 1);
    assert!(matches!(s[0].1, Settlement::Delivered), "{s:?}");
    let sent = r.sent.lock().unwrap();
    let n = sent
        .iter()
        .find_map(|m| match m {
            EventsMsg::Desktop {
                session, delivery, ..
            } => Some((session, delivery.clone())),
            EventsMsg::Notice { .. } => None,
        })
        .expect("a desktop delivery");
    assert_eq!(n.0, &Some(SessionId(7)));
    assert_eq!(n.1.title, "Build");
    assert_eq!(n.1.body, "done[2J\nin deploy/make");
    assert_eq!(n.1.pane, Some(PaneId(4)));
    assert_eq!(n.1.event_id.len(), 26);
}

#[cfg(unix)]
struct FakeHelper(Arc<Mutex<Vec<crabitty_notify::desktop_helper::DesktopRequest>>>);

#[cfg(unix)]
impl HelperRunner for FakeHelper {
    fn show(
        &self,
        r: &crabitty_notify::desktop_helper::DesktopRequest,
    ) -> Result<(), DeliveryError> {
        self.0.lock().unwrap().push(r.clone());
        Ok(())
    }
}

/// The race of the facts: they still say a client is connected, but the
/// actor finds no GUI client when the delivery arrives. The helper shows
/// it instead of the notification being lost.
// Unix only: the Windows daemon (a preview, remote-sessions spec 20) shows
// desktop notifications through a connected client only, never through the
// helper (`DesktopChannel`'s Windows branch).
#[cfg(unix)]
#[test]
fn a_desktop_delivery_no_client_takes_falls_back_to_the_helper() {
    let shown = Arc::new(Mutex::new(Vec::new()));
    let mut r = desktop_rig(
        true,
        Some(Box::new(FakeHelper(shown.clone()))),
        Notifications::default(),
    );
    r.client_takes.store(false, Ordering::Release);
    r.pane(4, |_| {});
    r.engine.signal(
        PaneId(4),
        PaneSignal::Notification {
            title: "Build".into(),
            body: "done".into(),
        },
        t(T0),
    );
    let s = r.deliver(T0 + 1);
    assert!(matches!(s[0].1, Settlement::Delivered), "{s:?}");
    let shown = shown.lock().unwrap().clone();
    assert_eq!(shown.len(), 1, "{shown:?}");
    assert_eq!(shown[0].title, "Build");
}

// Unix only: the Windows daemon (a preview, remote-sessions spec 20) shows
// desktop notifications through a connected client only, never through the
// helper (`DesktopChannel`'s Windows branch).
#[cfg(unix)]
#[test]
fn with_no_client_the_daemon_applies_the_phase3_policy() {
    let shown = Arc::new(Mutex::new(Vec::new()));
    let mut r = desktop_rig(
        false,
        Some(Box::new(FakeHelper(shown.clone()))),
        Notifications::default(),
    );
    r.pane(4, |_| {});
    // Bell: `notifications.bell` is off by default.
    r.engine.signal(PaneId(4), PaneSignal::Bell, t(T0));
    // A long command (≥ 10 s): shown.
    r.engine
        .signal(PaneId(4), mark(PromptKind::OutputStart, None), t(T0));
    r.engine.signal(
        PaneId(4),
        mark(PromptKind::CommandEnd, Some(3)),
        t(T0 + 12_000),
    );
    // A program notification: shown.
    r.engine.signal(
        PaneId(4),
        PaneSignal::Notification {
            title: String::new(),
            body: "hello".into(),
        },
        t(T0 + 12_001),
    );
    let s = r.deliver(T0 + 12_002);
    assert_eq!(s.len(), 3);
    let shown = shown.lock().unwrap().clone();
    assert_eq!(shown.len(), 2, "{shown:?}");
    assert_eq!(shown[0].title, "Command failed (exit 3)");
    assert_eq!(shown[0].body, "Took 12s\nin deploy/make");
    assert_eq!(
        shown[1].title, "make",
        "the tab title when the program gave none"
    );
    assert!(r.log_text().contains("[notifications] policy"));
}

// Unix only: the Windows daemon (a preview, remote-sessions spec 20) shows
// desktop notifications through a connected client only, never through the
// helper (`DesktopChannel`'s Windows branch).
#[cfg(unix)]
#[test]
fn with_no_client_policy_switches_and_rate_limits_apply() {
    let shown = Arc::new(Mutex::new(Vec::new()));
    let policy = Notifications {
        bell: true,
        ..Notifications::default()
    };
    let mut r = desktop_rig(false, Some(Box::new(FakeHelper(shown.clone()))), policy);
    r.pane(4, |_| {});
    for i in 0..6 {
        r.engine
            .signal(PaneId(4), PaneSignal::Bell, t(T0 + i * 5_000));
    }
    r.deliver(T0 + 30_000);
    // Phase 3: identical text from a pane within 5 s, and 3 per pane
    // with one back every 10 s (the limiter's own clock is real time, so
    // here the burst of 3 decides).
    assert_eq!(shown.lock().unwrap().len(), 1, "duplicate text suppressed");
    let off = Notifications {
        enabled: false,
        ..Notifications::default()
    };
    let shown2 = Arc::new(Mutex::new(Vec::new()));
    let mut r = desktop_rig(false, Some(Box::new(FakeHelper(shown2.clone()))), off);
    r.pane(4, |_| {});
    r.engine.signal(
        PaneId(4),
        PaneSignal::Notification {
            title: "a".into(),
            body: "b".into(),
        },
        t(T0),
    );
    r.deliver(T0);
    assert!(shown2.lock().unwrap().is_empty());
}

// Unix only: the Windows daemon (a preview, remote-sessions spec 20) shows
// desktop notifications through a connected client only, never through the
// helper (`DesktopChannel`'s Windows branch).
#[cfg(unix)]
#[test]
fn stale_or_headless_or_helperless_desktop_deliveries_are_dropped() {
    let mut r = desktop_rig(false, None, Notifications::default());
    r.pane(4, |_| {});
    r.engine.signal(
        PaneId(4),
        PaneSignal::Notification {
            title: "a".into(),
            body: "b".into(),
        },
        t(T0),
    );
    let s = r.deliver(T0);
    assert!(matches!(s[0].1, Settlement::Failed { gave_up: false }));
    assert!(r.log_text().contains("no notification helper"));
    // Stale (the router's clock says T0 + 1 s; this event is older).
    let e = pane_event(
        &host(),
        r.engine.pane(PaneId(4)).unwrap(),
        EventKind::Bell,
        serde_json::Map::new(),
        T0 - 120_000,
    );
    let err = r
        .router
        .deliver(&delivery(e, "desktop", "desktop"))
        .unwrap_err();
    assert!(err.message.contains("older"));
    // Headless.
    let shown = Arc::new(Mutex::new(Vec::new()));
    let mut r = desktop_rig(
        false,
        Some(Box::new(FakeHelper(shown.clone()))),
        Notifications::default(),
    );
    let mut d = Router {
        desktop: DesktopChannel {
            bus: Box::new(|| false),
            helper: Some(Box::new(FakeHelper(shown.clone()))),
            app_running: Arc::default(),
            to_actor: Arc::new(|_| {}),
            policy: Mutex::default(),
            limiter: Mutex::default(),
            now_ms: Box::new(|| T0),
        },
        log: Arc::new(Mutex::new(EventLog::open(&r.dir.0.join("y.log"), false))),
        test_channels: false,
        test_dir: r.dir.0.clone(),
        rules: r.engine.rules_handle(),
        plugins: RwLock::new(None),
        push: RwLock::new(None),
    };
    r.pane(4, |_| {});
    let e = pane_event(
        &host(),
        r.engine.pane(PaneId(4)).unwrap(),
        EventKind::OscNotify,
        serde_json::Map::new(),
        T0,
    );
    let err = d.deliver(&delivery(e, "desktop", "desktop")).unwrap_err();
    assert!(err.message.contains("headless"), "{err:?}");
    assert!(shown.lock().unwrap().is_empty());
    let _ = &mut d;
}

#[test]
fn session_bus_detection_uses_only_the_given_environment() {
    let dir = TempDir::new("bus");
    assert!(!session_bus_reachable(&|_| None));
    assert!(session_bus_reachable(&|k| {
        (k == "DBUS_SESSION_BUS_ADDRESS").then(|| "unix:path=/nonexistent".into())
    }));
    let d = dir.0.to_string_lossy().to_string();
    assert!(!session_bus_reachable(
        &|k| (k == "XDG_RUNTIME_DIR").then(|| d.clone())
    ));
    std::fs::write(dir.0.join("bus"), b"").unwrap();
    assert!(session_bus_reachable(
        &|k| (k == "XDG_RUNTIME_DIR").then(|| d.clone())
    ));
}

#[cfg(unix)]
mod helper_process {
    use super::*;
    use crabitty_notify::desktop_helper::DesktopRequest;

    /// A fake `notify-desktop` helper: a shell script that checks its
    /// argument, saves its request and prints `answer` (octal escapes for
    /// `printf`), then exits with `code`.
    fn script(dir: &Path, answer: &str, code: i32, sleep: u32) -> PathBuf {
        let p = dir.join("tool");
        let req = dir.join("request.bin");
        let body = format!(
            "#!/bin/sh\n[ \"$1\" = notify-desktop ] || exit 2\ncat > '{}'\nsleep {sleep}\nprintf '{answer}'\nexit {code}\n",
            req.display()
        );
        std::fs::write(&p, body).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
        p
    }

    fn req() -> DesktopRequest {
        DesktopRequest {
            title: "T".into(),
            body: "b".into(),
            urgency: 1,
        }
    }

    fn run(
        answer: &str,
        code: i32,
        sleep: u32,
        timeout: Duration,
    ) -> (Result<(), DeliveryError>, TempDir) {
        let dir = TempDir::new("helper");
        let h = ToolHelper {
            program: script(&dir.0, answer, code, sleep),
            timeout,
        };
        (h.show(&req()), dir)
    }

    const SHOWN: &str = "HNR1\\000\\000\\000\\000\\000";
    const NO_SERVICE: &str = "HNR1\\001\\006\\000\\000\\000no bus";

    #[test]
    fn shown_answer_is_success_and_the_request_is_well_formed() {
        let (r, dir) = run(SHOWN, 0, 0, Duration::from_secs(10));
        r.unwrap();
        let sent = std::fs::read(dir.0.join("request.bin")).unwrap();
        assert_eq!(
            crabitty_notify::desktop_helper::decode_request(&sent).unwrap(),
            req()
        );
    }

    #[test]
    fn no_service_is_a_final_failure() {
        let (r, _d) = run(NO_SERVICE, 0, 0, Duration::from_secs(10));
        let e = r.unwrap_err();
        assert!(!e.retryable);
        assert!(e.message.contains("no bus"));
    }

    #[test]
    fn nonzero_exit_or_bad_answer_or_timeout_fail() {
        let (r, _d) = run(SHOWN, 1, 0, Duration::from_secs(10));
        assert!(r.unwrap_err().retryable);
        let (r, _d) = run("garbage", 0, 0, Duration::from_secs(10));
        let e = r.unwrap_err();
        assert!(e.retryable && e.message.contains("answer"), "{e:?}");
        let (r, _d) = run(
            "HNR1\\000\\000\\000\\000\\000trailing",
            0,
            0,
            Duration::from_secs(10),
        );
        assert!(r.is_err());
        let started = std::time::Instant::now();
        let (r, _d) = run(SHOWN, 0, 5, Duration::from_millis(300));
        assert!(r.unwrap_err().message.contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(4));
        let h = ToolHelper {
            program: PathBuf::from("/nonexistent/tool"),
            timeout: Duration::from_secs(1),
        };
        assert!(h.show(&req()).unwrap_err().retryable);
    }

    #[test]
    fn the_bus_uses_the_helper_when_no_client_is_connected() {
        let dir = TempDir::new("bus-helper");
        let tool = script(&dir.0, SHOWN, 0, 0);
        let helper: Box<dyn HelperRunner> = Box::new(ToolHelper {
            program: tool,
            timeout: Duration::from_secs(10),
        });
        let (ev, _sent) = start(&dir, "[notify]\ndefault_rules = true\n", Some(helper));
        ev.set_pane(PaneInfo {
            pane: PaneId(1),
            session: SessionId(1),
            session_name: "s".into(),
            tab: Some((TabId(1), "tab".into())),
            title: "t".into(),
            cwd: None,
            parked: false,
            monitor_activity: false,
            monitor_silence_s: 0,
        });
        ev.signal(
            PaneId(1),
            PaneSignal::Notification {
                title: "hi".into(),
                body: "there".into(),
            },
        );
        let req = dir.0.join("request.bin");
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !req.exists() || std::fs::read(&req).unwrap().is_empty() {
            assert!(std::time::Instant::now() < deadline, "helper not run");
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(100));
        let got =
            crabitty_notify::desktop_helper::decode_request(&std::fs::read(&req).unwrap()).unwrap();
        assert_eq!(got.title, "hi");
        assert_eq!(got.body, "there\nin s/tab");
        ev.shutdown();
    }
}

#[test]
fn desktop_text_is_plain_and_capped() {
    let mut e = pane_event(
        &host(),
        &PaneInfo {
            pane: PaneId(1),
            session: SessionId(1),
            session_name: "s".into(),
            tab: Some((TabId(1), "t\u{202e}ab".into())),
            title: "x".into(),
            cwd: None,
            parked: true,
            monitor_activity: false,
            monitor_silence_s: 0,
        },
        EventKind::OscNotify,
        serde_json::Map::new(),
        T0,
    );
    e.data.insert("title".into(), "a\u{7}b".repeat(100).into());
    e.data
        .insert("body".into(), "line\nbreak ".repeat(100).into());
    let (title, body, urgency) = desktop_text(&delivery(e, "desktop", "desktop"));
    assert!(title.chars().count() <= 64 && !title.contains('\u{7}'));
    assert!(body.chars().count() <= 256);
    assert!(body.ends_with("\nin s/tab"), "{body}");
    assert!(!body[..body.len() - 9].contains('\n'));
    assert_eq!(urgency, 1);
    let pe = pane_event(
        &host(),
        &PaneInfo {
            pane: PaneId(1),
            session: SessionId(1),
            session_name: "s".into(),
            tab: None,
            title: "build".into(),
            cwd: None,
            parked: true,
            monitor_activity: false,
            monitor_silence_s: 0,
        },
        EventKind::PaneExited,
        [("exit_code".to_string(), serde_json::Value::from(0))]
            .into_iter()
            .collect(),
        T0,
    );
    let (title, body, _) = desktop_text(&delivery(pe, "desktop", "desktop"));
    assert_eq!(title, "Parked task ended");
    assert_eq!(body, "build (exit 0)\nin s");
}

#[test]
fn policy_switches() {
    let c = Notifications::default();
    let mk = |k: EventKind| Event::new(k, Origin::Daemon, host(), T0);
    assert!(!policy_wants(&c, &mk(EventKind::Bell)));
    assert!(policy_wants(&c, &mk(EventKind::OscNotify)));
    assert!(policy_wants(&c, &mk(EventKind::Silence)));
    let mut cf = mk(EventKind::CommandFinished);
    cf.data.insert("duration_ms".into(), 9_999.into());
    assert!(!policy_wants(&c, &cf));
    cf.data.insert("duration_ms".into(), 10_000.into());
    assert!(policy_wants(&c, &cf));
    let no_osc = Notifications {
        osc: false,
        ..c.clone()
    };
    assert!(!policy_wants(&no_osc, &mk(EventKind::OscNotify)));
}

// ------------------------------------------------------- default rules

#[test]
fn default_rules_reach_the_desktop_like_phase3() {
    let mut r = desktop_rig(true, None, Notifications::default());
    r.pane(1, |_| {});
    r.pane(2, |p| p.parked = true);
    r.engine.signal(PaneId(1), PaneSignal::Bell, t(T0));
    r.engine.signal(
        PaneId(1),
        PaneSignal::Exited {
            code: Some(0),
            signal: None,
        },
        t(T0),
    );
    r.engine.signal(
        PaneId(2),
        PaneSignal::Exited {
            code: Some(0),
            signal: None,
        },
        t(T0),
    );
    r.deliver(T0 + 1);
    let titles: Vec<String> = r
        .sent
        .lock()
        .unwrap()
        .iter()
        .filter_map(|m| match m {
            EventsMsg::Desktop { delivery, .. } => Some(delivery.title.clone()),
            EventsMsg::Notice { .. } => None,
        })
        .collect();
    // Bell and the parked pane's exit; an unparked pane's exit has no
    // built-in rule.
    assert_eq!(titles, vec!["Bell", "Parked task ended"]);
}

// ----------------------------------------------------------- hot reload

#[test]
fn hot_reload_keeps_the_previous_rules_when_any_entry_is_invalid() {
    let mut r = rig(ALL_TO_TEST);
    r.pane(1, |_| {});
    let bad = notify(&format!(
        "{ALL_TO_TEST}\n[[notify.rule]]\nname = \"typo\"\nevents = [\"bell\"]\nchannels = [\"t\"]\nwhen.all = [{{ sesion_focused = false }}]\n"
    ));
    let (set, d) = load_rules(&bad);
    assert!(set.rejected() > 0);
    let out = r
        .engine
        .reload(set, d, LongCommand(Duration::from_secs(10)), false);
    assert!(!out.applied);
    assert!(!out.diagnostics.is_empty());
    assert!(r.engine.rules().rules().iter().any(|x| x.name() == "all"));
    r.engine.signal(PaneId(1), PaneSignal::Bell, t(T0));
    assert_eq!(r.notices(), vec!["bell"]);
    assert!(r.log_text().contains("previous rules stay"));
    // A valid change replaces the set.
    let ok = notify("[notify]\ndefault_rules = false\n");
    let (set, d) = load_rules(&ok);
    assert!(
        r.engine
            .reload(set, d, LongCommand(Duration::from_secs(10)), false)
            .applied
    );
    assert!(r.engine.rules().rules().is_empty());
}

#[test]
fn events_reload_reports_without_blocking() {
    let dir = TempDir::new("reload");
    let (ev, _) = start(&dir, ALL_TO_TEST, None);
    let out = ev.reload(
        &notify("[notify]\n[[notify.rule]]\nname = \"x\"\nevents = [\"nope.nope\"]\nchannels = [\"desktop\"]\n"),
        &Notifications::default(),
    );
    assert!(!out.applied && out.rejected == 1);
    let out = ev.reload(&notify("[notify]\n"), &Notifications::default());
    assert!(out.applied);
    assert!(ev.sync(Duration::from_secs(10)));
    ev.shutdown();
}

// ------------------------------------------------------------ the gate

#[test]
fn event_rate_into_the_bus_is_bounded() {
    let dir = TempDir::new("gate");
    let n = notify("[notify]\ndefault_rules = false\n");
    let (rules, _) = load_rules(&n);
    let work = Work::new(Outbox::open(&dir.0.join("o")).unwrap());
    let sent: Sent = Arc::default();
    let s2 = sent.clone();
    let mut e = Engine::new(
        host(),
        rules,
        LongCommand(Duration::from_secs(10)),
        100,
        Arc::new(Mutex::new(EventLog::open(&dir.0.join("l"), false))),
        work,
        Outputs {
            to_actor: Arc::new(move |m| s2.lock().unwrap().push(m)),
            plugins: Arc::new(RwLock::new(None)),
        },
        FactStore::new(),
    );
    for _ in 0..250 {
        e.raise(
            Event::new(EventKind::Bell, Origin::Daemon, host(), T0),
            t(T0),
        );
    }
    assert_eq!(sent.lock().unwrap().len(), 100);
    assert_eq!(e.dropped(), 150);
    // One second later another second's worth is allowed.
    for _ in 0..150 {
        e.raise(
            Event::new(EventKind::Bell, Origin::Daemon, host(), T0),
            t(T0 + 1000),
        );
    }
    assert_eq!(sent.lock().unwrap().len(), 200);
    let log = std::fs::read_to_string(dir.0.join("l")).unwrap();
    assert_eq!(
        log.matches("event_rate").count(),
        2,
        "one note per run of drops"
    );
}

// ---------------------------------------------------------- quiet events

/// A plugin port that keeps the type of every event it is handed.
#[derive(Default)]
struct Heard(Mutex<Vec<String>>);

impl crate::msg::PluginsPort for Heard {
    fn hook(&self, _: crate::msg::HookCall, _: crate::msg::HookReplyTx) {}
    fn channel(&self, _: crate::msg::ChannelMsg) {}
    fn bus_events(&self, e: &[Event]) {
        self.0
            .lock()
            .unwrap()
            .extend(e.iter().map(|x| x.kind.as_type()));
    }
}

fn quiet_prompt(after: Option<u64>) -> QuietEvent {
    QuietEvent {
        what: Quiet::Prompt { after },
        dropped: 0,
    }
}

fn quiet_started(record: u64, command: Option<&str>) -> QuietEvent {
    QuietEvent {
        what: Quiet::Started {
            record,
            command: command.map(str::to_string),
            started_ms: T0,
        },
        dropped: 0,
    }
}

fn quiet_ended(record: u64, exit_code: Option<i32>, command: Option<&str>) -> QuietEvent {
    QuietEvent {
        what: Quiet::Ended {
            record,
            end: CommandState::Finished,
            exit_code,
            duration_ms: 1500,
            alt_screen: false,
            command: command.map(str::to_string),
        },
        dropped: 0,
    }
}

const QUIET_TYPES: [&str; 3] = [
    "shell.command_started",
    "shell.command_ended",
    "shell.prompt",
];

/// The three quiet events of one command, in the order a pane raises
/// them.
fn one_command(r: &mut Rig, pane: u64, at: u64) {
    r.engine.quiet(
        PaneId(pane),
        &quiet_started(41, Some("make release")),
        t(at),
    );
    r.engine.quiet(
        PaneId(pane),
        &quiet_ended(41, Some(0), Some("make release")),
        t(at + 1500),
    );
    r.engine
        .quiet(PaneId(pane), &quiet_prompt(Some(41)), t(at + 1501));
}

#[test]
fn a_quiet_event_reaches_the_tail_and_the_plugins_and_nothing_else() {
    // The rule names every type and sends it to a channel; the log is on.
    let mut r = rig(ALL_TO_TEST);
    let heard = Arc::new(Heard::default());
    *r.plugins.write().unwrap() = Some(heard.clone());
    r.pane(1, |_| {});
    one_command(&mut r, 1, T0);

    assert_eq!(r.notices(), QUIET_TYPES);
    assert_eq!(*heard.0.lock().unwrap(), QUIET_TYPES);
    // No rule saw them: nothing is queued, nothing was delivered.
    assert!(
        r.work
            .lock()
            .take_due(t(T0 + 60_000), usize::MAX)
            .is_empty()
    );
    assert!(r.deliver(T0 + 60_000).is_empty());
    assert!(r.received("t").is_empty());
    // Not in the event log either.
    assert!(!r.log_text().contains("shell."), "{}", r.log_text());

    // The same rule set does take an ordinary event: the rig works.
    r.engine.signal(PaneId(1), PaneSignal::Bell, t(T0 + 70_000));
    r.deliver(T0 + 70_001);
    assert_eq!(r.types("t"), ["bell"]);
}

#[test]
fn a_quiet_event_of_an_unknown_pane_raises_nothing() {
    let mut r = rig(ALL_TO_TEST);
    let heard = Arc::new(Heard::default());
    *r.plugins.write().unwrap() = Some(heard.clone());
    one_command(&mut r, 99, T0);
    assert!(r.notices().is_empty());
    assert!(heard.0.lock().unwrap().is_empty());
}

#[test]
fn a_quiet_event_is_not_held_by_the_rate_of_the_bus() {
    // The bus admits a burst and then drops; a pane's records have their
    // own rate, so every quiet event handed over is sent.
    let mut r = rig(ALL_TO_TEST);
    r.pane(1, |_| {});
    for i in 0..5000 {
        r.engine.quiet(PaneId(1), &quiet_prompt(Some(i)), t(T0));
    }
    assert_eq!(r.notices().len(), 5000);
}

fn quiet_json(r: &Rig) -> Vec<Event> {
    r.sent
        .lock()
        .unwrap()
        .iter()
        .filter_map(|m| match m {
            EventsMsg::Notice { json, .. } => {
                Some(Event::from_json(json, &EventLimits::default()).expect("valid event JSON"))
            }
            EventsMsg::Desktop { .. } => None,
        })
        .collect()
}

#[test]
fn the_data_of_the_three_quiet_events() {
    let mut r = rig(ALL_TO_TEST);
    r.pane(1, |_| {});
    let long = "x".repeat(4096);
    r.engine.quiet(PaneId(1), &quiet_prompt(None), t(T0));
    r.engine.quiet(PaneId(1), &quiet_prompt(Some(40)), t(T0));
    r.engine
        .quiet(PaneId(1), &quiet_started(41, Some(&long)), t(T0));
    r.engine.quiet(PaneId(1), &quiet_started(42, None), t(T0));
    r.engine.quiet(
        PaneId(1),
        &quiet_ended(42, Some(-7), Some("make \u{1b}[2Jrelease")),
        t(T0),
    );
    let mut gone = quiet_ended(43, None, None);
    if let Quiet::Ended {
        end, alt_screen, ..
    } = &mut gone.what
    {
        *end = CommandState::PaneExited;
        *alt_screen = true;
    }
    gone.dropped = 12;
    r.engine.quiet(PaneId(1), &gone, t(T0 + 9));
    let mut over = quiet_ended(44, None, None);
    if let Quiet::Ended { end, .. } = &mut over.what {
        *end = CommandState::Superseded;
    }
    r.engine.quiet(PaneId(1), &over, t(T0 + 9));

    let ev = quiet_json(&r);
    assert_eq!(ev.len(), 7);

    // shell.prompt: the record before it, or null.
    assert_eq!(ev[0].kind, EventKind::ShellPrompt);
    assert!(ev[0].data["after"].is_null());
    assert!(!ev[0].data.contains_key("dropped"));
    assert_eq!(ev[1].data["after"], 40);
    // The envelope names the pane as every pane event does.
    assert_eq!(ev[1].session.as_ref().unwrap().name, "deploy");
    assert_eq!(ev[1].pane.as_ref().unwrap().id, 1);
    assert_eq!(ev[1].time_ms, T0);

    // shell.command_started: the command cut to 1024 bytes, or absent.
    assert_eq!(ev[2].kind, EventKind::ShellCommandStarted);
    assert_eq!(ev[2].data["record"], 41);
    assert_eq!(ev[2].data["started_ms"], T0);
    // The engine cuts the command to `COMMAND_MAX` (1024) bytes; the JSON
    // form of every event then cuts a text a program controls to 256
    // bytes, as it does for `command.finished`.
    let (_, data) = super::raise::quiet(&quiet_started(41, Some(&long)));
    assert_eq!(data["command"].as_str().unwrap().len(), 1024);
    assert_eq!(ev[2].data["command"].as_str().unwrap().len(), 256);
    assert!(ev[2].untrusted.contains(&"data.command".to_string()));
    assert_eq!(ev[3].data["record"], 42);
    assert!(!ev[3].data.contains_key("command"));

    // shell.command_ended.
    assert_eq!(ev[4].kind, EventKind::ShellCommandEnded);
    assert_eq!(ev[4].data["record"], 42);
    assert_eq!(ev[4].data["end"], "finished");
    assert_eq!(ev[4].data["exit_code"], -7);
    assert_eq!(ev[4].data["duration_ms"], 1500);
    assert_eq!(ev[4].data["alt_screen"], false);
    assert!(
        !ev[4].data["command"].as_str().unwrap().contains('\u{1b}'),
        "{:?}",
        ev[4].data["command"]
    );
    assert!(ev[4].untrusted.contains(&"data.command".to_string()));
    assert_eq!(ev[5].data["end"], "pane_exited");
    assert!(ev[5].data["exit_code"].is_null());
    assert_eq!(ev[5].data["alt_screen"], true);
    assert_eq!(ev[5].data["dropped"], 12);
    assert!(!ev[5].data.contains_key("command"));
    assert_eq!(ev[6].data["end"], "superseded");
}

#[test]
fn command_finished_is_what_it_was_with_quiet_events_around_it() {
    // One long command with its marks, once alone and once with the quiet
    // events of the same command: the same single `command.finished`.
    let run = |with_quiet: bool| {
        let mut r = rig(ALL_TO_TEST);
        r.pane(1, |_| {});
        if with_quiet {
            r.engine
                .quiet(PaneId(1), &quiet_started(41, Some("make release")), t(T0));
        }
        r.engine
            .signal(PaneId(1), mark(PromptKind::OutputStart, None), t(T0));
        r.engine.signal(
            PaneId(1),
            mark(PromptKind::CommandEnd, Some(2)),
            t(T0 + 20_000),
        );
        if with_quiet {
            r.engine.quiet(
                PaneId(1),
                &quiet_ended(41, Some(2), Some("make release")),
                t(T0 + 20_000),
            );
            r.engine
                .quiet(PaneId(1), &quiet_prompt(Some(41)), t(T0 + 20_001));
        }
        r.deliver(T0 + 20_002);
        let got = r.received("t");
        assert_eq!(got.len(), 1, "{:?}", r.types("t"));
        assert_eq!(got[0].kind, EventKind::CommandFinished);
        let finished = r
            .notices()
            .iter()
            .filter(|k| *k == "command.finished")
            .count();
        assert_eq!(finished, 1);
        (got[0].data.clone(), got[0].untrusted.clone())
    };
    assert_eq!(run(false), run(true));
}

#[test]
fn a_tail_gets_a_quiet_type_only_when_it_names_it() {
    let star = TailFilter::new(&["*".into()]).unwrap();
    let none = TailFilter::new(&[]).unwrap();
    let shell = TailFilter::new(&["shell.*".into()]).unwrap();
    let one = TailFilter::new(&["shell.command_ended".into()]).unwrap();
    let other = TailFilter::new(&["command.*".into(), "bell".into()]).unwrap();
    let both = TailFilter::new(&["*".into(), "shell.prompt".into()]).unwrap();
    for ty in QUIET_TYPES {
        assert!(!star.matches(ty), "{ty}");
        assert!(!none.matches(ty), "{ty}");
        assert!(shell.matches(ty), "{ty}");
        assert!(!other.matches(ty), "{ty}");
        assert_eq!(one.matches(ty), ty == "shell.command_ended", "{ty}");
        assert_eq!(both.matches(ty), ty == "shell.prompt", "{ty}");
    }
    // What `*` took before, it takes now.
    for ty in [
        "command.finished",
        "bell",
        "plugin:io.example.agents/waiting",
    ] {
        assert!(star.matches(ty), "{ty}");
        assert!(both.matches(ty), "{ty}");
        assert!(!shell.matches(ty), "{ty}");
    }
}

#[test]
fn the_plugin_bus_and_the_event_types_agree_on_what_is_quiet() {
    use crabitty_plugin_api::bus;
    assert_eq!(bus::QUIET_PREFIX, EventKind::QUIET_PREFIX);
    for k in EventKind::QUIET {
        let ty = k.as_type();
        assert!(k.is_quiet());
        assert!(EventKind::is_quiet_type(&ty), "{ty}");
        assert!(bus::quiet(&ty), "{ty}");
    }
    for ty in ["command.finished", "bell", "pane.exited", "shellfish"] {
        assert!(!EventKind::is_quiet_type(ty), "{ty}");
        assert!(!bus::quiet(ty), "{ty}");
    }
}

// ---------------------------------------------------------- events tail

#[test]
fn tail_filters_and_lines() {
    let f = TailFilter::new(&[
        "command.*".into(),
        "bell".into(),
        "plugin:io.example.agents/*".into(),
    ])
    .unwrap();
    assert!(f.matches("command.finished"));
    assert!(f.matches("bell"));
    assert!(f.matches("plugin:io.example.agents/waiting"));
    assert!(!f.matches("plugin:io.other.x/y"));
    assert!(!f.matches("silence"));
    assert!(TailFilter::new(&["*".into()]).unwrap().matches("anything"));
    assert!(TailFilter::new(&[]).unwrap().is_empty());
    for bad in ["nope", "comm*and", "a*.*", "x".repeat(300).as_str()] {
        assert!(TailFilter::new(&[bad.to_string()]).is_err(), "{bad}");
    }
    assert!(TailFilter::new(&vec!["bell".to_string(); 65]).is_err());

    let mut e = pane_event(
        &host(),
        &PaneInfo {
            pane: PaneId(3),
            session: SessionId(1),
            session_name: "s".into(),
            tab: None,
            title: "x".into(),
            cwd: None,
            parked: false,
            monitor_activity: false,
            monitor_silence_s: 0,
        },
        EventKind::OscNotify,
        serde_json::Map::new(),
        T0,
    );
    e.data.insert("title".into(), "a\u{1b}[2Jb".into());
    e.data.insert("body".into(), "c".into());
    let line = tail_line(&e.to_json()).unwrap();
    assert!(line.contains("osc.notify s/3 @box"), "{line}");
    assert!(!line.contains('\u{1b}'));
    assert!(tail_line("{}").is_none());
}

#[test]
fn host_ref_from_key_or_persisted_id() {
    let dir = TempDir::new("host");
    let h = host_ref(&dir.0, Some([0xab; 16]), "lbl", &["prod".into()]).unwrap();
    assert_eq!(h.id, "abababababababab");
    assert_eq!(h.label, "lbl");
    let a = host_ref(&dir.0, None, "", &[]).unwrap();
    let b = host_ref(&dir.0, None, "", &[]).unwrap();
    assert_eq!(a.id, b.id, "persisted");
    assert_eq!(a.id.len(), 16);
    assert!(!a.label.is_empty());
}

/// The host id file is read without following a link and only when it is
/// ours and private; otherwise a fresh id replaces it (the link itself,
/// never its target) (I2c review item).
#[cfg(unix)]
#[test]
fn the_host_id_never_follows_a_link_or_trusts_a_loose_file() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = TempDir::new("hostlink");
    let target = dir.0.join("elsewhere");
    std::fs::write(&target, "0123456789abcdef").unwrap();
    std::os::unix::fs::symlink(&target, dir.0.join("host-id")).unwrap();
    let a = host_ref(&dir.0, None, "", &[]).unwrap();
    assert_ne!(a.id, "0123456789abcdef", "an id read through a link");
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "0123456789abcdef"
    );
    let m = std::fs::symlink_metadata(dir.0.join("host-id")).unwrap();
    assert!(m.is_file(), "the link was replaced by a private file");
    assert_eq!(m.permissions().mode() & 0o777, 0o600);
    // A world-readable id is not trusted either.
    std::fs::set_permissions(
        dir.0.join("host-id"),
        std::fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    let b = host_ref(&dir.0, None, "", &[]).unwrap();
    assert_ne!(a.id, b.id);
    let c = host_ref(&dir.0, None, "", &[]).unwrap();
    assert_eq!(b.id, c.id);
}

/// Broken, this shows a session that was brought into another one reported
/// as one that exited, or a person notified by the built-in rules about a
/// move in which no program ended.
#[test]
fn a_merged_session_says_so_and_the_built_in_rules_stay_silent() {
    let h = host();
    let s = SessionRef {
        id: 7,
        name: "work".into(),
    };
    let e = session_exited(&h, &s, SessionExitReason::Merged, T0);
    assert_eq!(e.data["reason"], "merged");
    // The built-in rules only (`default_rules` is on when nothing is said).
    let (rules, diags) = crabitty_notify::RuleSet::load(&toml::Table::new());
    assert!(diags.is_empty(), "{diags:?}");
    let got = rules.evaluate(
        &e,
        &crabitty_notify::Facts::default(),
        t(T0),
        &mut crabitty_notify::Cooldowns::default(),
    );
    assert!(got.is_empty(), "{got:?}");
}
