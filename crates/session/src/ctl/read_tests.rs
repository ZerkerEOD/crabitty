//! The commands of programs that drive sessions that read and type, against
//! a test daemon (scripted panes, its private socket) through the live
//! connector: `ls --json --panes` with each pane's facts in one request,
//! `capture --json` with colours, modes and history, `send --key` for the
//! pane's keyboard modes, the refusals, and what each does against a
//! service without the commands (one that answers as an older service).

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crabitty_core::launch::control::Reach;
use crabitty_core::launch::{exit_code, parse_session_command};
use crabitty_session_proto::features;
use crabitty_session_proto::msg::Role;
use crabitty_sessiond::testing::{abs, abs_path};

use super::control_tests::{Guests, Keys, Ran, ctl_with, daemon, eventually, out, session, valid};
use super::port::{Connector, Live, Port};
use super::run::Console;

/// The live connector for a test daemon, without the desktop's window
/// instance; `automation` false: every hello leaves out the bit of the
/// commands of programs that drive sessions, as an older service's would.
struct At {
    live: Live,
    automation: bool,
}

fn at(socket: &Path, automation: bool) -> At {
    let mut f = features::ZSTD;
    if automation {
        f |= features::AUTOMATION;
    }
    At {
        live: Live {
            features: f,
            endpoint: Some(socket.to_path_buf()),
            reach: Reach::Own,
        },
        automation,
    }
}

impl Connector for At {
    fn connect(
        &self,
        host: Option<&str>,
        endpoint: Option<&Path>,
        autostart: bool,
    ) -> Result<Box<dyn Port>, crabitty_session_client::ClientError> {
        self.live.connect(host, endpoint, autostart)
    }
    fn local_endpoint(&self) -> Option<PathBuf> {
        self.live.local_endpoint()
    }
    fn calls(
        &self,
        endpoint: Option<&Path>,
        features: u64,
    ) -> Result<Box<dyn super::control::CallPort>, crabitty_session_client::ClientError> {
        let f = if self.automation {
            features
        } else {
            features & !features::AUTOMATION
        };
        self.live.calls(endpoint, f)
    }
}

/// Runs `words` (any session command) through `c`.
fn run_with(c: &dyn Connector, words: &[&str]) -> Ran {
    let args: Vec<OsString> = words.iter().map(Into::into).collect();
    let Some(Ok(cmd)) = parse_session_command(&args) else {
        panic!("{words:?}")
    };
    let (mut o, mut err) = (Vec::new(), Vec::new());
    let mut input: &[u8] = b"";
    let mut no = |_: &str| false;
    let mut con = Console {
        out: &mut o,
        err: &mut err,
        interactive: false,
        ask: &mut no,
        stdin: &mut input,
        now_ms: 0,
        inside: None,
        cwd: None,
    };
    let code = super::run::run(&cmd, c, &mut con);
    Ran {
        code,
        out: String::from_utf8_lossy(&o).into_owned(),
        err: String::from_utf8_lossy(&err).into_owned(),
    }
}

/// The lines of the daemon's access log that name `action`.
fn logged(td: &crabitty_sessiond::testing::TestDaemon, action: &str) -> usize {
    fn find(d: &Path, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                find(&p, out);
            } else if p.file_name().is_some_and(|f| f == "access.log") {
                out.push(p);
            }
        }
    }
    let mut files = Vec::new();
    find(&td.state_dir(), &mut files);
    let needle = format!("\"action\":\"{action}\"");
    files
        .iter()
        .map(|f| {
            std::fs::read_to_string(f)
                .unwrap_or_default()
                .lines()
                .filter(|l| l.contains(&needle))
                .count()
        })
        .sum()
}

