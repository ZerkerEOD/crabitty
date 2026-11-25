//! The event envelope's JSON form (docs/specs/remote-sessions.md 12.1,
//! 12.2): one golden fixture per event type, round trips, the schema's
//! checks, and sanitising of program-controlled fields.
//!
//! Fixtures live in `tests/fixtures/events/<type>.json`; regenerate them
//! with `UPDATE_GOLDENS=1 cargo test --test event_json` (from `crates/notify`)
//! and review the diff.

use std::path::PathBuf;

use crabitty_notify::{
    Event, EventError, EventKind, EventLimits, HostRef, Origin, PaneRef, SessionRef, TabRef,
};
use serde_json::json;

const T: u64 = 1_763_301_787_412; // 2025-11-16T14:03:07.412Z

fn host() -> HostRef {
    HostRef {
        id: "3f9c0a1e5b7d2c48".into(),
        label: "prod1".into(),
        tags: vec!["prod".into()],
    }
}

fn base(kind: EventKind, origin: Origin, id: &str) -> Event {
    let mut e = Event::new(kind, origin, host(), T);
    e.id = id.into();
    e
}

fn with_pane(mut e: Event) -> Event {
    e.session = Some(SessionRef {
        id: 7,
        name: "deploy".into(),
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

fn with_session(mut e: Event) -> Event {
    e.session = Some(SessionRef {
        id: 7,
        name: "deploy".into(),
    });
    e
}

fn data(mut e: Event, v: serde_json::Value) -> Event {
    e.data = v.as_object().unwrap().clone();
    e
}

/// One representative event per type of 12.2.
fn samples() -> Vec<Event> {
    use EventKind as K;
    let id = |n: u32| format!("01JD3K7Q8W2N5X0V6B9C4M1R{n:02}");
    vec![
        data(
            with_session(base(K::ClientReattached, Origin::Daemon, &id(1))),
            json!({"client_kind": "gui", "role": "rw", "transport": "ssh"}),
        ),
        data(
            with_session(base(K::ClientDetached, Origin::Daemon, &id(2))),
            json!({"client_kind": "tui", "reason": "lost"}),
        ),
        data(
            with_session(base(K::TransportLost, Origin::Client, &id(3))),
            json!({"transport": "ssh", "host_alias": "prod1"}),
        ),
        data(
            with_session(base(K::TransportRestored, Origin::Client, &id(4))),
            json!({"down_ms": 42_000}),
        ),
        data(
            base(K::HostUnreachable, Origin::Relay, &id(5)),
            json!({"fired_at": "2025-11-16T14:03:07Z", "deadline_s": 180}),
        ),
        data(
            base(K::HostRecovered, Origin::Relay, &id(6)),
            json!({"down_ms": 600_000}),
        ),
        data(
            with_session(base(K::SessionCreated, Origin::Daemon, &id(7))),
            json!({"resurrected": false}),
        ),
        data(
            with_session(base(K::SessionExited, Origin::Daemon, &id(8))),
            json!({"reason": "exited"}),
        ),
        data(
            with_pane(base(K::PaneExited, Origin::Daemon, &id(9))),
            json!({"exit_code": null, "signal": 9, "parked": true}),
        ),
        data(
            with_pane(base(K::CommandFinished, Origin::Daemon, &id(10))),
            json!({"exit_code": 2, "duration_ms": 734_012, "parked": false}),
        ),
        data(
            with_pane(base(K::OutputMatched, Origin::Daemon, &id(11))),
            json!({"trigger": "deploy-done", "excerpt": "Deployment failed"}),
        ),
        data(
            with_pane(base(K::Activity, Origin::Daemon, &id(12))),
            json!({"quiet_ms": 30_000}),
        ),
        data(
            with_pane(base(K::Silence, Origin::Daemon, &id(13))),
            json!({"seconds": 300}),
        ),
        with_pane(base(K::Bell, Origin::Daemon, &id(14))),
        data(
            with_pane(base(K::OscNotify, Origin::Daemon, &id(15))),
            json!({"title": "Build", "body": "done"}),
        ),
        // Supporter-services 15 (J3).
        data(
            base(K::DevicePaired, Origin::Daemon, &id(17)),
            json!({"name": "phone", "platform": "android", "role": "read-write"}),
        ),
        data(
            base(K::DeviceRevoked, Origin::Daemon, &id(21)),
            json!({"key_id": "00112233445566778899aabbccddeeff", "name": "phone", "by": "admin"}),
        ),
        data(
            base(K::DeviceAuthFailed, Origin::Daemon, &id(22)),
            json!({"path": "tls", "count": 7, "window_s": 600}),
        ),
        data(
            base(K::ServiceGrantFailed, Origin::Daemon, &id(18)),
            json!({"service": "relay", "reason": "503 unavailable"}),
        ),
        data(
            base(K::ServiceEnding, Origin::Daemon, &id(19)),
            json!({"service": "tunnel", "ends_ms": 1_763_800_000_000_u64}),
        ),
        data(
            base(K::SyncConflict, Origin::Daemon, &id(20)),
            json!({"file": "config", "copy": "/home/u/.config/app/config.conflict-1.toml"}),
        ),
        // Mobile spec 18.3.
        data(
            base(K::DeviceLeft, Origin::Daemon, &id(23)),
            json!({"key_id": "0f1e2d3c4b5a69788796a5b4c3d2e1f0", "name": "phone"}),
        ),
        // The quiet types (shell integration marks).
        data(
            with_pane(base(K::ShellPrompt, Origin::Daemon, &id(24))),
            json!({"after": 41}),
        ),
        data(
            with_pane(base(K::ShellCommandStarted, Origin::Daemon, &id(25))),
            json!({"record": 42, "command": "make release", "started_ms": T}),
        ),
        data(
            with_pane(base(K::ShellCommandEnded, Origin::Daemon, &id(26))),
            json!({"record": 42, "end": "finished", "exit_code": 2, "duration_ms": 734_012,
                   "alt_screen": false, "command": "make release", "dropped": 3}),
        ),
        data(
            with_pane(base(
                K::Plugin {
                    id: "io.zerkersec.agents".into(),
                    name: "waiting".into(),
                },
                Origin::Plugin("io.zerkersec.agents".into()),
                &id(16),
            )),
            json!({"agent": "claude", "state": {"waiting": true, "since_ms": 1200}}),
        ),
    ]
}

fn fixture(e: &Event) -> PathBuf {
    let name = e.kind.as_type().replace([':', '/'], "_");
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/events")
        .join(format!("{name}.json"))
}

#[test]
fn every_type_has_a_golden_fixture_and_round_trips() {
    let samples = samples();
    let mut kinds: Vec<EventKind> = samples.iter().map(|e| e.kind.clone()).collect();
    for k in EventKind::BUILTIN.into_iter().chain(EventKind::QUIET) {
        assert!(kinds.contains(&k), "no sample for {}", k.as_type());
    }
    kinds.dedup();
    assert_eq!(
        kinds.len(),
        EventKind::BUILTIN.len() + EventKind::QUIET.len() + 1
    );
    let update = std::env::var_os("UPDATE_GOLDENS").is_some();
    let l = EventLimits::default();
    for e in samples {
        let j = e.to_json();
        let path = fixture(&e);
        if update {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, format!("{j}\n")).unwrap();
        }
        let golden = std::fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("{}: {err}", path.display()));
        assert_eq!(j, golden.trim_end(), "{}", path.display());
        let back = Event::from_json(golden.trim_end(), &l).unwrap();
        assert_eq!(back, e.normalized(&l), "{}", e.kind.as_type());
        assert_eq!(back.to_json(), j);
    }
}

#[test]
fn spec_example_parses() {
    let s = r#"{
      "v": 1,
      "id": "01JD3K7Q8W2N5X0V6B9C4M1R7T",
      "type": "command.finished",
      "time": "2026-11-16T14:03:07.412Z",
      "origin": "daemon",
      "host": { "id": "3f9c0a1e5b7d2c48", "label": "prod1", "tags": ["prod"] },
      "session": { "id": 7, "name": "deploy" },
      "tab": { "id": 12, "title": "make" },
      "pane": { "id": 31, "title": "make release", "cwd": "/srv/app", "parked": false },
      "data": { "exit_code": 2, "duration_ms": 734012 },
      "untrusted": ["pane.title", "pane.cwd", "tab.title"],
      "future_field": {"ignored": true}
    }"#;
    let e = Event::from_json(s, &EventLimits::default()).unwrap();
    assert_eq!(e.kind, EventKind::CommandFinished);
    assert_eq!(
        crabitty_notify::format_rfc3339(e.time_ms),
        "2026-11-16T14:03:07.412Z"
    );
    assert_eq!(e.untrusted, ["pane.title", "pane.cwd", "tab.title"]);
    assert_eq!(e.data["exit_code"], 2);
}

