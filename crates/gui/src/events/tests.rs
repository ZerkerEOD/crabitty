//! The GUI's local event bus (remote-sessions spec 12 to 14; WP-GUIN):
//! built-in rules equal the Phase 3 triggers and add nothing for a user
//! without rules; user rules deliver through the outbox to the `test`,
//! `log`, plugin and desktop kinds; untrusted text stays marked and
//! sanitised; rate limits hold for floods; the journal survives a restart
//! and is never shared by two processes; plugin events follow the
//! daemon's rules; transport events reach the rules.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use crabitty_config::Config;
use crabitty_core::layout::{PaneId, TabId, WindowId};
use crabitty_core::notify::{BUILTIN_DESKTOP_RULES, LocalEvents, Trigger};
use crabitty_core::plugins::{NotifyDelivery, NotifyFailure, NotifyKinds};
use crabitty_core::session::{LocalEvent, LocalEventKind, LocalEventSink, Presence};
use crabitty_notify::{
    Cooldowns, Delivery, Event, EventKind, EventLimits, Facts, HostRef, Origin, PaneRef, RuleSet,
    Template,
};

use super::{GuiEvents, Options, store};

const WAIT: Duration = Duration::from_secs(20);

/// A private state directory per test.
fn state_dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "{}-gui-events-{name}-{}",
        crabitty_brand::BINARY_NAME,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn config(notify_toml: &str) -> Config {
    let mut c = Config::default();
    let t: toml::Table = toml::from_str(notify_toml).unwrap();
    let tables = |k: &str| {
        t.get(k)
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_table().cloned()).collect())
            .unwrap_or_default()
    };
    c.notify.rule = crabitty_config::remote::RawTables(tables("rule"));
    c.notify.channel = crabitty_config::remote::RawTables(tables("channel"));
    c.notify.trigger = crabitty_config::remote::RawTables(tables("trigger"));
    c
}

fn bus(state: &Path, c: &Config) -> Arc<GuiEvents> {
    let b = GuiEvents::new(
        Options {
            state: Some(state.to_path_buf()),
            test_channels: true,
            workers: 2,
        },
        None,
    );
    b.configure(c);
    b
}

fn ev(kind: LocalEventKind) -> LocalEvent {
    LocalEvent {
        kind,
        window: WindowId(7),
        tab: Some(TabId(3)),
        pane: PaneId(5),
        tab_title: "tab".into(),
        pane_title: "pane".into(),
        cwd: Some("/srv/app".into()),
        parked: false,
    }
}

