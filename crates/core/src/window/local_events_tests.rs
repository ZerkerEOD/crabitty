//! Local panes' events (remote-sessions spec 12.2, 12.3, 21; WP-GUIN):
//! a local pane raises its events through the window's bus; the Phase 3
//! notifications, now the built-in default rules, show exactly as before
//! with a bus installed (one test per trigger); session panes raise
//! nothing; rule-made desktop deliveries go through the Phase 3 policy and
//! limiter; GUI plugins' `events2.emit` becomes a plugin event.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_config::Config;
use crabitty_pty::{ExitStatus, WinSize};
use crabitty_render::{Renderer, SurfaceSize};
use crabitty_text::{FontConfig, FontSystem, Hinting, Scale};
use crabitty_vt_core::Terminal;
use crabitty_vt_core::config::EngineRole;

use super::TerminalWindow;
use crate::layout::{PaneId, WindowId};
use crate::notify::{DesktopNotification, LocalEvents, RuleDesktop, Trigger};
use crate::session::{LocalEvent, LocalEventKind, LocalEventSink, Presence};
use crate::{Host, InputEvent, Pane, PaneEvent, PaneInput, PaneSource, Waker};

struct NoWake;

impl Waker for NoWake {
    fn wake(&self) {}
}

struct Silent;

impl PaneSource for Silent {
    fn write(&self, _: Vec<u8>) {}
    fn resize(&self, _: WinSize) {}
    fn terminate(&self) {}
    fn engine_role(&self) -> EngineRole {
        EngineRole::Owner
    }
}

/// Records the notifications the window shows.
#[derive(Default)]
struct Shown(Vec<DesktopNotification>);

impl Host for Shown {
    fn request_redraw(&mut self) {}
    fn schedule_wake(&mut self, _: Instant) {}
    fn set_title(&mut self, _: &str) {}
    fn bell(&mut self) {}
    fn set_clipboard(&mut self, _: crate::ClipboardKind, _: String) {}
    fn read_clipboard(&mut self, _: crate::ClipboardKind, _: crate::ClipboardToken) {}
    fn ask_clipboard_read(&mut self, _: crate::PromptId) {}
    fn set_pointer(&mut self, _: crate::PointerShape) {}
    fn set_ime_cursor_area(&mut self, _: [u32; 4]) {}
    fn request_surface_size(&mut self, _: u32, _: u32) {}
    fn set_decorations(&mut self, _: bool) {}
    fn close(&mut self, _: Option<ExitStatus>) {}
    fn show_notification(&mut self, n: &DesktopNotification) {
        self.0.push(n.clone());
    }
}

/// A bus that records what it is given and hands out scripted desktop
/// deliveries.
#[derive(Default)]
struct Bus {
    raised: Mutex<Vec<LocalEvent>>,
    presence: Mutex<Vec<(WindowId, Presence)>>,
    configured: Mutex<u32>,
    desktop: Mutex<Vec<RuleDesktop>>,
}

impl Bus {
    fn kinds(&self) -> Vec<LocalEventKind> {
        self.raised
            .lock()
            .unwrap()
            .iter()
            .map(|e| e.kind.clone())
            .collect()
    }
}

impl LocalEventSink for Bus {
    fn raise(&self, e: LocalEvent) {
        self.raised.lock().unwrap().push(e);
    }
    fn presence(&self, p: Presence) {
        self.presence.lock().unwrap().push((WindowId(0), p));
    }
}

impl LocalEvents for Bus {
    fn configure(&self, _: &Config) {
        *self.configured.lock().unwrap() += 1;
    }
    fn window_presence(&self, w: WindowId, p: Presence) {
        self.presence.lock().unwrap().push((w, p));
    }
    fn window_waker(&self, _: WindowId, _: Option<Arc<dyn Waker>>) {}
    fn take_desktop(&self, w: WindowId) -> Vec<RuleDesktop> {
        let mut d = self.desktop.lock().unwrap();
        let (mine, rest) = d.drain(..).partition(|x| x.window == w);
        *d = rest;
        mine
    }
}

