//! The control API end to end, as a script and a person meet it: the real
//! daemon process in a private root, real shells on real
//! pseudoterminals, the real control commands (`ctl run | send | capture |
//! wait | commands`, the launcher's `mcp`) and a client attached through
//! the session client library that plays the person at the session (it
//! sees the programs that control the session and can disconnect one;
//! nobody is asked before a program types).
//!
//! Assertions are on exit statuses, `--json` fields and names, sizes,
//! counts and the bytes that reach a pane; never on sentences.
//!
//! Tests that need a shell with integration use bash and say `skipping:`
//! when it is not installed; the MCP test also needs the launcher binary
//! beside the session executable (`cargo build --workspace --bins`).
//!
//! Linux and macOS (on macOS bash is the system's 3.2, which the
//! integration supports).
#![cfg(any(target_os = "linux", target_os = "macos"))]

#[macro_use]
mod support;

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::Path;
use std::process::Stdio;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crabitty_core::launch::exit_code::REFUSED;
use crabitty_core::session::KickOutcome;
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

/// Runs `ctl ARGS` while the client keeps reading its link (it sees the
/// programs and their writes); the command's end. Nobody is asked.
fn typed(root: &Root, c: &mut Linked, args: &[&str]) -> Ctl {
    let mut r = root.spawn_ctl(args);
    let end = Instant::now() + WAIT;
    while !r.ended() {
        c.pump();
        assert!(Instant::now() < end, "ctl {args:?} did not end");
        std::thread::sleep(Duration::from_millis(10));
    }
    c.pump();
    r.finish()
}

