//! The commands that change sessions for a program that drives them,
//! through the session executable against the real service in a private
//! root: `new -d --json --size --on-exit`, `split`, `new-tab`, `kill` of a
//! pane, a tab and a session with `--json` and `--grace`, and `forget`.
//! The ids they print are the ones `ls --json --panes` lists. Who may use
//! them, attached clients and held or parked panes are tested in the
//! service crate (`actor/manage/tests.rs`).
//!
//! Unix only, as the other end-to-end tests.
#![cfg(unix)]

#[macro_use]
mod support;

use std::path::Path;
use std::time::{Duration, Instant};

use support::{Root, validate_json};

const NEW: &str = include_str!("../src/ctl/new-schema.json");
const NEW_TAB: &str = include_str!("../src/ctl/new-tab-schema.json");
const SPLIT: &str = include_str!("../src/ctl/split-schema.json");
const KILL: &str = include_str!("../src/ctl/kill-schema.json");
const FORGET: &str = include_str!("../src/ctl/forget-schema.json");
const ERROR: &str = include_str!("../src/ctl/error-schema.json");
const MOVE: &str = include_str!("../src/ctl/move-schema.json");
const SWAP: &str = include_str!("../src/ctl/swap-pane-schema.json");

/// `(tab_id, id)` of every pane `ls --json --panes` lists for `name`.
fn positions(root: &Root, name: &str) -> Vec<(u64, u64)> {
    let s = root
        .sessions(&["--panes"])
        .into_iter()
        .find(|s| s["name"] == name)
        .unwrap_or_else(|| panic!("{name} is not listed"));
    s["positions"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| (p["tab_id"].as_u64().unwrap(), p["id"].as_u64().unwrap()))
        .collect()
}

fn json(root: &Root, schema: &str, args: &[&str]) -> serde_json::Value {
    let r = root.ctl(args);
    assert_eq!(r.code, 0, "{r}");
    assert_eq!(r.stdout.lines().count(), 1, "{r}");
    validate_json(schema, &r.stdout)
}

fn id(v: &serde_json::Value) -> u64 {
    v.as_u64().unwrap_or_else(|| panic!("not an id: {v}"))
}

