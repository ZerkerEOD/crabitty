//! Rules (docs/specs/remote-sessions.md 13.1, 13.2, 14.1, 14.3, 21):
//! syntax from a raw `toml::Table`, every condition, limits under hostile
//! rule files, globs, time windows (midnight wrap, DST), cooldowns, the
//! built-in default rules and templates.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crabitty_notify::{
    Cooldowns, Delivery, Event, EventKind, Facts, HostRef, Origin, PaneRef, RateLimit, RuleSet,
    SessionRef, TabRef, Template, Zone,
};
use serde_json::json;

/// Monday 2026-11-16 14:03:07.412 UTC.
const T: u64 = 1_794_837_787_412;

fn at(ms: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(ms)
}

fn notify(src: &str) -> toml::Table {
    let t: toml::Table = src.parse().unwrap();
    t.get("notify")
        .and_then(toml::Value::as_table)
        .cloned()
        .unwrap_or_default()
}

fn load(src: &str) -> (RuleSet, Vec<String>) {
    let (mut rs, d) = RuleSet::load(&notify(src));
    rs.set_zone(Arc::new(Zone::utc()));
    (
        rs,
        d.into_iter()
            .map(|d| format!("{:?}: {}", d.item, d.message))
            .collect(),
    )
}

fn event(kind: EventKind) -> Event {
    let mut e = Event::new(
        kind,
        Origin::Daemon,
        HostRef {
            id: "3f9c0a1e5b7d2c48".into(),
            label: "prod1".into(),
            tags: vec!["prod".into(), "eu".into()],
        },
        T,
    );
    e.session = Some(SessionRef {
        id: 7,
        name: "deploy-api".into(),
    });
    e.tab = Some(TabRef {
        id: 12,
        title: "make".into(),
    });
    e.pane = Some(PaneRef {
        id: 31,
        title: "make release".into(),
        cwd: Some("/srv/app".into()),
        parked: false,
    });
    e
}

fn finished(code: i64, ms: u64) -> Event {
    let mut e = event(EventKind::CommandFinished);
    e.data =
        json!({"exit_code": code, "duration_ms": ms, "command": "make release", "parked": false})
            .as_object()
            .unwrap()
            .clone();
    e
}

fn channels(ds: &[Delivery]) -> Vec<(&str, &str)> {
    ds.iter()
        .map(|d| (d.rule.as_str(), d.channel.as_str()))
        .collect()
}

const NO_DEFAULTS: &str = "[notify]\ndefault_rules = false\n";

#[test]
fn spec_example_rule() {
    let (rs, d) = load(
        r##"
[notify]
default_rules = false
[[notify.channel]]
name = "slack-ops"
kind = "slack"
secret = "slack-ops-webhook"
rate_limit = "30/h"
template = "short"
[notify.channel.options]
channel = "#ops"

[[notify.rule]]
name = "Slack when away"
events = ["command.finished", "session.exited", "host.unreachable", "plugin:io.zerkersec.agents/*"]
when.any = [{ session_focused = false }, { app_running = false }, { idle_minutes_gte = 10 }]
when.all = [{ exit_code_ne = 0 }, { host_tag = "prod" }]
when.none = [{ time_window = { from = "22:00", to = "07:00" } }]
channels = ["slack-ops"]
cooldown = "2m"
include_command = false
"##,
    );
    assert!(d.is_empty(), "{d:?}");
    let ch = rs.channel("slack-ops").unwrap();
    assert_eq!(ch.kind, "slack");
    assert_eq!(ch.secret.as_deref(), Some("slack-ops-webhook"));
    assert_eq!(ch.options["channel"].as_str(), Some("#ops"));
    assert_eq!(ch.rate_limit, RateLimit::default());
    let away = Facts {
        session_focused: false,
        app_running: true,
        ..Facts::default()
    };
    let here = Facts {
        session_focused: true,
        app_running: true,
        idle_minutes: Some(0),
        ..Facts::default()
    };
    let mut cd = Cooldowns::default();
    let ds = rs.evaluate(&finished(2, 60_000), &away, at(T), &mut cd);
    assert_eq!(channels(&ds), [("Slack when away", "slack-ops")]);
    assert_eq!(ds[0].kind, "slack");
    assert!(!ds[0].include_command);
    // Cooldown: same pane within 2 minutes delivers nothing.
    assert!(
        rs.evaluate(&finished(2, 60_000), &away, at(T + 60_000), &mut cd)
            .is_empty()
    );
    assert_eq!(
        rs.evaluate(&finished(2, 60_000), &away, at(T + 120_000), &mut cd)
            .len(),
        1
    );
    let mut cd = Cooldowns::default();
    // Focused and active: no `any` holds.
    assert!(
        rs.evaluate(&finished(2, 60_000), &here, at(T), &mut cd)
            .is_empty()
    );
    // Exit code 0: `all` fails.
    assert!(
        rs.evaluate(&finished(0, 60_000), &away, at(T), &mut cd)
            .is_empty()
    );
    // 23:00 UTC is inside the quiet window: `none` fails.
    let night = T + 9 * 3_600_000; // 23:03
    assert!(
        rs.evaluate(&finished(2, 1), &away, at(night), &mut cd)
            .is_empty()
    );
    // Plugin events match the plugin pattern.
    let p = event(EventKind::Plugin {
        id: "io.zerkersec.agents".into(),
        name: "waiting".into(),
    });
    let mut p2 = p.clone();
    p2.data = json!({"exit_code": 1}).as_object().unwrap().clone();
    assert_eq!(rs.evaluate(&p2, &away, at(T), &mut cd).len(), 1);
}

