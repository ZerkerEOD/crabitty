//! `ls --json --panes` against the real background session service with
//! real shells: each pane's process id, folder and foreground program, a
//! program that runs in the foreground, a pane whose program exited and is
//! held, and one whose program was ended by a signal. The process facts
//! come from the operating system, so a scripted pane cannot show them.
//!
//! Unix only, as the other end-to-end tests: the facts come from `/proc`
//! on Linux and from the process table on macOS.
#![cfg(unix)]

#[macro_use]
mod support;

use support::Root;

/// The first position of session `name` in `ls --json --panes`, checked
/// against the schema.
fn position(root: &Root, name: &str) -> Option<serde_json::Value> {
    let out = root.ctl(&["ls", "--json", "--panes"]);
    assert_eq!(out.code, 0, "{out}");
    let v = support::validate_ls_json(&out.stdout);
    assert_eq!(v["service"]["automation"], true, "{}", out.stdout);
    v["sessions"]
        .as_array()?
        .iter()
        .find(|s| s["name"] == name)?["positions"]
        .get(0)
        .cloned()
}

fn wait_for(root: &Root, name: &str, what: &str, f: impl Fn(&serde_json::Value) -> bool) {
    let end = std::time::Instant::now() + support::WAIT;
    loop {
        let p = position(root, name);
        if p.as_ref().is_some_and(&f) {
            return;
        }
        assert!(
            std::time::Instant::now() < end,
            "timed out waiting for {what}; last: {p:?}; daemon log:\n{}",
            root.daemon_log()
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[test]
fn panes_tell_their_process_folder_program_and_how_they_ended() {
    needs_tools!();
    let mut root = Root::new("shell.on_exit = \"hold\"");
    root.start_daemon();
    for name in ["work", "done", "killed"] {
        let made = root.ctl(&["new", "-s", name, "-d"]);
        assert_eq!(made.code, 0, "{made}");
    }
    // A shell at its prompt: its own process, its folder, its name.
    wait_for(&root, "work", "the shell at its prompt", |p| {
        support::program_is(p, "sh") && p["running"] == false
    });
    let p = position(&root, "work").unwrap();
    let pid = p["pid"].as_u64().expect("a process id");
    assert!(support::alive(u32::try_from(pid).unwrap()), "{p}");
    let cwd = p["cwd"].as_str().expect("a folder");
    assert!(std::path::Path::new(cwd).is_dir(), "{p}");
    assert_eq!(p["exited"], false);
    assert_eq!(p["held"], false);
    assert_eq!(p["exit_code"], serde_json::Value::Null);
    assert_eq!(p["focused"], true);
    assert!(p["cols"].as_u64().unwrap() > 0 && p["rows"].as_u64().unwrap() > 0);
    // A program in the foreground is named, and the pane's process is
    // still the shell.
    let sent = root.ctl(&["send", "-t", "work", "--enter", "sleep 30"]);
    assert_eq!(sent.code, 0, "{sent}");
    wait_for(&root, "work", "the program in the foreground", |p| {
        p["program"] == "sleep" && p["running"] == true
    });
    assert_eq!(position(&root, "work").unwrap()["pid"], pid);
    // A shell that exits with a code is held with it; its process is gone.
    let sent = root.ctl(&["send", "-t", "done", "--enter", "exit 3"]);
    assert_eq!(sent.code, 0, "{sent}");
    wait_for(&root, "done", "the held pane", |p| p["held"] == true);
    let p = position(&root, "done").unwrap();
    assert_eq!(p["exited"], true);
    assert_eq!(p["exit_code"], 3);
    assert_eq!(p["exit_signal"], serde_json::Value::Null);
    assert_eq!(p["pid"], serde_json::Value::Null);
    assert_eq!(p["running"], false);
    // One ended by a signal.
    let sent = root.ctl(&["send", "-t", "killed", "--enter", "kill -9 $$"]);
    assert_eq!(sent.code, 0, "{sent}");
    wait_for(&root, "killed", "the pane ended by a signal", |p| {
        p["held"] == true
    });
    let p = position(&root, "killed").unwrap();
    assert_eq!(p["exit_signal"], 9);
    assert_eq!(p["exit_code"], serde_json::Value::Null);
}
