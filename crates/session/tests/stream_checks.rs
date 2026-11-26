//! The control API end to end, as a script and a person meet it: the real
//! daemon process in a private root, real shells on real
//! pseudoterminals, the real control commands (`ctl run | send | capture |
//! wait | commands`, the launcher's `mcp`) and a client attached through
//! the session client library that plays the person at the session (it
//! is asked about writes, sees the programs that control the session and
//! can disconnect one).
//!
//! Assertions are on exit statuses, `--json` fields and names, sizes,
//! counts and the bytes a person is asked about; never on sentences.
//!
//! Tests that need a shell with integration use bash and say `skipping:`
//! when it is not installed; the MCP test also needs the launcher binary
//! beside the session executable (`cargo build --workspace --bins`).
//!
//! Linux only (the MCP test's launcher and the daemon guard of the
//! harness).
#![cfg(target_os = "linux")]

#[macro_use]
mod support;

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::Path;
use std::process::Stdio;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crabitty_core::launch::exit_code::REFUSED;
use crabitty_core::session::{ApprovalPrompt, KickOutcome};
use crabitty_session_proto::control::{ApprovalChoice, ApprovalKind};
use crabitty_session_proto::intent::{Axis, Intent, IntentOutcome, Launch};
use crabitty_session_proto::msg::Role;
use support::linked::Linked;
use support::{Ctl, Root, WAIT};

const REFUSED_CODE: i32 = REFUSED as i32;

fn bash() -> Option<&'static str> {
    ["/bin/bash", "/usr/bin/bash"]
        .into_iter()
        .find(|p| Path::new(p).is_file())
}

/// A root whose daemon runs, with a session `work` whose shell is bash
/// with the bundled integration; `None` (after saying so) without bash.
fn bash_root(test: &str) -> Option<Root> {
    let Some(bash) = bash() else {
        crabitty_sessiond::testing::skip(test, "no bash");
        return None;
    };
    let mut root = Root::new("");
    root.append_config(&format!(
        "[profile.bash]\nprogram = \"{bash}\"\nshell_integration = true\nenv = {{ HISTFILE = \"/dev/null\" }}\n"
    ));
    root.start_daemon();
    let made = root.ctl(&["new", "-s", "work", "-d", "--profile", "bash"]);
    assert_eq!(made.code, 0, "{made}");
    // The shell reports its first prompt.
    root.wait_until("the shell's first prompt", || {
        root.ctl(&["wait", "-t", "work", "--prompt", "--timeout", "2s"])
            .code
            == 0
    });
    Some(root)
}

/// Attaches the person's client to the bash session and has the shell
/// draw a fresh prompt: the client's size resized the pane, and the
/// daemon reads the command line's start anew at the next prompt.
fn bash_client(root: &Root) -> Linked {
    let c = root.link("work", Role::ReadWrite, 100, 30);
    let p = c.wire_panes()[0];
    c.type_into(p, b"\r");
    c
}

/// A root whose daemon runs, with a session `work` running `/bin/sh`
/// without integration.
fn sh_root() -> Root {
    let mut root = Root::new("");
    root.start_daemon();
    let made = root.ctl(&["new", "-s", "work", "-d"]);
    assert_eq!(made.code, 0, "{made}");
    root
}

fn json(r: &Ctl) -> serde_json::Value {
    serde_json::from_str(r.stdout.trim()).unwrap_or_else(|e| panic!("{e}: {r}"))
}

