//! Output triggers (docs/specs/remote-sessions.md 13.3).

use std::time::{Duration, Instant};

use crabitty_notify::{RuleSet, TriggerSet};

fn load(src: &str) -> (TriggerSet, Vec<String>) {
    let t: toml::Table = src.parse().unwrap();
    let n = t["notify"].as_table().unwrap().clone();
    let (s, d) = TriggerSet::load(&n);
    (s, d.into_iter().map(|d| d.message).collect())
}

#[test]
fn spec_example() {
    let (t, d) = load(
        r#"
[notify]
[[notify.trigger]]
name = "deploy-done"
regex = 'Deployment (succeeded|failed)'
panes = { session_name = "deploy*" }
cooldown = "30s"
[[notify.trigger]]
name = "oom"
regex = '(?i)out of memory'
"#,
    );
    assert!(d.is_empty(), "{d:?}");
    assert_eq!(t.len(), 2);
    assert!(t.applies("deploy-api") && t.applies("other"));
    assert_eq!(t.cooldown("deploy-done"), Duration::from_secs(30));
    assert_eq!(t.cooldown("nope"), Duration::ZERO);
    let m = t.matches("deploy-api", "12:00 Deployment failed on prod1");
    assert_eq!(m.len(), 1);
    assert_eq!(m[0].trigger, "deploy-done");
    assert_eq!(m[0].excerpt, "12:00 Deployment failed on prod1");
    assert!(t.matches("build", "Deployment failed").is_empty());
    let m = t.matches("build", "kernel: Out Of Memory: killed");
    assert_eq!(m[0].trigger, "oom");
    // Both match the same line.
    assert_eq!(
        t.matches("deploy", "Deployment succeeded, out of memory")
            .len(),
        2
    );
    // Only filtered triggers: panes of other sessions pay nothing.
    let (only, _) = load(
        "[notify]\n[[notify.trigger]]\nname = \"x\"\nregex = 'x'\npanes = { session_name = \"ci-*\" }\n",
    );
    assert!(only.applies("ci-1") && !only.applies("dev"));
    assert!(!TriggerSet::default().applies("any"));
    // RuleSet::load parses the same array.
    let t: toml::Table = "[[trigger]]\nname = \"a\"\nregex = 'a'\n".parse().unwrap();
    assert_eq!(RuleSet::load(&t).0.triggers().len(), 1);
}

#[test]
fn excerpts_are_sanitised_and_capped() {
    let (t, _) = load("[notify]\n[[notify.trigger]]\nname = \"e\"\nregex = 'ERROR'\n");
    let m = t.matches("s", "\u{202E}x\tERROR\x07 here");
    assert_eq!(m[0].excerpt, "x ERROR here");
    // A long line: the excerpt starts shortly before the match.
    let line = format!("{}ERROR{}", "a".repeat(1000), "b".repeat(1000));
    let m = t.matches("s", &line);
    let ex = &m[0].excerpt;
    assert!(ex.len() <= 256);
    assert!(
        ex.starts_with(&"a".repeat(64)) && ex[64..].starts_with("ERROR"),
        "{ex}"
    );
    // Multi-byte text is cut at character boundaries.
    let line = format!("{}ERROR{}", "é".repeat(1000), "ü".repeat(1000));
    let ex = &t.matches("s", &line)[0].excerpt;
    assert!(ex.len() <= 256 && ex.contains("ERROR"));
    // Beyond 4 KiB the line is not searched.
    let line = format!("{}ERROR", "x".repeat(4096));
    assert!(t.matches("s", &line).is_empty());
}

#[test]
fn limits_and_invalid_triggers() {
    let mut src = String::from("[notify]\n");
    for i in 0..40 {
        src.push_str(&format!(
            "[[notify.trigger]]\nname = \"t{i}\"\nregex = 'x{i}'\n"
        ));
    }
    let (t, d) = load(&src);
    assert_eq!((t.len(), d.len()), (32, 8));
    for bad in [
        "name = \"x\"",
        "name = \"x\"\nregex = ''",
        "name = \"x\"\nregex = '('",
        "name = \"x\"\nregex = 'a'\nflags = 'i'",
        "name = \"x\"\nregex = 'a'\npanes = { pane_title = \"x\" }",
        "name = \"x\"\nregex = 'a'\npanes = 1",
        "name = \"x\"\nregex = 'a'\ncooldown = \"2d\"",
        "regex = 'a'",
    ] {
        let (t, d) = load(&format!("[notify]\n[[notify.trigger]]\n{bad}\n"));
        assert!(t.is_empty() && d.len() == 1, "{bad}: {d:?}");
    }
    // A regex over the 64 KiB compiled limit is refused.
    let (t, d) = load(
        "[notify]\n[[notify.trigger]]\nname = \"big\"\nregex = '\\w{1000}\\w{1000}\\w{1000}'\n",
    );
    assert!(t.is_empty(), "{d:?}");
    let long = "a".repeat(5000);
    let (t, _) = load(&format!(
        "[notify]\n[[notify.trigger]]\nname = \"x\"\nregex = '{long}'\n"
    ));
    assert!(t.is_empty());
}

#[test]
fn matching_is_linear_on_hostile_input() {
    let (t, d) = load(
        "[notify]\n[[notify.trigger]]\nname = \"r\"\nregex = '(a+)+$'\n[[notify.trigger]]\nname = \"s\"\nregex = '(x|xx)*y'\n",
    );
    assert!(d.is_empty(), "{d:?}");
    let line = "a".repeat(4000) + "!";
    let x = "x".repeat(4096);
    let start = Instant::now();
    for _ in 0..100 {
        assert!(t.matches("s", &line).is_empty());
        assert!(t.matches("s", &x).is_empty());
    }
    assert!(start.elapsed() < Duration::from_secs(10));
}