#[test]
fn new_split_new_tab_kill_and_forget_through_the_executable() {
    needs_tools!();
    let mut root = Root::new("");
    root.start_daemon();

    // A session with its ids, a fixed size and panes that stay.
    let made = json(
        &root,
        NEW,
        &[
            "new",
            "-d",
            "-s",
            "agent",
            "--json",
            "--size",
            "220x60",
            "--on-exit",
            "hold",
        ],
    );
    assert_eq!(made["session"]["name"], "agent");
    let (sid, tab1, p1) = (
        id(&made["session"]["id"]),
        id(&made["tab"]),
        id(&made["pane"]),
    );
    assert_eq!(positions(&root, "agent"), [(tab1, p1)]);
    let s = root.session("agent").unwrap();
    assert_eq!(id(&s["id"]), sid);
    assert_eq!(
        (s["cols"].as_u64(), s["rows"].as_u64()),
        (Some(220), Some(60))
    );
    assert_eq!(s["policy"], "fixed:220x60");

    // A split whose program ends at once: it is held, as the session asked.
    let dir = root.dir.join("home");
    let split = json(
        &root,
        SPLIT,
        &[
            "split", "-t", "agent", "-h", "-d", "--json", "-c", "/", "--", "/bin/sh", "-c",
            "exit 4",
        ],
    );
    assert_eq!((id(&split["session"]), id(&split["tab"])), (sid, tab1));
    let p2 = id(&split["pane"]);
    let w = root.ctl(&[
        "wait",
        "-t",
        &format!("%{p2}"),
        "--exit",
        "--timeout",
        "30s",
    ]);
    assert_eq!(w.code, 0, "{w}");
    assert_eq!(positions(&root, "agent"), [(tab1, p1), (tab1, p2)]);

    // A tab after the last, not shown, with its own folder and program.
    let tab = json(
        &root,
        NEW_TAB,
        &[
            "new-tab",
            "-t",
            "=agent",
            "-d",
            "--title",
            "logs",
            "-c",
            dir.to_str().unwrap(),
            "--json",
            "--",
            "/bin/sh",
            "-c",
            "pwd > where; exec sleep 300",
        ],
    );
    let (tab2, p3) = (id(&tab["tab"]), id(&tab["pane"]));
    assert_eq!(id(&tab["session"]), sid);
    assert_eq!(
        positions(&root, "agent"),
        [(tab1, p1), (tab1, p2), (tab2, p3)]
    );
    // The folder as it was given: the pane's `PWD` names it, so `pwd`
    // prints it unresolved on macOS too, where `/tmp` is a link to
    // `/private/tmp`.
    root.wait_until("the new pane's folder", || {
        std::fs::read_to_string(dir.join("where")).is_ok_and(|w| w.trim() == dir.to_str().unwrap())
    });

    // Close a pane, then a tab, by id and by position.
    let closed = json(
        &root,
        KILL,
        &["kill", "-t", &format!("%{p2}"), "-y", "--json"],
    );
    assert_eq!(
        closed,
        serde_json::json!({"v":1,"closed":"pane","session":sid,"tab":tab1,"pane":p2,"session_ended":false})
    );
    let closed = json(&root, KILL, &["kill", "-t", "agent:2", "-y", "--json"]);
    assert_eq!(
        (closed["closed"].as_str(), closed["tab"].as_u64()),
        (Some("tab"), Some(tab2))
    );
    assert!(closed["pane"].is_null());
    assert_eq!(positions(&root, "agent"), [(tab1, p1)]);
    // Gone: exit 3, as JSON too.
    let gone = root.ctl(&["kill", "-t", &format!("%{p2}"), "-y", "--json"]);
    assert_eq!(gone.code, 3, "{gone}");
    assert_eq!(
        validate_json(ERROR, &gone.stdout)["error"]["name"],
        "not_found"
    );
    // Without -y and without a terminal nothing closes.
    let asked = root.ctl(&["kill", "-t", &format!("%{p1}")]);
    assert_eq!(asked.code, 1, "{asked}");
    assert_eq!(positions(&root, "agent"), [(tab1, p1)]);

    // A later split holds as well.
    let later = json(
        &root,
        SPLIT,
        &[
            "split", "-t", "agent", "--json", "--", "/bin/sh", "-c", "exit 0",
        ],
    );
    let p4 = id(&later["pane"]);
    let w = root.ctl(&[
        "wait",
        "-t",
        &format!("%{p4}"),
        "--exit",
        "--timeout",
        "30s",
    ]);
    assert_eq!(w.code, 0, "{w}");
    assert!(positions(&root, "agent").contains(&(tab1, p4)));

    // The last pane ends the session.
    let one = json(
        &root,
        KILL,
        &["kill", "-t", &format!("%{p4}"), "-y", "--json"],
    );
    assert_eq!(one["session_ended"], false);
    let last = json(
        &root,
        KILL,
        &["kill", "-t", &format!("%{p1}"), "-y", "--json"],
    );
    assert_eq!(last["session_ended"], true);
    assert!(last["tab"].is_null());
    assert!(root.session("agent").is_none());

    // Forget: a dormant session goes, a live one of the same name stays.
    assert_eq!(root.ctl(&["new", "-d", "-s", "keep"]).code, 0);
    let old = id(&root.session("keep").unwrap()["id"]);
    root.term_daemon();
    root.start_daemon();
    let s = root.session("keep").unwrap();
    assert_eq!(s["dormant"], true, "{s}");
    let live = json(&root, NEW, &["new", "-d", "-s", "keep", "--json"]);
    let live = id(&live["session"]["id"]);
    assert_ne!(live, old);
    let forgot = json(&root, FORGET, &["forget", "-t", "keep", "-y", "--json"]);
    assert_eq!(
        forgot["forgot"],
        serde_json::json!({"id": old, "name": "keep"})
    );
    let all = root.sessions(&["--all"]);
    let keeps: Vec<_> = all.iter().filter(|s| s["name"] == "keep").collect();
    assert_eq!(keeps.len(), 1, "{all:?}");
    assert_eq!(
        (id(&keeps[0]["id"]), &keeps[0]["dormant"]),
        (live, &serde_json::json!(false))
    );
    // Nothing dormant by that name now: 3.
    let none = root.ctl(&["kill", "--dormant", "-t", "keep", "-y"]);
    assert_eq!(none.code, 3, "{none}");
    // Its saved state is gone: after a restart only the live one, dormant.
    root.term_daemon();
    root.start_daemon();
    let all = root.sessions(&["--all"]);
    let ids: Vec<u64> = all
        .iter()
        .filter(|s| s["name"] == "keep")
        .map(|s| id(&s["id"]))
        .collect();
    assert_eq!(ids, [live], "{all:?}");
}

