//! Quiet event types: `shell.prompt`, `shell.command_started` and
//! `shell.command_ended`. They are event types with an envelope like any
//! other, and no rule ever sees one: a rule cannot name them, `*` does not
//! match them, and a rule file written before they existed loads and
//! behaves as it did.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crabitty_notify::{
    Cooldowns, Event, EventKind, EventLimits, Facts, HostRef, Origin, PaneRef, RuleSet, SessionRef,
    Zone,
};
use serde_json::json;

const T: u64 = 1_794_837_787_412;

fn at(ms: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(ms)
}

fn load(rules: &str) -> (RuleSet, Vec<String>) {
    let t: toml::Table = rules.parse().unwrap();
    let t = t
        .get("notify")
        .and_then(toml::Value::as_table)
        .cloned()
        .unwrap_or_default();
    let (mut rs, d) = RuleSet::load(&t);
    rs.set_zone(Arc::new(Zone::utc()));
    (rs, d.into_iter().map(|d| d.message).collect())
}

fn rule(pattern: &str) -> (RuleSet, Vec<String>) {
    load(&format!(
        "[notify]\ndefault_rules = false\n[[notify.rule]]\nname = \"r\"\nevents = [\"{pattern}\"]\nchannels = [\"log\"]\n"
    ))
}

fn event(kind: EventKind, data: serde_json::Value) -> Event {
    let mut e = Event::new(
        kind,
        Origin::Daemon,
        HostRef {
            id: "3f9c0a1e5b7d2c48".into(),
            label: "prod1".into(),
            tags: vec![],
        },
        T,
    );
    e.session = Some(SessionRef {
        id: 7,
        name: "deploy".into(),
    });
    e.pane = Some(PaneRef {
        id: 31,
        title: "make release".into(),
        cwd: Some("/srv/app".into()),
        parked: false,
    });
    e.data = data.as_object().unwrap().clone();
    e
}

fn quiet_events() -> [Event; 3] {
    [
        event(EventKind::ShellPrompt, json!({"after": 41})),
        event(
            EventKind::ShellCommandStarted,
            json!({"record": 42, "command": "make", "started_ms": T}),
        ),
        event(
            EventKind::ShellCommandEnded,
            json!({"record": 42, "end": "finished", "exit_code": 0, "duration_ms": 1200,
                   "alt_screen": false, "command": "make"}),
        ),
    ]
}

fn fires(rs: &RuleSet, e: &Event) -> bool {
    !rs.evaluate(e, &Facts::default(), at(T), &mut Cooldowns::default())
        .is_empty()
}

#[test]
fn the_three_types_are_quiet_and_not_built_in() {
    let types: Vec<String> = EventKind::QUIET.iter().map(EventKind::as_type).collect();
    assert_eq!(
        types,
        [
            "shell.prompt",
            "shell.command_started",
            "shell.command_ended"
        ]
    );
    assert_eq!(EventKind::BUILTIN.len(), 22);
    for k in EventKind::QUIET {
        assert!(k.is_quiet());
        assert!(!EventKind::BUILTIN.contains(&k), "{}", k.as_type());
        // The type string still parses: a tail prints these events.
        assert_eq!(EventKind::parse(&k.as_type()), Some(k));
    }
    for k in EventKind::BUILTIN {
        assert!(!k.is_quiet(), "{}", k.as_type());
        assert!(!k.as_type().starts_with("shell."));
    }
    let plugin = EventKind::Plugin {
        id: "io.example.agents".into(),
        name: "shell.prompt".into(),
    };
    assert!(!plugin.is_quiet());
}

#[test]
fn rules_written_before_load_as_before_and_do_not_fire_on_a_quiet_event() {
    for pattern in ["*", "command.*"] {
        let (rs, d) = rule(pattern);
        assert!(d.is_empty(), "{pattern}: {d:?}");
        assert_eq!((rs.rules().len(), rs.rejected()), (1, 0), "{pattern}");
        // The rule still fires on what it fired on.
        assert!(fires(
            &rs,
            &event(
                EventKind::CommandFinished,
                json!({"exit_code": 0, "duration_ms": 60_000, "parked": false})
            )
        ));
        for e in quiet_events() {
            assert!(!fires(&rs, &e), "{pattern} fired on {}", e.kind.as_type());
        }
    }
    // The default rules too.
    let (rs, d) = load("[notify]\n");
    assert!(d.is_empty(), "{d:?}");
    for e in quiet_events() {
        assert!(
            !fires(&rs, &e),
            "a default rule fired on {}",
            e.kind.as_type()
        );
    }
}

#[test]
fn a_rule_cannot_name_a_quiet_type() {
    // The prefix was no pattern before and is none now.
    let (rs, d) = rule("shell.*");
    assert_eq!((rs.rules().len(), rs.rejected()), (0, 1));
    assert_eq!(d, ["unknown event pattern `shell.*`"]);
    // The exact types say why.
    for k in EventKind::QUIET {
        let ty = k.as_type();
        let (rs, d) = rule(&ty);
        assert_eq!((rs.rules().len(), rs.rejected()), (0, 1), "{ty}");
        assert_eq!(
            d,
            [format!(
                "`{ty}` cannot be used in a rule: it is raised for every command and prompt, and rules never see it"
            )]
        );
    }
}

#[test]
fn the_envelope_round_trips_and_marks_what_the_shell_wrote() {
    let l = EventLimits::default();
    for e in quiet_events() {
        let e = e.normalized(&l);
        let back = Event::from_json(&e.to_json(), &l).unwrap();
        assert_eq!(back, e);
        assert!(back.untrusted.contains(&"pane.title".to_string()));
        assert!(back.untrusted.contains(&"pane.cwd".to_string()));
        assert_eq!(
            back.untrusted.contains(&"data.command".to_string()),
            back.data.contains_key("command"),
            "{}",
            e.kind.as_type()
        );
    }
}

#[test]
fn a_known_field_of_the_wrong_type_is_refused() {
    let l = EventLimits::default();
    for (kind, data) in [
        (EventKind::ShellPrompt, json!({"after": "41"})),
        (EventKind::ShellPrompt, json!({"dropped": -1})),
        (EventKind::ShellCommandStarted, json!({"record": "x"})),
        (EventKind::ShellCommandStarted, json!({"command": 1})),
        (EventKind::ShellCommandEnded, json!({"end": 1})),
        (EventKind::ShellCommandEnded, json!({"exit_code": "0"})),
        (EventKind::ShellCommandEnded, json!({"alt_screen": 0})),
        (EventKind::ShellCommandEnded, json!({"duration_ms": -5})),
    ] {
        let j = event(kind, data).to_json();
        assert!(Event::from_json(&j, &l).is_err(), "{j}");
    }
    // `after` and `exit_code` may be null.
    for e in [
        event(EventKind::ShellPrompt, json!({"after": null})),
        event(
            EventKind::ShellCommandEnded,
            json!({"record": 1, "end": "superseded", "exit_code": null,
                   "duration_ms": 0, "alt_screen": true}),
        ),
    ] {
        assert!(Event::from_json(&e.to_json(), &l).is_ok());
    }
}