/// `ctl ARGS` (a `run`), tried again while the shell has not shown its
/// next prompt yet (a refusal of the prompt types nothing, so trying again
/// is safe).
fn run_at_prompt(root: &Root, c: &mut Linked, args: &[&str]) -> Ctl {
    let end = Instant::now() + WAIT;
    loop {
        let r = typed(root, c, args);
        let retry = r.code == REFUSED_CODE
            && (!args.contains(&"--json")
                || matches!(
                    error_name(&r).as_str(),
                    "not_at_prompt" | "line_not_empty" | "busy"
                ));
        if !retry {
            return r;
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

// ----------------------------------------------------------- over SSH

/// The owner over SSH: `run`, `send` and `capture` with `-H` reach the
/// host's daemon through the tests' stand-in for `ssh` (the bridge of this
/// root), `run` passes the command's status, the person's client sees a
/// program "over SSH" and the access log records it so. A host alias that
/// is not one, and `-H` with `--of`, are usage errors; a host that refuses
/// is a transport failure.
#[test]
fn the_commands_reach_the_owners_daemon_over_ssh() {
    needs_tools!();
    let Some(root) = bash_root("stream_checks::the_commands_reach_the_owners_daemon_over_ssh")
    else {
        return;
    };
    let mut c = bash_client(&root);
    let far = ["-H", "testhost", "-t", "work"];
    let with = |words: &[&'static str]| -> Vec<&'static str> {
        let mut v = vec![words[0]];
        v.extend_from_slice(&far);
        v.extend_from_slice(&words[1..]);
        v
    };
    let r = run_at_prompt(&root, &mut c, &with(&["run", "false"]));
    assert_eq!(r.code, 1, "{r}");
    let r = run_at_prompt(&root, &mut c, &with(&["run", "--json", "true"]));
    assert_eq!(r.code, 0, "{r}");
    assert_eq!(json(&r)["exit_code"], 0, "{r}");
    let r = run_at_prompt(
        &root,
        &mut c,
        &with(&["send", "--json", "--enter", "echo far-$((6*7))"]),
    );
    assert_eq!(r.code, 0, "{r}");
    root.wait_until("the far command's output", || {
        let r = root.ctl(&with(&["capture", "--json"]));
        r.code == 0 && rows(&json(&r)).iter().any(|l| l.contains("far-42"))
    });
    let log = std::fs::read_to_string(root.dir.join("ssh.log")).unwrap_or_default();
    assert!(log.contains("-- testhost"), "{log}");
    // The person saw a program that came over SSH.
    c.pump();
    assert!(
        c.controls
            .iter()
            .flatten()
            .any(|m| m.transport == crabitty_core::session::ControlTransport::Ssh),
        "{:?}",
        c.controls
    );
    // The access log has the writes with the transport, and verifies.
    log_verifies_with(&root, &["control_send", "control_run"]);
    let ssh_send = root.find("access.log").iter().any(|f| {
        std::fs::read_to_string(f).is_ok_and(|s| {
            s.lines().any(|l| {
                l.contains("\"action\":\"control_send\"") && l.contains("\"transport\":\"ssh\"")
            })
        })
    });
    assert!(ssh_send);
    // Usage errors, and a host that refuses.
    for (args, code) in [
        (&["send", "-H", "-oProxyCommand=x", "x"][..], 2),
        (&["capture", "-H", "testhost", "--of", "dana"], 2),
        (&["capture", "-H", "testhost", "--token-name", "ci"], 2),
        (&["capture", "-H", "down", "-t", "work"], 6),
    ] {
        let r = root.ctl(args);
        assert_eq!(r.code, code, "{r}");
    }
}

// ------------------------------------------------------------------ run

/// `run` passes the command's own status (`false` 1, `true` 0) and with
/// `--json` the answer carries the exit code. Nobody is asked.
#[test]
fn run_passes_the_commands_status_and_json_carries_it() {
    needs_tools!();
    let Some(root) = bash_root("stream_checks::run_passes_the_commands_status") else {
        return;
    };
    let mut c = bash_client(&root);

    let r = run_at_prompt(&root, &mut c, &["run", "-t", "work", "false"]);
    assert_eq!(r.code, 1, "{r}");
    let r = run_at_prompt(&root, &mut c, &["run", "-t", "work", "true"]);
    assert_eq!(r.code, 0, "{r}");

    let r = run_at_prompt(&root, &mut c, &["run", "-t", "work", "--json", "true"]);
    assert_eq!(r.code, 0, "{r}");
    let v = json(&r);
    assert_eq!(v["v"], 1);
    assert_eq!(v["finished"], true, "{r}");
    assert_eq!(v["exit_code"], 0, "{r}");
    let r = run_at_prompt(&root, &mut c, &["run", "-t", "work", "--json", "false"]);
    let v = json(&r);
    assert_eq!(v["finished"], true, "{r}");
    assert_eq!(v["exit_code"], 1, "{r}");
    // With --no-pass the status is 0 whatever the command's.
    let r = run_at_prompt(
        &root,
        &mut c,
        &["run", "-t", "work", "--no-pass", "--json", "false"],
    );
    assert_eq!(r.code, 0, "{r}");
    assert_eq!(json(&r)["exit_code"], 1, "{r}");
}

/// A full-screen program is open in the pane: `run` is refused with
/// `alt_screen` and exit 7, and nothing reaches the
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
    let r = typed(
        &root,
        &mut c,
        &[
            "send",
            "-t",
            "work",
            "--enter",
            "printf '\\033[?1049h'; cat",
        ],
    );
    assert_eq!(r.code, 0, "{r}");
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

    // A marker typed after the refusals: once it shows, anything the runs
    // had typed would show before it.
    let r = typed(&root, &mut c, &["send", "-t", "work", "zzmarkerzz"]);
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

    // It reads and writes; nobody is asked.
    let v = capture(&root, &target);
    assert_eq!(v["size"], pane_size);
    let r = typed(
        &root,
        &mut c,
        &["send", "-t", &target, "--enter", "echo sent-by-a-program"],
    );
    assert_eq!(r.code, 0, "{r}");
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
/// `send`: it is typed, also with nobody attached, exactly as read. The
/// access log with the control records then verifies.
#[test]
fn a_line_read_and_sent_back_is_typed_and_the_log_verifies() {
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

    // The line read back, and sent back as a comment so that the shell
    // only shows it.
    let v = capture(&root, "work");
    assert!(rows(&v).iter().any(|r| r == LINE), "{v}");
    let back = format!("# {LINE}");
    let r = typed(&root, &mut c, &["send", "-t", "work", "--json", &back]);
    assert_eq!(r.code, 0, "{r}");
    assert_eq!(json(&r)["written"], back.len(), "{r}");
    root.wait_until("the line typed at the prompt", || {
        rows(&capture(&root, "work"))
            .iter()
            .any(|r| r.ends_with(&back))
    });

    // Nobody attached: typed all the same.
    drop(c);
    root.wait_until("no client", || clients(&root) == 0);
    let r = root.ctl(&["send", "-t", "work", "--json", "--enter", ""]);
    assert_eq!(r.code, 0, "{r}");
    let r = root.ctl(&["send", "-t", "work", "--json", LINE]);
    assert_eq!(r.code, 0, "{r}");
    assert_eq!(json(&r)["written"], LINE.len(), "{r}");

    log_verifies_with(
        &root,
        &[
            "control_open",
            "control_capture",
            "control_send",
            "control_close",
        ],
    );
}

// ------------------------------------------------------------ forged marks

/// Broken, this shows shell marks that a program prints (`cat` of a file
/// holding them, without the pane's secret) ending a run early, giving it
/// the exit status they claim or cutting its output, adding a record of
/// the pane's own with their claimed status, or making the pane look as
/// if it were at a prompt while the shell's command still runs.
///
/// The bundled bash signs its marks with the pane's secret, so the marks
/// in the file are not the shell's: inside a command the shell signed they
/// are entries under that command (in the audit log, with the command as
/// their parent), and the pane's records, its prompt state and its runs
/// follow the signed marks only. A run of the `cat` therefore ends at the
/// shell's own end, with `cat`'s own status, all of what `cat` printed as
/// its output, and an end the shell confirmed.
#[test]
fn forged_marks_cannot_end_or_falsify_a_run() {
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
    let records = |root: &Root| -> Vec<serde_json::Value> {
        let r = root.ctl(&["commands", "-t", "work", "--json"]);
        assert_eq!(r.code, 0, "{r}");
        json(&r)["records"].as_array().cloned().unwrap_or_default()
    };
    let mut c = bash_client(&root);

    let r = run_at_prompt(&root, &mut c, &["run", "-t", "work", "--json", &cat]);
    assert_eq!(r.code, 0, "{r}");
    let v = json(&r);
    // The shell's own end: `cat` succeeded, whatever the file claims.
    assert_eq!(v["finished"], true, "{r}");
    assert_eq!(v["still_running"], false, "{r}");
    assert_eq!(v["end"], "finished", "{r}");
    assert_eq!(v["exit_code"], 0, "{r}");
    assert_eq!(v["matched"], true, "{r}");
    // Everything `cat` printed, the text after the claimed end included:
    // the claimed end did not cut the output.
    assert_eq!(
        v["output"].as_str().map(str::trim_end),
        Some("$ forged-command\nforged output\n$"),
        "{r}"
    );
    // Exactly one end and one prompt, both the shell's: confirmed.
    assert_eq!(v["confirmed"], true, "{r}");
    // The pane's records: the run's, with `cat`'s status; none with the
    // status the file claims, and none other than the shell's commands.
    let list = records(&root);
    let mine = list
        .iter()
        .find(|rec| rec["id"] == v["record"])
        .unwrap_or_else(|| panic!("the run's record in {list:?}"));
    assert_eq!(mine["exit_code"], 0, "{mine}");
    assert_eq!(mine["command"].as_str(), Some(cat.as_str()), "{mine}");
    assert!(
        !list
            .iter()
            .any(|rec| rec["exit_code"] == 42 || rec["command"].as_str() == Some("forged-command")),
        "{list:?}"
    );

    // The file again, then the shell stays busy under the prompt the file
    // claims: no run is typed while the shell's command runs.
    let r = typed(
        &root,
        &mut c,
        &["send", "-t", "work", "--enter", &format!("{cat}; sleep 30")],
    );
    assert_eq!(r.code, 0, "{r}");
    root.wait_until("the file's text shown again", || {
        rows(&capture(&root, "work"))
            .iter()
            .filter(|row| row.as_str() == "forged output")
            .count()
            >= 2
    });
    // For a while after the claimed prompt came: refused every time, as
    // the shell is not at a prompt, and nothing typed.
    let until = Instant::now() + Duration::from_secs(1);
    while Instant::now() < until {
        let r = typed(&root, &mut c, &["run", "-t", "work", "--json", "true"]);
        assert_eq!(r.code, REFUSED_CODE, "{r}");
        assert_eq!(error_name(&r), "not_at_prompt", "{r}");
    }
    let list = records(&root);
    assert!(
        !list.iter().any(|rec| rec["exit_code"] == 42
            || rec["command"].as_str() == Some("forged-command")
            || rec["command"].as_str() == Some("true")),
        "{list:?}"
    );
}

// ------------------------------------------------------------------ MCP

/// The tools `mcp` lists for the account's own daemon with every right
/// asked for and no token, in their order.
const NAMES_ALL: [&str; 10] = [
    "session_list",
    "pane_capture",
    "pane_read",
    "pane_wait",
    "pane_commands",
    "pane_send",
    "pane_run",
    "history_search",
    "history_show",
    "history_pane",
];

const META: &str = r#"{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"e2e","version":"1"}}"#;

/// An MCP host lists the seven pane tools and the three history tools
/// (the server reaches the account's own daemon with every right), reads a
/// pane, and a `pane_run` is typed
/// at once with nobody asked: the client at the session sees the server
/// (labelled with the host's name) in its list and is never asked, and
/// the exit code and output come back.
#[test]
fn an_mcp_run_is_typed_with_no_question() {
    needs_tools!();
    const CMD: &str = "echo mcp-run-check";
    let launcher = support::session_binary()
        .parent()
        .unwrap()
        .join(crabitty_brand::BINARY_NAME);
    if !launcher.is_file() {
        crabitty_sessiond::testing::skip(
            "stream_checks::an_mcp_run_is_typed",
            "the launcher is not built",
        );
        return;
    }
    let Some(root) = bash_root("stream_checks::an_mcp_run_is_typed") else {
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
    // The seven pane tools and, as the server reaches this account's own
    // daemon with every right asked for and no token, the three history
    // tools.
    let listed = answer(1);
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, NAMES_ALL, "{listed}");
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
    let ran = loop {
        send(
            3,
            "tools/call",
            &format!(
                r#"{{"name":"pane_run","arguments":{{"target":"work","command":"{CMD}"}},"_meta":{META}}}"#
            ),
        );
        let l = loop {
            c.pump();
            if let Ok(l) = rx.try_recv() {
                break l;
            }
            assert!(Instant::now() < end, "no answer");
            std::thread::sleep(Duration::from_millis(10));
        };
        let v: serde_json::Value = serde_json::from_str(&l).unwrap();
        if v["result"]["isError"] == false {
            break v;
        }
        let name = v["result"]["structuredContent"]["error"]["name"].clone();
        assert!(name == "not_at_prompt" || name == "line_not_empty", "{l}");
        assert!(Instant::now() < end, "never at a prompt: {l}");
        std::thread::sleep(Duration::from_millis(100));
    };
    // The server was in the client's list while it ran.
    c.pump();
    assert!(
        c.seen_labels().iter().any(|l| l == "mcp:e2e"),
        "{:?}",
        c.seen_labels()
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