struct Harness {
    w: TerminalWindow,
    input: PaneInput,
    host: Shown,
    pane: PaneId,
    now: Instant,
}

impl Harness {
    fn new(config: Config, bus: Option<Arc<Bus>>) -> Self {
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
            width: 800,
            height: 400,
            scale: Scale(1.0),
        };
        let size = crabitty_vt_core::Size::new(80, 24);
        let engine = crate::apply::engine_config(&config, size);
        let (pane, input) =
            Pane::from_source(Terminal::new(engine), Arc::new(Silent), Arc::new(NoWake));
        let renderer = Renderer::new(fonts, crate::apply::render_options(&config), surface);
        let mut w = TerminalWindow::new(config, pane, renderer);
        w.disable_discovery();
        w.set_local_events(bus.map(|b| b as Arc<dyn LocalEvents>));
        let mut host = Shown::default();
        // Unfocused: the Phase 3 `when = "unfocused"` rule lets
        // notifications through.
        w.handle_input(&mut host, InputEvent::Focus(false));
        let pane = w.focused_pane();
        Self {
            w,
            input,
            host,
            pane,
            now: Instant::now(),
        }
    }

    fn output(&mut self, bytes: &[u8]) {
        self.input.feed(bytes);
        self.w.on_wake(&mut self.host, self.now);
    }

    fn later(&mut self, d: Duration) {
        self.now += d;
    }

    fn shown(&self) -> Vec<(String, String)> {
        self.host
            .0
            .iter()
            .map(|n| (n.title.clone(), n.body.clone()))
            .collect()
    }
}

fn config() -> Config {
    let mut c = Config::default();
    c.window.padding = 0;
    c
}

/// Runs `script` on a window without a bus and on one with a recording
/// bus; the notifications shown must be identical (spec 21: "nothing
/// changes for a user who never writes a rule").
fn same_with_and_without_a_bus(
    config: Config,
    script: impl Fn(&mut Harness),
) -> (Vec<(String, String)>, Arc<Bus>) {
    let mut plain = Harness::new(config.clone(), None);
    script(&mut plain);
    let bus = Arc::new(Bus::default());
    let mut with = Harness::new(config, Some(bus.clone()));
    script(&mut with);
    assert_eq!(plain.shown(), with.shown(), "the bus changed what is shown");
    (with.shown(), bus)
}

#[test]
fn builtin_rule_program_notification_unchanged() {
    let (shown, bus) = same_with_and_without_a_bus(config(), |h| {
        h.output(b"\x1b]2;builder\x07\x1b]777;notify;Build;done\x07");
        h.output(b"\x1b]9;plain\x07");
    });
    assert_eq!(
        shown,
        vec![
            ("Build".into(), "done\nin builder".into()),
            ("builder".into(), "plain\nin builder".into())
        ]
    );
    let osc: Vec<_> = bus
        .kinds()
        .into_iter()
        .filter(|k| matches!(k, LocalEventKind::OscNotify { .. }))
        .collect();
    assert_eq!(
        osc,
        vec![
            LocalEventKind::OscNotify {
                title: "Build".into(),
                body: "done".into()
            },
            LocalEventKind::OscNotify {
                title: String::new(),
                body: "plain".into()
            }
        ]
    );
}

#[test]
fn builtin_rule_bell_unchanged() {
    // Bell notifications are off by default: none shown, the event is
    // raised all the same (rules may use it).
    let (shown, bus) = same_with_and_without_a_bus(config(), |h| h.output(b"\x07"));
    assert!(shown.is_empty());
    assert_eq!(bus.kinds(), vec![LocalEventKind::Bell]);
    let mut c = config();
    c.notifications.bell = true;
    let (shown, bus) = same_with_and_without_a_bus(c, |h| {
        h.output(b"\x1b]2;htop\x07\x07");
        // Identical bells within 5 s coalesce (Phase 3 limiter).
        h.later(Duration::from_secs(1));
        h.output(b"\x07");
    });
    assert_eq!(shown, vec![("Bell".into(), "in htop".into())]);
    assert_eq!(
        bus.kinds(),
        vec![LocalEventKind::Bell, LocalEventKind::Bell]
    );
}

