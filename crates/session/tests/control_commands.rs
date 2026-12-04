//! The control API's commands through the session executable (`ctl send`,
//! `capture`, `wait`, `run`, `commands`, `token`) against the real daemon
//! in a private root: the arguments as the launcher hands them over, the
//! exit statuses and the JSON on standard output. On Linux the keychain is
//! never used here (the cleared environment has no session bus; the token
//! is moved with `--print` and `--token-stdin` only). On macOS the service
//! keeps its tokens in the Keychain only: with `<P>_TEST_KEYCHAIN=1` (the
//! macOS workflow's runner, whose login keychain the test may use) the
//! round trip runs against it, a token kept in the Keychain by the command
//! line as well, and every token made is revoked at the end, which removes
//! its entries; without it the token half is checked as a refusal.
//!
//! Unix only, as the other end-to-end tests.
#![cfg(unix)]

#[macro_use]
mod support;

use std::io::Write as _;
use std::process::Stdio;

use support::Root;

#[test]
fn the_control_commands_through_the_executable() {
    needs_tools!();
    let mut root = Root::new("");
    let keychain = cfg!(target_os = "macos")
        && std::env::var_os(format!("{}_TEST_KEYCHAIN", crabitty_brand::ENV_PREFIX))
            .is_some_and(|v| v == "1");
    if keychain {
        root.allow_keychain();
    }
    root.start_daemon();
    let made = root.ctl(&["new", "-s", "work", "-d"]);
    assert_eq!(made.code, 0, "{made}");

    // A capture: JSON with its version and the pane's id.
    let cap = root.ctl(&["capture", "-t", "work", "--json"]);
    assert_eq!(cap.code, 0, "{cap}");
    let v: serde_json::Value = serde_json::from_str(cap.stdout.trim()).expect("JSON");
    assert_eq!(v["v"], 1);
    assert!(v["pane"].as_u64().is_some(), "{cap}");
    assert_eq!(v["untrusted"], serde_json::json!(["rows"]));
    let pane = v["pane"].as_u64().unwrap();
    let by_id = root.ctl(&["capture", "-t", &format!("%{pane}")]);
    assert_eq!(by_id.code, 0, "{by_id}");

    // Usage errors (2), no such session (3), nobody to allow a write (7),
    // a wait that sees nothing in time (8).
    for (args, code) in [
        (&["send"][..], 2),
        (&["send", "-t", "work:0", "x"], 2),
        (&["send", "--token", "ct1-00", "x"], 2),
        (&["watch", "-t", "work"], 2),
        (&["capture", "-t", "nosuch"], 3),
        (
            &[
                "wait",
                "-t",
                "work",
                "--text",
                "never shown",
                "--timeout",
                "300ms",
            ],
            8,
        ),
    ] {
        let r = root.ctl(args);
        assert_eq!(r.code, code, "{r}");
    }
    // With nobody attached a send is typed: nobody is asked.
    let sent = root.ctl(&["send", "-t", "work", "--json", "ls"]);
    assert_eq!(sent.code, 0, "{sent}");
    let v: serde_json::Value = serde_json::from_str(sent.stdout.trim()).expect("JSON");
    assert_eq!(v["written"], 2, "{sent}");
    let mut fields: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    fields.sort_unstable();
    assert_eq!(fields, ["pane", "v", "written"], "{sent}");

    // A token that only reads, printed once and given on standard input.
    // The service keeps tokens with its secrets: on macOS only in the
    // Keychain, which a test in a private home must not reach (the harness
    // turns it off), so there a mint is refused with its reason and no
    // file takes the Keychain's place; the round trip is Linux's here.
    if cfg!(target_os = "macos") && !keychain {
        let refused = root.ctl(&["token", "mint", "reader", "--rights", "read", "--print"]);
        assert_eq!(refused.code, 1, "{refused}");
        assert!(refused.stdout.is_empty(), "{refused}");
        assert!(
            refused.stderr.contains("no token can be made now"),
            "{refused}"
        );
        return;
    }
    // A name of this run only: the runner's keychain may hold entries of
    // an earlier run that stopped before its revoke.
    let reader = format!("reader-{}", std::process::id());
    let reader = reader.as_str();
    let minted = root.ctl(&["token", "mint", reader, "--rights", "read", "--print"]);
    assert_eq!(minted.code, 0, "{minted}");
    let value = minted.stdout.trim().to_owned();
    assert!(value.starts_with("ct1-"), "{minted}");
    let mut child = root
        .command(&["ctl", "commands", "-t", "work", "--token-stdin", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("commands");
    writeln!(child.stdin.take().unwrap(), "{value}").unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let listed = root.ctl(&["token", "ls", "--json"]);
    assert_eq!(listed.code, 0, "{listed}");
    assert!(listed.stdout.contains(&format!("\"{reader}\"")), "{listed}");
    // The value is in no output but the one that printed it, and not in
    // the daemon's log.
    for r in [&cap, &by_id, &sent, &listed] {
        assert!(!r.stdout.contains(&value) && !r.stderr.contains(&value));
    }
    assert!(!String::from_utf8_lossy(&out.stdout).contains(&value));
    assert!(!String::from_utf8_lossy(&out.stderr).contains(&value));
    assert!(!root.daemon_log().contains(&value));
    if !keychain {
        // (`token revoke` would also ask the keychain for the entry of
        // that name: not here.)
        return;
    }
    // macOS with the runner's Keychain: a token the command line keeps in
    // the Keychain and reads back by name, then both revoked, which removes
    // the service's entries and the command line's.
    let kept = format!("kept-{}", std::process::id());
    let made = root.ctl(&["token", "mint", &kept, "--rights", "read"]);
    assert_eq!(made.code, 0, "{made}");
    assert!(
        !made.stdout.contains("ct1-"),
        "the value is not printed: {made}"
    );
    let by_name = root.ctl(&["commands", "-t", "work", "--token-name", &kept, "--json"]);
    assert_eq!(by_name.code, 0, "{by_name}");
    for name in [reader, kept.as_str()] {
        let gone = root.ctl(&["token", "revoke", name]);
        assert_eq!(gone.code, 0, "{gone}");
    }
    let listed = root.ctl(&["token", "ls", "--json"]);
    assert_eq!(listed.code, 0, "{listed}");
    assert!(
        !listed.stdout.contains(reader) && !listed.stdout.contains(&kept),
        "{listed}"
    );
    // The command line's entry went with the revoke: the name no longer
    // opens anything.
    let after = root.ctl(&["commands", "-t", "work", "--token-name", &kept, "--json"]);
    assert_ne!(after.code, 0, "{after}");
}
