//! The Phase 5 tables (`docs/specs/remote-sessions.md` section 21):
//! defaults equal the spec's table key by key, invalid values are errors
//! with a location, hostile files stay bounded, and the lossless editor
//! keeps files with the new tables intact.

use std::time::{Duration, Instant};

use crabitty_config::edit::{self, Edit};
use crabitty_config::remote;
use crabitty_config::units::{ByteSize, Cap, Duration as Dur};
use crabitty_config::{Config, Diagnostic, Layer, SETTINGS, Severity, parse_str, scope_of};

/// The schema block of section 21, kept as a fixture beside the tests.
const SCHEMA: &str = include_str!("fixtures/schema-phase5.toml");

/// The TOML block of section 21.
fn spec_block() -> String {
    SCHEMA.to_owned()
}

fn load(text: &str) -> Config {
    match parse_str(text, Layer::User) {
        Ok(l) => {
            assert!(l.warnings.is_empty(), "{text}\n{:#?}", l.warnings);
            l.config
        }
        Err(r) => panic!("{text}\nrejected: {:#?}", r.diagnostics),
    }
}

fn errors(text: &str) -> Vec<Diagnostic> {
    match parse_str(text, Layer::User) {
        Ok(l) => panic!("{text}\naccepted: {:#?}", l.config),
        Err(r) => r
            .diagnostics
            .into_iter()
            .filter(|d| d.severity == Severity::Error)
            .collect(),
    }
}

// ------------------------------------------------------------ defaults