#[test]
fn builtin_rule_command_finished_unchanged() {
    let script = |h: &mut Harness| {
        h.output(b"\x1b]2;make\x07\x1b]133;A\x07\x1b]133;B\x07make\x1b]133;C\x07");
        h.later(Duration::from_secs(83));
        h.output(b"\x1b]133;D;2\x07");
        // A short one: no notification (Phase 3's threshold), an event all
        // the same (the bus applies `notify.long_command`).
        h.output(b"\x1b]133;C\x07");
        h.later(Duration::from_secs(1));
        h.output(b"\x1b]133;D;0\x07");
    };
    let (shown, bus) = same_with_and_without_a_bus(config(), script);
    assert_eq!(
        shown,
        vec![(
            "Command failed (exit 2)".into(),
            "Took 1m 23s\nin make".into()
        )]
    );
    let finished: Vec<_> = bus
        .kinds()
        .into_iter()
        .filter_map(|k| match k {
            LocalEventKind::CommandFinished {
                exit_code,
                duration_ms,
                ..
            } => Some((exit_code, duration_ms)),
            _ => None,
        })
        .collect();
    assert_eq!(finished, vec![(Some(2), 83_000), (Some(0), 1_000)]);
}

#[test]
fn builtin_rule_parked_pane_exit_is_the_parking_notice() {
    // The parked pane's exit notice is the background-tasks feature's
    // own (`parking.notify`), shown inline whatever `default_rules` says;
    // the other built-in rules follow `default_rules`.
    use crate::notify::{BUILTIN_DESKTOP_RULES, shown_inline};
    for (_, ty) in BUILTIN_DESKTOP_RULES {
        let parked = ty == "pane.exited";
        assert!(shown_inline(ty, parked, true), "{ty}");
        assert_eq!(shown_inline(ty, parked, false), parked, "{ty}");
    }
    assert!(!shown_inline("pane.exited", false, true));
    assert!(!shown_inline("output.matched", false, true));
    assert!(!shown_inline("activity", false, true));
}

#[test]
fn pane_exit_raises_pane_exited() {
    let bus = Arc::new(Bus::default());
    let mut h = Harness::new(config(), Some(bus.clone()));
    h.input.post(PaneEvent::Exited(Some(ExitStatus {
        code: Some(3),
        signal: None,
    })));
    h.w.on_wake(&mut h.host, h.now);
    let e = bus.raised.lock().unwrap().last().cloned().expect("raised");
    assert_eq!(
        e.kind,
        LocalEventKind::PaneExited {
            exit_code: Some(3),
            signal: None
        }
    );
    assert_eq!(e.pane, h.pane);
    assert!(!e.parked);
    assert!(e.tab.is_some());
}

#[test]
fn events_carry_the_pane_facts_and_presence_is_reported() {
    let bus = Arc::new(Bus::default());
    let mut h = Harness::new(config(), Some(bus.clone()));
    h.output(b"\x1b]2;my\x1b[31mtitle\x07\x1b]7;file:///srv/app\x1b\\");
    h.output(b"\x07");
    let e = bus.raised.lock().unwrap().last().cloned().expect("raised");
    assert_eq!(e.kind, LocalEventKind::Bell);
    assert_eq!(e.window, h.w.id());
    assert_eq!(e.cwd.as_deref(), Some("/srv/app"));
    assert!(!e.pane_title.contains('\x1b'));
    assert_eq!(*bus.configured.lock().unwrap(), 1);
    let p = bus
        .presence
        .lock()
        .unwrap()
        .last()
        .cloned()
        .expect("presence");
    assert_eq!(p.0, h.w.id());
    assert!(!p.1.focused);
    assert_eq!(p.1.visible_panes, vec![h.pane]);
    // Unchanged presence is not sent again.
    let n = bus.presence.lock().unwrap().len();
    h.output(b"x");
    assert_eq!(bus.presence.lock().unwrap().len(), n);
}

