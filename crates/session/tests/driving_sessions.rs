//! A program that drives sessions, replayed through the real session
//! executable against a private session daemon: every call
//! such a program makes of a terminal multiplexer today (is it there,
//! start a session detached with a program in a folder at a size, list
//! every pane with its process, find the pane of a process, read the screen
//! with colours and history, type text, a paste and named keys, add a tab
//! and a split, ask whether a session exists and whether anyone is
//! attached, resize, follow screens, close a pane, a tab and a session),
//! in the order a real run makes them, each answer checked and every
//! `--json` line held against its schema file. The calls and the commands
//! that replace them are the table of `docs/user/driving-sessions.md`.
//!
//! The pane's program is a small script that logs every byte it reads as
//! hexadecimal, so what each command typed is seen as the program got it.
//!
//! Unix only, as the other end-to-end tests. The test's own look at the
//! processes (a parent, whether one runs) is `/proc` on Linux and the
//! process table on macOS; the environment of a pane's process is the one
//! it wrote itself.
#![cfg(unix)]

#[macro_use]
mod support;

use std::collections::HashMap;
use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::mpsc::Receiver;

use serde_json::Value;
use support::{Root, WAIT, validate_json};

const FEATURES: &str = include_str!("../src/ctl/features-schema.json");
const NEW: &str = include_str!("../src/ctl/new-schema.json");
const NEW_TAB: &str = include_str!("../src/ctl/new-tab-schema.json");
const SPLIT: &str = include_str!("../src/ctl/split-schema.json");
const KILL: &str = include_str!("../src/ctl/kill-schema.json");
const FORGET: &str = include_str!("../src/ctl/forget-schema.json");
const CAPTURE: &str = include_str!("../src/ctl/capture-schema.json");
const SEND: &str = include_str!("../src/ctl/send-schema.json");
const SEND_KEYS: &str = include_str!("../src/ctl/send-keys-schema.json");
const STREAM: &str = include_str!("../src/ctl/stream-schema.json");
const ERROR: &str = include_str!("../src/ctl/error-schema.json");

/// The pane's program: coloured marks (one of which scrolls off), the
/// pid of a child it starts, bracketed paste asked for, and then every
/// byte it reads, as hex, appended to `bytes.log` in its folder and shown.
/// `q` ends it with status 7. With the argument `modes` it also turns on
/// application cursor keys and xterm's modifyOtherKeys level 2.
const PROBE: &str = r#"#!/bin/sh
echo $$ > probe.pid
sh -c 'env > child.env.t && mv child.env.t child.env; exec sleep 600' &
echo $! > child.pid
printf '\033[32mOLD-MARK\033[m\n'
i=1
while [ $i -le 70 ]; do echo "filler $i"; i=$((i+1)); done
printf '\033[31mRED-MARK\033[m\n'
if [ "$1" = modes ]; then printf '\033[?1h\033[>4;2m'; fi
printf '\033[?2004h'
stty raw -echo
printf 'READY\r\n'
while :; do
  b=$(dd bs=1 count=1 2>/dev/null | od -An -tx1 | tr -d ' \n')
  [ -n "$b" ] || exit 0
  printf '%s' "$b" >> bytes.log
  printf '<%s>' "$b"
  [ "$b" = 71 ] && exit 7
done
"#;

/// `ctl ARGS` that must succeed with one line valid against `schema`.
fn json(root: &Root, schema: &str, args: &[&str]) -> Value {
    let r = root.ctl(args);
    assert_eq!(r.code, 0, "{r}");
    assert_eq!(r.stdout.lines().count(), 1, "{r}");
    // A success says nothing on standard error, which a program reads for
    // failures.
    assert_eq!(r.stderr, "", "{r}");
    validate_json(schema, &r.stdout)
}

/// `ctl ARGS` that must fail with `code`; with `--json`, the error object
/// with `name`.
fn refused(root: &Root, args: &[&str], code: i32, name: Option<&str>) {
    let r = root.ctl(args);
    assert_eq!(r.code, code, "{r}");
    if let Some(name) = name {
        assert_eq!(r.stdout.lines().count(), 1, "{r}");
        assert_eq!(
            validate_json(ERROR, &r.stdout)["error"]["name"],
            name,
            "{r}"
        );
    }
}

fn id(v: &Value) -> u64 {
    v.as_u64().unwrap_or_else(|| panic!("not an id: {v}"))
}

/// `ls --json --panes`, checked against its schema.
fn listing(root: &Root) -> Value {
    let r = root.ctl(&["ls", "--json", "--panes"]);
    assert_eq!(r.code, 0, "{r}");
    let v = support::validate_ls_json(&r.stdout);
    assert_eq!(v["service"]["automation"], true, "{}", r.stdout);
    v
}

/// The session and the position of pane `pane` in `ls --json --panes`.
fn find_pane(root: &Root, pane: u64) -> Option<(Value, Value)> {
    let v = listing(root);
    for s in v["sessions"].as_array()? {
        for p in s["positions"].as_array().into_iter().flatten() {
            if p["id"].as_u64() == Some(pane) {
                return Some((s.clone(), p.clone()));
            }
        }
    }
    None
}

/// The session named `name` (exactly) in `ls --json`, live ones only.
fn live(root: &Root, name: &str) -> Option<Value> {
    root.sessions(&[]).into_iter().find(|s| s["name"] == name)
}