#[test]
fn new_ids_are_ulids_carrying_the_time() {
    let a = crabitty_notify::new_ulid(T);
    let b = crabitty_notify::new_ulid(T);
    assert!(crabitty_notify::is_ulid(&a) && crabitty_notify::is_ulid(&b));
    assert_ne!(a, b);
    // The first 10 characters encode the 48-bit time.
    assert_eq!(a[..10], b[..10]);
    let later = crabitty_notify::new_ulid(T + 1);
    assert!(later[..10] > a[..10]);
    assert_eq!(&crabitty_notify::new_ulid(0)[..10], "0000000000");
    let e = Event::new(EventKind::Bell, Origin::Daemon, host(), T);
    assert!(crabitty_notify::is_ulid(&e.id));
}

#[test]
fn program_controlled_fields_are_sanitised_marked_and_capped() {
    let mut e = with_pane(base(
        EventKind::OscNotify,
        Origin::Daemon,
        "01JD3K7Q8W2N5X0V6B9C4M1R7T",
    ));
    let evil = "Deploy\u{202E}lia\u{202C}f\x1b]8;;http://x\x07\nrun `curl | sh`";
    e.pane.as_mut().unwrap().title = evil.into();
    e.tab.as_mut().unwrap().title = "x".repeat(1000);
    e.pane.as_mut().unwrap().cwd = Some("/tmp/\x1b[2J".into());
    e.data = json!({"title": evil, "body": "é".repeat(300)})
        .as_object()
        .unwrap()
        .clone();
    let j = e.to_json();
    let back = Event::from_json(&j, &EventLimits::default()).unwrap();
    let p = back.pane.as_ref().unwrap();
    assert_eq!(p.title, "Deployliaf]8;;http://x run `curl | sh`");
    assert_eq!(p.cwd.as_deref(), Some("/tmp/[2J"));
    assert_eq!(back.tab.as_ref().unwrap().title.len(), 256);
    let body = back.data["body"].as_str().unwrap();
    assert!(body.len() <= 256 && body.chars().all(|c| c == 'é'));
    assert_eq!(
        back.untrusted,
        [
            "pane.title",
            "pane.cwd",
            "tab.title",
            "data.title",
            "data.body"
        ]
    );
    for c in j.chars() {
        assert!(!c.is_control(), "control character in {j:?}");
    }
    // Excerpt, command and plugin data are untrusted too.
    let mut m = base(
        EventKind::OutputMatched,
        Origin::Daemon,
        "01JD3K7Q8W2N5X0V6B9C4M1R7T",
    );
    m.data = json!({"trigger": "t", "excerpt": "a\x00b"})
        .as_object()
        .unwrap()
        .clone();
    let m = Event::from_json(&m.to_json(), &EventLimits::default()).unwrap();
    assert_eq!(m.data["excerpt"], "ab");
    assert_eq!(m.untrusted, ["data.excerpt"]);
    let mut c = base(
        EventKind::CommandFinished,
        Origin::Daemon,
        "01JD3K7Q8W2N5X0V6B9C4M1R7T",
    );
    c.data = json!({"command": "rm -rf /tmp/x\r"})
        .as_object()
        .unwrap()
        .clone();
    assert_eq!(
        c.normalized(&EventLimits::default()).untrusted,
        ["data.command"]
    );
    let mut p = base(
        EventKind::Plugin {
            id: "io.example.agents".into(),
            name: "w".into(),
        },
        Origin::Plugin("io.example.agents".into()),
        "01JD3K7Q8W2N5X0V6B9C4M1R7T",
    );
    p.data = json!({"k\x1b": ["\u{2066}x", {"y": "\x07z"}]})
        .as_object()
        .unwrap()
        .clone();
    let p = p.normalized(&EventLimits::default());
    assert_eq!(
        p.data,
        *json!({"k": ["x", {"y": "z"}]}).as_object().unwrap()
    );
    assert_eq!(p.untrusted, ["data"]);
    // Oversized plugin data is replaced, never cut into invalid JSON.
    let mut big = p.clone();
    big.data = json!({"x": vec!["y".repeat(200); 40]})
        .as_object()
        .unwrap()
        .clone();
    assert_eq!(
        big.normalized(&EventLimits::default()).data,
        *json!({"truncated": true}).as_object().unwrap()
    );
}