/// The `test` channel's lines (JSON envelopes).
fn lines(state: &Path, channel: &str) -> Vec<serde_json::Value> {
    let p = state
        .join("gui-events")
        .join("test-channels")
        .join(format!("{channel}.jsonl"));
    std::fs::read_to_string(p)
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn settle(b: &GuiEvents) {
    assert!(b.sync(WAIT), "bus answered");
    assert!(b.drain(WAIT), "outbox drained");
}

const TEST_CHANNEL: &str = r#"
[[channel]]
name = "t"
kind = "test"
rate_limit = "1000/h"
"#;

fn kinds() -> Vec<LocalEventKind> {
    vec![
        LocalEventKind::OscNotify {
            title: "T".into(),
            body: "B".into(),
        },
        LocalEventKind::Bell,
        LocalEventKind::CommandFinished {
            exit_code: Some(1),
            duration_ms: 60_000,
            command: Some("make".into()),
        },
        LocalEventKind::PaneExited {
            exit_code: Some(0),
            signal: None,
        },
    ]
}

// ------------------------------------------------- built-in default rules

#[test]
fn builtin_rules_are_the_phase3_triggers() {
    // The notify crate's built-in rules and the core's inline table name
    // the same rules for the same event types, deliver to `desktop`, and
    // carry no conditions (every facts combination matches).
    let (set, diags) = RuleSet::load(&toml::Table::new());
    assert!(diags.is_empty());
    let builtin: Vec<_> = set.rules().iter().filter(|r| r.is_builtin()).collect();
    assert_eq!(builtin.len(), BUILTIN_DESKTOP_RULES.len());
    for (name, ty) in BUILTIN_DESKTOP_RULES {
        let full = format!("{}{name}", crabitty_notify::BUILTIN_PREFIX);
        let r = builtin
            .iter()
            .find(|r| r.name() == full)
            .unwrap_or_else(|| panic!("{full}"));
        assert_eq!(r.channels(), ["desktop"]);
        let mut e = Event::new(
            EventKind::parse(ty).unwrap(),
            Origin::Client,
            HostRef::default(),
            1,
        );
        e.pane = Some(PaneRef {
            id: 1,
            title: String::new(),
            cwd: None,
            parked: true,
        });
        for focused in [false, true] {
            let f = Facts {
                session_focused: focused,
                pane_visible: focused,
                client_attached: true,
                app_running: true,
                idle_minutes: Some(0),
            };
            let d = set.evaluate(&e, &f, SystemTime::now(), &mut Cooldowns::default());
            assert!(
                d.iter().any(|d| d.rule == full && d.channel == "desktop"),
                "{ty}"
            );
        }
    }
}

/// One test per Phase 3 trigger: with no rules the bus adds nothing (no
/// second desktop delivery, no other channel), so what a user without
/// rules sees is the window's Phase 3 path alone.
fn nothing_added_for(kind: LocalEventKind, parked: bool) {
    let state = state_dir(&format!("noop-{}", kind_name(&kind)));
    let b = bus(&state, &Config::default());
    let mut e = ev(kind);
    e.parked = parked;
    b.raise(e);
    settle(&b);
    assert!(b.take_desktop(WindowId(7)).is_empty());
    assert!(
        !state.join("gui-events").join("test-channels").exists(),
        "no channel written"
    );
}

fn kind_name(k: &LocalEventKind) -> &'static str {
    match k {
        LocalEventKind::OscNotify { .. } => "osc",
        LocalEventKind::Bell => "bell",
        LocalEventKind::CommandFinished { .. } => "cmd",
        LocalEventKind::PaneExited { .. } => "exit",
        _ => "other",
    }
}

#[test]
fn no_rules_program_notification_adds_nothing() {
    nothing_added_for(kinds()[0].clone(), false);
}

#[test]
fn no_rules_bell_adds_nothing() {
    nothing_added_for(kinds()[1].clone(), false);
}

#[test]
fn no_rules_command_finished_adds_nothing() {
    nothing_added_for(kinds()[2].clone(), false);
}

#[test]
fn no_rules_parked_pane_exit_adds_nothing() {
    nothing_added_for(kinds()[3].clone(), true);
}

#[test]
fn a_user_rule_to_desktop_does_not_repeat_a_builtin_one() {
    // With the default rules on, the window shows these inline; a user
    // rule naming `desktop` for them adds no second toast.
    let state = state_dir("dup");
    let c = config(
        r#"
[[rule]]
name = "all"
events = ["osc.notify", "bell", "command.finished", "pane.exited"]
channels = ["desktop"]
"#,
    );
    let b = bus(&state, &c);
    for k in kinds() {
        b.raise(ev(k));
    }
    settle(&b);
    let d = b.take_desktop(WindowId(7));
    // Only the unparked exit is not a built-in rule's: it is shown.
    assert_eq!(d.len(), 1, "{d:?}");
    assert!(matches!(d[0].trigger, Trigger::Background { .. }));
}

#[test]
fn without_default_rules_desktop_rules_reach_the_window_as_phase3_triggers() {
    let state = state_dir("nodefault");
    let mut c = config(
        r#"
[[rule]]
name = "desk"
events = ["osc.notify", "bell", "command.finished"]
channels = ["desktop"]
"#,
    );
    c.notify.default_rules = false;
    let b = bus(&state, &c);
    for k in kinds().into_iter().take(3) {
        b.raise(ev(k));
    }
    settle(&b);
    let d: Vec<_> = b
        .take_desktop(WindowId(7))
        .into_iter()
        .map(|d| d.trigger)
        .collect();
    // The outbox's workers deliver concurrently: the order is not part of
    // the contract, the set is.
    let want = [
        Trigger::Program {
            title: "T".into(),
            body: "B".into(),
            urgency: None,
        },
        Trigger::Bell,
        Trigger::CommandFinished {
            duration: Duration::from_secs(60),
            exit_code: Some(1),
        },
    ];
    assert_eq!(d.len(), want.len(), "{d:?}");
    assert!(want.iter().all(|w| d.contains(w)), "{d:?}");
}