/// The parent of process `pid`.
fn parent(pid: u32) -> Option<u32> {
    support::parent(pid)
}

/// The environment the child of the probe in `dir` started with, as it
/// wrote it (`env`) before it became `sleep`.
fn environ(root: &Root, dir: &Path) -> HashMap<String, String> {
    let file = dir.join("child.env");
    root.wait_until("the child's environment", || file.exists());
    std::fs::read_to_string(&file)
        .unwrap_or_default()
        .lines()
        .filter_map(|kv| {
            let (k, v) = kv.split_once('=')?;
            Some((k.to_owned(), v.to_owned()))
        })
        .collect()
}

/// Whether process `pid` runs (not gone, not a zombie).
fn alive(pid: u32) -> bool {
    support::alive(pid)
}

fn read_pid(path: &Path) -> Option<u32> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// The bytes a probe logged so far, as hex.
fn logged(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("bytes.log")).unwrap_or_default()
}

/// Waits until the probe in `dir` logged exactly `expect` (hex) after what
/// it had logged before.
fn arrives(root: &Root, dir: &Path, before: &mut String, expect: &str, what: &str) {
    let want = format!("{before}{expect}");
    let end = std::time::Instant::now() + WAIT;
    loop {
        let last = logged(dir);
        if last == want {
            *before = want;
            return;
        }
        assert!(
            std::time::Instant::now() < end && want.starts_with(&last),
            "{what}: the program read {last:?}, expected {want:?}; daemon log:\n{}",
            root.daemon_log()
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// A running `stream`: its lines, each checked against the schema.
struct Stream {
    child: std::process::Child,
    lines: Receiver<String>,
}

impl Stream {
    fn start(root: &Root, args: &[&str]) -> Self {
        let mut a = vec!["ctl", "stream", "--json"];
        a.extend_from_slice(args);
        let mut child = root
            .command(&a)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("stream");
        let out = child.stdout.take().expect("stdout");
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for l in BufReader::new(out).lines().map_while(Result::ok) {
                if tx.send(l).is_err() {
                    break;
                }
            }
        });
        Self { child, lines: rx }
    }

    /// The next line for which `f` holds (earlier lines are checked and
    /// dropped).
    fn until(&self, what: &str, f: impl Fn(&Value) -> bool) -> Value {
        let end = std::time::Instant::now() + WAIT;
        loop {
            let left = end.saturating_duration_since(std::time::Instant::now());
            let l = self
                .lines
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("stream: no line with {what}"));
            assert_eq!(l.lines().count(), 1);
            let v = validate_json(STREAM, &l);
            assert_eq!(v["v"], 1);
            if f(&v) {
                return v;
            }
        }
    }

    /// Waits for the end of the process; its exit status.
    fn ended(mut self) -> i32 {
        let end = std::time::Instant::now() + WAIT;
        loop {
            if let Some(s) = self.child.try_wait().expect("wait") {
                return s.code().unwrap_or(-1);
            }
            assert!(std::time::Instant::now() < end, "the stream did not end");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Whether a frame or a capture shows `needle` in a screen row.
fn shows(v: &Value, needle: &str) -> bool {
    v["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|r| r["text"].as_str().is_some_and(|t| t.contains(needle)))
}

/// The rows of a frame or a capture as (text, wrapped, ansi).
fn rows_of(v: &Value) -> Vec<(Value, Value, Value)> {
    v["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| (r["text"].clone(), r["wrapped"].clone(), r["ansi"].clone()))
        .collect()
}

fn folder(root: &Root, name: &str) -> PathBuf {
    let d = root.dir.join("home").join(name);
    std::fs::create_dir_all(&d).expect("folder");
    d.canonicalize().expect("canonical folder")
}

#[test]
fn a_program_that_drives_sessions_runs_as_it_did_with_tmux() {
    needs_tools!();
    // One stream at a time, so that the limit's refusal can be seen.
    let root = Root::new("sessiond.limits.screen_watch.connections = 1");
    let work = folder(&root, "work");
    let work2 = folder(&root, "work2");
    let probe = root.dir.join("home").join("probe");
    root.script(&probe, PROBE);
    let probe = probe.to_str().unwrap().to_owned();
    let work_s = work.to_str().unwrap().to_owned();
    let work2_s = work2.to_str().unwrap().to_owned();

    // ---- Is it there and new enough (`tmux -V`)? Answered without a
    // service, and nothing that only looks starts one.
    let f = json(&root, FEATURES, &["features", "--json"]);
    assert!(!f["version"].as_str().unwrap().is_empty());
    let have: Vec<&str> = f["features"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for need in [
        "target.exact",
        "target.id",
        "kill.pane",
        "kill.grace",
        "new.json",
        "new.size",
        "new.on_exit",
        "new_tab",
        "split",
        "forget",
        "ls.pane_facts",
        "capture.styled",
        "capture.history",
        "send.keys",
        "stream",
        // tmux's break-pane, join-pane within a session and swap-pane.
        "move_pane.new_tab",
        "move_pane.in_session",
        "swap_pane",
    ] {
        assert!(have.contains(&need), "{need} is missing from {have:?}");
    }
    refused(&root, &["ls", "--json", "--panes"], 4, None);
    refused(
        &root,
        &["capture", "-t", "%1", "--json"],
        4,
        Some("not_running"),
    );
    refused(&root, &["ls", "--json"], 4, None);

    // ---- `new-session -d -P -F '#{pane_id}' -s NAME -c DIR -x 220 -y 60
    // -- PROGRAM` and `set-option remain-on-exit on`: one command, which
    // starts the session daemon on demand.
    let made = json(
        &root,
        NEW,
        &[
            "new",
            "-d",
            "--json",
            "-s",
            "agent-1",
            "--size",
            "220x60",
            "--on-exit",
            "hold",
            "-c",
            &work_s,
            "--",
            &probe,
        ],
    );
    assert_eq!(made["session"]["name"], "agent-1");
    let (sid, tab1, p) = (
        id(&made["session"]["id"]),
        id(&made["tab"]),
        id(&made["pane"]),
    );
    // The pane by its id alone, as tmux's `-t %ID`; `qualified` names its
    // session too, which every command takes as well.
    let pane = format!("%{p}");
    let qualified = format!("${sid}:%{p}");
    root.wait_until("the program at its prompt", || {
        root.ctl(&["capture", "-t", &pane]).stdout.contains("READY")
    });

    // ---- `list-panes -a -F …` every few seconds: each pane with its
    // process, folder, program, size and whether it ended.
    let (s, pos) = find_pane(&root, p).expect("the new pane is listed");
    assert_eq!((id(&s["id"]), s["name"].as_str()), (sid, Some("agent-1")));
    assert_eq!(
        (s["cols"].as_u64(), s["rows"].as_u64()),
        (Some(220), Some(60))
    );
    assert_eq!(s["policy"], "fixed:220x60");
    assert_eq!(s["clients"], 0);
    assert_eq!((id(&pos["tab_id"]), pos["tab"].as_u64()), (tab1, Some(1)));
    let probe_pid = read_pid(&work.join("probe.pid")).expect("the program's pid");
    assert_eq!(pos["pid"].as_u64(), Some(u64::from(probe_pid)), "{pos}");
    assert_eq!(pos["cwd"].as_str(), Some(work_s.as_str()), "{pos}");
    assert!(support::program_is(&pos, "probe"), "{pos}");
    assert_eq!(
        (pos["exited"].as_bool(), pos["held"].as_bool()),
        (Some(false), Some(false))
    );
    assert!(pos["cols"].as_u64().unwrap() > 0 && pos["rows"].as_u64().unwrap() > 0);
    // A tab without a name of its own.
    assert!(pos["tab_name"].is_null(), "{pos}");
    let all = listing(&root);
    let untrusted: Vec<&str> = all["untrusted"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for path in [
        "sessions[].positions[].cwd",
        "sessions[].positions[].program",
        "sessions[].positions[].title",
        "sessions[].positions[].tab_name",
    ] {
        assert!(untrusted.contains(&path), "{untrusted:?}");
    }

    // ---- Discovery: a process the program knows (an agent's command
    // line, here the probe's child), found by walking its parents up to a
    // pane's process id, and by the variables in its environment.
    let child = read_pid(&work.join("child.pid")).expect("the child's pid");
    let by_pid: HashMap<u64, u64> = all["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|s| s["positions"].as_array().cloned().unwrap_or_default())
        .filter_map(|p| Some((p["pid"].as_u64()?, p["id"].as_u64()?)))
        .collect();
    let mut at = Some(child);
    let mut found = None;
    while let Some(pid) = at.filter(|p| *p > 1) {
        if let Some(pane) = by_pid.get(&u64::from(pid)) {
            found = Some(*pane);
            break;
        }
        at = parent(pid);
    }
    assert_eq!(found, Some(p), "the child's parents lead to its pane");
    let env = environ(&root, &work);
    let session_var = env
        .get(&crabitty_core::env::session_variable())
        .expect("the session variable in the child's environment");
    let parsed = crabitty_core::env::SessionEnv::parse(std::ffi::OsStr::new(session_var))
        .expect("the session variable parses");
    assert_eq!(parsed.session, sid);
    assert_eq!(parsed.socket, root.socket);
    assert_eq!(
        env.get(&crabitty_core::env::pane_variable()),
        Some(&p.to_string())
    );

    // ---- `capture-pane -p -e -S -200` and `display-message` with the
    // cursor and the size: the screen with colours and 200 rows above it.
    let c = json(
        &root,
        CAPTURE,
        &[
            "capture",
            "-t",
            &pane,
            "--json",
            "--styled",
            "--screen",
            "--history",
            "200",
        ],
    );
    assert_eq!(id(&c["pane"]), p);
    assert_eq!(
        (c["size"]["cols"].as_u64(), c["size"]["rows"].as_u64()),
        (Some(220), Some(60))
    );
    assert_eq!(c["alt_screen"], false);
    let red = c["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["text"] == "RED-MARK")
        .expect("the red mark on the screen");
    assert!(
        red["ansi"].as_str().unwrap().contains("\x1b[0;31mRED-MARK"),
        "{red}"
    );
    let history = c["history"].as_array().expect("history");
    assert!(!history.is_empty() && history.len() <= 200);
    assert_eq!(
        history[0]["text"], "OLD-MARK",
        "the oldest row scrolled off"
    );
    assert!(
        history[0]["ansi"]
            .as_str()
            .unwrap()
            .contains("\x1b[0;32mOLD-MARK"),
        "{}",
        history[0]
    );
    // The cursor is counted from the top of the screen, after READY.
    let (row, col) = (
        c["cursor"]["screen_row"].as_u64().unwrap(),
        c["cursor"]["col"].as_u64().unwrap(),
    );
    assert_eq!(col, 0);
    assert_eq!(
        c["rows"][usize::try_from(row - 1).unwrap()]["text"],
        "READY"
    );
    assert_eq!(c["modes"]["bracketed_paste"], true);
    // The screen's text, with its colours, is the pane's: listed as such.
    for path in ["rows", "history"] {
        assert!(
            c["untrusted"].as_array().unwrap().iter().any(|u| u == path),
            "{path} in {}",
            c["untrusted"]
        );
    }
    // The same pane named with its session.
    let q_capture = json(
        &root,
        CAPTURE,
        &["capture", "-t", &qualified, "--json", "--styled"],
    );
    assert_eq!(id(&q_capture["pane"]), p);
    // `capture-pane -p -e` of the screen alone: no history.
    let c = json(
        &root,
        CAPTURE,
        &["capture", "-t", &pane, "--json", "--styled"],
    );
    assert!(
        c.get("history")
            .is_none_or(|h| h.as_array().unwrap().is_empty())
    );

    // ---- `send-keys -l -- TEXT`, then `send-keys Enter`.
    let mut seen = String::new();
    let sent = json(&root, SEND, &["send", "-t", &pane, "--json", "hello"]);
    assert_eq!((id(&sent["pane"]), sent["written"].as_u64()), (p, Some(5)));
    arrives(&root, &work, &mut seen, "68656c6c6f", "typed text");
    let sent = json(&root, SEND, &["send", "-t", &qualified, "--json", "!"]);
    assert_eq!(id(&sent["pane"]), p);
    arrives(
        &root,
        &work,
        &mut seen,
        "21",
        "typed text, the session named",
    );
    json(
        &root,
        SEND_KEYS,
        &["send", "-t", &pane, "--json", "--key", "Enter"],
    );
    arrives(&root, &work, &mut seen, "0d", "Enter");
    // `set-buffer` and `paste-buffer -p`: a text with a line break as one
    // paste, bracketed because the program asked for it.
    let sent = json(
        &root,
        SEND,
        &["send", "-t", &pane, "--json", "--paste", "--", "one\ntwo"],
    );
    assert_eq!(sent["written"], 19);
    arrives(
        &root,
        &work,
        &mut seen,
        "1b5b3230307e6f6e650a74776f1b5b3230317e",
        "a bracketed paste",
    );
    json(
        &root,
        SEND,
        &["send", "-t", &qualified, "--json", "--paste", "--", "x"],
    );
    arrives(
        &root,
        &work,
        &mut seen,
        "1b5b3230307e781b5b3230317e",
        "a paste, the session named",
    );
    // `send-keys NAME…` with tmux's key names.
    let keys = json(
        &root,
        SEND_KEYS,
        &[
            "send", "-t", &pane, "--json", "--key", "Enter", "C-c", "Up", "Escape", "S-Enter",
            "BSpace", "Tab", "BTab",
        ],
    );
    let names: Vec<(&str, bool)> = keys["keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|k| (k["name"].as_str().unwrap(), k["lossy"].as_bool().unwrap()))
        .collect();
    assert_eq!(
        names,
        [
            ("Enter", false),
            ("C-c", false),
            ("Up", false),
            ("Escape", false),
            ("S-Enter", true),
            ("BSpace", false),
            ("Tab", false),
            ("BTab", false),
        ]
    );
    arrives(
        &root,
        &work,
        &mut seen,
        "0d031b5b411b0d7f091b5b5a",
        "the named keys without a keyboard protocol",
    );
    json(
        &root,
        SEND_KEYS,
        &["send", "-t", &qualified, "--json", "--key", "Tab"],
    );
    arrives(&root, &work, &mut seen, "09", "a key, the session named");
    // A key name tmux does not have is a usage error; nothing is typed.
    refused(&root, &["send", "-t", &pane, "--key", "Enterr"], 2, None);

    // ---- `new-window -d -P -F '#{pane_id}' -t =SESSION: -n NAME -c DIR
    // -- PROGRAM`: a tab after the last, not shown.
    let tab = json(
        &root,
        NEW_TAB,
        &[
            "new-tab",
            "-t",
            "=agent-1",
            "-d",
            "--title",
            "run-1",
            "-c",
            &work_s,
            "--json",
            "--",
            "/bin/sh",
            "-c",
            "echo RUN-OUT; exec sleep 600",
        ],
    );
    assert_eq!(id(&tab["session"]), sid);
    let (tab2, run_pane) = (id(&tab["tab"]), id(&tab["pane"]));
    let (_, pos) = find_pane(&root, run_pane).expect("the tab's pane is listed");
    assert_eq!((id(&pos["tab_id"]), pos["tab"].as_u64()), (tab2, Some(2)));
    // `display-message -t %ID '#{window_name}'`: the tab's own name, so the
    // program finds its tab again by the name it gave.
    assert_eq!(pos["tab_name"], "run-1", "{pos}");
    let by_name: Vec<u64> = listing(&root)["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|s| s["positions"].as_array().cloned().unwrap_or_default())
        .filter(|p| p["tab_name"] == "run-1")
        .map(|p| id(&p["id"]))
        .collect();
    assert_eq!(by_name, [run_pane]);
    // A split, its program with keyboard modes of its own.
    let split = json(
        &root,
        SPLIT,
        &[
            "split",
            "-t",
            &format!("%{p}"),
            "-h",
            "-d",
            "--json",
            "-c",
            &work2_s,
            "--",
            &probe,
            "modes",
        ],
    );
    assert_eq!((id(&split["session"]), id(&split["tab"])), (sid, tab1));
    let q = id(&split["pane"]);
    let split_pane = format!("%{q}");
    let (_, pos) = find_pane(&root, q).expect("the split's pane is listed");
    assert_eq!(id(&pos["tab_id"]), tab1);
    assert_eq!(pos["cwd"].as_str(), Some(work2_s.as_str()));
    root.wait_until("the split's program at its prompt", || {
        root.ctl(&["capture", "-t", &split_pane])
            .stdout
            .contains("READY")
    });
    // The same key names, for that program's modes: Shift+Enter is told
    // apart, Up is an application cursor key.
    let keys = json(
        &root,
        SEND_KEYS,
        &[
            "send",
            "-t",
            &split_pane,
            "--json",
            "--key",
            "S-Enter",
            "Up",
        ],
    );
    assert_eq!(keys["keys"][0]["lossy"], false, "{keys}");
    let mut seen2 = String::new();
    arrives(
        &root,
        &work2,
        &mut seen2,
        "1b5b32373b323b31337e1b4f41",
        "keys in modifyOtherKeys and application cursor mode",
    );

    // ---- `has-session -t =NAME`: the exact name is listed; a target by
    // the exact name or the id reaches it; a prefix never matches with `=`.
    assert!(live(&root, "agent-1").is_some());
    assert!(live(&root, "agent").is_none());
    json(&root, CAPTURE, &["capture", "-t", "=agent-1", "--json"]);
    json(
        &root,
        CAPTURE,
        &["capture", "-t", &format!("${sid}"), "--json"],
    );
    refused(
        &root,
        &["capture", "-t", "=agent", "--json"],
        3,
        Some("not_found"),
    );
    refused(
        &root,
        &["capture", "-t", "$999999", "--json"],
        3,
        Some("not_found"),
    );
    refused(
        &root,
        &["kill", "-t", "=agent", "-y", "--json"],
        3,
        Some("not_found"),
    );
    // Without `=` a unique prefix is the session, as it is for tmux.
    json(&root, CAPTURE, &["capture", "-t", "agent", "--json"]);
    // A pane of one session named with another session: not found.
    let other = json(&root, NEW, &["new", "-d", "--json", "-s", "other"]);
    let other_id = id(&other["session"]["id"]);
    let crossed = format!("other:%{p}");
    refused(
        &root,
        &["capture", "-t", &crossed, "--json"],
        3,
        Some("not_found"),
    );
    refused(
        &root,
        &["send", "-t", &crossed, "--json", "x"],
        3,
        Some("not_found"),
    );
    refused(
        &root,
        &["send", "-t", &crossed, "--json", "--key", "Enter"],
        3,
        Some("not_found"),
    );
    refused(
        &root,
        &["stream", "--json", "-t", &crossed],
        3,
        Some("not_found"),
    );
    refused(
        &root,
        &["kill", "-t", &crossed, "-y", "--json"],
        3,
        Some("not_found"),
    );
    refused(
        &root,
        &["split", "-t", &crossed, "--json"],
        3,
        Some("not_found"),
    );
    // An id that no session has: not found, for every command.
    for args in [
        &["capture", "-t", "%999999", "--json"][..],
        &["capture", "-t", "@999999", "--json"],
        &["send", "-t", "%999999", "--json", "x"],
        &["send", "-t", "%999999", "--json", "--key", "Enter"],
        &["stream", "--json", "-t", "%999999"],
        &["kill", "-t", "%999999", "-y", "--json"],
    ] {
        refused(&root, args, 3, Some("not_found"));
    }
    assert_eq!(logged(&work), seen, "nothing was typed into the pane");
    // Inside a session pane, as a program run in a tmux pane opens a window
    // there: `new-tab` without a target adds to the session it runs in.
    let inside = work.join("inside.json");
    let line = format!(
        "'{}' ctl new-tab --json -c '{work_s}' -- /bin/sh -c 'exec sleep 600' > '{}'",
        root.bin.display(),
        inside.display()
    );
    let r = root.ctl(&["send", "-t", "=other", "--enter", &line]);
    assert_eq!(r.code, 0, "{r}");
    root.wait_until("the tab made from inside", || {
        std::fs::read_to_string(&inside).is_ok_and(|t| t.ends_with('\n'))
    });
    let made_inside = validate_json(NEW_TAB, &std::fs::read_to_string(&inside).unwrap());
    assert_eq!(id(&made_inside["session"]), other_id);

    // `agent-1` is no longer the session used most recently: what follows
    // finds its panes by their ids alone.
    // ---- `display-message -p -t =NAME '#{session_attached}'`: nobody is
    // attached, and programs that read or follow the session are not
    // counted, while a stream and a watch run.
    let stream = Stream::start(&root, &["-t", &pane, "-t", &split_pane, "--styled"]);
    let first_p = stream.until("the first frame of the pane", |v| {
        v["kind"] == "screen" && v["pane"].as_u64() == Some(p)
    });
    assert_eq!(first_p["seq"], 1);
    assert_eq!(id(&first_p["session"]), sid);
    // A program that reads the pane's rows through a control attachment:
    // its first line says that it is connected.
    let mut watch = root
        .command(&[
            "ctl", "watch", "-t", &pane, "--json", "--rows", "--from", "screen",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("watch");
    let mut first = String::new();
    BufReader::new(watch.stdout.take().expect("stdout"))
        .read_line(&mut first)
        .expect("the watch's first line");
    let first: Value = serde_json::from_str(&first).expect("a JSON line");
    assert_eq!(first["kind"], "rows", "{first}");
    let s = live(&root, "agent-1").unwrap();
    assert_eq!(s["clients"], 0, "{s}");
    let _ = watch.kill();
    let _ = watch.wait();
    // A second stream is over the limit set above: refused.
    refused(&root, &["stream", "--json", "-t", &pane], 7, Some("limit"));

    // ---- `resize-window -t PANE -x COLS -y ROWS`: the session's size.
    let r = root.ctl(&["resize-policy", "-t", "=agent-1", "fixed:100x30"]);
    assert_eq!(r.code, 0, "{r}");
    assert_eq!(live(&root, "agent-1").unwrap()["policy"], "fixed:100x30");
    // The size follows a moment later (the service gathers resizes).
    root.wait_until("the session at the new size", || {
        live(&root, "agent-1")
            .is_some_and(|s| (s["cols"].as_u64(), s["rows"].as_u64()) == (Some(100), Some(30)))
    });
    root.wait_until("the panes at the new size", || {
        find_pane(&root, p).is_some_and(|(_, pos)| {
            pos["rows"].as_u64().is_some_and(|r| r <= 30)
                && pos["cols"].as_u64().is_some_and(|c| c <= 100)
        })
    });

    // ---- Follow both panes with one stream while typing into them.
    json(&root, SEND, &["send", "-t", &pane, "--json", "Z"]);
    arrives(&root, &work, &mut seen, "5a", "a key while streamed");
    let frame = stream.until("the pane's frame with the key", |v| {
        v["kind"] == "screen" && v["pane"].as_u64() == Some(p) && shows(v, "<5a>")
    });
    assert!(frame["seq"].as_u64().unwrap() > 1);
    assert!(frame["size"]["rows"].as_u64().unwrap() <= 30);
    // A capture of the same screen gives the same rows, colours and cursor.
    let c = json(
        &root,
        CAPTURE,
        &["capture", "-t", &pane, "--json", "--styled"],
    );
    assert_eq!(rows_of(&c), rows_of(&frame));
    assert_eq!(c["cursor"]["screen_row"], frame["cursor"]["screen_row"]);
    assert_eq!(c["cursor"]["col"], frame["cursor"]["col"]);
    assert_eq!(c["modes"], frame["modes"]);
    json(&root, SEND, &["send", "-t", &split_pane, "--json", "Y"]);
    stream.until("the split's frame with the key", |v| {
        v["kind"] == "screen" && v["pane"].as_u64() == Some(q) && shows(v, "<59>")
    });
    // The split's program ends: `exited`, and the pane is held.
    json(&root, SEND, &["send", "-t", &split_pane, "--json", "q"]);
    let ended = stream.until("the split's exit", |v| {
        v["kind"] == "exited" && v["pane"].as_u64() == Some(q)
    });
    assert_eq!(
        (ended["exit_code"].as_i64(), ended["exit_signal"].is_null()),
        (Some(7), true)
    );
    root.wait_until("the held pane in the list", || {
        find_pane(&root, q).is_some_and(|(_, pos)| pos["held"] == true)
    });
    let (_, pos) = find_pane(&root, q).unwrap();
    assert_eq!(
        (pos["exited"].as_bool(), pos["exit_code"].as_i64()),
        (Some(true), Some(7))
    );
    assert!(pos["pid"].is_null(), "{pos}");
    // A program that ended takes no more input.
    refused(
        &root,
        &["send", "-t", &split_pane, "--json", "x"],
        1,
        Some("pane_exited"),
    );

    // ---- Close the pane, then the tab (`kill-window -t PANE`), then the
    // session (`kill-session -t =NAME`) with a grace.
    let bare = format!("%{q}");
    refused(&root, &["kill", "-t", &bare], 1, None);
    let closed = json(&root, KILL, &["kill", "-t", &bare, "-y", "--json"]);
    assert_eq!(
        closed,
        serde_json::json!({"v":1,"closed":"pane","session":sid,"tab":tab1,"pane":q,"session_ended":false})
    );
    let gone = stream.until("the split's end", |v| {
        v["kind"] == "gone" && v["pane"].as_u64() == Some(q)
    });
    assert_eq!(gone["reason"], "closed");
    let closed = json(
        &root,
        KILL,
        &["kill", "-t", &format!("@{tab2}"), "-y", "--json"],
    );
    assert_eq!(
        (
            closed["closed"].as_str(),
            closed["tab"].as_u64(),
            closed["pane"].is_null()
        ),
        (Some("tab"), Some(tab2), true)
    );
    assert!(find_pane(&root, run_pane).is_none());
    let closed = json(
        &root,
        KILL,
        &["kill", "-t", "=agent-1", "-y", "--json", "--grace", "2s"],
    );
    assert_eq!(
        (closed["closed"].as_str(), closed["session_ended"].as_bool()),
        (Some("session"), Some(true))
    );
    let gone = stream.until("the session's end", |v| {
        v["kind"] == "gone" && v["pane"].as_u64() == Some(p)
    });
    assert_eq!(gone["reason"], "session_ended");
    assert_eq!(stream.ended(), 0, "the stream ends once every pane is gone");
    assert!(live(&root, "agent-1").is_none());
    refused(
        &root,
        &["kill", "-t", "=agent-1", "-y", "--json"],
        3,
        Some("not_found"),
    );
    // The pane's processes are gone with it.
    root.wait_until("the program and its child ended", || {
        !alive(probe_pid) && !alive(child)
    });
}

#[test]
fn after_a_restart_sessions_are_dormant_until_brought_back_or_forgotten() {
    needs_tools!();
    let mut root = Root::new("");
    root.start_daemon();
    let keep = json(
        &root,
        NEW,
        &["new", "-d", "--json", "-s", "keep", "--on-exit", "hold"],
    );
    let old = json(&root, NEW, &["new", "-d", "--json", "-s", "old"]);
    let old_id = id(&old["session"]["id"]);
    root.term_daemon();
    refused(&root, &["ls", "--json"], 4, None);
    root.start_daemon();
    // `has-session` after a restart: neither is live, both are dormant.
    assert!(live(&root, "keep").is_none() && live(&root, "old").is_none());
    for name in ["keep", "old"] {
        assert_eq!(root.session(name).unwrap()["dormant"], true);
    }
    // Brought back with a fresh shell, its hold on exit kept.
    let r = root.ctl(&["resurrect", "-t", "=keep"]);
    assert_eq!(r.code, 0, "{r}");
    // It keeps its id, and its tab and pane keep theirs.
    let s = live(&root, "keep").expect("live again");
    assert_eq!(s["id"], keep["session"]["id"], "{s}");
    let (_, pos) = find_pane(&root, id(&keep["pane"])).expect("the same pane id");
    assert_eq!(pos["tab_id"], keep["tab"]);
    let r = root.ctl(&["send", "-t", "=keep", "--enter", "exit 5"]);
    assert_eq!(r.code, 0, "{r}");
    root.wait_until("the held shell", || {
        listing(&root)["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["name"] == "keep")
            .flat_map(|s| s["positions"].as_array().cloned().unwrap_or_default())
            .any(|p| p["held"] == true && p["exit_code"] == 5)
    });
    // Forgotten for good.
    let forgot = json(&root, FORGET, &["forget", "-t", "old", "-y", "--json"]);
    assert_eq!(
        forgot["forgot"],
        serde_json::json!({"id": old_id, "name": "old"})
    );
    assert!(root.session("old").is_none());
    refused(
        &root,
        &["forget", "-t", "old", "-y", "--json"],
        3,
        Some("not_found"),
    );
}

/// A tmux pane id names its pane on the whole server, and a program that
/// drives sessions keeps only that id: every command finds a `%ID` or an
/// `@ID` given alone in whichever session has it, not only in the session
/// used most recently; with its session named it works the same.
#[test]
fn a_pane_id_alone_names_its_pane_in_any_session() {
    needs_tools!();
    let mut root = Root::new("");
    root.start_daemon();
    let first = json(&root, NEW, &["new", "-d", "--json", "-s", "first"]);
    let sid = id(&first["session"]["id"]);
    // The newer session is the default one.
    json(&root, NEW, &["new", "-d", "--json", "-s", "second"]);
    let p = id(&first["pane"]);
    let tab = id(&first["tab"]);
    for target in [format!("%{p}"), format!("${sid}:%{p}"), format!("@{tab}")] {
        let c = json(&root, CAPTURE, &["capture", "-t", &target, "--json"]);
        assert_eq!(id(&c["pane"]), p, "{target}");
        let w = json(&root, SEND, &["send", "-t", &target, "--json", "true"]);
        assert_eq!(id(&w["pane"]), p, "{target}");
        let k = json(
            &root,
            SEND_KEYS,
            &["send", "-t", &target, "--json", "--key", "Enter"],
        );
        assert_eq!(id(&k["pane"]), p, "{target}");
        let stream = Stream::start(&root, &["-t", &target]);
        let v = stream.until("a frame of the first session's pane", |_| true);
        assert_eq!(
            (
                v["kind"].as_str(),
                v["pane"].as_u64(),
                v["session"].as_u64()
            ),
            (Some("screen"), Some(p), Some(sid)),
            "{target}"
        );
    }
    let r = root.ctl(&[
        "wait",
        "-t",
        &format!("%{p}"),
        "--prompt",
        "--timeout",
        "1s",
    ]);
    assert_ne!(r.code, 3, "wait finds the pane: {r}");
}

/// A program that takes what it reads whole: in raw mode, with bracketed
/// paste asked for unless its argument says `plain`, it writes the next
/// `$2` bytes it reads to `got.bin` in its folder.
const TAKER: &str = r#"#!/bin/sh
if [ "$1" != plain ]; then printf '\033[?2004h'; fi
stty raw -echo
printf 'READY\r\n'
head -c "$2" > got.bin
printf 'GOT\r\n'
exec sleep 600
"#;

/// `ctl ARGS` with `input` on its standard input, waited for.
fn ctl_with_input(root: &Root, args: &[&str], input: Vec<u8>) -> std::process::Child {
    let mut a = vec!["ctl"];
    a.extend_from_slice(args);
    let mut child = root
        .command(&a)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("send");
    let mut stdin = child.stdin.take().expect("stdin");
    std::thread::spawn(move || {
        use std::io::Write as _;
        let _ = stdin.write_all(&input);
    });
    child
}

/// How often `needle` occurs in `hay`.
fn count(hay: &[u8], needle: &[u8]) -> usize {
    hay.windows(needle.len()).filter(|w| *w == needle).count()
}

/// A text of `len` bytes of lines.
fn lines_of(len: usize) -> Vec<u8> {
    let mut t = Vec::with_capacity(len + 64);
    let mut i = 0u32;
    while t.len() < len {
        t.extend_from_slice(format!("line {i:06} of a long paste\n").as_bytes());
        i += 1;
    }
    t.truncate(len);
    t
}

/// `set-buffer` and `paste-buffer -p` of a large text: one `send --paste`
/// of 256 KiB arrives as one paste, with one pair of brackets when the
/// program asked for them and every byte, while a second writer types:
/// what it typed lands before or after the paste, never inside. Without
/// bracketed paste the line feeds arrive as carriage returns. Over 1 MiB
/// nothing is sent.
#[test]
fn a_paste_of_256_kib_arrives_as_one_paste() {
    needs_tools!();
    let mut root = Root::new("");
    root.start_daemon();
    let taker = root.dir.join("home").join("taker");
    root.script(&taker, TAKER);
    let taker = taker.to_str().unwrap().to_owned();
    let text = lines_of(256 << 10);
    let (start, end) = (b"\x1b[200~".as_slice(), b"\x1b[201~".as_slice());
    let others = 5usize;
    for bracketed in [true, false] {
        let name = if bracketed { "br" } else { "plain" };
        let dir = folder(&root, name);
        let expect = if bracketed {
            start.len() + text.len() + end.len() + others
        } else {
            text.len()
        };
        let made = json(
            &root,
            NEW,
            &[
                "new",
                "-d",
                "--json",
                "-s",
                name,
                "-c",
                dir.to_str().unwrap(),
                "--",
                &taker,
                if bracketed { "brackets" } else { "plain" },
                &expect.to_string(),
            ],
        );
        let pane = format!("%{}", id(&made["pane"]));
        root.wait_until("the program at its prompt", || {
            root.ctl(&["capture", "-t", &pane]).stdout.contains("READY")
        });
        let paste = ctl_with_input(
            &root,
            &["send", "-t", &pane, "--paste", "--json", "-"],
            text.clone(),
        );
        if bracketed {
            // A second writer types while the paste goes.
            for _ in 0..others {
                let r = root.ctl(&["send", "-t", &pane, "Z"]);
                assert_eq!(r.code, 0, "{r}");
            }
        }
        let out = paste.wait_with_output().expect("send");
        assert_eq!(
            out.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let v = validate_json(SEND, &String::from_utf8_lossy(&out.stdout));
        let written = if bracketed {
            start.len() + text.len() + end.len()
        } else {
            text.len()
        };
        assert_eq!(v["written"].as_u64(), Some(written as u64));
        root.wait_until("everything read", || {
            root.ctl(&["capture", "-t", &pane]).stdout.contains("GOT")
        });
        let got = std::fs::read(dir.join("got.bin")).expect("what the program read");
        assert_eq!(got.len(), expect);
        if bracketed {
            assert_eq!((count(&got, start), count(&got, end)), (1, 1));
            let a = got.windows(start.len()).position(|w| w == start).unwrap();
            let b = got.windows(end.len()).position(|w| w == end).unwrap();
            // Every byte of the text between the one pair, nothing else.
            assert!(got[a + start.len()..b] == text[..], "the paste is whole");
            // The other writer's bytes before and after it.
            let outside = [&got[..a], &got[b + end.len()..]].concat();
            assert_eq!(outside, vec![b'Z'; others]);
        } else {
            assert_eq!(count(&got, start), 0);
            let want: Vec<u8> = text
                .iter()
                .map(|&b| if b == b'\n' { b'\r' } else { b })
                .collect();
            assert!(got == want, "every line feed a carriage return");
        }
    }
    // One record in the access log for the whole bracketed paste.
    let size = format!("\"bytes\":{}", start.len() + text.len() + end.len());
    root.wait_until("the paste in the access log", || {
        root.find("access.log").iter().any(|f| {
            std::fs::read_to_string(f).is_ok_and(|s| {
                s.lines()
                    .filter(|l| l.contains("\"action\":\"control_send\"") && l.contains(&size))
                    .count()
                    == 1
            })
        })
    });
    // Over 1 MiB: refused before anything is sent.
    let sends = || {
        root.find("access.log")
            .iter()
            .filter_map(|f| std::fs::read_to_string(f).ok())
            .map(|s| s.matches("\"action\":\"control_send\"").count())
            .sum::<usize>()
    };
    let before = sends();
    let over = ctl_with_input(
        &root,
        &["send", "-t", "=br", "--paste", "--json", "-"],
        vec![b'x'; (1 << 20) + 1],
    )
    .wait_with_output()
    .expect("send");
    assert_eq!(out_code(&over), 2);
    assert_eq!(
        validate_json(ERROR, &String::from_utf8_lossy(&over.stdout))["error"]["name"],
        "usage"
    );
    assert_eq!(sends(), before, "nothing was written");
}

fn out_code(o: &std::process::Output) -> i32 {
    o.status.code().unwrap_or(-1)
}