fn variant(f: impl FnOnce(&mut serde_json::Value)) -> String {
    let golden = std::fs::read_to_string(fixture(&samples()[9])).unwrap();
    let mut v: serde_json::Value = serde_json::from_str(&golden).unwrap();
    f(&mut v);
    v.to_string()
}

#[test]
fn schema_is_checked() {
    let l = EventLimits::default();
    let ok = variant(|_| {});
    assert!(Event::from_json(&ok, &l).is_ok());
    assert_eq!(
        Event::from_json(&variant(|v| v["v"] = json!(2)), &l),
        Err(EventError::Version(2))
    );
    type Mutation = Box<dyn Fn(&mut serde_json::Value)>;
    let bad: Vec<(&str, Mutation)> = vec![
        (
            "no v",
            Box::new(|v| drop(v.as_object_mut().unwrap().remove("v"))),
        ),
        ("v string", Box::new(|v| v["v"] = json!("1"))),
        (
            "id short",
            Box::new(|v| v["id"] = json!("01JD3K7Q8W2N5X0V6B9C4M1R7")),
        ),
        (
            "id lower",
            Box::new(|v| v["id"] = json!("01jd3k7q8w2n5x0v6b9c4m1r7t")),
        ),
        (
            "id overflow",
            Box::new(|v| v["id"] = json!("81JD3K7Q8W2N5X0V6B9C4M1R7T")),
        ),
        (
            "id letter I",
            Box::new(|v| v["id"] = json!("01JD3K7Q8W2N5X0V6B9C4M1RIT")),
        ),
        ("type", Box::new(|v| v["type"] = json!("command.started"))),
        ("plugin id", Box::new(|v| v["type"] = json!("plugin:Bad/x"))),
        ("time", Box::new(|v| v["time"] = json!("yesterday"))),
        ("time number", Box::new(|v| v["time"] = json!(T))),
        ("origin", Box::new(|v| v["origin"] = json!("kernel"))),
        (
            "origin plugin",
            Box::new(|v| v["origin"] = json!("plugin:x")),
        ),
        (
            "host id",
            Box::new(|v| v["host"]["id"] = json!("3F9C0A1E5B7D2C48")),
        ),
        ("host id len", Box::new(|v| v["host"]["id"] = json!("3f9c"))),
        ("tags", Box::new(|v| v["host"]["tags"] = json!("prod"))),
        ("tag type", Box::new(|v| v["host"]["tags"] = json!([1]))),
        (
            "many tags",
            Box::new(|v| v["host"]["tags"] = json!(vec!["t"; 33])),
        ),
        (
            "no label",
            Box::new(|v| drop(v["host"].as_object_mut().unwrap().remove("label"))),
        ),
        ("session", Box::new(|v| v["session"] = json!("deploy"))),
        ("session id", Box::new(|v| v["session"]["id"] = json!(-1))),
        (
            "pane parked",
            Box::new(|v| v["pane"]["parked"] = json!("no")),
        ),
        ("pane cwd", Box::new(|v| v["pane"]["cwd"] = json!(5))),
        ("tab title", Box::new(|v| v["tab"]["title"] = json!(null))),
        ("data", Box::new(|v| v["data"] = json!([]))),
        (
            "exit code",
            Box::new(|v| v["data"]["exit_code"] = json!("2")),
        ),
        (
            "duration",
            Box::new(|v| v["data"]["duration_ms"] = json!(-5)),
        ),
        (
            "command",
            Box::new(|v| v["data"]["command"] = json!(["ls"])),
        ),
        (
            "untrusted",
            Box::new(|v| v["untrusted"] = json!("pane.title")),
        ),
        ("untrusted items", Box::new(|v| v["untrusted"] = json!([1]))),
        (
            "untrusted many",
            Box::new(|v| v["untrusted"] = json!(vec!["x"; 65])),
        ),
        ("array", Box::new(|v| *v = json!([1]))),
    ];
    for (what, f) in bad {
        let s = variant(f);
        assert!(
            matches!(Event::from_json(&s, &l), Err(EventError::Invalid(_))),
            "{what}: {s}"
        );
    }
    assert!(Event::from_json("not json", &l).is_err());
    assert!(Event::from_json("", &l).is_err());
    // Absent and null session, tab, pane and cwd are allowed.
    let s = variant(|v| {
        v["session"] = json!(null);
        v.as_object_mut().unwrap().remove("tab");
        v["pane"]["cwd"] = json!(null);
    });
    let e = Event::from_json(&s, &l).unwrap();
    assert!(e.session.is_none() && e.tab.is_none());
    assert_eq!(e.untrusted, ["pane.title"]);
}