// ------------------------------------------------------- rules, channels

#[test]
fn events_reach_a_test_channel_untrusted_and_sanitised() {
    let state = state_dir("chan");
    let c = config(&format!(
        "{TEST_CHANNEL}
[[rule]]
name = \"r\"
events = [\"command.finished\", \"osc.notify\", \"pane.exited\"]
channels = [\"t\"]
"
    ));
    let b = bus(&state, &c);
    let mut e = ev(LocalEventKind::OscNotify {
        title: "evil\x1b[31m\u{202E}title".into(),
        body: "x".repeat(10_000),
    });
    e.pane_title = "p\x07ane".into();
    b.raise(e);
    b.raise(ev(kinds()[2].clone()));
    // Below `notify.long_command` (10 s): no event.
    b.raise(ev(LocalEventKind::CommandFinished {
        exit_code: Some(0),
        duration_ms: 9_999,
        command: None,
    }));
    settle(&b);
    let mut l = lines(&state, "t");
    // Delivered by two workers: the file is in completion order.
    l.sort_by(|a, b| b["type"].as_str().cmp(&a["type"].as_str()));
    assert_eq!(l.len(), 2, "{l:?}");
    let osc = &l[0];
    assert_eq!(osc["type"], "osc.notify");
    assert_eq!(osc["origin"], "client");
    assert!(
        osc.get("session").is_none(),
        "local panes are in no session"
    );
    assert_eq!(osc["pane"]["title"], "pane");
    assert_eq!(osc["pane"]["cwd"], "/srv/app");
    let title = osc["data"]["title"].as_str().unwrap();
    assert!(
        !title.contains('\x1b') && !title.contains('\u{202E}'),
        "{title}"
    );
    assert!(osc["data"]["body"].as_str().unwrap().len() <= 256);
    let untrusted: Vec<_> = osc["untrusted"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    for f in [
        "pane.title",
        "pane.cwd",
        "tab.title",
        "data.title",
        "data.body",
    ] {
        assert!(untrusted.iter().any(|u| u == f), "{f} in {untrusted:?}");
    }
    // The command text is not sent without `include_command`.
    let cmd = &l[1];
    assert_eq!(cmd["type"], "command.finished");
    assert_eq!(cmd["data"]["duration_ms"], 60_000);
    assert!(cmd["data"].get("command").is_none());
}

#[test]
fn include_command_sends_the_command_text() {
    let state = state_dir("cmd");
    let c = config(&format!(
        "{TEST_CHANNEL}
[[rule]]
name = \"r\"
events = [\"command.finished\"]
channels = [\"t\"]
include_command = true
"
    ));
    let b = bus(&state, &c);
    b.raise(ev(kinds()[2].clone()));
    settle(&b);
    assert_eq!(lines(&state, "t")[0]["data"]["command"], "make");
}

#[test]
fn a_flood_cannot_flood_a_channel() {
    // 2000 distinct program notifications: the event-rate gate (100 per
    // second into the bus) and the channel's token bucket (default 30 per
    // hour, burst 10) hold.
    let state = state_dir("flood");
    let c = config(
        r#"
[[channel]]
name = "t"
kind = "test"

[[rule]]
name = "r"
events = ["osc.notify", "bell"]
channels = ["t"]
"#,
    );
    let b = bus(&state, &c);
    for i in 0..2000 {
        b.raise(ev(LocalEventKind::OscNotify {
            title: format!("n{i}"),
            body: String::new(),
        }));
        b.raise(ev(LocalEventKind::Bell));
    }
    settle(&b);
    let l = lines(&state, "t");
    assert_eq!(l.len(), 10, "burst of 10");
    let bells = l.iter().filter(|x| x["type"] == "bell").count();
    assert!(bells <= 1, "one bell per pane per 5 s");
}

#[test]
fn rules_see_presence_facts() {
    let state = state_dir("facts");
    let c = config(&format!(
        "{TEST_CHANNEL}
[[rule]]
name = \"away\"
events = [\"bell\"]
when.all = [{{ session_focused = false }}]
channels = [\"t\"]
"
    ));
    let b = bus(&state, &c);
    b.window_presence(
        WindowId(7),
        Presence {
            focused: true,
            idle_ms: 0,
            visible_panes: vec![PaneId(5)],
            tray_expanded: false,
        },
    );
    b.raise(ev(LocalEventKind::Bell));
    settle(&b);
    assert!(lines(&state, "t").is_empty(), "seen: not delivered");
    b.window_presence(
        WindowId(7),
        Presence {
            focused: false,
            idle_ms: 0,
            visible_panes: vec![PaneId(5)],
            tray_expanded: false,
        },
    );
    let mut e = ev(LocalEventKind::Bell);
    e.pane = PaneId(6);
    b.raise(e);
    settle(&b);
    assert_eq!(lines(&state, "t").len(), 1);
}

#[test]
fn triggers_match_completed_lines_with_their_cooldown() {
    let state = state_dir("trig");
    let c = config(&format!(
        "{TEST_CHANNEL}
[[trigger]]
name = \"deploy\"
regex = 'Deployment (succeeded|failed)'
cooldown = \"1h\"

[[rule]]
name = \"r\"
events = [\"output.matched\"]
channels = [\"t\"]
"
    ));
    let b = bus(&state, &c);
    for line in ["nothing", "Deployment failed: x", "Deployment succeeded"] {
        b.raise(ev(LocalEventKind::OutputLine(line.into())));
    }
    settle(&b);
    let l = lines(&state, "t");
    assert_eq!(l.len(), 1, "the cooldown holds the second");
    assert_eq!(l[0]["data"]["trigger"], "deploy");
    assert_eq!(l[0]["data"]["excerpt"], "Deployment failed: x");
}

#[test]
fn transport_events_reach_the_rules() {
    let state = state_dir("transport");
    let c = config(&format!(
        "{TEST_CHANNEL}
[[rule]]
name = \"net\"
events = [\"transport.*\"]
channels = [\"t\"]
"
    ));
    let b = bus(&state, &c);
    crabitty_session_client::TransportEvents::lost(b.as_ref(), "ssh", Some("prod1"));
    crabitty_session_client::TransportEvents::restored(b.as_ref(), 4200);
    settle(&b);
    let mut l = lines(&state, "t");
    // Two workers deliver the two events, so the file's order is the order
    // the deliveries finished, not the order they were raised (the one-time
    // failure seen at wave 2): compare by type.
    l.sort_by(|a, b| a["type"].as_str().cmp(&b["type"].as_str()));
    assert_eq!(l.len(), 2);
    assert_eq!(l[0]["type"], "transport.lost");
    assert_eq!(l[0]["data"]["transport"], "ssh");
    assert_eq!(l[0]["data"]["host_alias"], "prod1");
    assert_eq!(l[1]["type"], "transport.restored");
    assert_eq!(l[1]["data"]["down_ms"], 4200);
}

#[test]
fn plugin_events_follow_the_daemons_rules() {
    let state = state_dir("plugin");
    let c = config(&format!(
        "{TEST_CHANNEL}
[[rule]]
name = \"p\"
events = [\"plugin:dev.example.watch/*\"]
channels = [\"t\"]
"
    ));
    let b = bus(&state, &c);
    let plugin = |data: &str| {
        ev(LocalEventKind::Plugin {
            plugin: "dev.example.watch".into(),
            name: "done".into(),
            data_json: data.into(),
        })
    };
    b.raise(plugin(r#"{"msg":"a\u001b[31mb"}"#));
    b.raise(plugin("[1]"));
    b.raise(plugin(&format!(r#"{{"x":"{}"}}"#, "y".repeat(5000))));
    settle(&b);
    let l = lines(&state, "t");
    assert_eq!(l.len(), 1, "an array and more than 4 KiB are refused");
    assert_eq!(l[0]["type"], "plugin:dev.example.watch/done");
    assert_eq!(l[0]["origin"], "plugin:dev.example.watch");
    assert!(l[0].get("pane").is_none(), "a plugin event names no pane");
    assert_eq!(l[0]["untrusted"], serde_json::json!(["data"]));
    assert!(!l[0]["data"]["msg"].as_str().unwrap().contains('\x1b'));
}

#[cfg(target_os = "linux")]
#[test]
fn plugin_event_equals_the_daemons() {
    let host = HostRef {
        id: "0123456789abcdef".into(),
        label: "h".into(),
        tags: Vec::new(),
    };
    let id = "01JD3K7Q8W2N5X0V6B9C4M1R7T";
    for (plugin, ty, data) in [
        ("dev.example.a", "plugin:dev.example.a/x", r#"{"k":1}"#),
        ("dev.example.a", "plugin:dev.example.b/x", r#"{"k":1}"#),
        ("dev.example.a", "plugin:dev.example.a", r#"{"k":1}"#),
        ("dev.example.a", "plugin:dev.example.a/x", "[]"),
        ("dev.example.a", "plugin:dev.example.a/x", "not json"),
    ] {
        let ours = super::plugin_event(&host, plugin, Some(id), ty, data, 5);
        let theirs = crabitty_sessiond::plugins::plugin_event(&host, plugin, id, ty, data, 5);
        assert_eq!(
            ours.map(|e| e.to_json()),
            theirs.map(|e| e.to_json()),
            "{ty} {data}"
        );
    }
}

// ------------------------------------------------------------- channels

#[derive(Default)]
struct FakeKinds {
    calls: Mutex<Vec<NotifyDelivery>>,
    fail: bool,
}

impl NotifyKinds for FakeKinds {
    fn kinds(&self) -> Vec<(String, String)> {
        vec![("ntfy".into(), "dev.example.channels".into())]
    }
    fn validate(&self, _: &str, _: &str) -> Result<(), String> {
        Ok(())
    }
    fn deliver(&self, d: NotifyDelivery) -> Result<Option<String>, NotifyFailure> {
        self.calls.lock().unwrap().push(d);
        if self.fail {
            Err(NotifyFailure {
                retryable: false,
                message: "GET https://ntfy.example/topic?token=SECRET failed".into(),
            })
        } else {
            Ok(None)
        }
    }
}

#[test]
fn plugin_kinds_deliver_with_the_daemons_endpoint_rules_and_log_redacted_text() {
    let state = state_dir("kinds");
    let c = config(
        r#"
[[channel]]
name = "phone"
kind = "ntfy"
allow_private = true
[channel.options]
server = "http://10.0.0.5:8080"

[[rule]]
name = "r"
events = ["bell"]
channels = ["phone"]
"#,
    );
    let b = bus(&state, &c);
    let fake = Arc::new(FakeKinds {
        fail: true,
        ..FakeKinds::default()
    });
    b.set_notify_kinds(Some(fake.clone()));
    b.raise(ev(LocalEventKind::Bell));
    settle(&b);
    let calls = fake.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    // The daemon's endpoint rules (`crabitty_notify::endpoint`): the
    // channel's `allow_private` host and the grant for its own endpoint.
    assert_eq!(calls[0].allow_private_host.as_deref(), Some("10.0.0.5"));
    assert_eq!(
        calls[0].endpoint_grant.as_deref(),
        Some("net:http://10.0.0.5:8080/*")
    );
    assert_eq!(calls[0].channel, "phone");
    assert_eq!(calls[0].attempt, 1);
    // The failure's log line is written by the worker after the kind's
    // call returned: wait for it (a loaded machine is slower than
    // `settle`).
    let path = state.join("gui-events").join("events.log");
    let deadline = std::time::Instant::now() + WAIT;
    let log = loop {
        let log = std::fs::read_to_string(&path).unwrap_or_default();
        if log.contains("\"failed\"") || std::time::Instant::now() >= deadline {
            break log;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(log.contains("\"failed\""), "{log}");
    assert!(!log.contains("SECRET") && !log.contains("topic"), "{log}");
}

// --------------------------------------------------------------- outbox

fn delivery(id: &str) -> Delivery {
    let host = HostRef {
        id: "0123456789abcdef".into(),
        label: "h".into(),
        tags: Vec::new(),
    };
    let mut e = Event::new(EventKind::Bell, Origin::Client, host, super::now_ms());
    e.id = id.into();
    Delivery {
        event: e,
        channel: "t".into(),
        kind: "test".into(),
        rule: "r".into(),
        template: Template::Short,
        include_command: false,
        attempt: 0,
    }
}

const ID_A: &str = "01JD3K7Q8W2N5X0V6B9C4M1R7A";
const ID_B: &str = "01JD3K7Q8W2N5X0V6B9C4M1R7B";

#[test]
fn a_journal_survives_a_restart_and_is_never_shared() {
    let state = state_dir("journal");
    let dir = store::events_dir(&state).unwrap();
    let now = SystemTime::now();
    let mut a = store::open_journal(&dir, now).unwrap();
    assert_eq!(a.slot, 0);
    // A second process cannot open slot 0 while the first holds it.
    let mut b = store::open_journal(&dir, now).unwrap();
    assert_eq!(b.slot, 1);
    a.outbox.enqueue(delivery(ID_A), now).unwrap();
    b.outbox.enqueue(delivery(ID_B), now).unwrap();
    // Both "crash".
    drop(a);
    drop(b);
    {
        let peek = crabitty_notify::Outbox::open(&store::journal_path(&dir, 1)).unwrap();
        assert_eq!(peek.stats().pending, 1, "slot 1 holds its delivery");
    }
    // The next GUI takes slot 0 (its pending delivery resumes) and adopts
    // slot 1's.
    let mut c = store::open_journal(&dir, now).unwrap();
    assert_eq!(c.slot, 0);
    assert_eq!(c.adopted, 1);
    assert_eq!(c.outbox.stats().pending, 2);
    // Adopted means settled in the old journal: nobody delivers it twice.
    let other = crabitty_notify::Outbox::open(&store::journal_path(&dir, 1)).unwrap();
    assert_eq!(other.stats().pending, 0);
    assert!(other.is_settled(ID_B, "t"));
    // And a delivery already held is a duplicate, not a second one.
    assert_eq!(
        c.outbox.enqueue(delivery(ID_B), now).unwrap(),
        crabitty_notify::Enqueued::Duplicate
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&store::journal_path(&dir, 0)), 0o700);
    }
}

#[test]
fn an_unsent_delivery_is_sent_after_a_gui_restart() {
    let state = state_dir("restart");
    let c = config(
        r#"
[[channel]]
name = "t"
kind = "test"
[channel.options]
fail_first = 1

[[rule]]
name = "r"
events = ["bell"]
channels = ["t"]
"#,
    );
    let b = bus(&state, &c);
    b.raise(ev(LocalEventKind::Bell));
    assert!(b.sync(WAIT));
    // The first attempt fails (retried 5 s later); the GUI exits before.
    std::thread::sleep(Duration::from_millis(300));
    b.shutdown();
    assert!(lines(&state, "t").is_empty());
    drop(b);
    // A new GUI process: the journal resumes and delivers once.
    let b = bus(&state, &c);
    b.raise(ev(LocalEventKind::Activity { quiet_ms: 1 }));
    let end = std::time::Instant::now() + WAIT;
    while lines(&state, "t").is_empty() && std::time::Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    settle(&b);
    let l = lines(&state, "t");
    assert_eq!(l.len(), 1, "{l:?}");
    assert_eq!(l[0]["type"], "bell");
}

#[test]
fn invalid_rules_keep_the_previous_ones() {
    let state = state_dir("reload");
    let c = config(&format!(
        "{TEST_CHANNEL}
[[rule]]
name = \"r\"
events = [\"bell\"]
channels = [\"t\"]
"
    ));
    let b = bus(&state, &c);
    b.raise(ev(LocalEventKind::Bell));
    settle(&b);
    let mut bad = c.clone();
    bad.notify
        .rule
        .0
        .push(toml::from_str("name = \"x\"\nbogus = 1").unwrap());
    b.configure(&bad);
    let mut e = ev(LocalEventKind::Bell);
    e.pane = PaneId(9);
    b.raise(e);
    settle(&b);
    assert_eq!(lines(&state, "t").len(), 2, "the previous rules stayed");
    assert!(!super::diagnostics(&bad).is_empty());
}

#[test]
fn local_events_never_carry_more_than_the_daemons() {
    // The envelope a local event becomes, normalised, against the
    // daemon's limits: no session, untrusted text clipped.
    let host = HostRef::default();
    let mut r = super::raise::Raiser::default();
    let mut e = ev(LocalEventKind::OscNotify {
        title: "t".repeat(1000),
        body: "b".repeat(1000),
    });
    e.tab_title = "x".repeat(1000);
    let out = r.raise(
        &host,
        &e,
        Duration::from_secs(10),
        &crabitty_notify::TriggerSet::default(),
        &mut Cooldowns::default(),
        SystemTime::now(),
    );
    let n = out[0].normalized(&EventLimits::default());
    assert!(n.session.is_none());
    assert!(n.tab.as_ref().unwrap().title.len() <= 256);
    assert!(n.data["title"].as_str().unwrap().len() <= 256);
    assert_eq!(n.data.len(), 2);
}

// ------------------------------------------------- built-in kinds, problems

/// A router over a fresh bus with no rules.
fn router(state: &Path) -> super::channels::Router {
    let b = bus(state, &Config::default());
    super::channels::Router {
        shared: b.shared.clone(),
        rules: Arc::new(std::sync::RwLock::new(Arc::new(
            RuleSet::load(&toml::Table::new()).0,
        ))),
        log: Arc::new(Mutex::new(store::EventLog::open(None, false))),
        test_channels: false,
        test_dir: None,
    }
}

fn kind_delivery(kind: &str) -> Delivery {
    let mut d = delivery(ID_A);
    d.channel = kind.into();
    d.kind = kind.into();
    d
}

/// Broken, this shows a local pane's push delivery looked for in the
/// plugins ("no plugin provides the channel kind `push`") instead of
/// saying that pushes are the session daemon's, or retried; or an old
/// journalled email delivery not told that email was removed.
#[test]
fn push_and_the_removed_email_kind_say_why_they_send_nothing() {
    use crabitty_notify::ChannelSink as _;
    let state = state_dir("kinds-builtin");
    let r = router(&state);
    let e = r.deliver(&kind_delivery("push")).unwrap_err();
    assert_eq!(e.message, super::channels::PUSH_FROM_DAEMON);
    assert!(!e.retryable);
    assert!(!e.message.contains("no plugin provides"), "{}", e.message);
    let e = r
        .deliver(&kind_delivery(crabitty_notify::REMOVED_EMAIL_KIND))
        .unwrap_err();
    assert_eq!(e.message, crabitty_notify::REMOVED_EMAIL);
    assert!(!e.retryable);
    // Any other kind is still a plugin's.
    let e = r.deliver(&kind_delivery("ntfy")).unwrap_err();
    assert!(e.message.contains("no plugin provides"), "{}", e.message);
}

/// Broken, this shows the problems in `[notify]` only counted (the
/// settings could not say which rule, channel or trigger is wrong), a
/// problem's sentence differing from the one in the event log, a hostile
/// name reaching the settings as it is, or a problem found in a correct
/// file.
#[test]
fn each_problem_in_notify_is_one_sentence_for_the_settings_and_the_log() {
    let state = state_dir("problems");
    let c = config(
        r#"
[[channel]]
name = "mail"
kind = "email"

[[rule]]
name = "r"
events = ["bell"]
channels = ["mail"]
"#,
    );
    let b = bus(&state, &c);
    let problems = b.notify_problems(&c);
    assert!(!problems.is_empty());
    assert_eq!(problems.len(), super::diagnostics(&c).len());
    for p in &problems {
        assert!(p.starts_with("[notify] "), "{p}");
    }
    assert!(problems.iter().any(|p| p.contains("mail")), "{problems:?}");
    // The log at the bus's start says each one, in the same words.
    b.raise(ev(LocalEventKind::Bell));
    settle(&b);
    let log = std::fs::read_to_string(state.join("gui-events").join("events.log")).unwrap();
    for p in &problems {
        let quoted = serde_json::to_string(&format!("config: {p}")).unwrap();
        assert!(log.contains(&quoted), "{p} not in {log}");
    }
    // A correct file has none; a hostile name is cleaned.
    assert!(b.notify_problems(&Config::default()).is_empty());
    let hostile = config("[[channel]]\nname = \"a\\u001b[2Jb\\u202ec\"\nkind = \"email\"\n");
    for p in b.notify_problems(&hostile) {
        assert!(
            !p.chars().any(|c| c.is_control() || c == '\u{202e}'),
            "{p:?}"
        );
    }
}