/// Broken, this would show a pane that `break-pane`, `move-pane` or
/// `swap-pane` moved ending, changing its id, landing in another tab or
/// place than the command says, a refusal without its sentence, or a
/// line that does not match its schema.
#[test]
fn panes_move_into_tabs_and_swap_through_the_executable() {
    needs_tools!();
    let mut root = Root::new("");
    root.start_daemon();
    let made = json(&root, NEW, &["new", "-d", "-s", "moves", "--json"]);
    let (sid, tab1, p1) = (
        id(&made["session"]["id"]),
        id(&made["tab"]),
        id(&made["pane"]),
    );
    let split = json(&root, SPLIT, &["split", "-t", "moves", "-d", "--json"]);
    let p2 = id(&split["pane"]);
    assert_eq!(positions(&root, "moves"), [(tab1, p1), (tab1, p2)]);

    // A pane to a tab of its own.
    let m = json(
        &root,
        MOVE,
        &["break-pane", "-s", &format!("%{p2}"), "--json"],
    );
    assert_eq!(m["moved"], "pane");
    assert_eq!(id(&m["session"]["id"]), sid);
    assert_eq!(m["panes"], serde_json::json!([p2]));
    let tab2 = id(&m["tabs"][0]);
    assert_ne!(tab2, tab1);
    assert_eq!(positions(&root, "moves"), [(tab1, p1), (tab2, p2)]);
    // Again: it is the only pane of its tab now.
    let again = root.ctl(&["move-pane", "-s", &format!("%{p2}"), "--new-tab"]);
    assert_eq!(again.code, 1, "{again}");
    assert!(again.stderr.contains("only pane of its tab"), "{again}");

    // Back beside p1, side by side; the emptied tab goes.
    let m = json(
        &root,
        MOVE,
        &[
            "move-pane",
            "-s",
            &format!("%{p2}"),
            "-t",
            &format!("%{p1}"),
            "-h",
            "--json",
        ],
    );
    assert_eq!(m["tabs"], serde_json::json!([tab1]));
    assert_eq!(positions(&root, "moves"), [(tab1, p1), (tab1, p2)]);
    // The session alone as the place: refused with what to name.
    let alone = root.ctl(&["move-pane", "-s", &format!("%{p2}"), "-t", "moves"]);
    assert_eq!(alone.code, 2, "{alone}");
    assert!(alone.stderr.contains("a tab of it"), "{alone}");

    // Swapped with its neighbour on the left.
    let sw = json(
        &root,
        SWAP,
        &["swap-pane", "-s", &format!("%{p2}"), "--left", "--json"],
    );
    assert_eq!(
        sw,
        serde_json::json!({"v": 1, "session": sid, "tab": tab1, "pane": p2})
    );
    assert_eq!(positions(&root, "moves"), [(tab1, p2), (tab1, p1)]);
    let edge = root.ctl(&["swap-pane", "-s", &format!("%{p2}"), "--left"]);
    assert_eq!(edge.code, 1, "{edge}");
    assert!(edge.stderr.contains("to the left of"), "{edge}");

    // Into another session as a tab of its own.
    assert_eq!(root.ctl(&["new", "-d", "-s", "other"]).code, 0);
    let m = json(
        &root,
        MOVE,
        &[
            "move-pane",
            "-s",
            &format!("%{p1}"),
            "--new-tab",
            "-t",
            "other",
            "-y",
            "--json",
        ],
    );
    assert_eq!(m["session"]["name"], "other");
    assert_eq!(m["source_ended"], false);
    let tab3 = id(&m["tabs"][0]);
    let other = positions(&root, "other");
    assert_eq!(other.len(), 2, "{other:?}");
    assert_eq!(other[1], (tab3, p1));
    assert_eq!(positions(&root, "moves"), [(tab1, p2)]);
}

