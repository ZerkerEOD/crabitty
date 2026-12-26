//! The history command on Windows, end to end with the real launcher:
//! `history search` (as text and as `--json`), `history panes` and
//! `history show`, run by the launcher the workspace built (which hands
//! them to the session executable beside it), read this computer's
//! windows' log from its folder and print its rows; the exit status says
//! whether rows were found (0), none matched (1) or nothing could be read
//! (4).
//!
//! The log is written into the private data folder by the audit log's own
//! recorder, as a window writes it (`common::write_log`). The audit
//! plugin itself is not run here (`local_e2e.rs`, which runs it, stages
//! the plugin the Unix way and runs on Linux and macOS only; a service
//! plugin inside a session daemon on Windows is run by
//! `crates/session/tests/windows_panes.rs`), and the
//! window's own test (`shells/windows/tests/history_e2e.rs`) records a
//! command with the real plugin. No daemon runs: a search never starts
//! one, and the daemon's log is read from its folder, which is empty.
//!
//! Every folder is private to the test (`USERPROFILE`, `APPDATA`,
//! `LOCALAPPDATA`, `TEMP`, a pipe of its own); nothing of the account's is
//! read or written. Every step prints what it saw (`OBSERVED:`).

#![cfg(windows)]

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::{Cmd, write_log};
use crabitty_history::offline::Instance;
use serde_json::Value;

/// How long one command may take.
const WAIT: Duration = Duration::from_secs(90);
const RUN: &str = "00000000000000ab";

fn built(name: &str) -> PathBuf {
    let exe = std::env::current_exe().expect("test executable");
    exe.parent()
        .and_then(Path::parent)
        .expect("target folder")
        .join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
}

/// A command's outcome.
struct Ran {
    code: i32,
    out: String,
    err: String,
}

impl Ran {
    fn lines(&self) -> Vec<Value> {
        self.out
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap_or(Value::Null))
            .collect()
    }

    fn show(&self) -> String {
        let cut = |s: &str| s.chars().take(1500).collect::<String>();
        format!(
            "exit {} stdout: {} stderr: {}",
            self.code,
            cut(self.out.trim_end()),
            cut(self.err.trim_end())
        )
    }
}

/// The private folders and the pipe.
struct Root {
    dir: PathBuf,
}