#[test]
fn ls_panes_lists_each_panes_facts_in_one_request() {
    let td = daemon("shell.on_exit = \"hold\"\n");
    let owner = td.connect();
    let p = session(&owner, "work");
    let owner2 = td.connect();
    let held = session(&owner2, "held");
    let s = td.scripts();
    s.set_program_running(p, Some(false));
    s.set_process_cwd(p, Some(abs_path("/srv/project")));
    out(s, p, "\x1b]2;my \u{202e}title\x07$ ");
    s.exit(held, 3);
    let c = at(&td.socket, true);
    eventually("the facts", || {
        let r = run_with(&c, &["ls", "--json", "--panes"]);
        r.code == 0 && r.out.contains("\"exit_code\":3") && r.out.contains("my title")
    });
    // Nothing of a control attachment is in the access log: before, each
    // session opened one.
    let opens = logged(&td, "control_open");
    let r = run_with(&c, &["ls", "--json", "--panes"]);
    assert_eq!(r.code, 0, "{r}");
    let v = valid(super::ls::SCHEMA, &r.out);
    assert_eq!(v["service"]["automation"], true);
    assert_eq!(v["untrusted"], serde_json::json!(super::ls::UNTRUSTED));
    // The text a program chose is cleaned; the line holds one line.
    assert!(!r.out.contains('\u{202e}'), "{r}");
    assert_eq!(r.out.matches('\n').count(), 1);
    let sessions = v["sessions"].as_array().unwrap();
    let by_name = |n: &str| {
        sessions
            .iter()
            .find(|x| x["name"] == n)
            .unwrap_or_else(|| panic!("{n}: {r}"))
    };
    let w = &by_name("work")["positions"][0];
    assert_eq!(
        (w["tab"].clone(), w["pane"].clone(), w["id"].clone()),
        (1.into(), 1.into(), p.0.into())
    );
    assert_eq!(w["pid"], serde_json::Value::Null, "a scripted pane");
    assert_eq!(w["cwd"], abs("/srv/project"));
    assert_eq!(w["program"], "script");
    assert_eq!(w["title"], "my title");
    assert_eq!(
        w["tab_name"],
        serde_json::Value::Null,
        "a tab without a name"
    );
    assert_eq!(w["exited"], false);
    assert_eq!(w["exit_code"], serde_json::Value::Null);
    assert_eq!(w["exit_signal"], serde_json::Value::Null);
    assert_eq!(w["held"], false);
    assert_eq!(w["running"], false);
    assert_eq!(
        (w["cols"].clone(), w["rows"].clone()),
        (80.into(), 24.into())
    );
    assert_eq!(w["focused"], true);
    let h = &by_name("held")["positions"][0];
    assert_eq!(h["id"], held.0);
    assert_eq!(h["exited"], true);
    assert_eq!(h["exit_code"], 3);
    assert_eq!(h["exit_signal"], serde_json::Value::Null);
    assert_eq!(h["held"], true);
    assert_eq!(h["running"], false);
    // A capture after it opens a control attachment, which the log takes
    // after anything the list would have written.
    let r = ctl_with(&c, &["capture", "-t", "work"], b"", &Keys::default());
    assert_eq!(r.code, 0, "{r}");
    eventually("the capture's open in the log", || {
        logged(&td, "control_open") > opens
    });
    assert_eq!(logged(&td, "control_open"), opens + 1, "ls opened nothing");
}

#[test]
fn ls_panes_against_an_older_service_is_the_old_list() {
    let td = daemon("");
    let owner = td.connect();
    let p = session(&owner, "work");
    let r = run_with(&at(&td.socket, false), &["ls", "--json", "--panes"]);
    assert_eq!(r.code, 0, "{r}");
    let v = valid(super::ls::SCHEMA, &r.out);
    assert_eq!(v["service"], serde_json::json!({"automation": false}));
    assert!(v.get("untrusted").is_none(), "{r}");
    let pos = &v["sessions"][0]["positions"][0];
    assert_eq!(
        pos,
        &serde_json::json!({"tab": 1, "tab_id": pos["tab_id"].clone(), "pane": 1, "id": p.0})
    );
    // Without --panes nothing changes.
    let r = run_with(&at(&td.socket, true), &["ls", "--json"]);
    let v = valid(super::ls::SCHEMA, &r.out);
    assert!(v.get("service").is_none() && v["sessions"][0].get("positions").is_none());
}