/// Each condition with an event and facts that make it hold and fail.
#[test]
fn every_condition() {
    type Case = (
        &'static str,
        Box<dyn Fn(&mut Event, &mut Facts)>,
        Box<dyn Fn(&mut Event, &mut Facts)>,
    );
    let cases: Vec<Case> = vec![
        (
            "{ session_focused = true }",
            Box::new(|_, f| f.session_focused = true),
            Box::new(|_, _| {}),
        ),
        (
            "{ pane_visible = false }",
            Box::new(|_, _| {}),
            Box::new(|_, f| f.pane_visible = true),
        ),
        (
            "{ client_attached = true }",
            Box::new(|_, f| f.client_attached = true),
            Box::new(|_, _| {}),
        ),
        (
            "{ app_running = false }",
            Box::new(|_, _| {}),
            Box::new(|_, f| f.app_running = true),
        ),
        (
            "{ idle_minutes_gte = 10 }",
            Box::new(|_, f| f.idle_minutes = Some(10)),
            Box::new(|_, f| f.idle_minutes = Some(9)),
        ),
        (
            "{ idle_minutes_gte = 1000 }",
            Box::new(|_, f| f.idle_minutes = None),
            Box::new(|_, f| f.idle_minutes = Some(0)),
        ),
        (
            "{ host_tag = \"e?\" }",
            Box::new(|_, _| {}),
            Box::new(|e, _| e.host.tags.clear()),
        ),
        (
            "{ host_label = \"prod*\" }",
            Box::new(|_, _| {}),
            Box::new(|e, _| e.host.label = "dev".into()),
        ),
        (
            "{ session_name = \"deploy*\" }",
            Box::new(|_, _| {}),
            Box::new(|e, _| e.session = None),
        ),
        (
            "{ session_name = \"*-api\" }",
            Box::new(|_, _| {}),
            Box::new(|e, _| e.session.as_mut().unwrap().name = "api-x".into()),
        ),
        (
            "{ exit_code_eq = 2 }",
            Box::new(|_, _| {}),
            Box::new(|e, _| e.data["exit_code"] = json!(3)),
        ),
        (
            "{ exit_code_ne = 0 }",
            Box::new(|_, _| {}),
            Box::new(|e, _| e.data["exit_code"] = json!(null)),
        ),
        (
            "{ exit_code_in = [1, 2] }",
            Box::new(|_, _| {}),
            Box::new(|e, _| e.data["exit_code"] = json!(0)),
        ),
        (
            "{ duration_gte = \"1m\" }",
            Box::new(|_, _| {}),
            Box::new(|e, _| e.data["duration_ms"] = json!(59_999)),
        ),
        (
            "{ parked = true }",
            Box::new(|e, _| e.pane.as_mut().unwrap().parked = true),
            Box::new(|_, _| {}),
        ),
        (
            "{ parked = true }",
            Box::new(|e, _| e.data["parked"] = json!(true)),
            Box::new(|e, _| e.pane = None),
        ),
        (
            "{ parked = false }",
            Box::new(|_, _| {}),
            Box::new(|e, _| e.pane.as_mut().unwrap().parked = true),
        ),
        (
            "{ origin = \"daemon\" }",
            Box::new(|_, _| {}),
            Box::new(|e, _| e.origin = Origin::Client),
        ),
        (
            "{ origin = \"plugin:*\" }",
            Box::new(|e, _| e.origin = Origin::Plugin("io.x.y".into())),
            Box::new(|_, _| {}),
        ),
        (
            "{ data = { key = \"command\", equals = \"make release\" } }",
            Box::new(|_, _| {}),
            Box::new(|e, _| e.data["command"] = json!("make")),
        ),
        (
            "{ data = { key = \"exit_code\", equals = \"2\" } }",
            Box::new(|e, _| e.data["exit_code"] = json!("2")),
            Box::new(|_, _| {}),
        ),
        (
            "{ time_window = { from = \"14:00\", to = \"15:00\" } }",
            Box::new(|_, _| {}),
            Box::new(|e, _| e.time_ms += 3_600_000),
        ),
        (
            "{ time_window = { from = \"00:00\", to = \"00:00\", days = [\"mon\"] } }",
            Box::new(|_, _| {}),
            Box::new(|e, _| e.time_ms += 86_400_000),
        ),
        (
            "{ time_window = { from = \"14:00\", to = \"24:00\", tz = \"UTC\" } }",
            Box::new(|_, _| {}),
            Box::new(|e, _| e.time_ms -= 3_600_000),
        ),
        (
            "{ exit_code_ne = 0, host_tag = \"prod\" }",
            Box::new(|_, _| {}),
            Box::new(|e, _| e.host.tags = vec!["dev".into()]),
        ),
    ];
    for (cond, holds, fails) in cases {
        let src = format!(
            "{NO_DEFAULTS}[[notify.rule]]\nname = \"r\"\nevents = [\"*\"]\nwhen.all = [{cond}]\nchannels = [\"log\"]\n"
        );
        let (rs, d) = load(&src);
        assert!(d.is_empty(), "{cond}: {d:?}");
        assert_eq!(rs.rules().len(), 1, "{cond}");
        for (want, f) in [(true, &holds), (false, &fails)] {
            let mut e = finished(2, 60_000);
            let mut facts = Facts::default();
            f(&mut e, &mut facts);
            // Time windows read the evaluation time: use the event's.
            let n = rs
                .evaluate(&e, &facts, at(e.time_ms), &mut Cooldowns::default())
                .len();
            assert_eq!(
                n == 1,
                want,
                "{cond} should {}hold",
                if want { "" } else { "not " }
            );
        }
    }
}