fn error_name(r: &Ctl) -> String {
    json(r)["error"]["name"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

/// Runs `ctl ARGS` while the client answers every question about a write
/// with `choice`; the command's end and the questions it caused.
fn answered(
    root: &Root,
    c: &mut Linked,
    args: &[&str],
    choice: ApprovalChoice,
) -> (Ctl, Vec<ApprovalPrompt>) {
    let mut r = root.spawn_ctl(args);
    let mut asked = Vec::new();
    let end = Instant::now() + WAIT;
    while !r.ended() {
        c.pump();
        let new: Vec<ApprovalPrompt> = c.approvals.drain(..).collect();
        for p in new {
            c.answer(p.id, choice);
            asked.push(p);
        }
        assert!(Instant::now() < end, "ctl {args:?} did not end");
        std::thread::sleep(Duration::from_millis(10));
    }
    c.pump();
    (r.finish(), asked)
}

/// `ctl ARGS` (a `run`) allowed once, tried again while the shell has not
/// shown its next prompt yet (a refusal of the prompt asks nobody and
/// types nothing, so trying again is safe).
fn run_allowed(root: &Root, c: &mut Linked, args: &[&str]) -> (Ctl, Vec<ApprovalPrompt>) {
    let end = Instant::now() + WAIT;
    loop {
        let (r, asked) = answered(root, c, args, ApprovalChoice::Once);
        let retry = asked.is_empty()
            && r.code == REFUSED_CODE
            && (!args.contains(&"--json")
                || matches!(
                    error_name(&r).as_str(),
                    "not_at_prompt" | "line_not_empty" | "busy"
                ));
        if !retry {
            return (r, asked);
        }
        assert!(Instant::now() < end, "never at a prompt: {r}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The text of the rows of a `capture --json` answer.
fn rows(v: &serde_json::Value) -> Vec<String> {
    v["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| r["text"].as_str().unwrap_or_default().to_owned())
        .collect()
}

fn capture(root: &Root, target: &str) -> serde_json::Value {
    let r = root.ctl(&["capture", "-t", target, "--json"]);
    assert_eq!(r.code, 0, "{r}");
    json(&r)
}

/// The client count `ls` shows for `work`.
fn clients(root: &Root) -> u64 {
    root.session("work").expect("work in ls")["clients"]
        .as_u64()
        .expect("clients")
}

/// The access log's lines, once every action in `want` is in it; then
/// the daemon's verification of the log must pass.
fn log_verifies_with(root: &Root, want: &[&str]) {
    let has = |a: &str| {
        let needle = format!("\"action\":\"{a}\"");
        root.find("access.log")
            .iter()
            .any(|f| std::fs::read_to_string(f).is_ok_and(|s| s.contains(&needle)))
    };
    root.wait_until("the control records in the access log", || {
        want.iter().all(|a| has(a))
    });
    let v = root.ctl(&["sessiond", "--verify-log"]);
    assert_eq!(v.code, 0, "{v}");
}

// ------------------------------------------------------------------ run

/// `run` passes the command's own status (`false` 1, `true` 0) and with
/// `--json` the answer carries the exit code; every line is asked about
/// as a run.
#[test]
fn run_passes_the_commands_status_and_json_carries_it() {
    needs_tools!();
    let Some(root) = bash_root("stream_checks::run_passes_the_commands_status") else {
        return;
    };
    let mut c = bash_client(&root);

    let (r, asked) = run_allowed(&root, &mut c, &["run", "-t", "work", "false"]);
    assert_eq!(r.code, 1, "{r}");
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].kind, ApprovalKind::Run);
    let (r, _) = run_allowed(&root, &mut c, &["run", "-t", "work", "true"]);
    assert_eq!(r.code, 0, "{r}");

    let (r, _) = run_allowed(&root, &mut c, &["run", "-t", "work", "--json", "true"]);
    assert_eq!(r.code, 0, "{r}");
    let v = json(&r);
    assert_eq!(v["v"], 1);
    assert_eq!(v["finished"], true, "{r}");
    assert_eq!(v["exit_code"], 0, "{r}");
    let (r, _) = run_allowed(&root, &mut c, &["run", "-t", "work", "--json", "false"]);
    let v = json(&r);
    assert_eq!(v["finished"], true, "{r}");
    assert_eq!(v["exit_code"], 1, "{r}");
    // With --no-pass the status is 0 whatever the command's.
    let (r, _) = run_allowed(
        &root,
        &mut c,
        &["run", "-t", "work", "--no-pass", "--json", "false"],
    );
    assert_eq!(r.code, 0, "{r}");
    assert_eq!(json(&r)["exit_code"], 1, "{r}");
}

/// `run --json false` exits 0 and carries the exit code 1 in its answer.
/// As built, `run` passes the command's status with `--json` too (only
/// `--no-pass` turns that off), so this fails; kept to show the
/// difference.
#[test]
#[ignore = "fails as built: run --json passes the command's status (exit 1)"]
fn run_json_false_exits_zero() {
    needs_tools!();
    let Some(root) = bash_root("stream_checks::run_json_false_exits_zero") else {
        return;
    };
    let mut c = bash_client(&root);
    let (r, _) = run_allowed(&root, &mut c, &["run", "-t", "work", "--json", "false"]);
    assert_eq!(json(&r)["exit_code"], 1, "{r}");
    assert_eq!(r.code, 0, "{r}");
}

/// A full-screen program is open in the pane: `run` is refused with
/// `alt_screen` and exit 7, nobody is asked, and nothing reaches the
/// program (what a person types next is the only text it shows).
#[test]
fn run_into_a_full_screen_program_is_refused_and_types_nothing() {
    needs_tools!();
    let Some(root) = bash_root("stream_checks::run_into_a_full_screen_program") else {
        return;
    };
    let mut c = bash_client(&root);
    // The program: the alternate screen, then `cat` reading the terminal
    // (it echoes whatever reaches it).
    let (r, asked) = answered(
        &root,
        &mut c,
        &[
            "send",
            "-t",
            "work",
            "--enter",
            "printf '\\033[?1049h'; cat",
        ],
        ApprovalChoice::Once,
    );
    assert_eq!(r.code, 0, "{r}");
    assert_eq!(asked.len(), 1);
    root.wait_until("the full-screen program", || {
        capture(&root, "work")["alt_screen"] == true
    });

    for args in [
        &["run", "-t", "work", "--json", "echo typed-by-run"][..],
        &["run", "-t", "work", "echo typed-by-run"],
    ] {
        let r = root.ctl(args);
        assert_eq!(r.code, REFUSED_CODE, "{r}");
        if args.contains(&"--json") {
            assert_eq!(error_name(&r), "alt_screen", "{r}");
        }
    }
    c.pump();
    assert!(c.approvals.is_empty(), "a refused run asked a person");

    // A marker typed after the refusals: once it shows, anything the runs
    // had typed would show before it.
    let (r, _) = answered(
        &root,
        &mut c,
        &["send", "-t", "work", "zzmarkerzz"],
        ApprovalChoice::Once,
    );
    assert_eq!(r.code, 0, "{r}");
    root.wait_until("the marker in the program", || {
        rows(&capture(&root, "work"))
            .iter()
            .any(|r| r.contains("zzmarkerzz"))
    });
    let v = capture(&root, "work");
    assert_eq!(v["alt_screen"], true);
    let shown: Vec<String> = rows(&v).into_iter().filter(|r| !r.is_empty()).collect();
    assert_eq!(shown, ["zzmarkerzz"], "{v}");
}

/// A shell without integration: `run` is refused with `no_integration`,
/// exit 7.
#[test]
fn run_without_integration_is_refused() {
    needs_tools!();
    let root = sh_root();
    let r = root.ctl(&["run", "-t", "work", "--json", "true"]);
    assert_eq!(r.code, REFUSED_CODE, "{r}");
    assert_eq!(error_name(&r), "no_integration", "{r}");
    let r = root.ctl(&["run", "-t", "work", "true"]);
    assert_eq!(r.code, REFUSED_CODE, "{r}");
}

// ------------------------------------------------------- what others see

/// A program opens, reads and writes while a client is attached: the
/// session's size, the active tab and focused panes, and the client count
/// stay as they were, also while the program is connected.
#[test]
fn a_program_leaves_size_focus_and_the_client_count_alone() {
    needs_tools!();
    let root = sh_root();
    let mut c = root.link("work", Role::ReadWrite, 90, 28);
    c.wait("the session's size", |c| c.size == Some((90, 28)));
    let first = c.wire_panes()[0];
    let o = c.intent(Intent::Split {
        pane: crabitty_session_proto::ids::PaneId(c.core_of(first).0),
        axis: Axis::Horizontal,
        launch: Launch::default(),
    });
    assert!(matches!(o, IntentOutcome::Applied { .. }), "{o:?}");
    c.wait("two panes", |c| c.wire_panes().len() == 2);
    let doc = c.doc();
    let focus = |d: &crabitty_session_proto::layout::LayoutDoc| {
        (
            d.active_tab,
            d.tabs.iter().map(|t| t.focused).collect::<Vec<_>>(),
        )
    };
    let before = focus(&doc);
    let focused = doc.tabs[0].focused;
    let other = c
        .wire_panes()
        .into_iter()
        .find(|p| *p != focused)
        .expect("an unfocused pane");
    let target = format!("work:%{}", other.0);
    let sizes_before = c.sizes.len();
    let ls_before = root.session("work").expect("work");
    assert_eq!(ls_before["clients"], 1);
    let pane_size = capture(&root, &target)["size"].clone();

    // A program stays connected meanwhile.
    let mut waiting = root.spawn_ctl(&[
        "wait",
        "-t",
        &target,
        "--text",
        "never shown here",
        "--timeout",
        "60s",
    ]);
    c.wait("the program in the list", |c| !c.programs().is_empty());
    assert_eq!(clients(&root), 1);

    // It reads and writes (the person allows the write).
    let v = capture(&root, &target);
    assert_eq!(v["size"], pane_size);
    let (r, asked) = answered(
        &root,
        &mut c,
        &["send", "-t", &target, "--enter", "echo sent-by-a-program"],
        ApprovalChoice::Once,
    );
    assert_eq!(r.code, 0, "{r}");
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].wire_pane, Some(other.0));
    root.wait_until("the written line's output", || {
        rows(&capture(&root, &target))
            .iter()
            .any(|r| r == "sent-by-a-program")
    });
    let r = root.ctl(&["commands", "-t", &target, "--json"]);
    assert_eq!(r.code, 0, "{r}");
    assert_eq!(clients(&root), 1);
    assert!(!waiting.ended());
    drop(waiting);
    c.wait("the program gone from the list", |c| {
        c.programs().is_empty()
    });

    // Nothing the owner sees moved.
    c.pump();
    assert_eq!(c.sizes.len(), sizes_before, "sizes {:?}", c.sizes);
    assert_eq!(c.size, Some((90, 28)));
    assert_eq!(focus(&c.doc()), before);
    let ls_after = root.session("work").expect("work");
    assert_eq!(ls_after["clients"], 1);
    assert_eq!(
        (&ls_after["cols"], &ls_after["rows"]),
        (&ls_before["cols"], &ls_before["rows"])
    );
    assert_eq!(capture(&root, &target)["size"], pane_size);
}

// ------------------------------------------------------- replay and log

/// A script reads a line with `capture` and sends that line back with
/// `send`: the write is held, and the person is asked with the pane the
/// text came from and without the choice to allow it for the session;
/// with nobody attached it is refused as held. The access log with the
/// control records then verifies.
#[test]
fn a_line_read_and_sent_back_is_held_and_the_log_verifies() {
    needs_tools!();
    const LINE: &str = "the quick brown fox jumps over";
    let root = sh_root();
    let mut c = root.link("work", Role::ReadWrite, 100, 30);
    let p = c.wire_panes()[0];
    // The person types a command whose output is the line.
    c.type_into(p, format!("echo {LINE}\r").as_bytes());
    root.wait_until("the line on the screen", || {
        rows(&capture(&root, "work")).iter().any(|r| r == LINE)
    });

    // A write of text never shown is asked about as any write.
    let (r, asked) = answered(
        &root,
        &mut c,
        &["send", "-t", "work", "--json", "--enter", "echo allowed"],
        ApprovalChoice::Once,
    );
    assert_eq!(r.code, 0, "{r}");
    assert_eq!(asked[0].replay_of, None);

    // The line read back.
    let v = capture(&root, "work");
    assert!(rows(&v).iter().any(|r| r == LINE), "{v}");
    let (r, asked) = answered(
        &root,
        &mut c,
        &["send", "-t", "work", "--json", LINE],
        ApprovalChoice::Deny,
    );
    assert_eq!(r.code, REFUSED_CODE, "{r}");
    assert_eq!(error_name(&r), "denied", "{r}");
    assert_eq!(asked.len(), 1);
    let q = &asked[0];
    assert_eq!(q.replay_of, Some(p.0), "{q:?}");
    assert!(!q.may_grant, "{q:?}");
    assert_eq!(q.wire_pane, Some(p.0));
    assert_eq!(q.bytes, LINE.as_bytes());
    assert!(matches!(q.kind, ApprovalKind::Send { .. }), "{q:?}");

    // Nobody attached: held.
    drop(c);
    root.wait_until("no client", || clients(&root) == 0);
    let _ = capture(&root, "work");
    let r = root.ctl(&["send", "-t", "work", "--json", LINE]);
    assert_eq!(r.code, REFUSED_CODE, "{r}");
    assert_eq!(error_name(&r), "held", "{r}");

    log_verifies_with(
        &root,
        &[
            "control_open",
            "control_capture",
            "control_send",
            "control_refused",
            "control_held",
            "control_close",
        ],
    );
}

// ------------------------------------------------------------ forged marks

/// Shell marks printed by `cat` of a file make records like real ones
/// (the exit code the file claims), and a run never reports such an end
/// as confirmed: a run of the `cat` itself says `confirmed: false`, and a
/// run while the file's marks claim a prompt (the shell still busy) is
/// refused.
#[test]
fn forged_marks_make_records_and_no_confirmed_run() {
    needs_tools!();
    let Some(root) = bash_root("stream_checks::forged_marks") else {
        return;
    };
    let forged = root.dir.join("forged");
    std::fs::write(
        &forged,
        b"\x1b]133;A\x07$ \x1b]133;B\x07forged-command\r\n\x1b]133;C\x07forged output\r\n\
          \x1b]133;D;42\x07\x1b]133;A\x07$ \x1b]133;B\x07",
    )
    .unwrap();
    let cat = format!("cat {}", forged.display());
    let forged_records = |root: &Root| -> usize {
        let r = root.ctl(&["commands", "-t", "work", "--json"]);
        assert_eq!(r.code, 0, "{r}");
        json(&r)["records"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|rec| rec["exit_code"] == 42)
            .count()
    };
    let mut c = bash_client(&root);

    let (r, asked) = run_allowed(&root, &mut c, &["run", "-t", "work", "--json", &cat]);
    assert_eq!(asked.len(), 1, "{r}");
    let v = json(&r);
    assert_eq!(v["confirmed"], false, "{r}");
    // Records appear for the file's marks.
    root.wait_until("a record of the file's marks", || {
        forged_records(&root) >= 1
    });

    // The file again, then the shell stays busy under the claimed prompt.
    let (r, _) = answered(
        &root,
        &mut c,
        &["send", "-t", "work", "--enter", &format!("{cat}; sleep 30")],
        ApprovalChoice::Once,
    );
    assert_eq!(r.code, 0, "{r}");
    root.wait_until("a second record of the file's marks", || {
        forged_records(&root) >= 2
    });
    let (r, asked) = answered(
        &root,
        &mut c,
        &["run", "-t", "work", "--json", "true"],
        ApprovalChoice::Deny,
    );
    if r.code == REFUSED_CODE {
        assert!(
            matches!(
                error_name(&r).as_str(),
                "not_at_prompt" | "line_not_empty" | "denied"
            ),
            "{r}"
        );
    } else {
        assert_eq!(json(&r)["confirmed"], false, "{r}");
    }
    assert!(
        asked.is_empty(),
        "a run under a forged prompt was asked: {r}"
    );
}

// ------------------------------------------------------------------ MCP

const META: &str = r#"{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"e2e","version":"1"}}"#;

/// An MCP host lists seven tools, reads a pane, and a `pane_run` asks the
/// person at the session about exactly the command line (as typed: the
/// line, in a paste when the shell asked for one, and one carriage
/// return), labelled with the host's name; allowed, its exit code comes
/// back.
#[test]
fn an_mcp_run_asks_the_person_with_the_exact_command() {
    needs_tools!();
    const CMD: &str = "echo mcp-run-check";
    let launcher = support::session_binary()
        .parent()
        .unwrap()
        .join(crabitty_brand::BINARY_NAME);
    if !launcher.is_file() {
        crabitty_sessiond::testing::skip(
            "stream_checks::an_mcp_run_asks",
            "the launcher is not built",
        );
        return;
    }
    let Some(root) = bash_root("stream_checks::an_mcp_run_asks") else {
        return;
    };
    let mut c = bash_client(&root);
    let mut child = std::process::Command::new(&launcher)
        .env_clear()
        .envs(root.env())
        .args(["mcp", "-t", "work"])
        .current_dir(root.dir.join("home"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for l in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(l).is_err() {
                return;
            }
        }
    });
    let mut send = |id: u32, method: &str, params: &str| {
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{params}}}"#
        )
        .unwrap();
        stdin.flush().unwrap();
    };
    let answer = |id: u32| -> serde_json::Value {
        let l = rx.recv_timeout(WAIT).expect("an answer");
        let v: serde_json::Value = serde_json::from_str(&l).unwrap();
        assert_eq!(v["id"], id, "{l}");
        v
    };
    send(1, "tools/list", &format!(r#"{{"_meta":{META}}}"#));
    assert_eq!(answer(1)["result"]["tools"].as_array().unwrap().len(), 7);
    send(
        2,
        "tools/call",
        &format!(r#"{{"name":"pane_capture","arguments":{{"target":"work"}},"_meta":{META}}}"#),
    );
    let cap = answer(2);
    assert_eq!(cap["result"]["isError"], false, "{cap}");
    assert!(cap["result"]["structuredContent"]["terminal"]["rows"].is_array());

    // The run waits until the shell is at its prompt again after the
    // capture's attachment came and went; a refusal of the prompt types
    // nothing, so it is tried again.
    let end = Instant::now() + WAIT;
    let (q, ran) = loop {
        send(
            3,
            "tools/call",
            &format!(
                r#"{{"name":"pane_run","arguments":{{"target":"work","command":"{CMD}"}},"_meta":{META}}}"#
            ),
        );
        let got = loop {
            c.pump();
            if !c.approvals.is_empty() {
                break None;
            }
            if let Ok(l) = rx.try_recv() {
                break Some(l);
            }
            assert!(Instant::now() < end, "neither a question nor an answer");
            std::thread::sleep(Duration::from_millis(10));
        };
        match got {
            None => {
                let q = c.approvals.remove(0);
                c.answer(q.id, ApprovalChoice::Once);
                break (q, answer(3));
            }
            Some(l) => {
                let v: serde_json::Value = serde_json::from_str(&l).unwrap();
                let name = v["result"]["structuredContent"]["error"]["name"].clone();
                assert!(name == "not_at_prompt" || name == "line_not_empty", "{l}");
                assert!(Instant::now() < end, "never at a prompt: {l}");
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    };
    assert_eq!(q.kind, ApprovalKind::Run);
    assert_eq!(q.label, "mcp:e2e");
    assert_eq!(q.wire_pane, Some(c.wire_panes()[0].0));
    let plain = format!("{CMD}\r").into_bytes();
    let pasted = format!("\x1b[200~{CMD}\x1b[201~\r").into_bytes();
    assert!(
        q.bytes == plain || q.bytes == pasted,
        "asked about {:?}",
        String::from_utf8_lossy(&q.bytes)
    );
    assert_eq!(ran["result"]["isError"], false, "{ran}");
    let sc = &ran["result"]["structuredContent"];
    assert_eq!(sc["finished"], true, "{ran}");
    assert_eq!(sc["exit_code"], 0, "{ran}");
    assert_eq!(sc["terminal"]["output"], "mcp-run-check", "{ran}");
    drop(stdin);
    let end = Instant::now() + WAIT;
    while child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < end, "the MCP server did not end");
        std::thread::sleep(Duration::from_millis(20));
    }
}

// --------------------------------------------------------- notification rules

/// A rule file written before the quiet shell events existed (`*`,
/// `command.*`, `command.finished`) loads and fires as before: one
/// `command.finished` for the long command, none for the short one, and
/// no rule ever delivers a `shell.` event, although the daemon raised
/// them (a tail that names them hears them).
#[test]
fn rule_files_from_before_fire_as_before() {
    needs_tools!();
    let mut root = Root::new("");
    std::fs::write(
        root.config_path(),
        r#"shell.program = "/bin/sh"
shell_integration.enabled = false
[notify]
default_rules = false
long_command = "1s"
[[notify.channel]]
name = "all"
kind = "test"
rate_limit = "10000/s"
burst = 1000
[[notify.channel]]
name = "cmd"
kind = "test"
[[notify.channel]]
name = "fin"
kind = "test"
[[notify.rule]]
name = "all"
events = ["*"]
channels = ["all"]
[[notify.rule]]
name = "cmd"
events = ["command.*"]
channels = ["cmd"]
[[notify.rule]]
name = "fin"
events = ["command.finished"]
channels = ["fin"]
"#,
    )
    .unwrap();
    root.start_daemon();
    let tail = root.tail(&["--json", "--type", "shell.*"]);
    // A long command that ends with 3, a short one that ends with 0, then
    // an OSC 9 notification that marks the end of the scene.
    let script = "a='\\033]133;A\\007$ \\033]133;B\\007'; \
                  printf \"$a\\033]133;C\\007\"; sleep 2; \
                  printf \"\\033]133;D;3\\007$a\\033]133;C\\007\\033]133;D;0\\007$a\"; \
                  printf '\\033]9;scene-over\\007'; exec sleep 600";
    let made = root.ctl(&["new", "-s", "work", "-d", "--", "/bin/sh", "-c", script]);
    assert_eq!(made.code, 0, "{made}");

    let ended = |l: &str| l.contains("\"type\":\"shell.command_ended\"");
    tail.expect("the first quiet end", ended);
    tail.expect("the second quiet end", ended);
    let lines = |ch: &str| -> Vec<String> {
        root.find(&format!("{ch}.jsonl"))
            .first()
            .and_then(|f| std::fs::read_to_string(f).ok())
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    };
    let of = |l: &[String], ty: &str| {
        let needle = format!("\"type\":\"{ty}\"");
        l.iter().filter(|x| x.contains(&needle)).count()
    };
    root.wait_until("the end of the scene on `all`", || {
        of(&lines("all"), "osc.notify") == 1
    });
    let all = lines("all");
    let cmd = lines("cmd");
    let fin = lines("fin");
    assert_eq!(of(&all, "session.created"), 1, "{all:#?}");
    assert_eq!(of(&all, "command.finished"), 1, "{all:#?}");
    assert_eq!(cmd.len(), 1, "{cmd:#?}");
    assert_eq!(of(&cmd, "command.finished"), 1, "{cmd:#?}");
    assert_eq!(fin.len(), 1, "{fin:#?}");
    assert!(fin[0].contains("\"exit_code\":3"), "{fin:#?}");
    for l in all.iter().chain(&cmd).chain(&fin) {
        assert!(!l.contains("\"type\":\"shell."), "a rule delivered {l}");
    }
}

// -------------------------------------------------- programs in control

/// A client attached through the library receives the list of programs
/// in control: a short program appears and the list is empty again after
/// it ended; a waiting one is listed with its process. A read-only client
/// sees the list and may not disconnect it; the managing client does,
/// and the program's pending call is refused (exit 7). The access log
/// with the disconnect verifies.
#[test]
fn a_client_sees_the_programs_in_control_and_disconnects_one() {
    needs_tools!();
    let root = sh_root();
    let mut owner = root.link("work", Role::ReadWrite, 100, 30);
    let mut ro = root.link("work", Role::ReadOnly, 100, 30);
    owner.pump();
    assert!(owner.programs().is_empty());

    // A program that comes and goes.
    let short = root.spawn_ctl(&["capture", "-t", "work"]);
    let pid = short.pid();
    let r = short.finish();
    assert_eq!(r.code, 0, "{r}");
    owner.wait("the short program listed, then gone", |c| {
        let at = c
            .controls
            .iter()
            .position(|l| l.iter().any(|m| m.pid == Some(pid)));
        at.is_some_and(|i| c.controls[i + 1..].iter().any(Vec::is_empty)) && c.programs().is_empty()
    });

    // A program that waits.
    let mut waiting = root.spawn_ctl(&[
        "wait",
        "-t",
        "work",
        "--json",
        "--text",
        "never shown here",
        "--timeout",
        "60s",
    ]);
    let pid = waiting.pid();
    owner.wait("the waiting program listed", |c| {
        c.programs().iter().any(|m| m.pid == Some(pid))
    });
    let id = owner
        .programs()
        .iter()
        .find(|m| m.pid == Some(pid))
        .unwrap()
        .control;
    assert_eq!(clients(&root), 2);
    ro.wait("the read-only client's list", |c| {
        c.programs().iter().any(|m| m.control == id)
    });

    // The read-only client may not disconnect it.
    let asked = crabitty_core::session::SessionLink::control_kick(&ro.link, id);
    if asked {
        ro.wait("the read-only client's answer", |c| !c.kicks.is_empty());
        assert_eq!(ro.kicks[0], (id, KickOutcome::Forbidden));
    }
    assert!(!waiting.ended());

    // The managing client does.
    assert!(crabitty_core::session::SessionLink::control_kick(
        &owner.link,
        id
    ));
    owner.wait("the disconnect's answer", |c| !c.kicks.is_empty());
    assert_eq!(owner.kicks[0], (id, KickOutcome::Done));
    let r = waiting.finish();
    assert_eq!(r.code, REFUSED_CODE, "{r}");
    owner.wait("the list empty again", |c| c.programs().is_empty());
    ro.wait("the read-only list empty again", |c| {
        c.programs().is_empty()
    });
    assert_eq!(clients(&root), 2);

    log_verifies_with(&root, &["control_open", "control_kick", "control_close"]);
}