#[test]
fn without_default_rules_only_rules_show_desktop_notifications() {
    let mut c = config();
    c.notify.default_rules = false;
    c.notifications.bell = true;
    let bus = Arc::new(Bus::default());
    let mut h = Harness::new(c, Some(bus.clone()));
    h.output(b"\x1b]2;tab\x07\x1b]777;notify;T;B\x07\x07");
    assert!(h.host.0.is_empty(), "no inline Phase 3 notifications");
    assert_eq!(bus.kinds().len(), 2, "the events are raised");
    // A rule's desktop delivery: shown through the Phase 3 policy.
    bus.desktop.lock().unwrap().push(RuleDesktop {
        window: h.w.id(),
        pane: h.pane,
        trigger: Trigger::Program {
            title: "Rule".into(),
            body: "matched".into(),
            urgency: None,
        },
    });
    h.output(b"");
    h.w.on_wake(&mut h.host, h.now);
    assert_eq!(h.shown(), vec![("Rule".into(), "matched\nin tab".into())]);
    // And through the process's limiter: a flood of rule deliveries cannot
    // outrun the Phase 3 limits (burst 3 per pane).
    for i in 0..20 {
        bus.desktop.lock().unwrap().push(RuleDesktop {
            window: h.w.id(),
            pane: h.pane,
            trigger: Trigger::Background {
                title: format!("n{i}"),
                body: "x".into(),
            },
        });
    }
    h.w.on_wake(&mut h.host, h.now);
    assert_eq!(h.host.0.len(), 3);
    // Another window's deliveries stay for it.
    bus.desktop.lock().unwrap().push(RuleDesktop {
        window: WindowId(u64::MAX),
        pane: h.pane,
        trigger: Trigger::Bell,
    });
    h.w.on_wake(&mut h.host, h.now);
    assert_eq!(bus.desktop.lock().unwrap().len(), 1);
}

#[test]
fn session_panes_raise_nothing_locally() {
    use crate::session::{
        ChannelId, ClientAnswer, ConnectionState, IntentId, Role, SessionInfoView, SessionLink,
        SessionUpdate, ViewMode,
    };
    struct Link;
    impl SessionLink for Link {
        fn info(&self) -> SessionInfoView {
            SessionInfoView {
                name: "s".into(),
                host: "h".into(),
                alias: None,
                role: Role::ReadWrite,
                view: ViewMode::Follow,
                state: ConnectionState::Connected { screen_mode: false },
                tmux: false,
            }
        }
        fn send_intent(&self, _: crabitty_session_proto::intent::Intent) -> IntentId {
            IntentId(1)
        }
        fn take_updates(&self) -> Vec<SessionUpdate> {
            Vec::new()
        }
        fn report_area(&self, _: u16, _: u16, _: (u16, u16)) {}
        fn presence(&self, _: Presence) {}
        fn answer(&self, _: ClientAnswer) {}
        fn set_view(&self, _: ViewMode) {}
        fn open_channel(&self, _: &str, _: &str) -> Result<ChannelId, String> {
            Err(String::new())
        }
        fn channel_send(&self, _: ChannelId, _: Vec<u8>) {}
        fn detach(&self) {}
    }
    let bus = Arc::new(Bus::default());
    let mut h = Harness::new(config(), Some(bus.clone()));
    h.w.attach_session(&mut h.host, Box::new(Link));
    // The placeholder pane of the session window: its output raises
    // nothing (the daemon raises its events, spec 12.3).
    h.output(b"\x07\x1b]777;notify;T;B\x07\x1b]133;C\x07");
    h.later(Duration::from_secs(60));
    h.output(b"\x1b]133;D;0\x07");
    h.input.post(PaneEvent::Exited(None));
    h.w.on_wake(&mut h.host, h.now);
    assert!(bus.kinds().is_empty(), "{:?}", bus.kinds());
    assert!(h.host.0.is_empty());
}