#[test]
fn any_all_none_and_stop() {
    let (rs, d) = load(&format!(
        r#"{NO_DEFAULTS}
[[notify.rule]]
name = "any"
events = ["bell"]
when.any = [{{ pane_visible = true }}, {{ app_running = true }}]
channels = ["log"]
[[notify.rule]]
name = "none"
events = ["bell"]
when.none = [{{ pane_visible = true }}, {{ app_running = true }}]
channels = ["desktop"]
[[notify.rule]]
name = "stopper"
events = ["bell"]
when.all = [{{ client_attached = true }}]
channels = ["desktop", "log"]
stop = true
[[notify.rule]]
name = "after"
events = ["*"]
channels = ["extra"]
[[notify.channel]]
name = "extra"
kind = "test"
"#
    ));
    assert!(d.is_empty(), "{d:?}");
    let e = event(EventKind::Bell);
    let ev = |f: Facts| {
        channels(&rs.evaluate(&e, &f, at(T), &mut Cooldowns::default()))
            .into_iter()
            .map(|(r, c)| format!("{r}>{c}"))
            .collect::<Vec<_>>()
    };
    assert_eq!(ev(Facts::default()), ["none>desktop", "after>extra"]);
    assert_eq!(
        ev(Facts {
            app_running: true,
            ..Facts::default()
        }),
        ["any>log", "after>extra"]
    );
    // One delivery per channel; `stop` ends evaluation.
    assert_eq!(
        ev(Facts {
            client_attached: true,
            ..Facts::default()
        }),
        ["none>desktop", "stopper>log"]
    );
}