#[test]
fn capture_json_has_modes_and_with_asking_colours_and_history() {
    let td = daemon("");
    let owner = td.connect();
    let p = session(&owner, "work");
    let mut text = String::new();
    for i in 1..=30 {
        text.push_str(&format!("line {i}\r\n"));
    }
    text.push_str("\x1b[1;32mgreen\x1b[m\x1b[?1h\x1b[?2004h\x1b[?25l");
    out(td.scripts(), p, &text);
    let c = at(&td.socket, true);
    let keys = Keys::default();
    eventually("the modes", || {
        let r = ctl_with(&c, &["capture", "-t", "work", "--json"], b"", &keys);
        r.out.contains("\"bracketed_paste\":true")
    });
    let r = ctl_with(&c, &["capture", "-t", "work", "--json"], b"", &keys);
    assert_eq!(r.code, 0, "{r}");
    let v = valid(super::capture::SCHEMA, &r.out);
    assert_eq!(
        v["modes"],
        serde_json::json!({
            "app_cursor": true,
            "app_keypad": false,
            "bracketed_paste": true,
            "cursor_visible": false,
            "kitty_flags": 0,
            "modify_other_keys": 0,
            "mouse": "off",
            "focus_reporting": false,
        })
    );
    assert!(v.get("history").is_none());
    assert_eq!(v["untrusted"], serde_json::json!(["rows"]));
    assert!(v["rows"][0].get("ansi").is_none());
    // The cursor: its row's id, as before, and its row from the top of
    // the screen (the whole screen was read: the first row is the top).
    assert_eq!(v["truncated"], false);
    let top = v["first_row"].as_u64().unwrap();
    assert_eq!(
        v["cursor"],
        serde_json::json!({"row": top + 23, "col": 5, "screen_row": 23})
    );
    // Colours and history.
    let r = ctl_with(
        &c,
        &[
            "capture",
            "-t",
            "work",
            "--json",
            "--styled",
            "--history",
            "3",
        ],
        b"",
        &keys,
    );
    assert_eq!(r.code, 0, "{r}");
    let v = valid(super::capture::SCHEMA, &r.out);
    let rows = v["rows"].as_array().unwrap();
    assert!(rows.iter().all(|r| r["ansi"].is_string()), "{v}");
    assert_eq!(rows[23]["text"], "green");
    assert_eq!(rows[23]["ansi"], "\u{1b}[0;1;32mgreen\u{1b}[m");
    let past: Vec<&str> = v["history"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["text"].as_str().unwrap())
        .collect();
    assert_eq!(past, ["line 5", "line 6", "line 7"]);
    assert_eq!(v["untrusted"], serde_json::json!(["rows", "history"]));
    // No escape byte reaches the terminal of the caller.
    assert!(!r.out.contains('\u{1b}'), "{r}");
    // On the alternate screen the history is empty, and asked for, there.
    out(td.scripts(), p, "\x1b[?1049h\x1b[Hfull");
    eventually("the alternate screen", || {
        ctl_with(&c, &["capture", "-t", "work", "--json"], b"", &keys)
            .out
            .contains("\"alt_screen\":true")
    });
    let r = ctl_with(
        &c,
        &["capture", "-t", "work", "--json", "--history", "3"],
        b"",
        &keys,
    );
    let v = valid(super::capture::SCHEMA, &r.out);
    assert_eq!(v["history"], serde_json::json!([]));
    assert_eq!(v["rows"][0]["text"], "full");
    // The other selections print the modes too.
    for words in [
        &["capture", "-t", "work", "--tail", "5", "--json", "--styled"][..],
        &["capture", "-t", "work", "--rows", "0:3", "--json"],
    ] {
        let r = ctl_with(&c, words, b"", &keys);
        assert_eq!(r.code, 0, "{words:?}: {r}");
        assert!(valid(super::capture::SCHEMA, &r.out)["modes"].is_object());
    }
}

#[test]
fn an_emoji_with_a_joiner_and_a_selector_reaches_a_json_reader_whole() {
    let td = daemon("");
    let owner = td.connect();
    let p = session(&owner, "work");
    let emoji = "\u{1f469}\u{200d}\u{1f4bb} \u{2764}\u{fe0f}";
    out(td.scripts(), p, &format!("say {emoji} ok"));
    let c = at(&td.socket, true);
    let keys = Keys::default();
    eventually("the text", || {
        ctl_with(&c, &["capture", "-t", "work", "--json"], b"", &keys)
            .out
            .contains("ok")
    });
    for styled in [false, true] {
        let mut words = vec!["capture", "-t", "work", "--json"];
        if styled {
            words.push("--styled");
        }
        let r = ctl_with(&c, &words, b"", &keys);
        let v = valid(super::capture::SCHEMA, &r.out);
        assert_eq!(v["rows"][0]["text"], format!("say {emoji} ok"));
        if styled {
            assert!(v["rows"][0]["ansi"].as_str().unwrap().contains(emoji));
        }
        // Written as escapes, so that the invisible characters do nothing
        // on a terminal.
        assert!(!r.out.contains('\u{200d}') && !r.out.contains('\u{fe0f}'));
        assert!(r.out.contains("\\u200d"), "{r}");
    }
}