#[test]
fn profile_monitors_raise_activity_and_silence() {
    let mut c = config();
    let mut p = crabitty_config::model::Profile::default();
    p.monitor.activity = true;
    p.monitor.silence = 30;
    c.profile.insert("mon".into(), p);
    let bus = Arc::new(Bus::default());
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
    .unwrap();
    let engine = crate::apply::engine_config(&c, crabitty_vt_core::Size::new(80, 24));
    let (mut pane, mut input) =
        Pane::from_source(Terminal::new(engine), Arc::new(Silent), Arc::new(NoWake));
    let mut launch = pane.launch().clone();
    launch.profile = Some("mon".into());
    pane.set_launch(launch);
    let renderer = Renderer::new(
        fonts,
        crate::apply::render_options(&c),
        SurfaceSize {
            width: 800,
            height: 400,
            scale: Scale(1.0),
        },
    );
    let mut w = TerminalWindow::new(c, pane, renderer);
    w.disable_discovery();
    w.set_local_events(Some(bus.clone() as Arc<dyn LocalEvents>));
    let mut host = Shown::default();
    let t0 = Instant::now();
    w.on_wake(&mut host, t0);
    // Output after 12 s of quiet: activity.
    input.feed(b"x");
    w.on_wake(&mut host, t0 + Duration::from_secs(12));
    // Rendering would clear the dirty flag; here the engine does.
    w.panes.values().for_each(|s| {
        s.pane.take_dirty();
    });
    // 30 s without output: silence, once.
    w.on_wake(&mut host, t0 + Duration::from_secs(43));
    w.on_wake(&mut host, t0 + Duration::from_secs(80));
    let kinds = bus.kinds();
    assert_eq!(
        kinds,
        vec![
            LocalEventKind::Activity { quiet_ms: 12_000 },
            LocalEventKind::Silence { seconds: 30 }
        ]
    );
}

#[test]
fn plugin_emit_becomes_a_local_plugin_event() {
    use crate::action::ActionError;
    use crate::plugins::{
        BridgeError, BridgeStart, Contributions, CoreEvent, Invocation, PluginBridge,
        PluginRequest, RemoteRequest, UiEvent,
    };
    struct Emitter(Mutex<Vec<RemoteRequest>>);
    impl PluginBridge for Emitter {
        fn start(&mut self, _: BridgeStart) -> Result<(), BridgeError> {
            Ok(())
        }
        fn contributions(&self) -> Arc<Contributions> {
            Arc::new(Contributions::default())
        }
        fn run_action(
            &mut self,
            _: &crabitty_config::ActionRef,
            _: Invocation,
        ) -> Result<(), ActionError> {
            Ok(())
        }
        fn ui_event(&mut self, _: &str, _: UiEvent) {}
        fn core_event(&mut self, _: CoreEvent) {}
        fn set_enabled(&mut self, _: &str, _: bool) {}
        fn take_requests(&mut self) -> Vec<PluginRequest> {
            Vec::new()
        }
        fn shutdown(&mut self) {}
        fn take_remote_requests(&mut self) -> Vec<RemoteRequest> {
            std::mem::take(&mut self.0.lock().unwrap())
        }
    }
    let emit = |ty: &str| RemoteRequest::Emit {
        plugin: "dev.example.watch".into(),
        id: "01JD3K7Q8W2N5X0V6B9C4M1R7T".into(),
        event_type: ty.into(),
        data_json: r#"{"k":"v"}"#.into(),
        time_ms: 1,
    };
    let bus = Arc::new(Bus::default());
    let mut h = Harness::new(config(), Some(bus.clone()));
    h.w.process_state()
        .set_plugin_bridge(Box::new(Emitter(Mutex::new(vec![
            emit("plugin:dev.example.watch/done"),
            // Another plugin's namespace: refused.
            emit("plugin:dev.example.other/done"),
        ]))));
    h.w.on_wake(&mut h.host, h.now);
    assert_eq!(
        bus.kinds(),
        vec![LocalEventKind::Plugin {
            plugin: "dev.example.watch".into(),
            name: "done".into(),
            data_json: r#"{"k":"v"}"#.into()
        }]
    );
}

