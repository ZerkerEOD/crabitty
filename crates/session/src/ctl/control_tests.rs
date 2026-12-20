//! The control API's commands against a test daemon (scripted panes, its
//! private socket) through the live connector, as a program runs them:
//! each command on its good path, every exit status of the control
//! commands, writes typed with and without a client attached, tokens
//! through a keychain in memory, and every `--json` answer against its
//! schema.
//!
//! Nothing here reaches the user's keyring, session bus or runtime
//! folder: the daemon's root is private, the keychain is [`Keys`], and the
//! connector is told the daemon's socket.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_core::launch::{SessionCommand, exit_code, parse_session_command};
use crabitty_keychain::{Keychain, KeychainError};
use crabitty_session_proto::ids::PaneId;
use crabitty_session_proto::intent::Launch;
use crabitty_session_proto::msg::{Area, ControlMsg, SessionInfo};
use crabitty_sessiond::testing::{ScriptPanes, TestConn, TestDaemon, TestOptions, attach_params};

use super::control::{self, CtlEnv};
use super::port::Live;
use super::run::Console;

pub(super) const A: &str = "\x1b]133;A\x07";
pub(super) const B: &str = "\x1b]133;B\x07";
pub(super) const C: &str = "\x1b]133;C\x07";
pub(super) const D0: &str = "\x1b]133;D;0\x07";

// ------------------------------------------------------------ keychain

/// A keychain in memory; `down` makes every call unavailable.
#[derive(Default)]
pub(super) struct Keys {
    entries: Mutex<HashMap<(String, String), String>>,
    pub down: bool,
}

impl Keys {
    fn unavailable() -> Result<(), KeychainError> {
        Err(KeychainError::Unavailable(
            "no keychain in this test".into(),
        ))
    }
    pub(super) fn has(&self, name: &str) -> bool {
        self.entries
            .lock()
            .unwrap()
            .contains_key(&(control::keychain_service(), name.to_owned()))
    }
}

impl Keychain for Keys {
    fn get(&self, service: &str, name: &str) -> Result<Option<String>, KeychainError> {
        if self.down {
            Self::unavailable()?;
        }
        Ok(self
            .entries
            .lock()
            .unwrap()
            .get(&(service.to_owned(), name.to_owned()))
            .cloned())
    }
    fn set(&self, service: &str, name: &str, value: &str) -> Result<(), KeychainError> {
        if self.down {
            Self::unavailable()?;
        }
        self.entries
            .lock()
            .unwrap()
            .insert((service.to_owned(), name.to_owned()), value.to_owned());
        Ok(())
    }
    fn delete(&self, service: &str, name: &str) -> Result<(), KeychainError> {
        if self.down {
            Self::unavailable()?;
        }
        self.entries
            .lock()
            .unwrap()
            .remove(&(service.to_owned(), name.to_owned()));
        Ok(())
    }
    fn purge(&self, _: &str) -> Result<usize, KeychainError> {
        Self::unavailable().map(|()| 0)
    }
}

// ------------------------------------------------------------ running

/// A finished command.
#[derive(Debug, Clone)]
pub(super) struct Ran {
    pub code: u8,
    pub out: String,
    pub err: String,
}

impl std::fmt::Display for Ran {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "exit {}\nstdout: {}\nstderr: {}",
            self.code, self.out, self.err
        )
    }
}

/// Every output of every command a test ran, to search for a token.
static PRINTED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Runs `words` against the daemon at `socket`.
pub(super) fn ctl_at(socket: &Path, words: &[&str], stdin: &[u8], keys: &Keys) -> Ran {
    ctl_with(&Live::at(socket), words, stdin, keys)
}

/// Runs `words` through `connector`.
pub(super) fn ctl_with(
    connector: &dyn super::port::Connector,
    words: &[&str],
    stdin: &[u8],
    keys: &Keys,
) -> Ran {
    let args: Vec<OsString> = words.iter().map(Into::into).collect();
    let cmd = match parse_session_command(&args) {
        Some(Ok(SessionCommand::Control(c))) => c,
        other => panic!("{words:?}: {other:?}"),
    };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let mut input = stdin;
    let mut no = |_: &str| false;
    let mut con = Console {
        out: &mut out,
        err: &mut err,
        interactive: false,
        ask: &mut no,
        stdin: &mut input,
        now_ms: 0,
        inside: None,
        cwd: None,
    };
    let flag = AtomicBool::new(false);
    let env = CtlEnv {
        keychain: keys,
        pane: None,
        interrupt: &flag,
    };
    let code = control::run(&cmd, connector, &mut con, &env);
    let r = Ran {
        code,
        out: String::from_utf8_lossy(&out).into_owned(),
        err: String::from_utf8_lossy(&err).into_owned(),
    };
    PRINTED
        .lock()
        .unwrap()
        .push(format!("{words:?}\n{}\n{}", r.out, r.err));
    r
}

/// Runs `words` on another thread (while the test answers a prompt).
fn spawn(
    socket: &Path,
    words: &[&str],
    stdin: &[u8],
    keys: &Arc<Keys>,
) -> std::thread::JoinHandle<Ran> {
    let socket = socket.to_path_buf();
    let words: Vec<String> = words.iter().map(|s| (*s).to_owned()).collect();
    let stdin = stdin.to_vec();
    let keys = Arc::clone(keys);
    std::thread::spawn(move || {
        let w: Vec<&str> = words.iter().map(String::as_str).collect();
        ctl_at(&socket, &w, &stdin, &keys)
    })
}

// ------------------------------------------------- another account

/// A connection of another account to a test daemon, as a call port: the
/// daemon's actor itself with no socket between (one account's socket
/// cannot be reached as another account in a test). Its features are the
/// ones a guest's hello ends with.
pub(super) struct GuestPort(TestConn);

impl super::control::CallPort for GuestPort {
    fn send(&mut self, m: ControlMsg) -> Result<(), crabitty_session_client::ClientError> {
        self.0.send(m);
        Ok(())
    }
    fn next(
        &mut self,
        deadline: Instant,
    ) -> Result<Option<ControlMsg>, crabitty_session_client::ClientError> {
        let left = deadline.saturating_duration_since(Instant::now());
        Ok(self.0.recv_control(left))
    }
    fn features(&self) -> u64 {
        crabitty_session_proto::features::OFFERED & crabitty_sessiond::conn::GUEST_FEATURES
    }
    fn daemon_epoch(&self) -> u64 {
        0
    }
}

/// Connections of accounts on the owner's list, made beforehand (each one
/// is an account of its own with an entry of `role` for `sessions`), one
/// for each connection a command or the MCP server opens.
pub(super) struct Guests(Mutex<std::collections::VecDeque<TestConn>>);

impl Guests {
    pub(super) fn new(
        td: &TestDaemon,
        role: crabitty_session_proto::msg::Role,
        sessions: &[&str],
        n: usize,
    ) -> Self {
        let conns = (0..n)
            .map(|_| td.connect_guest(crabitty_session_proto::msg::ClientKind::Ctl, role, sessions))
            .collect();
        Self(Mutex::new(conns))
    }
}