impl Root {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("history-cmd-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for sub in ["profile", "appdata", "local", "tmp", "work"] {
            std::fs::create_dir_all(dir.join(sub)).expect("a private folder");
        }
        Self { dir }
    }

    /// This computer's data folder as the program finds it.
    fn data_root(&self) -> PathBuf {
        self.dir
            .join("local")
            .join(crabitty_brand::DIR_NAME)
            .join("data")
    }

    /// `<launcher> ARGS`, waited for at most [`WAIT`].
    fn run(&self, args: &[&str]) -> Ran {
        let d = |s: &str| self.dir.join(s);
        let mut c = Command::new(built(crabitty_brand::BINARY_NAME));
        c.env_clear();
        for k in [
            "SystemRoot",
            "windir",
            "ComSpec",
            "PATH",
            "PATHEXT",
            "SystemDrive",
            "ProgramData",
            "ProgramFiles",
            "USERNAME",
            "USERDOMAIN",
            "OS",
            "NUMBER_OF_PROCESSORS",
            "PROCESSOR_ARCHITECTURE",
        ] {
            if let Some(v) = std::env::var_os(k) {
                c.env(k, v);
            }
        }
        c.env("USERPROFILE", d("profile"))
            .env("HOME", d("profile"))
            .env("APPDATA", d("appdata"))
            .env("LOCALAPPDATA", d("local"))
            .env("TEMP", d("tmp"))
            .env("TMP", d("tmp"))
            .env(
                format!("{}_SESSIOND_SOCKET", crabitty_brand::ENV_PREFIX),
                format!(
                    r"\\.\pipe\{}-history-cmd-{}",
                    crabitty_brand::DIR_NAME,
                    std::process::id()
                ),
            )
            .args(args)
            .current_dir(d("work"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = c.spawn().unwrap_or_else(|e| panic!("{args:?}: {e}"));
        let mut out = child.stdout.take().expect("stdout");
        let mut err = child.stderr.take().expect("stderr");
        let read_out = std::thread::spawn(move || {
            let mut s = String::new();
            let _ = std::io::Read::read_to_string(&mut out, &mut s);
            s
        });
        let read_err = std::thread::spawn(move || {
            let mut s = String::new();
            let _ = std::io::Read::read_to_string(&mut err, &mut s);
            s
        });
        let end = Instant::now() + WAIT;
        let code = loop {
            if let Some(st) = child.try_wait().expect("wait") {
                break st.code().unwrap_or(-1);
            }
            if Instant::now() >= end {
                let _ = child.kill();
                let _ = child.wait();
                break -2;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        Ran {
            code,
            out: read_out.join().unwrap_or_default(),
            err: read_err.join().unwrap_or_default(),
        }
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn observed(what: &str, r: &Ran) {
    println!("OBSERVED: {what}: {}", r.show());
}

#[test]
fn the_history_command_prints_this_computers_rows_and_says_by_its_status_what_it_found() {
    // Broken, one of these fails with what the command printed: the
    // launcher does not hand `history` to the session executable on
    // Windows, the windows' log is not found in this computer's data
    // folder, a row lacks its command or source, `--json` lines are not
    // one object each with `"v":1` and a last `end` line, a search that
    // matches nothing does not end with 1 (or one with nothing to read
    // with 4), `panes` does not list the log's pane, or `show` does not
    // give the details of the row a search printed.
    for name in [
        crabitty_brand::BINARY_NAME,
        crabitty_brand::SESSION_BINARY_NAME,
    ] {
        assert!(
            built(name).is_file(),
            "{} is not built next to this test: build the workspace's programs first \
             (`cargo build --workspace --all-features --bins`)",
            built(name).display()
        );
    }

    // Nothing to read at all: 4.
    let empty = Root::new("empty");
    let r = empty.run(&["history", "search", "anything"]);
    observed("search with no log", &r);
    assert_eq!(r.code, 4, "{}", r.show());

    let root = Root::new("log");
    let window = Instance::Window.folder(&root.data_root());
    write_log(
        &window,
        RUN,
        &[
            Cmd::new(1, "echo wincmd-marker-one", b"wincmd-output\r\n"),
            Cmd::new(2, "echo something-else", b"other\r\n"),
        ],
        &[],
    );
    println!("OBSERVED: a log written in {}", window.display());

    // Found, as text: 0, the command's line printed.
    let r = root.run(&["history", "search", "wincmd-marker"]);
    observed("search as text", &r);
    assert_eq!(r.code, 0, "{}", r.show());
    assert!(r.out.contains("echo wincmd-marker-one"), "{}", r.show());
    assert!(!r.out.contains("echo something-else"), "{}", r.show());

    // Found, as JSON.
    let r = root.run(&["history", "search", "wincmd-marker", "--json"]);
    observed("search as JSON", &r);
    assert_eq!(r.code, 0, "{}", r.show());
    let lines = r.lines();
    assert!(
        lines.iter().all(|l| l["v"] == 1),
        "every line one object with v 1: {}",
        r.show()
    );
    assert_eq!(
        lines.last().map(|l| l["type"].clone()),
        Some("end".into()),
        "{}",
        r.show()
    );
    let rows: Vec<&Value> = lines.iter().filter(|l| l["type"] == "row").collect();
    assert_eq!(rows.len(), 1, "{}", r.show());
    let row = rows[0];
    assert_eq!(row["command"], "echo wincmd-marker-one", "{}", r.show());
    assert_eq!(row["source"], "local", "{}", r.show());
    assert_eq!(row["run"], RUN, "{}", r.show());
    assert_eq!(row["pane"], 1, "{}", r.show());

    // Nothing matches: 1, still an `end` line.
    let r = root.run(&["history", "search", "no-such-words-here", "--json"]);
    observed("search that matches nothing", &r);
    assert_eq!(r.code, 1, "{}", r.show());
    let lines = r.lines();
    assert!(!lines.iter().any(|l| l["type"] == "row"), "{}", r.show());
    assert_eq!(
        lines.last().map(|l| l["type"].clone()),
        Some("end".into()),
        "{}",
        r.show()
    );

    // The panes with history: the log's two panes of its run.
    let r = root.run(&["history", "panes", "--json"]);
    observed("panes", &r);
    assert_eq!(r.code, 0, "{}", r.show());
    let panes: Vec<Value> = r
        .lines()
        .into_iter()
        .filter(|l| l["type"] == "pane")
        .collect();
    assert!(
        panes
            .iter()
            .any(|p| p["run"] == RUN && p["pane"] == 1 && p["source"] == "local"),
        "{}",
        r.show()
    );

    // The details of the row the search printed, by its short form.
    let id = row["handle"]
        .as_str()
        .or_else(|| row["id"].as_str())
        .expect("a row has an id")
        .to_owned();
    let r = root.run(&["history", "show", &id, "--json"]);
    observed("show", &r);
    assert_eq!(r.code, 0, "{}", r.show());
    let lines = r.lines();
    let details: Vec<&Value> = lines.iter().filter(|l| l["type"] == "details").collect();
    assert_eq!(details.len(), 1, "{}", r.show());
    assert_eq!(details[0]["id"], row["id"], "{}", r.show());
    assert!(
        lines
            .iter()
            .any(|l| l["type"] == "row" && l["command"] == "echo wincmd-marker-one"),
        "show names the command: {}",
        r.show()
    );
}