/// A plugin bridge with nothing to say (the plugin registry is live).
struct QuietBridge;

impl crate::plugins::PluginBridge for QuietBridge {
    fn start(&mut self, _: crate::plugins::BridgeStart) -> Result<(), crate::plugins::BridgeError> {
        Ok(())
    }
    fn contributions(&self) -> Arc<crate::plugins::Contributions> {
        Arc::new(crate::plugins::Contributions::default())
    }
    fn run_action(
        &mut self,
        _: &crabitty_config::ActionRef,
        _: crate::plugins::Invocation,
    ) -> Result<(), crate::action::ActionError> {
        Ok(())
    }
    fn ui_event(&mut self, _: &str, _: crate::plugins::UiEvent) {}
    fn core_event(&mut self, _: crate::plugins::CoreEvent) {}
    fn set_enabled(&mut self, _: &str, _: bool) {}
    fn take_requests(&mut self) -> Vec<crate::plugins::PluginRequest> {
        Vec::new()
    }
    fn shutdown(&mut self) {}
}

fn output_lines(bus: &Bus) -> Vec<String> {
    bus.kinds()
        .into_iter()
        .filter_map(|k| match k {
            LocalEventKind::OutputLine(l) => Some(l),
            _ => None,
        })
        .collect()
}

#[test]
fn triggers_run_with_plugins_enabled_beside_a_plugin_subscriber() {
    use crate::plugins::PaneAccess as _;
    let mut c = crabitty_config::parse_str(
        "[[notify.trigger]]\nname = \"done\"\nregex = 'done'\n",
        crabitty_config::Layer::User,
    )
    .expect("trigger config")
    .config;
    c.window.padding = 0;
    assert!(c.plugins.enabled, "plugins on (the default)");
    let bus = Arc::new(Bus::default());
    let mut h = Harness::new(c, Some(bus.clone()));
    h.w.process_state().set_plugin_bridge(Box::new(QuietBridge));
    h.w.on_wake(&mut h.host, h.now);
    // A plugin subscribes to the pane's lines through the plugin host's
    // registry, after the trigger tap was installed.
    let plugin = Arc::new(crate::plugins::BoundedOutput::new());
    let access = h.w.process_state().plugin_panes();
    assert!(access.subscribe_output(h.pane, Some(plugin.clone())));
    h.output(b"one\r\nbuild done\r\n");
    h.output(b"three\r\n");
    assert_eq!(output_lines(&bus), ["one", "build done", "three"]);
    let (got, lost) = plugin.drain(16);
    assert_eq!(lost, 0);
    let got: Vec<String> = got.into_iter().map(|(_, l)| l).collect();
    assert_eq!(got, ["one", "build done", "three"], "each line once");
    // The plugin unsubscribing leaves the triggers' tap alone, and the
    // reverse.
    assert!(access.subscribe_output(h.pane, None));
    h.output(b"four\r\n");
    assert_eq!(output_lines(&bus).last().map(String::as_str), Some("four"));
    assert!(plugin.drain(16).0.is_empty());
    assert!(access.subscribe_output(h.pane, Some(plugin.clone())));
    h.w.pane().set_trigger_lines(h.pane, None);
    h.input.feed(b"five\r\n");
    assert_eq!(
        plugin
            .drain(16)
            .0
            .into_iter()
            .map(|(_, l)| l)
            .collect::<Vec<_>>(),
        ["five"]
    );
    assert_eq!(output_lines(&bus).last().map(String::as_str), Some("four"));
    h.w.shutdown();
}