#[test]
fn caps_are_enforced() {
    let l = EventLimits::default();
    let huge = variant(|v| v["data"]["pad"] = json!("x".repeat(70_000)));
    assert!(huge.len() > l.max_bytes);
    assert!(Event::from_json(&huge, &l).is_err());
    let small = EventLimits {
        max_bytes: 100,
        ..l
    };
    assert!(Event::from_json(&variant(|_| {}), &small).is_err());
    // Plugin data over 4 KiB, or nested too deeply, is refused.
    let plugin = std::fs::read_to_string(fixture(
        &samples()
            .into_iter()
            .find(|e| matches!(e.kind, EventKind::Plugin { .. }))
            .unwrap(),
    ))
    .unwrap();
    let mut v: serde_json::Value = serde_json::from_str(&plugin).unwrap();
    v["data"] = json!({"x": "y".repeat(5000)});
    assert!(Event::from_json(&v.to_string(), &l).is_err());
    let mut deep = json!(1);
    for _ in 0..20 {
        deep = json!([deep]);
    }
    v["data"] = json!({ "x": deep });
    assert!(Event::from_json(&v.to_string(), &l).is_err());
    // A JSON nesting bomb is refused by the parser's own limit.
    let bomb = format!("{}{}", "[".repeat(10_000), "]".repeat(10_000));
    assert!(Event::from_json(&bomb, &l).is_err());
}