fn alive(pid: u32) -> bool {
    support::alive(pid)
}

fn read_pid(path: &Path) -> Option<u32> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

#[test]
fn a_grace_ends_what_ignores_the_hang_up_and_spares_what_left() {
    needs_tools!();
    let Some(setsid) = support::setsid_words() else {
        eprintln!("skipped: neither setsid nor perl is installed");
        return;
    };
    let mut root = Root::new("");
    root.start_daemon();
    assert_eq!(root.ctl(&["new", "-d", "-s", "g"]).code, 0);
    let dir = root.dir.join("home");
    // The shell and its job ignore the hang-up; a third process leaves the
    // terminal session on purpose.
    let script = format!(
        "trap '' HUP; {setsid} sleep 300 & echo $! > left; sleep 300 & echo $! > job; \
         echo $$ > shell; wait"
    );
    let split = json(
        &root,
        SPLIT,
        &[
            "split",
            "-t",
            "g",
            "--json",
            "-c",
            dir.to_str().unwrap(),
            "--",
            "/bin/sh",
            "-c",
            &script,
        ],
    );
    let pane = id(&split["pane"]);
    let mut pids = (None, None, None);
    root.wait_until("the pane's processes", || {
        pids = (
            read_pid(&dir.join("shell")),
            read_pid(&dir.join("job")),
            read_pid(&dir.join("left")),
        );
        matches!(pids, (Some(a), Some(b), Some(c)) if alive(a) && alive(b) && alive(c))
    });
    let (Some(shell), Some(job), Some(left)) = pids else {
        unreachable!()
    };
    let started = Instant::now();
    let closed = json(
        &root,
        KILL,
        &[
            "kill",
            "-t",
            &format!("%{pane}"),
            "-y",
            "--json",
            "--grace",
            "1s",
        ],
    );
    let took = started.elapsed();
    assert_eq!(closed["closed"], "pane");
    // The answer came after the grace, with what ignored the hang-up gone.
    assert!(took >= Duration::from_millis(900), "{took:?}");
    assert!(took < Duration::from_secs(20), "{took:?}");
    assert!(!alive(shell), "the shell outlived the grace");
    assert!(!alive(job), "its job outlived the grace");
    assert!(
        alive(left),
        "a process that left the terminal session was ended"
    );
    let _ = std::process::Command::new("kill")
        .arg(left.to_string())
        .status();

    // A pane whose programs end at the hang-up is answered at once.
    let quick = json(
        &root,
        SPLIT,
        &[
            "split",
            "-t",
            "g",
            "--json",
            "--",
            "/bin/sh",
            "-c",
            "exec sleep 300",
        ],
    );
    let started = Instant::now();
    let r = root.ctl(&[
        "kill",
        "-t",
        &format!("%{}", id(&quick["pane"])),
        "-y",
        "--grace",
        "4m",
    ]);
    assert_eq!(r.code, 0, "{r}");
    assert!(
        started.elapsed() < Duration::from_secs(60),
        "{:?}",
        started.elapsed()
    );
}
