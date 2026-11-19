//! Rules benchmark (docs/specs/remote-sessions.md 13.2, 22: one event
//! against 256 rules in ≤ 50 µs on the reference machine). Ignored by
//! default; run in a release build, from `crates/notify`:
//!
//! ```text
//! cargo test --release --test rules_bench -- --ignored --nocapture --test-threads=1
//! ```
//!
//! The figures are printed, not asserted: they depend on the machine and
//! its load. Two sets: a realistic one (256 rules, mixed conditions, the
//! event matching about half of them) and a heavy one (every rule
//! matching the event's type and evaluating all 32 of its conditions:
//! 31 globs and a local time window).

use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use crabitty_notify::{
    Cooldowns, Event, EventKind, Facts, HostRef, Origin, PaneRef, RuleSet, SessionRef, Zone,
};
use serde_json::json;

fn event() -> Event {
    let mut e = Event::new(
        EventKind::CommandFinished,
        Origin::Daemon,
        HostRef {
            id: "3f9c0a1e5b7d2c48".into(),
            label: "prod1".into(),
            tags: vec!["prod".into(), "eu".into()],
        },
        1_794_837_787_412,
    );
    e.session = Some(SessionRef {
        id: 7,
        name: "deploy-api".into(),
    });
    e.pane = Some(PaneRef {
        id: 31,
        title: "make".into(),
        cwd: None,
        parked: false,
    });
    e.data = json!({"exit_code": 2, "duration_ms": 734_012})
        .as_object()
        .unwrap()
        .clone();
    e
}

fn measure(name: &str, src: &str) {
    let t: toml::Table = src.parse().unwrap();
    let (mut rs, d) = RuleSet::load(&t);
    assert!(d.is_empty(), "{d:?}");
    rs.set_zone(Arc::new(
        Zone::from_posix("CET-1CEST,M3.5.0,M10.5.0/3").unwrap(),
    ));
    let e = event();
    let f = Facts {
        app_running: true,
        idle_minutes: Some(20),
        ..Facts::default()
    };
    let now = UNIX_EPOCH + Duration::from_millis(e.time_ms);
    let n = 20_000;
    let mut delivered = 0;
    let start = Instant::now();
    for _ in 0..n {
        // A fresh cooldown store each time so every rule does its work.
        let mut cd = Cooldowns::default();
        delivered += rs.evaluate(&e, &f, now, &mut cd).len();
    }
    let per = start.elapsed() / n;
    println!(
        "{name}: {} rules, {per:?} per event ({} deliveries each)",
        rs.rules().len(),
        delivered / n as usize
    );
}

#[test]
#[ignore = "benchmark; run with --ignored in a release build"]
fn one_event_against_256_rules() {
    let mut realistic = String::from("default_rules = false\n");
    for i in 0..64 {
        realistic.push_str(&format!("[[channel]]\nname = \"c{i}\"\nkind = \"test\"\n"));
    }
    for i in 0..256 {
        let events = if i % 2 == 0 {
            r#"["command.finished", "session.exited", "plugin:io.example.agents/*"]"#
        } else {
            r#"["bell", "osc.notify", "host.*"]"#
        };
        realistic.push_str(&format!(
            "[[rule]]\nname = \"r{i}\"\nevents = {events}\n\
             when.any = [{{ session_focused = false }}, {{ app_running = false }}, {{ idle_minutes_gte = 10 }}]\n\
             when.all = [{{ exit_code_ne = 0 }}, {{ host_tag = \"pro*\" }}, {{ session_name = \"deploy*\" }}]\n\
             when.none = [{{ time_window = {{ from = \"22:00\", to = \"07:00\" }} }}]\n\
             channels = [\"c{}\", \"c{}\"]\ncooldown = \"2m\"\n",
            i % 64,
            (i + 1) % 64
        ));
    }
    measure("realistic", &realistic);

    let glob = format!("*{}*", "a*".repeat(10));
    let conds: Vec<String> = (0..31)
        .map(|_| format!("{{ session_name = \"{glob}\" }}"))
        .chain(std::iter::once(
            "{ time_window = { from = \"00:00\", to = \"00:00\" } }".to_string(),
        ))
        .collect();
    let mut worst = String::from("default_rules = false\n");
    for i in 0..256 {
        worst.push_str(&format!(
            "[[rule]]\nname = \"r{i}\"\nevents = [\"*\"]\nwhen.none = [{}]\nchannels = [\"log\"]\n",
            conds.join(", ")
        ));
    }
    measure("heavy", &worst);
}