#[test]
fn keys_are_typed_for_the_three_keyboard_modes() {
    let td = daemon("");
    let owner = td.connect();
    let p = session(&owner, "work");
    let c = at(&td.socket, true);
    let keys = Keys::default();
    let send = |words: &[&str]| {
        let mut w = vec!["send", "-t", "work", "--json", "--key"];
        w.extend_from_slice(words);
        let r = ctl_with(&c, &w, b"", &keys);
        assert_eq!(r.code, 0, "{r}");
        valid(super::send::KEYS_SCHEMA, &r.out)
    };
    let typed = |from: usize| td.scripts().written(p)[from..].to_vec();
    let at0 = td.scripts().written(p).len();
    let v = send(&["Enter", "C-c", "Up", "S-Enter"]);
    assert_eq!(
        v,
        serde_json::json!({
            "v": 1, "pane": p.0, "written": 6,
            "keys": [
                {"name": "Enter", "lossy": false},
                {"name": "C-c", "lossy": false},
                {"name": "Up", "lossy": false},
                {"name": "S-Enter", "lossy": true},
            ],
        })
    );
    eventually("the keys", || typed(at0).len() >= 6);
    assert_eq!(typed(at0), b"\r\x03\x1b[A\r");
    // Application cursor keys and modifyOtherKeys 2.
    out(td.scripts(), p, "\x1b[?1h\x1b[>4;2m");
    eventually("the modes", || {
        ctl_with(&c, &["capture", "-t", "work", "--json"], b"", &keys)
            .out
            .contains("\"modify_other_keys\":2")
    });
    let at1 = td.scripts().written(p).len();
    let v = send(&["Up", "S-Enter"]);
    assert_eq!(
        v["keys"][1],
        serde_json::json!({"name": "S-Enter", "lossy": false})
    );
    eventually("the keys", || typed(at1).len() >= 13);
    assert_eq!(typed(at1), b"\x1bOA\x1b[27;2;13~");
    // The kitty keyboard protocol.
    out(td.scripts(), p, "\x1b[>1u");
    eventually("the protocol", || {
        ctl_with(&c, &["capture", "-t", "work", "--json"], b"", &keys)
            .out
            .contains("\"kitty_flags\":1")
    });
    let at2 = td.scripts().written(p).len();
    let v = send(&["S-Enter"]);
    assert_eq!(v["keys"][0]["lossy"], false);
    eventually("the key", || typed(at2).len() >= 7);
    assert_eq!(typed(at2), b"\x1b[13;2u");
}

#[test]
fn reading_and_typing_are_refused_as_they_must_be() {
    let td = daemon("");
    let owner = td.connect();
    let p = session(&owner, "work");
    let keys = Keys::default();
    // An older service: the new options and keys fail with exit 5, before
    // anything is typed; a plain capture reads as before, without modes.
    let old = at(&td.socket, false);
    let before = td.scripts().written(p).len();
    for words in [
        &["capture", "-t", "work", "--json", "--styled"][..],
        &["capture", "-t", "work", "--json", "--history", "5"],
        &["send", "-t", "work", "--key", "Enter"],
    ] {
        let r = ctl_with(&old, words, b"", &keys);
        assert_eq!(r.code, exit_code::VERSION, "{words:?}: {r}");
    }
    let r = ctl_with(
        &old,
        &["send", "-t", "work", "--json", "--key", "Enter"],
        b"",
        &keys,
    );
    assert_eq!(r.code, exit_code::VERSION, "{r}");
    assert_eq!(
        valid(super::control::ERROR_SCHEMA, &r.out)["error"]["name"],
        "unsupported"
    );
    assert_eq!(td.scripts().written(p).len(), before);
    let r = ctl_with(&old, &["capture", "-t", "work", "--json"], b"", &keys);
    assert_eq!(r.code, 0, "{r}");
    let v = valid(super::capture::SCHEMA, &r.out);
    assert!(v.get("modes").is_none(), "{r}");
    assert!(v["cursor"]["row"].is_u64() && v["cursor"].get("screen_row").is_none());
    // A read-only account of the owner's list reads with colours and is
    // refused the keys (exit 7); a read-write one types.
    let ro = Guests::new(&td, Role::ReadOnly, &["work"], 2);
    let r = ctl_with(
        &ro,
        &["capture", "-t", "work", "--json", "--styled"],
        b"",
        &keys,
    );
    assert_eq!(r.code, 0, "{r}");
    let r = ctl_with(&ro, &["send", "-t", "work", "--key", "Enter"], b"", &keys);
    assert_eq!(r.code, exit_code::REFUSED, "{r}");
    assert_eq!(td.scripts().written(p).len(), before);
    let rw = Guests::new(&td, Role::ReadWrite, &["work"], 1);
    let r = ctl_with(&rw, &["send", "-t", "work", "--key", "Enter"], b"", &keys);
    assert_eq!(r.code, 0, "{r}");
    eventually("the key", || td.scripts().written(p).len() > before);
    // More keys than one input holds is a usage error of the words.
    let mut words: Vec<OsString> = ["send", "-t", "work", "--key"]
        .iter()
        .map(Into::into)
        .collect();
    words.extend(std::iter::repeat_n(OsString::from("x"), 257));
    assert!(matches!(parse_session_command(&words), Some(Err(_))));
}