#[test]
fn event_patterns() {
    let rule = |pats: &str| {
        load(&format!(
            "{NO_DEFAULTS}[[notify.rule]]\nname = \"r\"\nevents = {pats}\nchannels = [\"log\"]\n"
        ))
    };
    let matches = |rs: &RuleSet, k: EventKind| {
        !rs.evaluate(
            &event(k),
            &Facts::default(),
            at(T),
            &mut Cooldowns::default(),
        )
        .is_empty()
    };
    let plugin = |id: &str| EventKind::Plugin {
        id: id.into(),
        name: "x".into(),
    };
    let (rs, d) = rule(r#"["command.*", "plugin:io.example.agents/*", "bell"]"#);
    assert!(d.is_empty());
    assert!(matches(&rs, EventKind::CommandFinished));
    assert!(matches(&rs, EventKind::Bell));
    assert!(matches(&rs, plugin("io.example.agents")));
    assert!(!matches(&rs, plugin("io.example.other")));
    assert!(!matches(&rs, EventKind::OscNotify));
    let (rs, _) = rule(r#"["plugin:*"]"#);
    assert!(matches(&rs, plugin("io.a.b")) && !matches(&rs, EventKind::Bell));
    let (rs, _) = rule(r#"["host.*"]"#);
    assert!(matches(&rs, EventKind::HostUnreachable) && matches(&rs, EventKind::HostRecovered));
    let (rs, _) = rule(r#"["*"]"#);
    assert!(EventKind::BUILTIN.into_iter().all(|k| matches(&rs, k)));
    for bad in [
        r#"["command.started"]"#,
        r#"["comm*"]"#,
        r#"["*.finished"]"#,
        r#"["nope.*"]"#,
        r#"["plugin:Bad/*"]"#,
        r#"["plugin:io.a.b/x/*"]"#,
        r#"["plugin:io.a.b/*x"]"#,
        r#"[]"#,
        r#"[1]"#,
        r#""bell""#,
    ] {
        let (rs, d) = rule(bad);
        assert!(rs.rules().is_empty() && rs.rejected() == 1, "{bad}");
        assert_eq!(d.len(), 1, "{bad}");
    }
}

#[test]
fn invalid_entries_are_reported_and_left_out() {
    let bad_rules = [
        "events = [\"bell\"]\nchannels = [\"log\"]", // no name
        "name = \"\"\nevents = [\"bell\"]\nchannels = [\"log\"]", // empty name
        "name = \"x\"\nevents = [\"bell\"]\nchannels = [\"log\"]\nchanels = 1", // unknown key
        "name = \"x\"\nevents = [\"bell\"]\nchannels = [\"log\"]\nwhen.all = [{ sesion_focused = false }]",
        "name = \"x\"\nevents = [\"bell\"]\nchannels = [\"log\"]\nwhen.anny = [{ app_running = false }]",
        "name = \"x\"\nevents = [\"bell\"]\nchannels = [\"log\"]\nwhen.all = [{}]",
        "name = \"x\"\nevents = [\"bell\"]\nchannels = [\"log\"]\nwhen.all = [{ app_running = 1 }]",
        "name = \"x\"\nevents = [\"bell\"]\nchannels = [\"log\"]\nwhen.all = [{ idle_minutes_gte = -1 }]",
        "name = \"x\"\nevents = [\"bell\"]\nchannels = [\"log\"]\nwhen.all = [{ duration_gte = \"5 minutes\" }]",
        "name = \"x\"\nevents = [\"bell\"]\nchannels = [\"log\"]\nwhen.all = [{ time_window = { from = \"7:00\", to = \"08:00\" } }]",
        "name = \"x\"\nevents = [\"bell\"]\nchannels = [\"log\"]\nwhen.all = [{ time_window = { from = \"07:00\", to = \"08:00\", tz = \"CET\" } }]",
        "name = \"x\"\nevents = [\"bell\"]\nchannels = [\"log\"]\nwhen.all = [{ time_window = { from = \"07:00\", to = \"08:00\", days = [\"monday\"] } }]",
        "name = \"x\"\nevents = [\"bell\"]\nchannels = [\"log\"]\nwhen.all = [{ data = { key = \"k\" } }]",
        "name = \"x\"\nevents = [\"bell\"]\nchannels = [\"log\"]\nwhen.all = [{ exit_code_in = [] }]",
        "name = \"x\"\nevents = [\"bell\"]\nchannels = [\"log\"]\ncooldown = \"25h\"",
        "name = \"x\"\nevents = [\"bell\"]\nchannels = [\"log\"]\ncooldown = 5",
        "name = \"x\"\nevents = [\"bell\"]\nchannels = []",
        "name = \"x\"\nevents = [\"bell\"]\nchannels = [\"a b\"]",
        "name = \"x\"\nevents = [\"bell\"]\nchannels = [\"log\"]\nstop = \"yes\"",
        "name = \"builtin:mine\"\nevents = [\"bell\"]\nchannels = [\"log\"]",
        "name = \"x\\u0007\"\nevents = [\"bell\"]\nchannels = [\"log\"]",
    ];
    for r in bad_rules {
        let (rs, d) = load(&format!("{NO_DEFAULTS}[[notify.rule]]\n{r}\n"));
        assert!(rs.rules().is_empty(), "{r}");
        assert_eq!((rs.rejected(), d.len()), (1, 1), "{r}: {d:?}");
    }
    let bad_channels = [
        "name = \"c\"",
        "name = \"c\"\nkind = \"Slack\"",
        "name = \"c d\"\nkind = \"slack\"",
        "name = \"c\"\nkind = \"slack\"\nrate_limit = \"lots\"",
        "name = \"c\"\nkind = \"slack\"\nrate_limit = \"0/h\"",
        "name = \"c\"\nkind = \"slack\"\nburst = 0",
        "name = \"c\"\nkind = \"slack\"\ntemplate = \"html\"",
        "name = \"c\"\nkind = \"slack\"\nsecret = \"https://hooks.example/abc\"",
        "name = \"c\"\nkind = \"slack\"\noptions = \"x\"",
        "name = \"c\"\nkind = \"slack\"\nallow_private = \"yes\"",
        "name = \"c\"\nkind = \"slack\"\nwebhook = \"x\"",
    ];
    for c in bad_channels {
        let (rs, d) = load(&format!("{NO_DEFAULTS}[[notify.channel]]\n{c}\n"));
        assert!(
            rs.channel("c").is_none() && rs.channel("c d").is_none(),
            "{c}"
        );
        assert_eq!((rs.rejected(), d.len()), (1, 1), "{c}: {d:?}");
    }
    // Duplicate names; not tables; a rule naming an unknown channel is
    // kept and reported.
    let (rs, d) = load(&format!(
        "{NO_DEFAULTS}rule = [1, {{ name = \"a\", events = [\"bell\"], channels = [\"nowhere\", \"log\"] }}, \
         {{ name = \"a\", events = [\"bell\"], channels = [\"log\"] }}]\n"
    ));
    assert_eq!(rs.rules().len(), 1);
    assert_eq!(rs.rejected(), 2);
    assert_eq!(d.len(), 3, "{d:?}");
    assert!(d.iter().any(|m| m.contains("unknown channel `nowhere`")));
    let ds = rs.evaluate(
        &event(EventKind::Bell),
        &Facts::default(),
        at(T),
        &mut Cooldowns::default(),
    );
    assert_eq!(channels(&ds), [("a", "log")]);
    let (_, d) = load("[notify]\nrule = 5\nchannel = \"x\"\ntrigger = {}\ndefault_rules = 1\n");
    assert_eq!(d.len(), 4, "{d:?}");
}

#[test]
fn channels_parse() {
    let (rs, d) = load(&format!(
        r#"{NO_DEFAULTS}
[[notify.channel]]
name = "ntfy-lan"
kind = "ntfy"
rate_limit = "5/10m"
burst = 2
template = "full"
allow_private = true
[[notify.channel]]
name = "desktop"
kind = "desktop"
template = "json"
"#
    ));
    assert!(d.is_empty(), "{d:?}");
    let c = rs.channel("ntfy-lan").unwrap();
    assert_eq!(
        c.rate_limit,
        RateLimit {
            count: 5,
            per: Duration::from_secs(600),
            burst: 2
        }
    );
    assert_eq!(c.template, Template::Full);
    assert!(c.allow_private && !c.builtin);
    // A configured `desktop` replaces the built-in one; `log` and `push`
    // stay.
    assert_eq!(rs.channel("desktop").unwrap().template, Template::Json);
    assert!(rs.channel("log").unwrap().builtin);
    assert!(rs.channel("push").unwrap().builtin);
    assert_eq!(rs.channels().len(), 4);
}

/// `channels = ["push"]` works without a `[[notify.channel]]` entry, as the
/// pages and the phone app's suggested rule say. Before `push` was built
/// in, this load reported "unknown channel `push`" and the event went
/// nowhere; if that came back, the diagnostics would not be empty and the
/// delivery list would be.
#[test]
fn push_is_a_built_in_channel() {
    let (rs, d) = load(&format!(
        "{NO_DEFAULTS}[[notify.rule]]\nname = \"phone\"\nevents = [\"bell\"]\nchannels = [\"push\"]\n"
    ));
    assert!(d.is_empty(), "{d:?}");
    let push = rs.channel("push").expect("a built-in push channel");
    assert!(push.builtin);
    assert_eq!(push.kind, "push");
    let ds = rs.evaluate(
        &event(EventKind::Bell),
        &Facts::default(),
        at(T),
        &mut Cooldowns::default(),
    );
    assert_eq!(channels(&ds), [("phone", "push")]);
    assert_eq!(ds[0].kind, "push");
    assert_eq!(
        crabitty_notify::BUILTIN_CHANNELS,
        ["desktop", "log", "push"]
    );
}

/// A person's own `[[notify.channel]]` named `push` still works and wins
/// over the built-in one (its rate limit and template are used). If the
/// built-in one won, the template here would be the default `short`.
#[test]
fn a_configured_push_channel_replaces_the_built_in_one() {
    let (rs, d) = load(&format!(
        "{NO_DEFAULTS}[[notify.channel]]\nname = \"push\"\nkind = \"push\"\ntemplate = \"full\"\n\
         rate_limit = \"5/h\"\n[[notify.rule]]\nname = \"r\"\nevents = [\"bell\"]\nchannels = [\"push\"]\n"
    ));
    assert!(d.is_empty(), "{d:?}");
    let push = rs.channel("push").unwrap();
    assert!(!push.builtin);
    assert_eq!(push.template, Template::Full);
    assert_eq!(rs.channels().iter().filter(|c| c.name == "push").count(), 1);
}

/// A file that still declares a channel of the removed kind `email` loads:
/// the channel is left out with one sentence that says email
/// notifications were removed and names the kinds that exist, nothing is
/// rejected (so a reload still applies the rest), the rule that names it
/// is kept without a second "unknown channel" note, and its other
/// channels still deliver. If the email channel made the file fail, the
/// rejected count would be 1; if it were dropped silently, there would be
/// no diagnostic.
#[test]
fn a_removed_email_channel_is_reported_in_one_sentence_and_the_rest_loads() {
    let (rs, d) = load(&format!(
        r#"{NO_DEFAULTS}
[[notify.channel]]
name = "mail"
kind = "email"
secret = "smtp-password"
[notify.channel.options]
host = "smtp.example.org"
from = "a@example.org"
to = "b@example.org"
[[notify.rule]]
name = "r"
events = ["bell"]
channels = ["mail", "log"]
"#
    ));
    assert_eq!(rs.rejected(), 0);
    assert_eq!(d.len(), 1, "{d:?}");
    assert_eq!(
        d[0],
        format!("Some(\"mail\"): {}", crabitty_notify::REMOVED_EMAIL)
    );
    assert!(d[0].contains("Email notifications were removed"));
    for kind in ["desktop", "log", "push", "ntfy", "webhook"] {
        assert!(crabitty_notify::REMOVED_EMAIL.contains(kind), "{kind}");
    }
    assert!(rs.channel("mail").is_none());
    assert!(rs.is_removed_email("mail"));
    assert!(!rs.is_removed_email("log"));
    assert_eq!(rs.rules().len(), 1);
    let ds = rs.evaluate(
        &event(EventKind::Bell),
        &Facts::default(),
        at(T),
        &mut Cooldowns::default(),
    );
    assert_eq!(channels(&ds), [("r", "log")]);
}

#[test]
fn default_rules_reproduce_phase_3() {
    for src in ["[notify]\n", "[notify]\ndefault_rules = true\n", ""] {
        let (rs, d) = load(src);
        assert!(d.is_empty());
        let names: Vec<&str> = rs.rules().iter().map(|r| r.name()).collect();
        assert_eq!(
            names,
            [
                "builtin:command-finished",
                "builtin:bell",
                "builtin:program-notification",
                "builtin:parked-pane-exited"
            ]
        );
        assert!(
            rs.rules()
                .iter()
                .all(|r| r.is_builtin() && r.channels() == ["desktop"])
        );
        let ev = |e: &Event| {
            rs.evaluate(e, &Facts::default(), at(T), &mut Cooldowns::default())
                .into_iter()
                .map(|d| format!("{}>{}", d.rule, d.channel))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ev(&finished(0, 10_000)),
            ["builtin:command-finished>desktop"]
        );
        assert_eq!(ev(&event(EventKind::Bell)), ["builtin:bell>desktop"]);
        assert_eq!(
            ev(&event(EventKind::OscNotify)),
            ["builtin:program-notification>desktop"]
        );
        let mut exited = event(EventKind::PaneExited);
        assert!(ev(&exited).is_empty());
        exited.pane.as_mut().unwrap().parked = true;
        assert_eq!(ev(&exited), ["builtin:parked-pane-exited>desktop"]);
        // Focus does not matter here: the desktop channel's Phase 3 policy
        // (`notifications.when`, `bell`, `osc`) decides, as before.
        let focused = Facts {
            session_focused: true,
            pane_visible: true,
            client_attached: true,
            app_running: true,
            idle_minutes: Some(0),
        };
        assert_eq!(
            rs.evaluate(
                &event(EventKind::Bell),
                &focused,
                at(T),
                &mut Cooldowns::default()
            )
            .len(),
            1
        );
        for k in [
            EventKind::Activity,
            EventKind::Silence,
            EventKind::SessionExited,
            EventKind::TransportLost,
            EventKind::HostUnreachable,
        ] {
            assert!(ev(&event(k)).is_empty());
        }
    }
    let (rs, _) = load(NO_DEFAULTS);
    assert!(rs.rules().is_empty());
    // User rules come first; one with `stop` can silence the defaults.
    let (rs, _) = load(
        "[notify]\n[[notify.rule]]\nname = \"quiet\"\nevents = [\"bell\"]\nchannels = [\"log\"]\nstop = true\n",
    );
    let ds = rs.evaluate(
        &event(EventKind::Bell),
        &Facts::default(),
        at(T),
        &mut Cooldowns::default(),
    );
    assert_eq!(channels(&ds), [("quiet", "log")]);
}

#[test]
fn cooldowns_per_rule_and_pane_or_host() {
    let (rs, _) = load(&format!(
        "{NO_DEFAULTS}[[notify.rule]]\nname = \"r\"\nevents = [\"*\"]\nchannels = [\"log\"]\ncooldown = \"30s\"\n\
         [[notify.rule]]\nname = \"s\"\nevents = [\"*\"]\nchannels = [\"desktop\"]\ncooldown = \"0s\"\n"
    ));
    let f = Facts::default();
    let mut cd = Cooldowns::default();
    let fire = |e: &Event, t: u64, cd: &mut Cooldowns| {
        channels(&rs.evaluate(e, &f, at(t), cd))
            .iter()
            .map(|(r, _)| r.to_string())
            .collect::<Vec<_>>()
            .join(",")
    };
    let a = event(EventKind::Bell);
    let mut b = a.clone();
    b.pane.as_mut().unwrap().id = 32;
    assert_eq!(fire(&a, T, &mut cd), "r,s");
    assert_eq!(fire(&a, T + 29_999, &mut cd), "s");
    assert_eq!(fire(&b, T + 29_999, &mut cd), "r,s"); // another pane
    assert_eq!(fire(&a, T + 30_000, &mut cd), "r,s");
    // host.* events are per host, whatever their pane.
    let mut h = event(EventKind::HostUnreachable);
    assert_eq!(fire(&h, T, &mut cd), "r,s");
    h.pane.as_mut().unwrap().id = 99;
    assert_eq!(fire(&h, T + 1, &mut cd), "s");
    h.host.id = "0000000000000001".into();
    assert_eq!(fire(&h, T + 1, &mut cd), "r,s");
    // Clock jumps: back by a day restarts the cooldown from the new time
    // (no day-long silence); forward simply lets it fire.
    let mut cd = Cooldowns::default();
    assert_eq!(fire(&a, T, &mut cd), "r,s");
    let back = T - 86_400_000;
    assert_eq!(fire(&a, back, &mut cd), "s");
    assert_eq!(fire(&a, back + 29_999, &mut cd), "s");
    assert_eq!(fire(&a, back + 30_000, &mut cd), "r,s");
    assert_eq!(fire(&a, T + 86_400_000 * 3, &mut cd), "r,s");
    // Before the epoch: treated as the epoch, no panic.
    let _ = rs.evaluate(&a, &f, UNIX_EPOCH - Duration::from_secs(5), &mut cd);
    // Trigger cooldowns share the store.
    assert!(cd.allow_trigger("t", 1, Duration::from_secs(30), at(T)));
    assert!(!cd.allow_trigger("t", 1, Duration::from_secs(30), at(T + 1000)));
    assert!(cd.allow_trigger("t", 2, Duration::from_secs(30), at(T + 1000)));
}

#[test]
fn cooldown_store_is_bounded() {
    let (rs, _) = load(&format!(
        "{NO_DEFAULTS}[[notify.rule]]\nname = \"r\"\nevents = [\"*\"]\nchannels = [\"log\"]\ncooldown = \"1h\"\n"
    ));
    let mut cd = Cooldowns::default();
    let mut e = event(EventKind::Bell);
    for i in 0..20_000u64 {
        e.pane.as_mut().unwrap().id = i;
        let _ = rs.evaluate(&e, &Facts::default(), at(T + i), &mut cd);
    }
    assert!(cd.len() <= 4096, "{}", cd.len());
}

fn windows(win: &str, zone: Zone) -> RuleSet {
    let (mut rs, d) = load(&format!(
        "{NO_DEFAULTS}[[notify.rule]]\nname = \"w\"\nevents = [\"*\"]\nwhen.all = [{{ time_window = {win} }}]\nchannels = [\"log\"]\n"
    ));
    assert!(d.is_empty(), "{d:?}");
    rs.set_zone(Arc::new(zone));
    rs
}

fn utc_ms(y: i64, m: u32, d: u32, h: u64, mi: u64) -> u64 {
    // Days from the civil date (H. Hinnant's algorithm), as the crate does.
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mm = i64::from(m);
    let doy = (153 * (if mm > 2 { mm - 3 } else { mm + 9 }) + 2) / 5 + i64::from(d) - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    (days as u64 * 86_400 + h * 3600 + mi * 60) * 1000
}

fn inside(rs: &RuleSet, t: u64) -> bool {
    !rs.evaluate(
        &event(EventKind::Bell),
        &Facts::default(),
        at(t),
        &mut Cooldowns::default(),
    )
    .is_empty()
}

#[test]
fn time_windows_wrap_midnight_and_follow_days() {
    // Friday nights 22:00 to 07:00 (the window belongs to Friday).
    let rs = windows(
        r#"{ from = "22:00", to = "07:00", days = ["fri"] }"#,
        Zone::utc(),
    );
    let fri = |h, m| utc_ms(2026, 11, 20, h, m);
    let sat = |h, m| utc_ms(2026, 11, 21, h, m);
    assert!(!inside(&rs, fri(21, 59)));
    assert!(inside(&rs, fri(22, 0)));
    assert!(inside(&rs, fri(23, 59)));
    assert!(inside(&rs, sat(0, 0)));
    assert!(inside(&rs, sat(6, 59)));
    assert!(!inside(&rs, sat(7, 0)));
    assert!(!inside(&rs, sat(22, 30))); // Saturday's own night is not Friday's
    assert!(!inside(&rs, utc_ms(2026, 11, 20, 3, 0))); // Friday 03:00 is Thursday's night
    // A window ending at 24:00 and a whole-day window.
    let rs = windows(r#"{ from = "23:00", to = "24:00" }"#, Zone::utc());
    assert!(inside(&rs, fri(23, 59)) && !inside(&rs, sat(0, 0)));
    // Local time zone versus UTC.
    let cet = || Zone::from_posix("CET-1CEST,M3.5.0,M10.5.0/3").unwrap();
    let rs = windows(r#"{ from = "09:00", to = "10:00" }"#, cet());
    assert!(inside(&rs, utc_ms(2026, 11, 20, 8, 30))); // 09:30 CET
    assert!(!inside(&rs, utc_ms(2026, 11, 20, 9, 30)));
    assert!(inside(&rs, utc_ms(2026, 7, 20, 7, 30))); // 09:30 CEST
    let rs = windows(r#"{ from = "09:00", to = "10:00", tz = "UTC" }"#, cet());
    assert!(inside(&rs, utc_ms(2026, 11, 20, 9, 30)));
}

#[test]
fn time_windows_across_dst_changes() {
    let cet = || Zone::from_posix("CET-1CEST,M3.5.0,M10.5.0/3").unwrap();
    // Spring forward, Sunday 29 March 2026: local 02:00–03:00 does not
    // exist, so a window inside it never holds that day.
    let rs = windows(r#"{ from = "02:15", to = "02:45" }"#, cet());
    let mut hits = 0;
    for m in (0..24 * 60).step_by(5) {
        if inside(&rs, utc_ms(2026, 3, 28, 22, 0) + m * 60_000) {
            hits += 1;
        }
    }
    assert_eq!(hits, 0);
    // The day before it holds for its 30 minutes.
    let mut hits = 0;
    for m in (0..24 * 60).step_by(5) {
        if inside(&rs, utc_ms(2026, 3, 27, 22, 0) + m * 60_000) {
            hits += 1;
        }
    }
    assert_eq!(hits, 6);
    // Fall back, Sunday 25 October 2026: local 02:00–03:00 happens twice,
    // and the window holds both times (wall-clock time).
    let rs = windows(r#"{ from = "02:00", to = "03:00", days = ["sun"] }"#, cet());
    assert!(inside(&rs, utc_ms(2026, 10, 25, 0, 30))); // 02:30 CEST
    assert!(inside(&rs, utc_ms(2026, 10, 25, 1, 30))); // 02:30 CET
    assert!(!inside(&rs, utc_ms(2026, 10, 25, 2, 0))); // 03:00 CET
    // A night window across the change keeps its local edges.
    let rs = windows(r#"{ from = "22:00", to = "07:00" }"#, cet());
    assert!(inside(&rs, utc_ms(2026, 3, 29, 4, 59))); // 06:59 CEST
    assert!(!inside(&rs, utc_ms(2026, 3, 29, 5, 0))); // 07:00 CEST
    assert!(inside(&rs, utc_ms(2026, 10, 25, 5, 59))); // 06:59 CET
    assert!(!inside(&rs, utc_ms(2026, 10, 25, 6, 0)));
}

#[test]
fn hostile_rule_files_stay_within_limits() {
    // 400 rules: 256 kept, the rest reported (diagnostics capped).
    let mut src = String::from(NO_DEFAULTS);
    for i in 0..400 {
        src.push_str(&format!(
            "[[notify.rule]]\nname = \"r{i}\"\nevents = [\"*\"]\nchannels = [\"log\"]\n"
        ));
    }
    let (rs, d) = load(&src);
    assert_eq!(rs.rules().len(), 256);
    assert_eq!(rs.rejected(), 144);
    assert!(
        d.len() <= 65 && d.last().unwrap().contains("more problems"),
        "{}",
        d.len()
    );
    // 33 conditions, 65 patterns, 65 channels in one rule, a 257-byte
    // glob, and 65 channels: refused.
    let conds: Vec<String> = (0..33)
        .map(|i| format!("{{ idle_minutes_gte = {i} }}"))
        .collect();
    let pats = vec!["\"bell\""; 65].join(", ");
    let chans: Vec<String> = (0..65).map(|i| format!("\"c{i}\"")).collect();
    for r in [
        format!(
            "when.any = [{}]\nevents = [\"*\"]\nchannels = [\"log\"]",
            conds.join(", ")
        ),
        format!("events = [{pats}]\nchannels = [\"log\"]"),
        format!("events = [\"*\"]\nchannels = [{}]", chans.join(", ")),
        format!(
            "events = [\"*\"]\nchannels = [\"log\"]\nwhen.all = [{{ session_name = \"{}\" }}]",
            "a".repeat(257)
        ),
    ] {
        let (rs, d) = load(&format!(
            "{NO_DEFAULTS}[[notify.rule]]\nname = \"x\"\n{r}\n"
        ));
        assert!(rs.rules().is_empty(), "{r}");
        assert_eq!(d.len(), 1);
    }
    let mut src = String::from(NO_DEFAULTS);
    for i in 0..70 {
        src.push_str(&format!(
            "[[notify.channel]]\nname = \"c{i}\"\nkind = \"test\"\n"
        ));
    }
    let (rs, _) = load(&src);
    assert_eq!(rs.channels().len(), 67); // 64 plus desktop, log and push
    assert_eq!(rs.rejected(), 6);

    // The worst evaluation a valid file allows: 256 rules of 32
    // pathological globs over 256-byte names, every rule matching.
    let glob = format!("*{}*b", "a*".repeat(60));
    let set = format!("{{ session_name = \"{glob}\" }}");
    let any = vec![set; 32].join(", ");
    let mut src = String::from(NO_DEFAULTS);
    for i in 0..256 {
        src.push_str(&format!(
            "[[notify.rule]]\nname = \"r{i}\"\nevents = [\"*\"]\nwhen.any = [{any}]\nchannels = [\"log\"]\n"
        ));
    }
    let (rs, d) = load(&src);
    assert!(d.is_empty(), "{d:?}");
    let mut e = event(EventKind::Bell);
    e.session.as_mut().unwrap().name = "a".repeat(256);
    let start = Instant::now();
    for _ in 0..10 {
        let _ = rs.evaluate(&e, &Facts::default(), at(T), &mut Cooldowns::default());
    }
    // Generous: debug build on a loaded machine.
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "{:?}",
        start.elapsed()
    );
}

#[test]
fn templates_and_command_privacy() {
    let (rs, _) = load(&format!(
        r#"{NO_DEFAULTS}
[[notify.channel]]
name = "s"
kind = "test"
[[notify.channel]]
name = "f"
kind = "test"
template = "full"
[[notify.channel]]
name = "j"
kind = "test"
template = "json"
[[notify.rule]]
name = "plain"
events = ["command.finished"]
channels = ["s", "f", "j"]
[[notify.rule]]
name = "with-command"
events = ["command.finished"]
channels = ["s", "f", "j", "log"]
include_command = true
"#
    ));
    let mut e = finished(2, 734_012);
    e.pane.as_mut().unwrap().title = "<b>make</b>\x1b[31m".into();
    e.data["command"] = json!("deploy --token=s3cr3t");
    let ds = rs.evaluate(&e, &Facts::default(), at(T), &mut Cooldowns::default());
    assert_eq!(ds.len(), 4);
    let get = |c: &str| ds.iter().find(|d| d.channel == c).unwrap();
    assert_eq!(
        get("s").render(),
        "command.finished · deploy-api/<b>make</b>[31m · prod1\nexit_code: 2"
    );
    assert_eq!(
        get("f").render(),
        "command.finished · deploy-api/<b>make</b>[31m · prod1\ncwd: /srv/app\nduration_ms: 734012\nexit_code: 2\nparked: false"
    );
    let j: serde_json::Value = serde_json::from_str(&get("j").render()).unwrap();
    assert!(j["data"].get("command").is_none());
    assert!(
        !j["untrusted"]
            .as_array()
            .unwrap()
            .contains(&json!("data.command"))
    );
    // The rule that asked for it carries the command (log channel only,
    // since s, f and j were already taken by the first rule).
    let log = get("log");
    assert_eq!(log.rule, "with-command");
    assert!(log.include_command);
    let mut full = log.clone();
    full.template = Template::Full;
    assert!(full.render().contains("command: deploy --token=s3cr3t"));
    let env: serde_json::Value = serde_json::from_str(&log.envelope()).unwrap();
    assert_eq!(env["data"]["command"], "deploy --token=s3cr3t");
    // Host-only events and events without a pane.
    let mut h = event(EventKind::HostUnreachable);
    h.session = None;
    h.tab = None;
    h.pane = None;
    h.host.label = String::new();
    h.data = json!({"deadline_s": 180}).as_object().unwrap().clone();
    let d = Delivery {
        event: h,
        channel: "s".into(),
        kind: "test".into(),
        rule: "r".into(),
        template: Template::Short,
        include_command: false,
        attempt: 0,
    };
    assert_eq!(
        d.render(),
        "host.unreachable · 3f9c0a1e5b7d2c48\ndeadline_s: 180"
    );
}
