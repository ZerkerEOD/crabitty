//! The redaction corpus (true and false positives in
//! `tests/redaction-corpus/`), markers that never carry the secret, user
//! patterns with their bounds, and a time bound on hostile input.

use std::time::Instant;

use hermitty_plugin_audit_log::redact::{MARK_PREFIX, Redactor};

fn corpus(name: &str) -> Vec<String> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/redaction-corpus")
        .join(name);
    std::fs::read_to_string(p)
        .unwrap()
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_owned)
        .collect()
}

#[test]
fn true_positives() {
    let r = Redactor::builtin();
    let mut n = 0;
    let mut failures = Vec::new();
    for line in corpus("positive.txt") {
        let (rule, marked) = line.split_once('\t').unwrap();
        let mut secrets = Vec::new();
        let mut input = String::new();
        let mut rest = marked;
        while let Some(a) = rest.find('«') {
            input.push_str(&rest[..a]);
            let after = &rest[a + '«'.len_utf8()..];
            let b = after.find('»').unwrap();
            secrets.push(after[..b].to_owned());
            input.push_str(&after[..b]);
            rest = &after[b + '»'.len_utf8()..];
        }
        input.push_str(rest);
        let prefix = &marked[..marked.find('«').unwrap()];
        let out = r.redact(&input);
        let leaked: Vec<&String> = secrets.iter().filter(|s| out.text.contains(*s)).collect();
        if !leaked.is_empty()
            || !out.rules.iter().any(|x| x == rule)
            || !out.text.starts_with(prefix)
        {
            failures.push(format!("{input}\n  -> {} {:?}", out.text, out.rules));
        }
        assert!(out.text.contains(MARK_PREFIX));
        n += 1;
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    println!("{n} true positives redacted");
    assert!(n >= 45);
}

#[test]
fn false_positives_stay_unchanged() {
    let r = Redactor::builtin();
    let mut failures = Vec::new();
    let mut n = 0;
    for line in corpus("negative.txt") {
        let out = r.redact(&line);
        if out.text != line {
            failures.push(format!("{line}\n  -> {} {:?}", out.text, out.rules));
        }
        n += 1;
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    println!("{n} false-positive candidates unchanged");
}

#[test]
fn markers_name_the_rule_never_the_secret() {
    let r = Redactor::builtin();
    let out = r.redact("A_TOKEN=one B_TOKEN=two curl -u u:three https://four:five@x");
    for s in ["one", "two", "three", "five"] {
        assert!(
            !out.text.contains(&format!("={s}")) && !out.text.contains(&format!(":{s}")),
            "{}",
            out.text
        );
    }
    assert!(out.text.contains("[REDACTED:env-assignment]"));
    assert_eq!(
        out.rules,
        vec!["env-assignment", "user-password", "url-password"],
        "{}",
        out.text
    );
}

#[test]
fn hostile_input_is_bounded_in_time() {
    // Long runs that make backtracking engines explode; the `regex` crate
    // matches in linear time.
    let r = Redactor::builtin();
    let (user, rejected) = Redactor::with_user(&[
        "(a+)+$".to_owned(),
        "(x|x)*y".to_owned(),
        r"(?P<s>(\w+\s?)+)!".to_owned(),
    ]);
    assert!(rejected.is_empty(), "{rejected:?}");
    let inputs = [
        "a".repeat(60_000),
        format!("{}z", "x".repeat(60_000)),
        "--password ".repeat(6000),
        "A=".repeat(30_000),
        format!("curl {}", " -u".repeat(20_000)),
        "-----BEGIN PRIVATE KEY-----".repeat(2000),
    ];
    let t = Instant::now();
    for i in &inputs {
        let _ = r.redact(i);
        let _ = user.redact(i);
    }
    let el = t.elapsed();
    println!("hostile inputs: {el:?}");
    assert!(el.as_secs() < 30, "{el:?}");
}