/// The spec's block, without what is an example rather than a default: the
/// `[session.host."prod1"]` table and the `[[notify.*]]` headers.
fn spec_defaults_text() -> String {
    let mut out = String::new();
    let mut skipping = false;
    for line in spec_block().lines() {
        let t = line.trim_start();
        if t.starts_with('[') {
            skipping = t.starts_with("[session.host.") || t.starts_with("[[");
        }
        if !skipping {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

#[test]
fn the_spec_block_parses_to_the_defaults() {
    let text = spec_defaults_text();
    let mut c = load(&text);
    // `[client.prefix_keys] "d" = "detach"` restates a default key.
    assert_eq!(
        c.client.prefix_keys.get("d").map(|a| a.as_str()),
        Some("detach")
    );
    assert_eq!(
        c.client.effective_prefix_keys(),
        Config::default().client.effective_prefix_keys()
    );
    c.client.prefix_keys.clear();
    assert_eq!(c, Config::default());
}

#[test]
fn every_key_of_the_spec_block_is_a_setting_with_the_default_value() {
    let text = spec_defaults_text();
    let table: toml::Table = toml::from_str(&text).unwrap();
    let defaults = edit::config_table(&Config::default()).unwrap();
    let parsed = edit::config_table(&load(&text)).unwrap();
    let mut leaves = Vec::new();
    fn walk(prefix: &str, t: &toml::Table, out: &mut Vec<String>) {
        for (k, v) in t {
            let path = if prefix.is_empty() {
                k.clone()
            } else {
                format!("{prefix}.{k}")
            };
            match v {
                toml::Value::Table(sub) if scope_of(&path).is_none() => walk(&path, sub, out),
                _ => out.push(path),
            }
        }
    }
    walk("", &table, &mut leaves);
    assert_eq!(leaves.len(), 46, "{leaves:?}");
    for path in &leaves {
        assert!(scope_of(path).is_some(), "{path} is not a setting");
        if path == "client.prefix_keys" {
            continue;
        }
        assert_eq!(
            edit::lookup(&parsed, path),
            edit::lookup(&defaults, path),
            "{path}"
        );
    }
    // And the other way: every Phase 5 key is in the spec's block (the
    // examples left out above aside).
    for s in SETTINGS {
        let phase5 = [
            "session.",
            "sessiond.",
            "client.",
            "notify.",
            "relay.",
            "tmux.",
        ]
        .iter()
        .any(|p| s.path.starts_with(p));
        let example = matches!(
            s.path,
            "session.host" | "notify.rule" | "notify.channel" | "notify.trigger"
        );
        // Phase 6 keys in the Phase 5 tables (supporter-services spec 19;
        // `tests/phase6.rs` checks them against that block).
        let phase6 = s.path.starts_with("sessiond.listen.") || s.path == "notify.accept_managed";
        if phase6 {
            continue;
        }
        // Later keys in the Phase 5 tables: the ones for programs that
        // control a session (`tests/control_keys.rs`).
        let control = s.path.starts_with("sessiond.control.")
            || matches!(
                s.path,
                "sessiond.limits.control_per_session" | "sessiond.limits.control"
            );
        if control {
            continue;
        }
        // The limits of programs that follow screens
        // (`tests/screen_watch_keys.rs`).
        if s.path.starts_with("sessiond.limits.screen_watch.") {
            continue;
        }
        // The switch that starts the daemon at login, added later
        // (`at_login` in the session transport crate tests it).
        if s.path == "sessiond.start_at_login" {
            continue;
        }
        // The commands this computer runs for the status bars of its
        // sessions, added later (`tests/status_bar.rs`).
        if s.path == "sessiond.status_command" || s.path.starts_with("sessiond.status_command.") {
            continue;
        }
        // Focus that follows the pointer in the in-terminal client, added
        // later (`spec_defaults_spelled_out` checks its default).
        if s.path == "client.focus_follows_mouse" {
            continue;
        }
        if phase5 && !example {
            assert!(
                leaves.iter().any(|l| l == s.path),
                "{} not in spec 21",
                s.path
            );
        }
    }
}

#[test]
fn spec_defaults_spelled_out() {
    let c = Config::default();
    assert_eq!(c.session.lost_after, Dur::from_secs(15));
    assert_eq!(c.session.snapshot_history_rows, 1000);
    assert_eq!(c.session.subscribe, remote::Subscribe::All);
    assert!(c.session.reattach_banner);
    assert!(c.session.host.is_empty());
    assert_eq!(c.sessiond.size_policy, remote::SizePolicy::Smallest);
    assert_eq!(c.sessiond.exit_when_idle, Dur::from_secs(60));
    assert_eq!(c.sessiond.output_ring, ByteSize::mib(4));
    assert!(!c.sessiond.persist_scrollback);
    assert_eq!(c.sessiond.resurrect, remote::Resurrect::Shells);
    assert_eq!(c.sessiond.dormant_days, 7);
    assert!(c.sessiond.default_persistent);
    assert_eq!(c.sessiond.host_label, "");
    assert!(c.sessiond.host_tags.is_empty());
    assert!(c.sessiond.plugins);
    let l = &c.sessiond.limits;
    assert_eq!(
        (
            l.sessions,
            l.panes_per_session,
            l.panes,
            l.tabs_per_session,
            l.clients_per_session,
            l.clients,
            l.pending_connections,
            l.event_rate
        ),
        (64, 256, 1024, 128, 16, 64, 16, 100)
    );
    assert_eq!(l.image_budget, ByteSize::gib(1));
    assert_eq!(c.client.prefix, "ctrl+b");
    assert_eq!(c.client.status, remote::StatusPosition::Bottom);
    assert!(c.client.direct_bindings && c.client.copy_on_select);
    // Off by default: while on, the outer terminal reports every pointer
    // move, which a person has to choose.
    assert!(!c.client.focus_follows_mouse);
    assert_eq!(c.client.bell, remote::Bell::Forward);
    assert!(!c.client.desktop_notifications);
    assert_eq!(
        c.client.effective_prefix_keys()["d"].as_str(),
        "detach",
        "the detach key"
    );
    let caps = &c.client.caps;
    assert_eq!(
        [
            caps.truecolor,
            caps.kitty_keyboard,
            caps.kitty_graphics,
            caps.hyperlinks
        ],
        [Cap::Auto; 4]
    );
    assert_eq!(caps.osc52, Cap::On);
    assert_eq!(c.notify.long_command, Dur::from_secs(10));
    assert!(c.notify.default_rules && !c.notify.log_text);
    assert!(c.notify.rules_table().is_empty());
    assert_eq!(c.relay.url, "");
    assert_eq!(c.relay.interval, Dur::from_secs(60));
    assert_eq!(c.relay.deadline, Dur::from_secs(180));
    assert!(!c.relay.alert_on_clean_stop && !c.relay.allow_http_private);
    assert_eq!(c.tmux.path, "tmux");
    assert!(c.tmux.adopt.is_empty());
    assert_eq!(c.tmux.pause_after, Dur::from_secs(5));
    assert_eq!(c.colors.letterbox, None);
    let p = crabitty_config::model::Profile::default();
    assert!(!p.persistent);
    assert_eq!(p.monitor, remote::ProfileMonitor::default());
    assert!(!p.monitor.activity && p.monitor.silence == 0);
}

#[test]
fn the_raw_arrays_reach_the_notify_crate_unchanged() {
    let block = spec_block();
    // Section 13.1's rule, 14.1's channel and 13.3's trigger.
    let text = r##"
[[notify.rule]]
name = "Slack when away"
events = ["command.finished", "session.exited", "host.unreachable", "plugin:io.zerkersec.agents/*"]
when.any = [{ session_focused = false }, { app_running = false }, { idle_minutes_gte = 10 }]
when.all = [{ exit_code_ne = 0 }, { host_tag = "prod" }]
when.none = [{ time_window = { from = "22:00", to = "07:00" } }]
channels = ["slack-ops"]
cooldown = "2m"
include_command = false

[[notify.channel]]
name = "slack-ops"
kind = "slack"
secret = "slack-ops-webhook"
rate_limit = "30/h"
template = "short"
[notify.channel.options]
channel = "#ops"

[[notify.trigger]]
name = "deploy-done"
regex = 'Deployment (succeeded|failed)'
panes = { session_name = "deploy*" }
cooldown = "30s"
"##;
    assert!(block.contains("[[notify.rule]]"));
    let c = load(text);
    let want: toml::Table = toml::from_str(text).unwrap();
    let want = want["notify"].as_table().unwrap().clone();
    assert_eq!(c.notify.rules_table(), want);
    // Unknown keys inside an entry are the notify crate's business: no
    // warning here.
    let c = load("[[notify.rule]]\nfrobnicate = 1\n");
    assert_eq!(
        c.notify.rule.entries()[0]["frobnicate"].as_integer(),
        Some(1)
    );
}

// ------------------------------------------------------------ invalid values

#[test]
fn invalid_values_are_errors_with_their_location() {
    // (file, message fragment, line)
    let cases: &[(&str, &str, u32)] = &[
        (
            "session.lost_after = \"1s\"",
            "`session.lost_after` must be between \"5s\" and \"300s\", found \"1s\"",
            1,
        ),
        ("session.lost_after = \"15\"", "expected a duration like", 1),
        ("session.lost_after = 15", "expects a duration string", 1),
        (
            "session.snapshot_history_rows = 10001",
            "must be between 0 and 10000",
            1,
        ),
        (
            "session.subscribe = \"some\"",
            "must be one of \"all\" or \"visible\"",
            1,
        ),
        (
            "[session.host.\"-oProxyCommand=x\"]\nread_only = true",
            "must not start with `-`",
            1,
        ),
        (
            "[session.host.prod]\n\nremote_command = \"x; rm -rf ~\"",
            "may contain only letters",
            3,
        ),
        (
            "[session.host.prod]\nremote_command = \"bin/x\"",
            "absolute path",
            2,
        ),
        (
            "[session.host.prod]\nread_only = \"no\"",
            "expects true or false",
            2,
        ),
        ("session.host = 1", "expects a table of SSH host tables", 1),
        (
            "sessiond.size_policy = \"fixed:80x24\"",
            "\"smallest\", \"active\" or \"largest\"",
            1,
        ),
        (
            "sessiond.output_ring = \"128MiB\"",
            "between \"64KiB\" and \"64MiB\", found \"128MiB\"",
            1,
        ),
        ("sessiond.output_ring = \"4MB\"", "expected a size like", 1),
        (
            "sessiond.exit_when_idle = \"25h\"",
            "between \"0s\" and \"86400s\"",
            1,
        ),
        ("sessiond.dormant_days = 366", "between 0 and 365", 1),
        (
            "sessiond.host_label = \"a\\u0007b\"",
            "control characters",
            1,
        ),
        ("sessiond.host_tags = [\"a b\"]", "white space", 1),
        ("sessiond.host_tags = [1]", "expects an array of strings", 1),
        (
            "[sessiond.limits]\nsessions = 1025",
            "between 1 and 1024",
            2,
        ),
        ("[sessiond.limits]\nclients = 0", "between 1 and 256", 2),
        ("[sessiond.limits]\npanes = 4097", "between 1 and 4096", 2),
        (
            "[sessiond.limits]\nimage_budget = \"5GiB\"",
            "between \"16MiB\" and \"4GiB\"",
            2,
        ),
        (
            "[sessiond.limits]\nevent_rate = 1001",
            "between 1 and 1000",
            2,
        ),
        ("client.prefix = \"ctrl+nope\"", "a key chord is", 1),
        ("client.prefix = \"\"", "a key chord is", 1),
        (
            "client.status = \"left\"",
            "\"top\", \"bottom\" or \"off\"",
            1,
        ),
        ("client.bell = \"loud\"", "\"forward\" or \"ignore\"", 1),
        (
            "client.caps.truecolor = \"yes\"",
            "must be \"auto\", true or false",
            1,
        ),
        (
            "client.caps.osc52 = 1",
            "expects \"auto\", true or false",
            1,
        ),
        (
            "[client.prefix_keys]\n\"d\" = \"explode\"",
            "expected an action",
            2,
        ),
        (
            "[client.prefix_keys]\n\"ctrl+\" = \"detach\"",
            "a key chord is",
            2,
        ),
        ("notify.long_command = \"2d\"", "expected a duration", 1),
        ("notify.rule = 1", "expects an array of tables", 1),
        ("notify.rule = [1]", "entries must be tables", 1),
        ("[[notify.rule]]\nx = nan", "must be finite", 2),
        ("[[notify.trigger]]\nregex = \"a\\u0000\"", "NUL", 2),
        (
            "relay.url = \"ftp://relay\"",
            "must start with https:// or http://",
            1,
        ),
        ("relay.url = \"https://u:p@relay\"", "user name", 1),
        (
            "relay.interval = \"500ms\"",
            "between \"1s\" and \"3600s\"",
            1,
        ),
        (
            "relay.interval = \"60s\"\nrelay.deadline = \"90s\"",
            "must be at least twice `relay.interval`",
            0,
        ),
        ("tmux.path = \"\"", "1 to 4096 bytes", 1),
        (
            "tmux.adopt = [\"*\", \"main\"]",
            "must be the only entry",
            1,
        ),
        ("tmux.adopt = [\"\"]", "1 to 64 bytes", 1),
        (
            "tmux.pause_after = \"0s\"",
            "between \"1s\" and \"3600s\"",
            1,
        ),
        ("colors.letterbox = \"red\"", "colors.letterbox", 1),
        (
            "[profile.p]\nmonitor = { silence = 90000 }",
            "between 0 and 86400",
            2,
        ),
        (
            "[profile.p]\npersistent = \"yes\"",
            "expects true or false",
            2,
        ),
        ("[profile.p]\nmonitor = 5", "expects a table like", 2),
    ];
    for (text, fragment, line) in cases {
        let errs = errors(text);
        assert!(
            errs.iter().any(|d| d.message.contains(fragment)),
            "{text:?}: no error containing {fragment:?} in {errs:#?}"
        );
        let d = errs.iter().find(|d| d.message.contains(fragment)).unwrap();
        assert_eq!(d.line, *line, "{text:?}: {d:?}");
    }
}

#[test]
fn unknown_keys_in_new_tables_are_warnings() {
    let l = parse_str(
        "[session.host.prod]\nread_onyl = true\n[client]\nprefx = \"ctrl+a\"\n[profile.p]\nmonitor = { loud = true }",
        Layer::User,
    )
    .unwrap();
    let msgs: Vec<&str> = l.warnings.iter().map(|w| w.message.as_str()).collect();
    assert_eq!(msgs.len(), 3, "{msgs:#?}");
    assert!(msgs[0].contains("read_onyl"), "{msgs:#?}");
    assert!(
        msgs[1].contains("did you mean `client.prefix`"),
        "{msgs:#?}"
    );
    assert!(msgs[2].contains("monitor.loud"), "{msgs:#?}");
}

#[test]
fn accepted_spellings() {
    let c = load(
        r#"
client.caps.truecolor = true
client.caps.kitty_keyboard = "false"
client.caps.hyperlinks = "true"
client.prefix = "none"
session.lost_after = "300s"
sessiond.exit_when_idle = "24h"
notify.long_command = "1500ms"
sessiond.output_ring = "65536B"
tmux.adopt = ["*"]
relay.url = "http://127.0.0.1:8787"
relay.interval = "1s"
relay.deadline = "3s"
"#,
    );
    assert_eq!(c.client.caps.truecolor, Cap::On);
    assert_eq!(c.client.caps.kitty_keyboard, Cap::Off);
    assert_eq!(c.client.caps.hyperlinks, Cap::On);
    assert!(c.client.prefix_disabled());
    assert_eq!(c.sessiond.exit_when_idle, Dur::from_secs(86_400));
    assert_eq!(c.notify.long_command.as_millis(), 1500);
    assert_eq!(c.sessiond.output_ring, ByteSize::kib(64));
    assert_eq!(c.relay.deadline.as_std(), Duration::from_secs(3));
}

#[test]
fn the_relay_rule_holds_across_layers() {
    // A deadline from one layer and an interval from another are checked
    // together on the merged result.
    let dir = std::env::temp_dir().join(format!("cfg-relay-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let user = dir.join("user.toml");
    std::fs::write(&user, "relay.deadline = \"100s\"\n").unwrap();
    let mut sources = crabitty_config::Sources {
        user: Some(user),
        ..Default::default()
    };
    assert!(crabitty_config::load(&sources).is_err(), "100s < 2 × 60s");
    sources.overrides.push("relay.interval=\"50s\"".into());
    let c = crabitty_config::load(&sources).unwrap().config;
    assert_eq!(c.relay.interval, Dur::from_secs(50));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn validate_checks_the_new_tables_of_a_decoded_config() {
    type Mutation = Box<dyn Fn(&mut Config)>;
    let cases: Vec<Mutation> = vec![
        Box::new(|c| c.session.lost_after = Dur::from_secs(1)),
        Box::new(|c| c.session.snapshot_history_rows = 10_001),
        Box::new(|c| {
            c.session.host.insert("-x".into(), Default::default());
        }),
        Box::new(|c| {
            c.session.host.insert(
                "ok".into(),
                remote::SessionHost {
                    remote_command: Some("$(id)".into()),
                    read_only: false,
                },
            );
        }),
        Box::new(|c| c.sessiond.output_ring = ByteSize::gib(1)),
        Box::new(|c| c.sessiond.dormant_days = 400),
        Box::new(|c| c.sessiond.host_label = "x".repeat(256)),
        Box::new(|c| c.sessiond.host_tags = vec!["t".into(); 33]),
        Box::new(|c| c.sessiond.limits.sessions = 0),
        Box::new(|c| c.sessiond.limits.image_budget = ByteSize::gib(5)),
        Box::new(|c| c.client.prefix = "ctrl+".into()),
        Box::new(|c| {
            c.client
                .prefix_keys
                .insert("".into(), remote::ClientAction::parse("detach").unwrap());
        }),
        Box::new(|c| c.notify.long_command = Dur::from_secs(90_000)),
        Box::new(|c| c.notify.trigger = remote::RawTables(vec![toml::Table::new(); 33])),
        Box::new(|c| c.relay.url = "gopher://x".into()),
        Box::new(|c| c.relay.deadline = Dur::from_secs(60)),
        Box::new(|c| c.tmux.path = String::new()),
        Box::new(|c| c.tmux.adopt = vec!["*".into(), "a".into()]),
        Box::new(|c| c.tmux.pause_after = Dur::ZERO),
        Box::new(|c| {
            c.profile.insert(
                "p".into(),
                crabitty_config::model::Profile {
                    monitor: remote::ProfileMonitor {
                        activity: false,
                        silence: 100_000,
                    },
                    ..Default::default()
                },
            );
        }),
    ];
    for (i, f) in cases.iter().enumerate() {
        let mut c = Config::default();
        f(&mut c);
        assert!(crabitty_config::validate(&c).is_err(), "case {i}");
    }
}

// ------------------------------------------------------------ hostile files

/// Every hostile file is answered (accepted or rejected) quickly; nothing
/// in it grows without bound.
fn bounded(text: &str) -> Result<Config, Vec<Diagnostic>> {
    let t = Instant::now();
    let r = parse_str(text, Layer::User);
    assert!(
        t.elapsed() < Duration::from_secs(10),
        "{} bytes took {:?}",
        text.len(),
        t.elapsed()
    );
    match r {
        Ok(l) => Ok(l.config),
        Err(r) => {
            assert!(r.diagnostics.len() <= 101, "{}", r.diagnostics.len());
            Err(r.diagnostics)
        }
    }
}

fn rejected_with(text: &str, fragment: &str) {
    match bounded(text) {
        Ok(_) => panic!("accepted"),
        Err(d) => assert!(
            d.iter().any(|d| d.message.contains(fragment)),
            "{fragment:?} not in {d:#?}"
        ),
    }
}

#[test]
fn hostile_counts_are_refused() {
    let mut hosts = String::new();
    for i in 0..257 {
        hosts.push_str(&format!("[session.host.h{i}]\nread_only = true\n"));
    }
    rejected_with(&hosts, "at most 256 are allowed");

    let mut keys = String::from("[client.prefix_keys]\n");
    for i in 0..257u32 {
        let c = char::from_u32(0x4e00 + i).unwrap();
        keys.push_str(&format!("\"{c}\" = \"detach\"\n"));
    }
    rejected_with(&keys, "at most 256 are allowed");

    for (name, max) in [("rule", 256), ("channel", 64), ("trigger", 32)] {
        let mut text = String::new();
        for i in 0..=max {
            text.push_str(&format!("[[notify.{name}]]\nname = \"n{i}\"\n"));
        }
        rejected_with(&text, &format!("at most {max} are allowed"));
        // Exactly the maximum is fine.
        let ok: String = (0..max)
            .map(|i| format!("[[notify.{name}]]\nname = \"n{i}\"\n"))
            .collect();
        bounded(&ok).unwrap();
    }

    let tags: Vec<String> = (0..33).map(|i| format!("\"t{i}\"")).collect();
    rejected_with(
        &format!("sessiond.host_tags = [{}]", tags.join(",")),
        "at most 32 are allowed",
    );
    let names: Vec<String> = (0..65).map(|i| format!("\"s{i}\"")).collect();
    rejected_with(
        &format!("tmux.adopt = [{}]", names.join(",")),
        "at most 64 are allowed",
    );
}

#[test]
fn hostile_depth_is_refused() {
    // Inline arrays one level past the limit.
    let deep = format!(
        "[[notify.rule]]\nx = {}1{}\n",
        "[".repeat(remote::RAW_MAX_DEPTH),
        "]".repeat(remote::RAW_MAX_DEPTH)
    );
    rejected_with(&deep, "nested at most");
    // At the limit is accepted.
    let ok = format!(
        "[[notify.rule]]\nx = {}1{}\n",
        "[".repeat(remote::RAW_MAX_DEPTH - 1),
        "]".repeat(remote::RAW_MAX_DEPTH - 1)
    );
    bounded(&ok).unwrap();
    // Dotted keys and sub-tables nest too.
    let dotted = format!(
        "[[notify.rule]]\n{} = 1\n",
        (0..remote::RAW_MAX_DEPTH + 1)
            .map(|i| format!("k{i}"))
            .collect::<Vec<_>>()
            .join(".")
    );
    rejected_with(&dotted, "nested at most");
    let tables = format!(
        "[[notify.channel]]\nname = \"x\"\n[notify.channel.{}]\nv = 1\n",
        (0..remote::RAW_MAX_DEPTH)
            .map(|i| format!("k{i}"))
            .collect::<Vec<_>>()
            .join(".")
    );
    rejected_with(&tables, "nested at most");
    // Inline nesting past the TOML parser's own limit is a parse error,
    // not a crash.
    let very = format!(
        "[[notify.rule]]\nx = {}1{}\n",
        "[".repeat(5000),
        "]".repeat(5000)
    );
    assert!(bounded(&very).is_err());
}

#[test]
fn hostile_sizes_are_refused() {
    let long = "x".repeat(remote::RAW_MAX_STRING_BYTES + 1);
    rejected_with(
        &format!("[[notify.rule]]\nname = \"{long}\"\n"),
        "a string is at most",
    );
    rejected_with(
        &format!("[[notify.rule]]\n\"{long}\" = 1\n"),
        "a key is too long",
    );
    let many: Vec<String> = (0..remote::RAW_MAX_NODES).map(|i| i.to_string()).collect();
    rejected_with(
        &format!("[[notify.rule]]\nevents = [{}]\n", many.join(",")),
        "at most 1024 values",
    );
    rejected_with(
        &format!("sessiond.host_label = \"{}\"", "x".repeat(256)),
        "at most 255 bytes",
    );
    rejected_with(
        &format!(
            "[session.host.prod]\nremote_command = \"/{}\"",
            "x".repeat(1024)
        ),
        "1 to 1024 bytes",
    );
    rejected_with(
        &format!("[session.host.\"{}\"]\nread_only = true", "a".repeat(256)),
        "1 to 255 bytes",
    );
    rejected_with(
        &format!("relay.url = \"https://{}\"", "a".repeat(2048)),
        "at most 2048 bytes",
    );
    rejected_with(
        &format!(
            "[client.prefix_keys]\n\"ctrl+{}\" = \"detach\"",
            "a".repeat(80)
        ),
        "a key chord is",
    );
    // A file at the size cap full of valid rules loads within the bound.
    let rule = "[[notify.rule]]\nname = \"r\"\nevents = [\"command.finished\"]\n\
                when.any = [{ session_focused = false }, { idle_minutes_gte = 10 }]\n\
                channels = [\"a\", \"b\"]\ncooldown = \"2m\"\n";
    let text: String = std::iter::repeat_n(rule, 256).collect();
    assert_eq!(bounded(&text).unwrap().notify.rule.entries().len(), 256);
}

// ------------------------------------------------------------ the editor

const CORPUS: &str = include_str!("edit-corpus/phase5.toml");

fn corpus() -> String {
    CORPUS.replace("\r\n", "\n")
}

fn apply(original: &str, edits: &[Edit]) -> String {
    edit::apply_edits(original, edits).unwrap_or_else(|e| panic!("{edits:?} failed: {e}"))
}

/// `original` with the one occurrence of `from` replaced by `to`.
fn replaced(original: &str, from: &str, to: &str) -> String {
    assert_eq!(original.matches(from).count(), 1, "{from:?}");
    original.replacen(from, to, 1)
}

#[test]
fn the_phase5_corpus_loads_and_survives_no_edits() {
    let text = corpus();
    let c = load(&text);
    assert_eq!(c.session.host.len(), 2);
    assert_eq!(c.notify.rule.entries().len(), 2);
    assert_eq!(c.notify.channel.entries().len(), 1);
    assert_eq!(c.notify.trigger.entries().len(), 1);
    assert!(c.profile["work"].persistent);
    assert_eq!(apply(&text, &[]), text);
}

#[test]
fn edits_change_only_their_bytes() {
    let text = corpus();
    let cases: Vec<(Vec<Edit>, String)> = vec![
        (
            vec![Edit::set("sessiond.limits.sessions", 32i64)],
            replaced(&text, "sessions = 16", "sessions = 32"),
        ),
        (
            vec![Edit::set("session.lost_after", "30s")],
            replaced(&text, "lost_after = \"15s\"", "lost_after = \"30s\""),
        ),
        (
            vec![Edit::set_in(
                &["session", "host", "prod1", "read_only"],
                true,
            )],
            replaced(
                &text,
                "remote_command = \"~/.local/bin/myterm\"\nread_only = false",
                "remote_command = \"~/.local/bin/myterm\"\nread_only = true",
            ),
        ),
        (
            vec![Edit::set("client.caps.osc52", "false")],
            replaced(&text, "caps.osc52 = \"auto\"", "caps.osc52 = \"false\""),
        ),
        (
            vec![Edit::set_in(&["client", "prefix_keys", "y"], "copy_mode")],
            replaced(&text, "\"y\" = \"detach\"", "\"y\" = \"copy_mode\""),
        ),
        (
            vec![Edit::set("tmux.pause_after", "10s")],
            replaced(&text, "pause_after = \"5s\"", "pause_after = \"10s\""),
        ),
        (
            vec![Edit::set("colors.letterbox", "#202020")],
            replaced(&text, "letterbox = \"#141414\"", "letterbox = \"#202020\""),
        ),
        (
            vec![Edit::set_in(&["profile", "work", "persistent"], false)],
            replaced(&text, "persistent = true", "persistent = false"),
        ),
    ];
    for (edits, want) in cases {
        let got = apply(&text, &edits);
        assert_eq!(got, want, "{edits:?}");
        load(&got);
        // The raw arrays are untouched.
        let tail = &text[text.find("[[notify.rule]]").unwrap()..text.find("[relay]").unwrap()];
        assert!(got.contains(tail), "{edits:?}");
    }
}

#[test]
fn new_keys_and_tables_are_added_and_removed_cleanly() {
    let text = corpus();
    // A new host table.
    let got = apply(
        &text,
        &[Edit::set_in(
            &["session", "host", "new.example", "remote_command"],
            "/opt/x/bin/x",
        )],
    );
    let c = load(&got);
    assert_eq!(
        c.session.host["new.example"].remote_command.as_deref(),
        Some("/opt/x/bin/x")
    );
    let raw = &text[text.find("[[notify.rule]]").unwrap()..text.find("[relay]").unwrap()];
    assert!(got.contains(raw), "{got}");
    // Unset and reset round trip to the original.
    let removed = apply(&got, &[Edit::unset_in(&["session", "host", "new.example"])]);
    assert_eq!(load(&removed), load(&text));
    // Relay url removed: back to the default.
    let got = apply(&text, &[Edit::unset("relay.url")]);
    assert_eq!(load(&got).relay.url, "");
    // A key the file lacks, in an existing table.
    let got = apply(&text, &[Edit::set("sessiond.dormant_days", 3i64)]);
    assert_eq!(load(&got).sessiond.dormant_days, 3);
    // A table the file lacks.
    let got = apply(
        "font.size = 12\n",
        &[Edit::set("client.caps.truecolor", "true")],
    );
    assert_eq!(load(&got).client.caps.truecolor, Cap::On);
    assert!(got.starts_with("font.size = 12\n"), "{got}");
}

#[test]
fn invalid_edits_are_refused_and_change_nothing() {
    let text = corpus();
    for e in [
        Edit::set("sessiond.limits.sessions", 5000i64),
        Edit::set("session.lost_after", "forever"),
        Edit::set("client.prefix", "ctrl+nope"),
        Edit::set("relay.deadline", "10s"),
        Edit::set_in(&["session", "host", "-bad", "read_only"], true),
        Edit::set_in(&["client", "prefix_keys", "y"], "explode"),
    ] {
        assert!(
            edit::apply_edits(&text, std::slice::from_ref(&e)).is_err(),
            "{e:?}"
        );
    }
}
