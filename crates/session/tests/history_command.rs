//! `history` through the session executable in a private root (home, XDG
//! folders and a fake `ssh` of its own; never the person's audit log,
//! keyring or `~/.ssh`): a computer that needs a password ends within its
//! deadline with exit 6 and `ssh` was told never to ask, nothing to read
//! is exit 4, usage errors are exit 2, shared accounts are refused with
//! exit 7, and every JSON line keeps its schema.
//!
//! Unix only, as the other end-to-end tests (the fake `ssh` is a shell
//! script).
#![cfg(unix)]

#[macro_use]
mod support;

use std::time::{Duration, Instant};

use support::{Root, validate_json};

const SCHEMA: &str = include_str!("../src/ctl/history-schema.json");

fn json_lines(text: &str) -> Vec<serde_json::Value> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| validate_json(SCHEMA, l))
        .collect()
}

#[test]
fn a_computer_that_needs_a_password_ends_in_time_without_asking() {
    // Broken, the command would wait for a password (no prompt can be
    // answered from a script), run ssh without batch mode or a connect
    // timeout, or end with an exit status that does not say a computer
    // could not be reached.
    needs_tools!();
    let root = Root::new("");
    let started = Instant::now();
    let r = root.ctl(&["history", "search", "--on", "needpw", "--no-local"]);
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(r.code, 6, "{r}");
    assert!(r.stderr.contains("needpw"), "{r}");
    let log = std::fs::read_to_string(root.dir.join("ssh.log")).unwrap_or_default();
    assert!(log.contains("BatchMode=yes"), "{log}");
    assert!(log.contains("ConnectTimeout=4"), "{log}");
    assert!(log.contains("-- needpw"), "{log}");
    // The same in JSON: the computer's line says it could not be reached.
    let r = root.ctl(&[
        "history",
        "search",
        "--on",
        "needpw",
        "--no-local",
        "--json",
    ]);
    assert_eq!(r.code, 6, "{r}");
    let lines = json_lines(&r.stdout);
    assert!(
        lines.iter().any(|l| l["type"] == "source"
            && l["id"] == "host:needpw"
            && l["state"] == "unreachable"),
        "{r}"
    );
    assert_eq!(
        lines.last().map(|l| l["type"].clone()),
        Some("end".into()),
        "{r}"
    );
}

#[test]
fn nothing_to_read_usage_and_refusals_have_their_statuses() {
    // Broken, a script could not tell an empty log from no log, a typing
    // mistake from a failure, or a refused connection from either; and
    // the command would start the daemon to read its log.
    needs_tools!();
    let root = Root::new("");
    let r = root.ctl(&["history", "search", "make"]);
    assert_eq!(r.code, 4, "{r}");
    let r = root.ctl(&["history", "search", "make", "--json"]);
    assert_eq!(r.code, 4, "{r}");
    let lines = json_lines(&r.stdout);
    assert_eq!(
        lines.last().map(|l| l["type"].clone()),
        Some("end".into()),
        "{r}"
    );
    assert!(!root.socket.exists(), "a search never starts the daemon");
    let r = root.ctl(&["history", "search", "--remote"]);
    assert_eq!(r.code, 2, "{r}");
    assert!(r.stderr.contains("--on group:NAME"), "{r}");
    let r = root.ctl(&["history", "search", "--remote", "--json"]);
    assert_eq!(r.code, 2, "{r}");
    let v = json_lines(&r.stdout);
    assert_eq!(v[0]["error"]["name"], "usage", "{r}");
    let r = root.ctl(&["history", "search", "--of", "dana", "--json"]);
    assert_eq!(r.code, 7, "{r}");
    let v = json_lines(&r.stdout);
    assert_eq!(v[0]["error"]["name"], "refused", "{r}");
    let r = root.ctl(&["history", "show", "not-an-id"]);
    assert_eq!(r.code, 2, "{r}");
    let r = root.ctl(&["history", "--help"]);
    assert_eq!(r.code, 0, "{r}");
    assert!(r.stdout.contains("history search"), "{r}");
    let r = root.ctl(&["features"]);
    assert!(r.stdout.lines().any(|l| l == "history"), "{r}");
}