impl super::port::Connector for Guests {
    fn connect(
        &self,
        _: Option<&str>,
        _: Option<&Path>,
        _: bool,
    ) -> Result<Box<dyn super::port::Port>, crabitty_session_client::ClientError> {
        Err(crabitty_session_client::ClientError::Unsupported("guests"))
    }
    fn local_endpoint(&self) -> Option<PathBuf> {
        None
    }
    fn calls(
        &self,
        _: Option<&Path>,
        _: u64,
    ) -> Result<Box<dyn super::control::CallPort>, crabitty_session_client::ClientError> {
        let c = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("a guest connection left");
        Ok(Box::new(GuestPort(c)))
    }
}

pub(super) fn eventually(what: &str, f: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !f() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A daemon with scripted panes, its own services (the access log, the
/// event bus, a key store in memory) and `toml` in its configuration.
pub(super) fn daemon(toml: &str) -> TestDaemon {
    TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        config_toml: toml.into(),
        ..TestOptions::default()
    })
    .unwrap()
}

/// A session named `name` with the owner attached: its first pane.
pub(super) fn session(owner: &TestConn, name: &str) -> PaneId {
    owner.send(ControlMsg::NewSession {
        name: Some(name.into()),
        launch: Launch::default(),
        size: None,
        attach: Some(attach_params(80, 24)),
    });
    match owner.expect("Attached", |m| {
        matches!(m, ControlMsg::Attached { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Attached { panes, .. } => panes[0].pane,
        other => panic!("{other:?}"),
    }
}

/// A session nobody is attached to: its first pane.
pub(super) fn detached(td: &TestDaemon, name: &str) -> PaneId {
    let c = td.connect();
    c.send(ControlMsg::NewSession {
        name: Some(name.into()),
        launch: Launch::default(),
        size: Some(Area { cols: 80, rows: 24 }),
        attach: None,
    });
    c.expect("Created", |m| matches!(m, ControlMsg::Created { .. }));
    let r = ctl_at(
        &td.socket,
        &["commands", "-t", name, "--json"],
        b"",
        &Keys::default(),
    );
    assert_eq!(r.code, 0, "{r}");
    let v: serde_json::Value = serde_json::from_str(&r.out).unwrap();
    PaneId(v["pane"].as_u64().unwrap())
}

/// The session list as a connection of its own sees it.
pub(super) fn sessions(td: &TestDaemon) -> Vec<SessionInfo> {
    let c = td.connect();
    c.send(ControlMsg::ListSessions { dormant: false });
    match c.expect("SessionList", |m| {
        matches!(m, ControlMsg::SessionList { .. })
    }) {
        ControlMsg::SessionList { sessions } => sessions,
        _ => unreachable!(),
    }
}

pub(super) fn out(scripts: &ScriptPanes, p: PaneId, text: &str) {
    scripts.output(p, text.as_bytes());
}

/// The shell at `p` ran one command and shows a fresh prompt; waits
/// until the daemon took the marks (`wait --prompt` answers).
pub(super) fn shell(td: &TestDaemon, p: PaneId, name: &str) {
    out(td.scripts(), p, &format!("{A}$ {B}\r\n{C}{D0}{A}$ {B}"));
    let keys = Keys::default();
    eventually("the prompt taken", || {
        ctl_at(
            &td.socket,
            &["wait", "-t", name, "--prompt", "--timeout", "1s"],
            b"",
            &keys,
        )
        .code
            == 0
    });
    std::thread::sleep(Duration::from_millis(50));
}

/// Once `line` was typed into `p`, the shell runs it: `output`, the end
/// mark with `code`, a fresh prompt.
pub(super) fn shell_answers(
    scripts: ScriptPanes,
    p: PaneId,
    line: &'static str,
    output: &'static str,
    code: i32,
) -> std::thread::JoinHandle<()> {
    let before = scripts.written(p).len();
    std::thread::spawn(move || {
        let end = Instant::now() + Duration::from_secs(30);
        loop {
            let w = scripts.written(p);
            if w.len() > before && w[before..].ends_with(b"\r") {
                break;
            }
            if Instant::now() > end {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        scripts.output(
            p,
            format!("{line}\r\n{C}{output}\x1b]133;D;{code}\x07{A}$ {B}").as_bytes(),
        );
    })
}

// ------------------------------------------------------------ schemas

/// The subset of JSON Schema 2020-12 the schema files use: `type` (one or
/// a list), `const`, `enum`, `required`, `properties`, `items`, `minimum`,
/// `maximum`, `pattern`. Any other keyword is refused, so the check cannot
/// pass a schema it does not understand.
fn check(s: &serde_json::Value, v: &serde_json::Value, at: &str, errors: &mut Vec<String>) {
    use serde_json::Value;
    let Some(obj) = s.as_object() else {
        errors.push(format!("{at}: schema is not an object"));
        return;
    };
    for (k, kw) in obj {
        match k.as_str() {
            "$schema" | "title" | "description" => {}
            "type" => {
                let types: Vec<&str> = match kw {
                    Value::String(t) => vec![t.as_str()],
                    Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
                    _ => vec![],
                };
                let ok = types.iter().any(|t| match *t {
                    "object" => v.is_object(),
                    "array" => v.is_array(),
                    "string" => v.is_string(),
                    "boolean" => v.is_boolean(),
                    "null" => v.is_null(),
                    "integer" => v.is_u64() || v.is_i64(),
                    "number" => v.is_number(),
                    _ => false,
                });
                if !ok {
                    errors.push(format!("{at}: {v} is not of type {types:?}"));
                }
            }
            "const" => {
                if kw != v {
                    errors.push(format!("{at}: {v} is not {kw}"));
                }
            }
            "enum" => {
                if !kw.as_array().is_some_and(|a| a.contains(v)) {
                    errors.push(format!("{at}: {v} is not one of {kw}"));
                }
            }
            "required" => {
                for r in kw
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    if v.as_object().is_some_and(|o| !o.contains_key(r)) {
                        errors.push(format!("{at}: lacks {r}"));
                    }
                }
            }
            "properties" => {
                if let (Some(props), Some(o)) = (kw.as_object(), v.as_object()) {
                    for (name, sub) in props {
                        if let Some(x) = o.get(name) {
                            check(sub, x, &format!("{at}.{name}"), errors);
                        }
                    }
                }
            }
            "items" => {
                for (i, x) in v.as_array().into_iter().flatten().enumerate() {
                    check(kw, x, &format!("{at}[{i}]"), errors);
                }
            }
            "minimum" => {
                if let (Some(m), Some(x)) = (kw.as_f64(), v.as_f64())
                    && x < m
                {
                    errors.push(format!("{at}: {x} < {m}"));
                }
            }
            "maximum" => {
                if let (Some(m), Some(x)) = (kw.as_f64(), v.as_f64())
                    && x > m
                {
                    errors.push(format!("{at}: {x} > {m}"));
                }
            }
            "pattern" => {
                let re = regex::Regex::new(kw.as_str().unwrap_or("")).expect("pattern");
                if let Some(x) = v.as_str()
                    && !re.is_match(x)
                {
                    errors.push(format!("{at}: {x:?} does not match {re}"));
                }
            }
            other => errors.push(format!("{at}: keyword {other} not understood")),
        }
    }
}

/// Parses one JSON line and holds it to `schema`.
pub(super) fn valid(schema: &str, line: &str) -> serde_json::Value {
    let s: serde_json::Value = serde_json::from_str(schema).expect("the schema is JSON");
    let v: serde_json::Value =
        serde_json::from_str(line.trim_end()).unwrap_or_else(|e| panic!("{e}: {line}"));
    let mut errors = Vec::new();
    check(&s, &v, "$", &mut errors);
    assert!(errors.is_empty(), "{errors:?}\n{line}");
    v
}

/// The schema files themselves: JSON, draft 2020-12, `v` pinned to 1,
/// every keyword one the check understands, every type a JSON Schema type.
#[test]
fn the_schema_files_are_json_schemas() {
    fn walk(s: &serde_json::Value, at: &str) {
        let o = s
            .as_object()
            .unwrap_or_else(|| panic!("{at}: not an object"));
        for (k, v) in o {
            match k.as_str() {
                "$schema" => assert_eq!(v, "https://json-schema.org/draft/2020-12/schema"),
                "title" | "description" => assert!(v.is_string(), "{at}.{k}"),
                "type" => {
                    let ok = |t: &serde_json::Value| {
                        matches!(
                            t.as_str(),
                            Some(
                                "object"
                                    | "array"
                                    | "string"
                                    | "boolean"
                                    | "null"
                                    | "integer"
                                    | "number"
                            )
                        )
                    };
                    assert!(
                        ok(v)
                            || v.as_array()
                                .is_some_and(|a| !a.is_empty() && a.iter().all(ok)),
                        "{at}.type"
                    );
                }
                "const" => {}
                "enum" => assert!(v.as_array().is_some_and(|a| !a.is_empty()), "{at}.enum"),
                "required" => assert!(
                    v.as_array()
                        .is_some_and(|a| a.iter().all(serde_json::Value::is_string)),
                    "{at}.required"
                ),
                "properties" => {
                    for (name, sub) in v.as_object().expect("properties") {
                        walk(sub, &format!("{at}.{name}"));
                    }
                }
                "items" => walk(v, &format!("{at}[]")),
                "minimum" | "maximum" => assert!(v.is_number(), "{at}.{k}"),
                "pattern" => {
                    regex::Regex::new(v.as_str().expect("pattern")).expect("a pattern");
                }
                other => panic!("{at}: keyword {other}"),
            }
        }
    }
    for (name, s) in [
        ("send", super::send::SCHEMA),
        ("capture", super::capture::SCHEMA),
        ("wait", super::wait::SCHEMA),
        ("run", super::exec::SCHEMA),
        ("watch", super::watch::SCHEMA),
        ("commands", super::commands::SCHEMA),
        ("token", super::token::SCHEMA),
        ("error", control::ERROR_SCHEMA),
        ("ls", super::ls::SCHEMA),
        ("features", super::features::SCHEMA),
        ("kill", super::manage::KILL_SCHEMA),
        ("forget", super::manage::FORGET_SCHEMA),
        ("new", super::manage::NEW_SCHEMA),
        ("new-tab", super::manage::NEW_TAB_SCHEMA),
        ("split", super::manage::SPLIT_SCHEMA),
        ("send-keys", super::send::KEYS_SCHEMA),
        ("stream", super::stream::SCHEMA),
        ("start", super::start::SCHEMA),
        ("kill-all", super::manage::KILL_ALL_SCHEMA),
        ("move", super::move_in::MOVE_SCHEMA),
        ("detach-pane", super::move_in::DETACH_PANE_SCHEMA),
        ("swap-pane", super::move_in::SWAP_PANE_SCHEMA),
    ] {
        let v: serde_json::Value =
            serde_json::from_str(s).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(v.get("$schema").is_some(), "{name}");
        assert_eq!(v["properties"]["v"]["const"], 1, "{name}");
        walk(&v, name);
    }
}

// ------------------------------------------------------------ tests

/// A program that reads a session and ends gives its place back as it
/// ends: many in a row against one session, each started when the one
/// before ended, never meet the limit of programs working on it. A call
/// refused for the limit is tried again until it goes through, and how
/// long that took is said, so a place given back late is measured.
#[test]
fn programs_that_end_give_their_places_back() {
    let td = daemon("");
    let owner = td.connect();
    let _p = session(&owner, "work");
    let keys = Keys::default();
    let mut late = Vec::new();
    for i in 0..24 {
        let start = Instant::now();
        let mut refused = 0;
        loop {
            let r = ctl_at(&td.socket, &["capture", "-t", "work"], b"", &keys);
            if r.code == 0 {
                break;
            }
            assert!(r.err.contains("its limit"), "call {i}: {r}");
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "call {i} still refused: {r}"
            );
            refused += 1;
            std::thread::sleep(Duration::from_millis(10));
        }
        if refused > 0 {
            late.push((i, refused, start.elapsed()));
        }
    }
    assert!(
        late.is_empty(),
        "calls refused for the limit (call, refusals, until it went through): {late:?}"
    );
}

#[test]
fn capture_commands_and_wait_on_their_good_paths() {
    let td = daemon("");
    let owner = td.connect();
    let p = session(&owner, "work");
    let keys = Keys::default();
    let size = |td: &TestDaemon| {
        let s = sessions(td);
        let w = s.iter().find(|s| s.name == "work").unwrap();
        (w.cols, w.rows, w.clients)
    };
    let before = size(&td);
    out(
        td.scripts(),
        p,
        "hello \x1b[31mred\x1b[0m\r\n\u{202e}gnp.txt\r\n",
    );
    eventually("the text on the screen", || {
        ctl_at(&td.socket, &["capture", "-t", "work"], b"", &keys)
            .out
            .contains("hello red")
    });
    let r = ctl_at(&td.socket, &["capture", "-t", "work"], b"", &keys);
    assert_eq!(r.code, 0, "{r}");
    // A direction override is shown escaped, never as it is.
    assert!(r.out.contains("\\u{202e}gnp.txt"), "{r}");
    assert!(!r.out.contains('\u{202e}'), "{r}");
    let r = ctl_at(&td.socket, &["capture", "-t", "work", "--json"], b"", &keys);
    assert_eq!(r.code, 0, "{r}");
    let v = valid(super::capture::SCHEMA, &r.out);
    assert_eq!(v["pane"], p.0);
    assert_eq!(v["untrusted"], serde_json::json!(["rows"]));
    assert!(!r.out.contains('\u{202e}'), "escaped in JSON too: {r}");
    let rows = v["rows"].as_array().unwrap();
    assert!(rows.iter().any(|r| r["text"] == "\u{202e}gnp.txt"));
    // The other kinds of capture.
    for words in [
        &["capture", "-t", "work:1.1", "--tail", "5", "--json"][..],
        &["capture", "-t", &format!("%{}", p.0), "--screen", "--json"],
        &["capture", "-t", "work:1", "--rows", "0:3", "--json"],
    ] {
        let r = ctl_at(&td.socket, words, b"", &keys);
        assert_eq!(r.code, 0, "{words:?}: {r}");
        valid(super::capture::SCHEMA, &r.out);
    }
    // Records, after the shell ran a command.
    shell(&td, p, "work");
    let r = ctl_at(
        &td.socket,
        &["commands", "-t", "work", "--json"],
        b"",
        &keys,
    );
    assert_eq!(r.code, 0, "{r}");
    let v = valid(super::commands::SCHEMA, &r.out);
    assert_eq!(v["marks"], "full");
    let r = ctl_at(&td.socket, &["commands", "-t", "work"], b"", &keys);
    assert_eq!(r.code, 0, "{r}");
    assert!(r.out.contains("finished"), "{r}");
    // A wait that is met, and one that times out (exit 8).
    let r = ctl_at(
        &td.socket,
        &["wait", "-t", "work", "--prompt", "--json"],
        b"",
        &keys,
    );
    assert_eq!(r.code, 0, "{r}");
    let v = valid(super::wait::SCHEMA, &r.out);
    assert_eq!(v["met"], "prompt");
    let r = ctl_at(
        &td.socket,
        &[
            "wait",
            "-t",
            "work",
            "--text",
            "never here",
            "--timeout",
            "300ms",
            "--json",
        ],
        b"",
        &keys,
    );
    assert_eq!(r.code, exit_code::TIMED_OUT, "{r}");
    let v = valid(super::wait::SCHEMA, &r.out);
    assert_eq!(v["met"], serde_json::Value::Null);
    assert_eq!(v["timed_out"], true);
    // A control attachment changed nothing the owner sees.
    assert_eq!(size(&td), before);
    assert_eq!(before.2, 1);
}

#[test]
fn a_write_is_typed_at_once_with_or_without_a_client_attached() {
    let td = daemon("");
    let owner = td.connect();
    let p = session(&owner, "work");
    let keys = Arc::new(Keys::default());
    // With the owner attached: typed at once, nothing said while it goes,
    // and the answer carries no word of a person.
    let r = ctl_at(
        &td.socket,
        &["send", "-t", "work", "--json", "--enter", "make test"],
        b"",
        &keys,
    );
    assert_eq!(r.code, 0, "{r}");
    assert!(r.err.is_empty(), "{r}");
    let v = valid(super::send::SCHEMA, &r.out);
    assert_eq!(v["written"].as_u64(), Some(10));
    let mut fields: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    fields.sort_unstable();
    assert_eq!(fields, ["pane", "v", "written"], "{r}");
    eventually("the bytes at the pane", || {
        td.scripts().written(p) == b"make test\r"
    });
    // Over 4096 bytes is typed as well: only the 64 KiB limit remains.
    let big = "x".repeat(5000);
    let r = ctl_at(&td.socket, &["send", "-t", "work", &big], b"", &keys);
    assert_eq!(r.code, 0, "{r}");
    eventually("the long write at the pane", || {
        td.scripts().written(p).len() == 10 + 5000
    });
    // Nobody attached: typed all the same.
    let q = detached(&td, "alone");
    let r = ctl_at(
        &td.socket,
        &["send", "-t", "alone", "--json", "ls"],
        b"",
        &keys,
    );
    assert_eq!(r.code, 0, "{r}");
    assert_eq!(valid(super::send::SCHEMA, &r.out)["written"], 2);
    eventually("the bytes at the pane nobody watches", || {
        td.scripts().written(q) == b"ls"
    });
    // Standard input over 64 KiB is a usage error, nothing is sent.
    let r = ctl_at(
        &td.socket,
        &["send", "-t", "work", "-"],
        &vec![b'x'; 65 * 1024],
        &keys,
    );
    assert_eq!(r.code, exit_code::USAGE, "{r}");
    assert_eq!(td.scripts().written(p).len(), 10 + 5000);
}

#[test]
fn run_passes_the_commands_status_and_is_refused_away_from_a_prompt() {
    let td = daemon("");
    let owner = td.connect();
    let p = session(&owner, "s");
    let keys = Arc::new(Keys::default());
    // No marks at all: refused, nothing typed, nobody asked.
    let r = ctl_at(
        &td.socket,
        &["run", "-t", "s", "--json", "true"],
        b"",
        &keys,
    );
    assert_eq!(r.code, exit_code::REFUSED, "{r}");
    assert_eq!(
        valid(control::ERROR_SCHEMA, &r.out)["error"]["name"],
        "no_integration"
    );
    shell(&td, p, "s");
    // `false` exits 1.
    // `run -t s false` exits 1, with nobody asked in between.
    let shell_side = shell_answers(td.scripts().clone(), p, "false", "", 1);
    let h = spawn(&td.socket, &["run", "-t", "s", "false"], b"", &keys);
    shell_side.join().unwrap();
    let r = h.join().unwrap();
    assert_eq!(r.code, 1, "{r}");
    // With --no-pass it exits 0, and --json says what the marks said.
    let shell_side = shell_answers(td.scripts().clone(), p, "false", "one\r\ntwo\r\n", 1);
    let h = spawn(
        &td.socket,
        &["run", "-t", "s", "--no-pass", "--json", "false"],
        b"",
        &keys,
    );
    shell_side.join().unwrap();
    let r = h.join().unwrap();
    assert_eq!(r.code, 0, "{r}");
    let v = valid(super::exec::SCHEMA, &r.out);
    assert_eq!(v["exit_code"], 1);
    assert_eq!(v["finished"], true);
    assert_eq!(v["output"], "one\ntwo");
    assert_eq!(
        v["untrusted"],
        serde_json::json!(["output", "exit_code", "end"])
    );
    // A command that is running: not at a prompt, refused and nothing
    // typed.
    out(td.scripts(), p, &format!("sleep 9\r\n{C}"));
    eventually("the command started", || {
        ctl_at(&td.socket, &["run", "-t", "s", "--json", "ls"], b"", &keys)
            .out
            .contains("not_at_prompt")
    });
    let before = td.scripts().written(p).len();
    let r = ctl_at(&td.socket, &["run", "-t", "s", "ls"], b"", &keys);
    assert_eq!(r.code, exit_code::REFUSED, "{r}");
    assert_eq!(td.scripts().written(p).len(), before);
}

#[test]
fn watch_prints_json_lines_and_ends_when_the_pane_ends() {
    let td = daemon("");
    let owner = td.connect();
    let p = session(&owner, "w");
    let keys = Arc::new(Keys::default());
    out(td.scripts(), p, "first line\r\nsecond line\r\n");
    eventually("the rows on the screen", || {
        ctl_at(&td.socket, &["capture", "-t", "w"], b"", &keys)
            .out
            .contains("second line")
    });
    let h = spawn(
        &td.socket,
        &["watch", "-t", "w", "--from", "screen", "--json"],
        b"",
        &keys,
    );
    std::thread::sleep(Duration::from_millis(500));
    out(td.scripts(), p, "third line\r\n");
    std::thread::sleep(Duration::from_millis(300));
    td.scripts().exit(p, 0);
    let r = h.join().unwrap();
    assert_eq!(r.code, 0, "{r}");
    let lines: Vec<serde_json::Value> = r
        .out
        .lines()
        .map(|l| valid(super::watch::SCHEMA, l))
        .collect();
    assert_eq!(lines.last().unwrap()["kind"], "end", "{r}");
    let rows: Vec<String> = lines
        .iter()
        .filter(|l| l["kind"] == "rows")
        .flat_map(|l| l["rows"].as_array().cloned().unwrap_or_default())
        .map(|r| r["text"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert!(rows.contains(&"first line".to_owned()), "{r}");
    assert!(rows.contains(&"second line".to_owned()), "{r}");
}

#[test]
fn tokens_mint_open_revoke_and_never_show_their_value() {
    let td = daemon("");
    let owner = td.connect();
    let p = session(&owner, "work");
    let keys = Arc::new(Keys::default());
    // A token that writes: minted at once with nobody asked, and --print
    // shows the value once.
    let minted = ctl_at(
        &td.socket,
        &[
            "token",
            "mint",
            "bot",
            "--rights",
            "write,read_screen",
            "--session",
            "work",
            "--print",
        ],
        b"",
        &keys,
    );
    assert_eq!(minted.code, 0, "{minted}");
    let value = minted.out.trim().to_owned();
    assert!(value.starts_with("ct1-") && value.len() == 68, "{minted}");
    assert!(!keys.has("bot"), "--print keeps nothing");
    // The token on standard input: written.
    let r = ctl_at(
        &td.socket,
        &["send", "-t", "work", "--token-stdin", "--json", "hello"],
        format!("{value}\n").as_bytes(),
        &keys,
    );
    assert_eq!(r.code, 0, "{r}");
    let v = valid(super::send::SCHEMA, &r.out);
    let mut fields: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    fields.sort_unstable();
    assert_eq!(fields, ["pane", "v", "written"], "{r}");
    eventually("the bytes at the pane", || {
        td.scripts().written(p) == b"hello"
    });
    // A wrong token refuses the open and nothing is written.
    let wrong = format!("ct1-{}", "ab".repeat(32));
    let r = ctl_at(
        &td.socket,
        &["send", "-t", "work", "--token-stdin", "x"],
        wrong.as_bytes(),
        &keys,
    );
    assert_eq!(r.code, exit_code::REFUSED, "{r}");
    // A line that is not a token is a usage error.
    let r = ctl_at(
        &td.socket,
        &["send", "-t", "work", "--token-stdin", "x"],
        b"nope\n",
        &keys,
    );
    assert_eq!(r.code, exit_code::USAGE, "{r}");
    // A token without the right to write: kept in the keychain, only the
    // name printed, read back by name.
    let r = ctl_at(
        &td.socket,
        &["token", "mint", "reader", "--rights", "read"],
        b"",
        &keys,
    );
    assert_eq!(r.code, 0, "{r}");
    assert_eq!(r.out, "reader\n");
    assert!(keys.has("reader"));
    let r = ctl_at(
        &td.socket,
        &["capture", "-t", "work", "--token-name", "reader"],
        b"",
        &keys,
    );
    assert_eq!(r.code, 0, "{r}");
    let r = ctl_at(&td.socket, &["token", "ls", "--json"], b"", &keys);
    assert_eq!(r.code, 0, "{r}");
    let v = valid(super::token::SCHEMA, &r.out);
    assert_eq!(v["tokens"].as_array().unwrap().len(), 2, "{r}");
    // Revoked: the keychain's entry goes, and the token refuses.
    let r = ctl_at(&td.socket, &["token", "revoke", "bot"], b"", &keys);
    assert_eq!(r.code, 0, "{r}");
    let r = ctl_at(
        &td.socket,
        &["send", "-t", "work", "--token-stdin", "--json", "again"],
        value.as_bytes(),
        &keys,
    );
    assert_eq!(r.code, exit_code::REFUSED, "{r}");
    valid(control::ERROR_SCHEMA, &r.out);
    let r = ctl_at(&td.socket, &["token", "revoke", "reader"], b"", &keys);
    assert_eq!(r.code, 0, "{r}");
    assert!(!keys.has("reader"));
    // Without a keychain a mint that would keep the value fails before
    // anything is made.
    let down = Keys {
        down: true,
        ..Keys::default()
    };
    let r = ctl_at(
        &td.socket,
        &["token", "mint", "lost", "--rights", "read"],
        b"",
        &down,
    );
    assert_eq!(r.code, exit_code::FAILURE, "{r}");
    assert!(r.err.contains("no keychain is available"), "{r}");
    let r = ctl_at(&td.socket, &["token", "ls", "--json"], b"", &keys);
    assert!(!r.out.contains("\"lost\""), "{r}");
    let r = ctl_at(
        &td.socket,
        &["capture", "--token-name", "reader", "-t", "work"],
        b"",
        &down,
    );
    assert_eq!(r.code, exit_code::FAILURE, "{r}");
    // The value was printed once, by --print, and nowhere else.
    let printed = PRINTED.lock().unwrap();
    let hits: Vec<&String> = printed.iter().filter(|s| s.contains(&value)).collect();
    assert_eq!(hits.len(), 1, "{hits:?}");
    assert!(hits[0].contains("--print"));
}

#[test]
fn every_exit_status_of_the_control_commands() {
    let td = daemon("shell.on_exit = \"hold\"\n");
    let owner = td.connect();
    let p = session(&owner, "work");
    let keys = Keys::default();
    // 0, 3 (no such session, pane or record).
    assert_eq!(
        ctl_at(&td.socket, &["capture", "-t", "work"], b"", &keys).code,
        0
    );
    for words in [
        &["capture", "-t", "nosuch"][..],
        &["capture", "-t", "work:9"],
        &["capture", "-t", "%999999"],
        &["capture", "-t", "work", "--command", "999999"],
    ] {
        let r = ctl_at(&td.socket, words, b"", &keys);
        assert_eq!(r.code, exit_code::NO_SESSION, "{words:?}: {r}");
    }
    // 7: a read without the right (a token that only reads history).
    // 1: a wait on a program that ended.
    td.scripts().exit(p, 0);
    owner.expect("the pane's end", |m| {
        matches!(m, ControlMsg::LayoutUpdate { doc } if doc.panes.iter().any(|f| f.pane == p && f.exited.is_some()))
    });
    let r = ctl_at(
        &td.socket,
        &["wait", "-t", "work", "--silence", "250ms", "--json"],
        b"",
        &keys,
    );
    assert_eq!(r.code, exit_code::FAILURE, "{r}");
    assert_eq!(
        valid(control::ERROR_SCHEMA, &r.out)["error"]["name"],
        "pane_exited"
    );
    // 4: no daemon at that socket.
    let nowhere = td.socket.with_file_name("nothing.sock");
    let r = ctl_at(&nowhere, &["capture", "--json"], b"", &keys);
    assert_eq!(r.code, exit_code::NOT_RUNNING, "{r}");
    assert_eq!(
        valid(control::ERROR_SCHEMA, &r.out)["error"]["name"],
        "not_running"
    );
    // 5: a daemon without the control calls.
    let old = daemon("sessiond.control.enabled = false\n");
    let o = old.connect();
    let _ = session(&o, "work");
    let r = ctl_at(&old.socket, &["capture", "-t", "work"], b"", &keys);
    assert_eq!(r.code, exit_code::VERSION, "{r}");
}

/// The live connector for a test daemon, without the desktop's window
/// instance.
struct NoWindows(Live);

impl super::port::Connector for NoWindows {
    fn connect(
        &self,
        host: Option<&str>,
        endpoint: Option<&Path>,
        autostart: bool,
    ) -> Result<Box<dyn super::port::Port>, crabitty_session_client::ClientError> {
        self.0.connect(host, endpoint, autostart)
    }
    fn local_endpoint(&self) -> Option<PathBuf> {
        self.0.local_endpoint()
    }
    fn calls(
        &self,
        endpoint: Option<&Path>,
        features: u64,
    ) -> Result<Box<dyn control::CallPort>, crabitty_session_client::ClientError> {
        self.0.calls(endpoint, features)
    }
}

#[test]
fn ls_panes_names_the_positions_a_target_names() {
    let td = daemon("");
    let owner = td.connect();
    let p = session(&owner, "work");
    let args: Vec<OsString> = ["ls", "--json", "--panes"].iter().map(Into::into).collect();
    let Some(Ok(cmd)) = parse_session_command(&args) else {
        panic!()
    };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let mut input: &[u8] = b"";
    let mut no = |_: &str| false;
    let mut con = Console {
        out: &mut out,
        err: &mut err,
        interactive: false,
        ask: &mut no,
        stdin: &mut input,
        now_ms: 0,
        inside: None,
        cwd: None,
    };
    let code = super::run::run(&cmd, &NoWindows(Live::at(&td.socket)), &mut con);
    let out = String::from_utf8_lossy(&out).into_owned();
    assert_eq!(code, 0, "{out}{}", String::from_utf8_lossy(&err));
    let v = valid(super::ls::SCHEMA, &out);
    let panes = &v["sessions"][0]["positions"];
    assert_eq!(panes[0]["tab"], 1);
    assert_eq!(panes[0]["pane"], 1);
    assert_eq!(panes[0]["id"], p.0);
    // The same position as a target names the same pane.
    let r = ctl_at(
        &td.socket,
        &["capture", "-t", "work:1.1", "--json"],
        b"",
        &Keys::default(),
    );
    assert_eq!(valid(super::capture::SCHEMA, &r.out)["pane"], p.0);
}

#[test]
fn a_read_only_token_refuses_a_write() {
    let td = daemon("");
    let owner = td.connect();
    let p = session(&owner, "work");
    let keys = Keys::default();
    let r = ctl_at(
        &td.socket,
        &["token", "mint", "ro", "--rights", "read_screen"],
        b"",
        &keys,
    );
    assert_eq!(r.code, 0, "{r}");
    let r = ctl_at(
        &td.socket,
        &["send", "-t", "work", "--token-name", "ro", "--json", "x"],
        b"",
        &keys,
    );
    assert_eq!(r.code, exit_code::REFUSED, "{r}");
    assert!(td.scripts().written(p).is_empty());
    let _: PathBuf = td.socket.clone();
}

// ------------------------------------------------------------ scripted

mod scripted {
    use std::collections::VecDeque;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use crabitty_core::launch::control::{PaneSel, TabSel, Target, parse_target};
    use crabitty_core::launch::{SessionCommand, exit_code, parse_session_command};
    use crabitty_session_client::ClientError;
    use crabitty_session_proto::command::Refusal;
    use crabitty_session_proto::control::Rights;
    use crabitty_session_proto::features;
    use crabitty_session_proto::ids::{Instance, PaneId, SessionId, TabId};
    use crabitty_session_proto::intent::{Axis, SizePolicy};
    use crabitty_session_proto::layout::{LayoutDoc, Node, PaneFacts, Progress, TabDoc};
    use crabitty_session_proto::msg::{ByeReason, ControlMsg, SessionInfo};
    use crabitty_session_transport::TransportError;

    use super::super::control::{self, CallPort, CtlEnv, resolve_pane, safe_text, walk};
    use super::super::port::{Connector, Port};
    use super::super::run::Console;
    use super::{Keys, valid};

    fn leaf(n: u64) -> Node {
        Node::Leaf(PaneId(n))
    }

    fn split(a: Node, b: Node) -> Node {
        Node::Split {
            axis: Axis::Horizontal,
            ratio_bits: 0.5f32.to_bits(),
            first: Box::new(a),
            second: Box::new(b),
        }
    }

    fn tab(id: u64, root: Node, focused: u64) -> TabDoc {
        TabDoc {
            id: TabId(id),
            name: None,
            root,
            focused: PaneId(focused),
            zoomed: None,
            history: Vec::new(),
            bell: false,
            activity: false,
            progress: Progress::default(),
        }
    }

    fn facts(n: u64) -> PaneFacts {
        PaneFacts {
            pane: PaneId(n),
            instance: Instance(1),
            profile: None,
            program: "sh".into(),
            integrated: false,
            exited: None,
            command_since_ms: None,
            program_running: None,
            monitor_activity: false,
            monitor_silence_s: 0,
        }
    }

    /// Two tabs: tab 7 is `1 | (2 / 3)` with 2 focused, tab 8 is `4`;
    /// pane 5 is parked. Tab 8 is active.
    fn layout() -> LayoutDoc {
        LayoutDoc {
            rev: 1,
            daemon_now_ms: 0,
            session: SessionId(3),
            name: "work".into(),
            cols: 80,
            rows: 24,
            policy: SizePolicy::Smallest,
            tabs: vec![
                tab(7, split(leaf(1), split(leaf(2), leaf(3))), 2),
                tab(8, leaf(4), 4),
            ],
            active_tab: TabId(8),
            tray: Vec::new(),
            panes: (1..=5).map(facts).collect(),
        }
    }

    #[test]
    fn positions_come_from_one_walk_of_each_tab() {
        let l = layout();
        let w: Vec<(u32, u64, u32, u64)> = walk(&l)
            .iter()
            .map(|p| (p.tab, p.tab_id, p.pane, p.id.0))
            .collect();
        assert_eq!(w, [(1, 7, 1, 1), (1, 7, 2, 2), (1, 7, 3, 3), (2, 8, 1, 4)]);
        let at = |t: &str| resolve_pane(&l, Some(&parse_target(t).unwrap()), None).map(|p| p.0);
        assert_eq!(at("work").unwrap(), 4, "the active tab's focused pane");
        assert_eq!(at("work:1").unwrap(), 2);
        assert_eq!(at("work:1.3").unwrap(), 3);
        assert_eq!(at("work:@7.1").unwrap(), 1);
        assert_eq!(at("work:@7.%3").unwrap(), 3);
        assert_eq!(at("%5").unwrap(), 5, "a parked pane by its id");
        assert_eq!(at(":2").unwrap(), 4);
        for bad in [
            "work:3",
            "work:1.4",
            "work:@9",
            "work:@8.%1",
            "%6",
            "work:2.2",
        ] {
            assert!(
                matches!(at(bad), Err(control::CtlError::NotFound(_))),
                "{bad}"
            );
        }
        // The pane this runs in, for a target without a session.
        assert_eq!(resolve_pane(&l, None, Some(PaneId(3))).unwrap().0, 3);
        let t = Target {
            session: None,
            tab: Some(TabSel::Position(1)),
            pane: Some(PaneSel::Position(1)),
        };
        assert_eq!(resolve_pane(&l, Some(&t), Some(PaneId(3))).unwrap().0, 1);
        let named = parse_target("work").unwrap();
        assert_eq!(
            resolve_pane(&l, Some(&named), Some(PaneId(3))).unwrap().0,
            4
        );
        assert!(resolve_pane(&l, None, Some(PaneId(9))).is_err());
    }

    #[test]
    fn terminal_text_is_printed_harmless() {
        assert_eq!(safe_text("plain\ttext", false), "plain\ttext");
        assert_eq!(safe_text("a\x1b[31mb", false), "a\\x1b[31mb");
        assert_eq!(safe_text("a\nb", false), "a\\x0ab");
        assert_eq!(safe_text("a\nb", true), "a\nb");
        assert_eq!(safe_text("\u{9b}2J", false), "\\u{9b}2J");
        assert_eq!(
            safe_text("x\u{202e}y\u{200b}", false),
            "x\\u{202e}y\\u{200b}"
        );
        assert_eq!(safe_text("\x7f\x07\r", false), "\\x7f\\x07\\x0d");
        assert_eq!(safe_text("caf\u{e9} \u{65e5}", false), "caf\u{e9} \u{65e5}");
        // Every char below 0x100 and the invisible ones come out without a
        // control character.
        let all: String = (0u32..0x3000)
            .filter_map(char::from_u32)
            .filter(|c| *c != '\t')
            .collect();
        assert!(!safe_text(&all, false).chars().any(char::is_control));
        let v = serde_json::json!({ "t": "a\u{9b}b\u{202e}c\u{e0041}\x1b" });
        let j = control::json_text(&v);
        assert!(!j.chars().any(|c| c.is_control() || c == '\u{202e}'), "{j}");
        assert_eq!(serde_json::from_str::<serde_json::Value>(&j).unwrap(), v);
    }

    #[test]
    fn every_refusal_has_its_exit_status() {
        use Refusal as R;
        let table = [
            (R::Forbidden, 7),
            (R::NotFound, 3),
            (R::Invalid, 2),
            (R::TooLarge, 2),
            (R::Limit, 7),
            (R::Limited, 7),
            (R::Unsupported, 5),
            (R::PaneExited, 1),
            (R::AltScreen, 7),
            (R::NoIntegration, 7),
            (R::NotAtPrompt, 7),
            (R::LineNotEmpty, 7),
            (R::Busy, 7),
            (R::NotStarted, 1),
            (R::Gap, 1),
            (R::Cancelled, 130),
            (R::Failed, 1),
        ];
        assert_eq!(table.len(), R::ALL.len());
        for (r, code) in table {
            assert_eq!(control::refusal_exit(r), code, "{r:?}");
        }
    }

    // ---------------------------------------------------- a daemon script

    type React = Box<dyn FnMut(&ControlMsg) -> Vec<ControlMsg> + Send>;

    struct Script {
        features: u64,
        react: React,
        queue: VecDeque<ControlMsg>,
        sent: Arc<Mutex<Vec<ControlMsg>>>,
    }

    impl CallPort for Script {
        fn send(&mut self, m: ControlMsg) -> Result<(), ClientError> {
            let more = (self.react)(&m);
            self.queue.extend(more);
            self.sent.lock().unwrap().push(m);
            Ok(())
        }
        fn next(&mut self, deadline: Instant) -> Result<Option<ControlMsg>, ClientError> {
            if let Some(m) = self.queue.pop_front() {
                return Ok(Some(m));
            }
            let now = Instant::now();
            if deadline > now {
                std::thread::sleep((deadline - now).min(Duration::from_millis(5)));
            }
            Ok(None)
        }
        fn features(&self) -> u64 {
            self.features
        }
        fn daemon_epoch(&self) -> u64 {
            1
        }
    }

    enum Dial {
        Port(Script),
        Fail(fn() -> ClientError),
    }

    struct Daemon(Mutex<Option<Dial>>);

    impl Connector for Daemon {
        fn connect(
            &self,
            _: Option<&str>,
            _: Option<&Path>,
            _: bool,
        ) -> Result<Box<dyn Port>, ClientError> {
            Err(ClientError::Unsupported("scripted"))
        }
        fn local_endpoint(&self) -> Option<PathBuf> {
            None
        }
        fn calls(&self, _: Option<&Path>, _: u64) -> Result<Box<dyn CallPort>, ClientError> {
            match self.0.lock().unwrap().take().expect("one connection") {
                Dial::Port(s) => Ok(Box::new(s)),
                Dial::Fail(e) => Err(e()),
            }
        }
    }

    /// A daemon that opens the attachment, then answers each call with
    /// `call_answer` (given the call number).
    fn daemon(
        call_answer: impl FnMut(&ControlMsg, u32) -> Vec<ControlMsg> + Send + 'static,
        sent: &Arc<Mutex<Vec<ControlMsg>>>,
    ) -> Daemon {
        let mut call_answer = call_answer;
        let react: React = Box::new(move |m| match m {
            ControlMsg::ListSessions { .. } => vec![ControlMsg::SessionList {
                sessions: vec![SessionInfo {
                    id: SessionId(3),
                    name: "work".into(),
                    tabs: 2,
                    panes: 5,
                    cols: 80,
                    rows: 24,
                    policy: SizePolicy::Smallest,
                    clients: 1,
                    created_ms: 1,
                    last_attached_ms: Some(2),
                    dormant: false,
                    tmux: false,
                    last_active_ms: None,
                    running: false,
                }],
            }],
            ControlMsg::ControlOpen { want, .. } => vec![ControlMsg::ControlOpened {
                control: 9,
                session: SessionId(3),
                name: "work".into(),
                rights: *want,
                layout: layout(),
            }],
            ControlMsg::PaneSend { call, .. }
            | ControlMsg::PaneCapture { call, .. }
            | ControlMsg::PaneRun { call, .. }
            | ControlMsg::PaneWait { call, .. }
            | ControlMsg::CommandsRequest { call, .. }
            | ControlMsg::CallCancel { call } => call_answer(m, *call),
            _ => Vec::new(),
        });
        Daemon(Mutex::new(Some(Dial::Port(Script {
            features: features::CONTROL | features::COMMANDS,
            react,
            queue: VecDeque::new(),
            sent: Arc::clone(sent),
        }))))
    }

    fn run_with(d: &Daemon, words: &[&str], interrupt: &AtomicBool) -> super::Ran {
        let args: Vec<std::ffi::OsString> = words.iter().map(Into::into).collect();
        let Some(Ok(SessionCommand::Control(cmd))) = parse_session_command(&args) else {
            panic!("{words:?}")
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut input: &[u8] = b"";
        let mut no = |_: &str| false;
        let mut con = Console {
            out: &mut out,
            err: &mut err,
            interactive: false,
            ask: &mut no,
            stdin: &mut input,
            now_ms: 0,
            inside: None,
            cwd: None,
        };
        let keys = Keys::default();
        let env = CtlEnv {
            keychain: &keys,
            pane: None,
            interrupt,
        };
        let code = control::run(&cmd, d, &mut con, &env);
        super::Ran {
            code,
            out: String::from_utf8_lossy(&out).into_owned(),
            err: String::from_utf8_lossy(&err).into_owned(),
        }
    }

    fn run(d: &Daemon, words: &[&str]) -> super::Ran {
        run_with(d, words, &AtomicBool::new(false))
    }

    #[test]
    fn the_rights_asked_for_are_the_fewest_the_command_needs() {
        let cases: &[(&[&str], u8)] = &[
            (&["capture", "-t", "work"], Rights::READ_SCREEN),
            (
                &["capture", "-t", "work", "--tail", "3"],
                Rights::READ_HISTORY,
            ),
            (&["send", "-t", "work", "x"], Rights::WRITE),
            (
                &["run", "-t", "work", "ls"],
                Rights::WRITE | Rights::READ_SCREEN,
            ),
            (&["run", "-t", "work", "--no-output", "ls"], Rights::WRITE),
            (&["wait", "-t", "work", "--exit"], Rights::READ_SCREEN),
            (&["commands", "-t", "work"], Rights::READ_HISTORY),
        ];
        for (words, want) in cases {
            let sent = Arc::new(Mutex::new(Vec::new()));
            let d = daemon(
                |_, call| {
                    vec![ControlMsg::CallError {
                        call,
                        name: Refusal::Forbidden,
                        message: "no".into(),
                    }]
                },
                &sent,
            );
            let _ = run(&d, words);
            let asked = sent
                .lock()
                .unwrap()
                .iter()
                .find_map(|m| match m {
                    ControlMsg::ControlOpen { want, token, .. } => {
                        assert!(token.is_none());
                        Some(*want)
                    }
                    _ => None,
                })
                .expect("an open");
            assert_eq!(asked, Rights(*want), "{words:?}");
        }
    }

    #[test]
    fn a_refusal_of_the_daemon_and_a_daemon_that_cannot_be_reached() {
        // A refusal: exit 7, the daemon's name and sentence unchanged.
        let sent = Arc::new(Mutex::new(Vec::new()));
        let d = daemon(
            |_, call| {
                vec![ControlMsg::CallError {
                    call,
                    name: Refusal::Busy,
                    message: "the pane is busy".into(),
                }]
            },
            &sent,
        );
        let r = run(&d, &["send", "-t", "work", "--json", "x"]);
        assert_eq!(r.code, exit_code::REFUSED, "{r}");
        let v = valid(control::ERROR_SCHEMA, &r.out);
        assert_eq!(v["error"]["name"], "busy");
        assert_eq!(v["error"]["message"], "the pane is busy");
        // The transport failed: exit 6.
        let d = Daemon(Mutex::new(Some(Dial::Fail(|| {
            ClientError::Transport(TransportError::Io(std::io::Error::other("broken pipe")))
        }))));
        let r = run(&d, &["capture"]);
        assert_eq!(r.code, exit_code::TRANSPORT, "{r}");
        // No control calls: exit 5.
        let mut s = daemon(|_, _| Vec::new(), &sent);
        if let Some(Dial::Port(p)) = s.0.get_mut().unwrap().as_mut() {
            p.features = features::COMMANDS;
        }
        let r = run(&s, &["capture", "-t", "work"]);
        assert_eq!(r.code, exit_code::VERSION, "{r}");
    }

    #[test]
    fn ctrl_c_withdraws_a_write_not_yet_answered_and_is_never_a_second_try() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        // The daemon holds the write until it is cancelled.
        let d = daemon(
            |m, call| match m {
                ControlMsg::CallCancel { .. } => vec![ControlMsg::CallError {
                    call,
                    name: Refusal::Cancelled,
                    message: "cancelled by the program".into(),
                }],
                _ => Vec::new(),
            },
            &sent,
        );
        let flag = Arc::new(AtomicBool::new(false));
        let f = Arc::clone(&flag);
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            f.store(true, Ordering::Release);
        });
        let r = run_with(&d, &["send", "-t", "work", "x"], &flag);
        t.join().unwrap();
        assert_eq!(r.code, 130, "{r}");
        let sent = sent.lock().unwrap();
        let sends = sent
            .iter()
            .filter(|m| matches!(m, ControlMsg::PaneSend { .. }))
            .count();
        let cancels = sent
            .iter()
            .filter(|m| matches!(m, ControlMsg::CallCancel { .. }))
            .count();
        assert_eq!((sends, cancels), (1, 1));
    }

    #[test]
    fn a_closed_attachment_is_said_plainly() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let d = daemon(
            |_, _| {
                vec![ControlMsg::Bye {
                    reason: ByeReason::Kicked,
                }]
            },
            &sent,
        );
        let r = run(&d, &["wait", "-t", "work", "--exit", "--json"]);
        assert_eq!(r.code, exit_code::REFUSED, "{r}");
        let v = valid(control::ERROR_SCHEMA, &r.out);
        assert_eq!(v["error"]["name"], "closed");
        // A write answered: the pane and the bytes, nothing more.
        let d = daemon(
            |_, call| vec![ControlMsg::PaneSent { call, written: 1 }],
            &sent,
        );
        let r = run(&d, &["send", "-t", "work:1.1", "--json", "x"]);
        assert_eq!(r.code, 0, "{r}");
        let v = valid(super::super::send::SCHEMA, &r.out);
        assert_eq!(
            (v["pane"].as_u64(), v["written"].as_u64()),
            (Some(1), Some(1))
        );
        let mut fields: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        fields.sort_unstable();
        assert_eq!(fields, ["pane", "v", "written"], "{r}");
    }
}

// ------------------------------------------------- another account's script

/// A read-write account on the owner's list types and runs through the
/// commands on its sessions; the exit status of `run` is the command's.
#[test]
fn a_read_write_account_sends_and_runs_with_of() {
    use crabitty_session_proto::msg::Role;
    let td = daemon("");
    let owner = td.connect();
    let p = session(&owner, "work");
    let keys = Arc::new(Keys::default());
    let g = Guests::new(&td, Role::ReadWrite, &["work"], 4);
    let r = ctl_with(
        &g,
        &["send", "--of", "dana", "-t", "work", "--json", "ls"],
        b"",
        &keys,
    );
    assert_eq!(r.code, 0, "{r}");
    assert_eq!(valid(super::send::SCHEMA, &r.out)["written"], 2);
    eventually("the bytes at the pane", || td.scripts().written(p) == b"ls");
    shell(&td, p, "work");
    let shell_side = shell_answers(td.scripts().clone(), p, "false", "", 1);
    let r = ctl_with(
        &g,
        &["run", "--of", "dana", "-t", "work", "false"],
        b"",
        &keys,
    );
    shell_side.join().unwrap();
    assert_eq!(r.code, 1, "{r}");
}

/// A read-only account reads (capture, wait, commands) and is refused
/// `send` and `run` with the sentence for its role; nothing is typed.
#[test]
fn a_read_only_account_reads_and_is_refused_typing_with_of() {
    use crabitty_session_proto::msg::Role;
    let td = daemon("");
    let owner = td.connect();
    let p = session(&owner, "work");
    shell(&td, p, "work");
    let keys = Arc::new(Keys::default());
    let g = Guests::new(&td, Role::ReadOnly, &["work"], 8);
    for words in [
        &["capture", "--of", "dana", "-t", "work", "--json"][..],
        &["commands", "--of", "dana", "-t", "work", "--json"],
        &[
            "wait",
            "--of",
            "dana",
            "-t",
            "work",
            "--prompt",
            "--timeout",
            "2s",
        ],
    ] {
        let r = ctl_with(&g, words, b"", &keys);
        assert_eq!(r.code, 0, "{words:?}: {r}");
    }
    let typed = td.scripts().written(p).len();
    for words in [
        &["send", "--of", "dana", "-t", "work", "x"][..],
        &["run", "--of", "dana", "-t", "work", "ls"],
    ] {
        let r = ctl_with(&g, words, b"", &keys);
        assert_eq!(r.code, exit_code::REFUSED, "{words:?}: {r}");
        assert!(
            r.err
                .contains("this account may only read the owner's sessions"),
            "{r}"
        );
    }
    assert_eq!(td.scripts().written(p).len(), typed);
    // A session outside its entry answers as one that does not exist.
    let _ = detached(&td, "build");
    let a = ctl_with(&g, &["capture", "--of", "dana", "-t", "build"], b"", &keys);
    let b = ctl_with(&g, &["capture", "--of", "dana", "-t", "nosuch"], b"", &keys);
    assert_eq!(
        (a.code, b.code),
        (exit_code::NO_SESSION, exit_code::NO_SESSION)
    );
    assert_eq!(a.err.replace("build", "X"), b.err.replace("nosuch", "X"));
}
