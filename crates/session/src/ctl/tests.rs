//! The control commands against a scripted daemon: a fake [`Connector`]
//! records every connection and request and answers from a script, so
//! each command's requests, output and exit status (spec 8.4) are checked
//! without a daemon, a socket or a terminal.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crabitty_core::env::SessionEnv;
use crabitty_core::launch::{SessionCommand, exit_code, parse_session_command};
use crabitty_session_client::ClientError;
use crabitty_session_proto::ids::{PaneId, SessionId};
use crabitty_session_proto::intent::{Launch, SizePolicy};
use crabitty_session_proto::msg::{
    ControlMsg, ErrorAbout, ErrorCode, LogVerdict, SessionInfo, SessionTarget,
};
use crabitty_session_transport::{SshFailure, Started, TransportError};

use crabitty_ipc::{OpenSessionRequest, PromoteWindow, WindowInfo};

use super::gui::Gui;
use super::port::{Connector, Port};
use super::run::{self, Console, LogindFacts, MAX_SECRET_BYTES};

type MakeError = Box<dyn Fn() -> ClientError + Send>;

#[derive(Default)]
struct Script {
    sessions: Vec<SessionInfo>,
    replies: VecDeque<ControlMsg>,
    events: VecDeque<String>,
    connect_error: Option<MakeError>,
    /// Every request fails with this (a daemon that cannot be asked).
    control_error: Option<MakeError>,
    // What happened.
    connects: Vec<(Option<String>, Option<PathBuf>, bool)>,
    lists: Vec<bool>,
    sent: Vec<ControlMsg>,
    /// The window instance: its open windows that are not sessions yet
    /// (`None`: no instance runs), its answer to a hand-over (`None`: the
    /// session's name is the window's, or the new name asked for), and
    /// the hand-overs asked of it.
    windows: Option<Vec<WindowInfo>>,
    handover: Option<Result<String, String>>,
    promoted: Vec<PromoteWindow>,
    /// Whether the instance finds the asking process in one of its open
    /// windows, how often it was asked, and the sessions it was asked to
    /// show in a window.
    inside: bool,
    inside_asked: usize,
    opened: Vec<OpenSessionRequest>,
    /// How `sessiond --start` finds the daemon (`None`: already
    /// running), and how often it was asked.
    started: Option<Started>,
    starts: usize,
    /// Whether the daemon's process ends within the wait once it is
    /// watched (`None`: the port cannot tell), how many requests had been
    /// sent each time the watch began, and the waits asked for.
    ended: Option<bool>,
    watched: Vec<usize>,
    waits: Vec<std::time::Duration>,
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<Script>>);

impl Fake {
    fn with(sessions: Vec<SessionInfo>) -> Self {
        let f = Self::default();
        f.0.lock().unwrap().sessions = sessions;
        f
    }

    fn reply(&self, m: ControlMsg) -> &Self {
        self.0.lock().unwrap().replies.push_back(m);
        self
    }

    fn fail_connect(&self, e: impl Fn() -> ClientError + Send + 'static) {
        self.0.lock().unwrap().connect_error = Some(Box::new(e));
    }

    fn fail_control(&self, e: impl Fn() -> ClientError + Send + 'static) {
        self.0.lock().unwrap().control_error = Some(Box::new(e));
    }

    /// The daemon's process can be watched, and ends within the wait or
    /// does not.
    fn ends(&self, within_the_wait: bool) -> &Self {
        self.0.lock().unwrap().ended = Some(within_the_wait);
        self
    }

    /// How many requests had been sent each time the daemon's process
    /// began to be watched, and the waits for its end.
    fn watched(&self) -> (Vec<usize>, Vec<std::time::Duration>) {
        let s = self.0.lock().unwrap();
        (s.watched.clone(), s.waits.clone())
    }

    fn sent(&self) -> Vec<ControlMsg> {
        self.0.lock().unwrap().sent.clone()
    }

    fn connects(&self) -> Vec<(Option<String>, Option<PathBuf>, bool)> {
        self.0.lock().unwrap().connects.clone()
    }

    /// A window instance runs and has these open windows.
    fn gui(&self, windows: &[&str]) -> &Self {
        self.0.lock().unwrap().windows = Some(windows.iter().map(|n| window(n)).collect());
        self
    }

    fn handover(&self, answer: Result<&str, &str>) -> &Self {
        self.0.lock().unwrap().handover = Some(answer.map(str::to_owned).map_err(str::to_owned));
        self
    }

    fn promoted(&self) -> Vec<PromoteWindow> {
        self.0.lock().unwrap().promoted.clone()
    }
}

fn window(name: &str) -> WindowInfo {
    WindowInfo {
        name: name.into(),
        tabs: 1,
        panes: 2,
        title: format!("title of {name}"),
    }
}

impl Gui for Fake {
    fn windows(&self) -> Option<Vec<WindowInfo>> {
        self.0.lock().unwrap().windows.clone()
    }

    /// As the instance does: the window leaves the open windows and its
    /// session is in the daemon's list.
    fn promote(&self, ask: &PromoteWindow) -> Result<String, String> {
        let mut s = self.0.lock().unwrap();
        s.promoted.push(ask.clone());
        if s.windows.is_none() {
            return Err("no instance".into());
        }
        let answer = s.handover.clone().unwrap_or_else(|| {
            ask.name
                .clone()
                .or_else(|| ask.window.clone())
                .ok_or_else(|| "no window was named".to_owned())
        });
        if let Ok(name) = &answer {
            if let (Some(open), Some(w)) = (s.windows.as_mut(), &ask.window) {
                open.retain(|x| &x.name != w);
            }
            let id = 100 + s.sessions.len() as u64;
            s.sessions.push(info(id, name));
        }
        answer
    }

    fn inside(&self) -> bool {
        let mut s = self.0.lock().unwrap();
        s.inside_asked += 1;
        s.windows.is_some() && s.inside
    }

    fn open_session(&self, ask: &OpenSessionRequest) -> Result<(), String> {
        let mut s = self.0.lock().unwrap();
        if s.windows.is_none() {
            return Err("no instance".into());
        }
        s.opened.push(ask.clone());
        Ok(())
    }
}

struct FakePort(Arc<Mutex<Script>>);

impl Port for FakePort {
    fn list(&mut self, dormant: bool) -> Result<Vec<SessionInfo>, ClientError> {
        let mut s = self.0.lock().unwrap();
        s.lists.push(dormant);
        Ok(s.sessions
            .iter()
            .filter(|x| dormant || !x.dormant)
            .cloned()
            .collect())
    }

    fn control(&mut self, c: ControlMsg) -> Result<ControlMsg, ClientError> {
        let mut s = self.0.lock().unwrap();
        s.sent.push(c);
        if let Some(e) = &s.control_error {
            return Err(e());
        }
        Ok(s.replies.pop_front().unwrap_or(ControlMsg::Done))
    }

    fn next_event(&mut self) -> Result<Option<String>, ClientError> {
        Ok(self.0.lock().unwrap().events.pop_front())
    }

    fn daemon_epoch(&self) -> u64 {
        99
    }

    fn watch_daemon(&mut self) {
        let mut s = self.0.lock().unwrap();
        if s.ended.is_some() {
            let sent = s.sent.len();
            s.watched.push(sent);
        }
    }

    fn daemon_ended(&mut self, limit: std::time::Duration) -> Option<bool> {
        let mut s = self.0.lock().unwrap();
        if s.watched.is_empty() {
            return None;
        }
        s.waits.push(limit);
        s.ended
    }

    fn daemon_pid(&self) -> Option<u32> {
        let s = self.0.lock().unwrap();
        (!s.watched.is_empty()).then_some(4242)
    }
}

impl Connector for Fake {
    fn connect(
        &self,
        host: Option<&str>,
        endpoint: Option<&Path>,
        autostart: bool,
    ) -> Result<Box<dyn Port>, ClientError> {
        let mut s = self.0.lock().unwrap();
        s.connects.push((
            host.map(str::to_owned),
            endpoint.map(Path::to_path_buf),
            autostart,
        ));
        if let Some(e) = &s.connect_error {
            return Err(e());
        }
        Ok(Box::new(FakePort(Arc::clone(&self.0))))
    }

    fn local_endpoint(&self) -> Option<PathBuf> {
        Some(PathBuf::from("/run/user/1000/app/sessiond.sock"))
    }

    fn start(&self) -> Result<Started, ClientError> {
        let mut s = self.0.lock().unwrap();
        s.starts += 1;
        if let Some(e) = &s.connect_error {
            return Err(e());
        }
        Ok(s.started.unwrap_or(Started::AlreadyRunning))
    }

    fn gui(&self) -> &dyn Gui {
        self
    }
}

/// How a test's console behaves.
#[derive(Default)]
struct Term {
    interactive: bool,
    answer: bool,
    stdin: Vec<u8>,
    inside: Option<SessionEnv>,
    /// Runs `hook-env` with this `TMUX_PANE` instead of the command.
    tmux_pane: Option<Option<u32>>,
}

struct Ran {
    code: u8,
    out: String,
    err: String,
    asked: Vec<String>,
}

const NOW: u64 = 1_763_300_000_000;

fn run_with(args: &[&str], fake: &Fake, term: Term) -> Ran {
    let words: Vec<OsString> = args.iter().map(OsString::from).collect();
    let cmd: SessionCommand = parse_session_command(&words)
        .expect("a session command")
        .expect("parses");
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let mut asked = Vec::new();
    let answer = term.answer;
    let mut ask = |q: &str| {
        asked.push(q.to_owned());
        answer
    };
    let mut stdin = term.stdin.as_slice();
    let mut con = Console {
        out: &mut out,
        err: &mut err,
        interactive: term.interactive,
        ask: &mut ask,
        stdin: &mut stdin,
        now_ms: NOW,
        inside: term.inside,
        cwd: Some(PathBuf::from("/home/u/src")),
    };
    let code = match term.tmux_pane {
        Some(tmux) => run::run_hook_env(fake, &mut con, tmux),
        None => run::run(&cmd, fake, &mut con),
    };
    Ran {
        code,
        out: String::from_utf8(out).unwrap(),
        err: String::from_utf8(err).unwrap(),
        asked,
    }
}

fn run(args: &[&str], fake: &Fake) -> Ran {
    run_with(args, fake, Term::default())
}

fn info(id: u64, name: &str) -> SessionInfo {
    SessionInfo {
        id: SessionId(id),
        name: name.into(),
        tabs: 1,
        panes: 2,
        cols: 80,
        rows: 24,
        policy: SizePolicy::Smallest,
        clients: 1,
        created_ms: NOW - 60_000,
        last_attached_ms: Some(NOW - 1_000),
        dormant: false,
        tmux: false,
        last_active_ms: None,
        running: false,
    }
}

fn dormant(id: u64, name: &str) -> SessionInfo {
    SessionInfo {
        dormant: true,
        clients: 0,
        ..info(id, name)
    }
}

fn sessions() -> Vec<SessionInfo> {
    vec![
        info(1, "work"),
        info(2, "worker"),
        info(3, "web"),
        dormant(4, "old"),
    ]
}

// ------------------------------------------------------------------ ls

#[test]
fn ls_prints_the_table_and_never_starts_the_daemon() {
    let f = Fake::with(sessions());
    let r = run(&["ls"], &f);
    assert_eq!(r.code, 0, "{}", r.err);
    let lines: Vec<&str> = r.out.lines().collect();
    assert!(lines[0].starts_with("NAME"));
    // Sorted by name; dormant ones only with --all.
    assert!(lines[1].starts_with("web") && lines[2].starts_with("work "));
    assert_eq!(lines.len(), 4);
    assert_eq!(f.connects(), [(None, None, false)]);
    let r = run(&["ls", "--all"], &f);
    assert!(r.out.contains("dormant"));
}

/// `ls --users` is root's: anyone else is told so; root gets its own
/// sessions under `root` and every account found, named from the uid.
#[test]
fn ls_users_is_roots_and_names_every_account_from_its_uid() {
    use super::ls::UserState;
    let f = Fake::with(sessions());
    let r = run(&["ls", "--users"], &f);
    if let Some(m) = run::users_refusal(std::env::consts::OS) {
        // Not built here: refused for everyone, nothing reached.
        assert_eq!(r.code, 1);
        assert_eq!(r.err, format!("{}: {m}\n", crabitty_brand::BINARY_NAME));
        assert!(r.out.is_empty());
        assert!(f.connects().is_empty(), "nothing reached");
    } else if cfg!(windows) {
        // An elevated administrator lists (the runner is one); anyone else
        // is told where it works.
        if r.code != 0 {
            assert_eq!(
                r.err,
                format!(
                    "{}: {}\n",
                    crabitty_brand::BINARY_NAME,
                    run::USERS_NOT_ELEVATED
                )
            );
        }
    } else if crabitty_config::sharing::own_euid() != Some(0) {
        assert_eq!(r.code, 1);
        assert_eq!(
            r.err,
            format!("{}: {}\n", crabitty_brand::BINARY_NAME, run::USERS_NOT_ROOT)
        );
        assert!(r.out.is_empty());
        assert!(f.connects().is_empty(), "nothing reached");
    }
    let others = || {
        vec![
            (
                1001,
                UserState::Answered(vec![info(9, "zed"), info(8, "app")]),
            ),
            (1002, UserState::Older),
            (1003, UserState::Failed),
            (0, UserState::Failed),
        ]
    };
    let name_of = |uid: u32| match uid {
        1001 => Some("dana".to_owned()),
        1002 => Some("\u{1b}[2J".to_owned()),
        _ => None,
    };
    let t = run::ls_users(&f, false, NOW, true, &others, &name_of).unwrap();
    let lines: Vec<&str> = t.lines().collect();
    assert!(lines[0].starts_with("USER  NAME"), "{t}");
    assert!(lines[1].starts_with("root  web "), "{t}");
    assert!(lines[2].starts_with("root  work "), "{t}");
    assert!(lines[3].starts_with("root  worker "), "{t}");
    assert!(lines[4].starts_with("dana  app "), "{t}");
    assert!(lines[5].starts_with("dana  zed "), "{t}");
    assert_eq!(
        lines[6],
        "[2J: the session daemon does not admit root: it runs an older version."
    );
    assert_eq!(lines[7], "#1003: the session daemon did not answer.");
    assert_eq!(lines.len(), 8, "{t}");
    // Root's own service is asked without being started; its dormant
    // sessions are not listed.
    assert_eq!(f.connects().last(), Some(&(None, None, false)));
    assert!(lines.iter().all(|l| !l.starts_with("root  old ")), "{t}");
    let j = run::ls_users(&f, true, NOW, true, &others, &name_of).unwrap();
    assert!(
        j.contains(r#""users":[{"user":"root","uid":0,"state":"answered""#),
        "{j}"
    );
    assert!(j.contains(r##"{"user":"#1003","uid":1003,"state":"failed","sessions":[]}"##));
    assert_eq!(
        run::ls_users(&f, false, NOW, false, &others, &name_of)
            .err()
            .as_deref(),
        Some(run::USERS_NOT_ROOT)
    );
}

/// `ls --users` is refused on no system with root's reach: Linux and
/// macOS (root), Windows (an elevated administrator or SYSTEM); elsewhere
/// with a sentence that names the system, never an empty list. Checked on
/// every system. Broken, this would show macOS or Windows refused again.
#[test]
fn ls_users_is_refused_with_a_sentence_outside_linux_macos_and_windows() {
    assert_eq!(run::users_refusal("linux"), None);
    assert_eq!(run::users_refusal("macos"), None);
    assert_eq!(run::users_refusal("windows"), None);
    assert_eq!(
        run::users_refusal("freebsd").as_deref(),
        Some(
            "ls: --users is not available on freebsd yet: listing every account's sessions \
             works only on Linux, macOS and Windows"
        )
    );
}

#[test]
fn ls_json_is_the_versioned_object() {
    let f = Fake::with(vec![info(7, "work")]);
    let r = run(&["list-sessions", "--json"], &f);
    assert_eq!(r.code, 0);
    assert!(
        r.out
            .starts_with(r#"{"v":1,"sessions":[{"id":7,"name":"work","#),
        "{}",
        r.out
    );
    assert!(r.out.ends_with("]}\n"));
    let empty = Fake::default();
    assert_eq!(
        run(&["ls", "--json"], &empty).out,
        "{\"v\":1,\"sessions\":[],\"windows\":[]}\n"
    );
}

// ------------------------------------------------- the open windows in ls

#[test]
fn ls_marks_the_open_windows_that_are_not_sessions_yet() {
    let f = Fake::with(vec![info(7, "work")]);
    f.gui(&["logs-2", "default-1"]);
    let r = run(&["ls"], &f);
    assert_eq!(r.code, 0, "{}", r.err);
    let lines: Vec<&str> = r.out.lines().collect();
    assert_eq!(lines.len(), 4, "{}", r.out);
    assert!(lines[1].starts_with("work "), "{}", r.out);
    // After the sessions, by name, marked.
    for (line, name) in [(lines[2], "default-1"), (lines[3], "logs-2")] {
        assert!(line.starts_with(name), "{}", r.out);
        assert!(
            line.ends_with("open window, not a session yet"),
            "{}",
            r.out
        );
    }
    assert!(!lines[1].contains("open window"), "{}", r.out);
    // The sessions are asked of the daemon as before, which is not started.
    assert_eq!(f.connects(), [(None, None, false)]);
}

#[test]
fn ls_json_keeps_the_sessions_and_adds_the_windows() {
    let f = Fake::with(vec![info(7, "work")]);
    f.gui(&["default-1"]);
    let r = run(&["ls", "--json"], &f);
    assert_eq!(r.code, 0, "{}", r.err);
    let v: serde_json::Value = serde_json::from_str(&r.out).expect("JSON");
    assert_eq!(v["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(v["sessions"][0]["name"], "work");
    assert_eq!(v["sessions"][0]["kind"], "session");
    assert_eq!(v["sessions"][0]["id"], 7);
    let w = v["windows"].as_array().unwrap();
    assert_eq!(w.len(), 1);
    assert_eq!(w[0]["kind"], "window");
    assert_eq!(w[0]["name"], "default-1");
    assert_eq!(w[0]["tabs"], 1);
    assert_eq!(w[0]["panes"], 2);
    assert_eq!(w[0]["title"], "title of default-1");
}

#[test]
fn ls_without_a_window_instance_or_with_no_window_is_as_before() {
    // No instance.
    let f = Fake::with(vec![info(7, "work")]);
    let plain = run(&["ls"], &f);
    assert_eq!(plain.out.lines().count(), 2, "{}", plain.out);
    assert!(!plain.out.contains("open window"));
    // An instance without a plain window.
    f.gui(&[]);
    assert_eq!(run(&["ls"], &f).out, plain.out);
    let j = run(&["ls", "--json"], &f).out;
    assert!(j.ends_with("\"windows\":[]}\n"), "{j}");
    // Neither sessions nor windows.
    let none = Fake::default();
    none.gui(&[]);
    assert_eq!(run(&["ls"], &none).out, "no sessions\n");
}

/// Another host's list is that host's: this desktop's windows are not in
/// it.
#[test]
fn ls_of_another_host_lists_no_window_of_this_desktop() {
    let f = Fake::with(vec![info(7, "work")]);
    f.gui(&["default-1"]);
    let r = run(&["ls", "-H", "box"], &f);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(!r.out.contains("default-1"), "{}", r.out);
    let j = run(&["ls", "-H", "box", "--json"], &f).out;
    assert!(j.ends_with("\"windows\":[]}\n"), "{j}");
}

/// Without the session service the windows are listed all the same, and
/// the exit status still says that it is not running.
#[test]
fn ls_lists_the_windows_when_the_session_service_is_not_running() {
    let f = Fake::default();
    f.gui(&["default-1"]);
    f.fail_connect(|| ClientError::Transport(TransportError::NotRunning));
    let r = run(&["ls"], &f);
    assert_eq!(r.code, exit_code::NOT_RUNNING);
    assert!(r.out.contains("default-1"), "{}", r.out);
    assert!(r.err.contains("is not running"), "{}", r.err);
    let r = run(&["ls", "--json"], &f);
    assert_eq!(r.code, exit_code::NOT_RUNNING);
    let v: serde_json::Value = serde_json::from_str(&r.out).expect("JSON");
    assert_eq!(v["sessions"].as_array().unwrap().len(), 0);
    assert_eq!(v["windows"][0]["name"], "default-1");
    // Another failure prints no list.
    f.fail_connect(|| ClientError::Timeout);
    let r = run(&["ls"], &f);
    assert_eq!(r.code, exit_code::TRANSPORT);
    assert_eq!(r.out, "");
}

// -------------------------------------------------------------- promote

#[test]
fn promote_hands_the_named_window_over_and_prints_the_session() {
    let f = Fake::default();
    f.gui(&["default-1", "logs-2"]);
    let r = run(&["promote", "-t", "default-1"], &f);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.out, "default-1\n");
    assert_eq!(
        f.promoted(),
        [PromoteWindow {
            window: Some("default-1".into()),
            keep_open: true,
            name: None,
            nested: true,
        }]
    );
    // The daemon is not asked anything: the window instance does the work.
    assert!(f.connects().is_empty());
}

#[test]
fn promote_all_hands_every_open_window_over_one_by_one_under_its_own_name() {
    let f = Fake::default();
    f.gui(&["default-1", "logs-2"]);
    let r = run(&["promote", "--all"], &f);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.out, "default-1\nlogs-2\n");
    let ask = |w: &str| PromoteWindow {
        window: Some(w.into()),
        keep_open: true,
        name: None,
        nested: true,
    };
    assert_eq!(f.promoted(), [ask("default-1"), ask("logs-2")]);
    assert!(f.connects().is_empty());
    // With --close each window closes once its session has its programs.
    let f = Fake::default();
    f.gui(&["default-1"]);
    assert_eq!(run(&["promote", "--all", "--close"], &f).code, 0);
    assert!(!f.promoted()[0].keep_open);
    // No window to promote is not a failure.
    let f = Fake::default();
    f.gui(&[]);
    let r = run(&["promote", "--all"], &f);
    assert_eq!((r.code, r.out.as_str()), (0, ""));
}

#[test]
fn promote_all_goes_on_past_a_window_that_stays_and_then_fails() {
    let f = Fake::default();
    f.gui(&["default-1", "logs-2"]).handover(Err("it is busy"));
    let r = run(&["promote", "--all"], &f);
    assert_eq!(r.code, exit_code::FAILURE);
    assert_eq!(f.promoted().len(), 2, "both were asked");
    assert!(r.err.contains("window default-1: it is busy"), "{}", r.err);
    assert!(r.err.contains("window logs-2: it is busy"), "{}", r.err);
    // No instance answers: nothing is promoted, and it says so.
    let f = Fake::default();
    let r = run(&["promote", "--all"], &f);
    assert_eq!(r.code, exit_code::FAILURE);
    assert!(r.err.contains("no window was promoted"), "{}", r.err);
    assert!(f.promoted().is_empty());
}

#[test]
fn promote_takes_a_new_name_and_closes_the_window_when_asked() {
    let f = Fake::default();
    f.gui(&["default-1"]);
    let r = run(
        &["promote", "-t", "default-1", "--name", "work", "--close"],
        &f,
    );
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.out, "work\n");
    assert_eq!(
        f.promoted(),
        [PromoteWindow {
            window: Some("default-1".into()),
            keep_open: false,
            name: Some("work".into()),
            nested: true,
        }]
    );
    // The name the session really got is the one printed.
    let f = Fake::default();
    f.gui(&["default-1"]).handover(Ok("work-2"));
    let r = run(&["promote", "-t", "default-1", "--name", "work"], &f);
    assert_eq!(r.out, "work-2\n");
}

#[test]
fn promote_resolves_a_prefix_as_a_session_target_does() {
    let f = Fake::default();
    f.gui(&["default-1", "default-12", "logs-2"]);
    // The exact name wins over a longer one.
    assert_eq!(run(&["promote", "-t", "default-1"], &f).code, 0);
    assert_eq!(f.promoted()[0].window.as_deref(), Some("default-1"));
    // The only window with the prefix.
    assert_eq!(run(&["promote", "-t", "lo"], &f).code, 0);
    assert_eq!(f.promoted()[1].window.as_deref(), Some("logs-2"));
    // Several: nothing is handed over.
    let f = Fake::default();
    f.gui(&["default-1", "default-12"]);
    let r = run(&["promote", "-t", "def"], &f);
    assert_eq!(r.code, exit_code::FAILURE);
    assert!(
        r.err
            .contains("ambiguous window prefix; candidates: default-1, default-12"),
        "{}",
        r.err
    );
    assert!(f.promoted().is_empty());
}

#[test]
fn promote_prints_the_reason_when_the_window_is_not_handed_over() {
    // No window of that name among the plain ones: the instance says why
    // (it may be a session already).
    let f = Fake::default();
    f.gui(&["default-1"])
        .handover(Err("no open window is named nope"));
    let r = run(&["promote", "-t", "nope"], &f);
    assert_eq!(r.code, exit_code::FAILURE);
    assert_eq!(r.out, "");
    assert!(r.err.contains("no open window is named nope"), "{}", r.err);
    assert_eq!(f.promoted()[0].window.as_deref(), Some("nope"));
    // No instance at all.
    let f = Fake::default();
    let r = run(&["promote", "-t", "default-1"], &f);
    assert_eq!(r.code, exit_code::FAILURE);
    assert!(!r.err.trim().is_empty());
}

#[test]
fn promote_without_a_target_means_the_window_it_runs_in() {
    let f = Fake::default();
    f.gui(&["default-1"]).handover(Ok("default-1"));
    // The daemon places this process in no session.
    f.reply(ControlMsg::Nowhere);
    let r = run(&["promote"], &f);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.out, "default-1\n");
    assert_eq!(
        f.promoted(),
        [PromoteWindow {
            window: None,
            keep_open: true,
            name: None,
            nested: true,
        }]
    );
    assert_eq!(f.sent(), [ControlMsg::WhereAmI]);
    // Never started for the question.
    assert_eq!(f.connects(), [(None, None, false)]);
}

#[test]
fn promote_without_a_target_in_a_session_pane_is_refused() {
    // With the session variable.
    let f = Fake::default();
    f.gui(&["default-1"]);
    let inside = SessionEnv {
        socket: PathBuf::from("/run/user/1000/app/sessiond.sock"),
        session: 7,
        epoch: 1,
    };
    let r = run_with(
        &["promote"],
        &f,
        Term {
            inside: Some(inside),
            ..Term::default()
        },
    );
    assert_eq!(r.code, exit_code::FAILURE);
    assert!(r.err.contains("already belongs to a session"), "{}", r.err);
    assert!(f.promoted().is_empty());
    // Without it: a shell a window handed over, as the daemon answers.
    let f = Fake::default();
    f.gui(&["default-1"]);
    f.reply(ControlMsg::Here {
        session: SessionId(7),
        pane: PaneId(3),
    });
    let r = run(&["promote"], &f);
    assert_eq!(r.code, exit_code::FAILURE);
    assert!(r.err.contains("already belongs to a session"), "{}", r.err);
    assert!(f.promoted().is_empty());
    // A named window is handed over from there all the same.
    let r = run(&["promote", "-t", "default-1"], &f);
    assert_eq!(r.code, 0, "{}", r.err);
}

// ------------------------------------- attach -t on an open plain window

fn attach_window(args: &[&str], f: &Fake) -> Result<Option<String>, (u8, String)> {
    let words: Vec<OsString> = args.iter().map(OsString::from).collect();
    let cmd = parse_session_command(&words).unwrap().unwrap();
    let mut port = f.connect(None, None, false).unwrap();
    run::attach_window(&cmd, port.as_mut(), f)
}

#[test]
fn attach_hands_an_open_window_over_and_keeps_it_open() {
    let f = Fake::with(vec![info(1, "work")]);
    f.gui(&["default-1", "logs-2"]);
    assert_eq!(
        attach_window(&["attach", "-t", "default-1"], &f),
        Ok(Some("default-1".into()))
    );
    assert_eq!(
        f.promoted(),
        [PromoteWindow {
            window: Some("default-1".into()),
            keep_open: true,
            name: None,
            nested: false,
        }]
    );
    // The attach then finds the session, as for any other.
    let words: Vec<OsString> = ["attach", "-t", "default-1"]
        .iter()
        .map(OsString::from)
        .collect();
    let cmd = parse_session_command(&words).unwrap().unwrap();
    let mut port = f.connect(None, None, false).unwrap();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let mut ask = |_: &str| false;
    let mut stdin = std::io::empty();
    let mut con = Console {
        out: &mut out,
        err: &mut err,
        interactive: false,
        ask: &mut ask,
        stdin: &mut stdin,
        now_ms: NOW,
        inside: None,
        cwd: None,
    };
    let found = run::attach_nesting(&cmd, port.as_mut(), None, &mut con);
    assert!(matches!(found, Ok(Some(_))), "{found:?}");
    // A prefix, and `--nested` as the request's own flag.
    assert_eq!(
        attach_window(&["attach", "-t", "lo", "--nested"], &f),
        Ok(Some("logs-2".into()))
    );
    let last = f.promoted().pop().unwrap();
    assert_eq!(last.window.as_deref(), Some("logs-2"));
    assert!(last.nested && last.keep_open);
}

#[test]
fn attach_asks_for_no_window_when_a_session_matches_or_nothing_does() {
    let f = Fake::with(vec![info(1, "work"), info(2, "worker")]);
    f.gui(&["work-1", "default-1"]);
    for args in [
        // A session of that name; a session prefix, even an ambiguous one;
        // no target; another host; no window of that name.
        &["attach", "-t", "worker"][..],
        &["attach", "-t", "wor"],
        &["attach"],
        &["attach", "-t", "default-1", "-H", "box"],
        &["attach", "-t", "nope"],
        &["attach", "-t", "tmux:main"],
    ] {
        assert_eq!(attach_window(args, &f), Ok(None), "{args:?}");
    }
    assert!(f.promoted().is_empty());
    // No window instance.
    let f = Fake::with(vec![info(1, "work")]);
    assert_eq!(attach_window(&["attach", "-t", "default-1"], &f), Ok(None));
}

#[test]
fn attach_reports_why_a_window_was_not_handed_over() {
    let f = Fake::default();
    f.gui(&["default-1", "default-12"])
        .handover(Err("refusing to attach the window default-1 from inside"));
    let r = attach_window(&["attach", "-t", "default-1"], &f);
    assert_eq!(
        r,
        Err((
            exit_code::FAILURE,
            "refusing to attach the window default-1 from inside".into()
        ))
    );
    let r = attach_window(&["attach", "-t", "defa"], &f).unwrap_err();
    assert_eq!(r.0, exit_code::NO_SESSION);
    assert!(r.1.contains("default-1, default-12"), "{}", r.1);
}

#[test]
fn a_daemon_that_is_not_running_is_exit_4() {
    for args in [
        &["ls"][..],
        &["ls", "--json"],
        &["kill", "-t", "w", "-y"],
        &["kill-server", "-y"],
        &["rename", "-t", "w", "x"],
        &["notify", "test", "c"],
    ] {
        let f = Fake::default();
        f.fail_connect(|| ClientError::Transport(TransportError::NotRunning));
        let r = run(args, &f);
        assert_eq!(r.code, exit_code::NOT_RUNNING, "{args:?}");
        assert!(r.err.contains("not running"), "{}", r.err);
        assert!(r.out.is_empty(), "{args:?}: {}", r.out);
        assert!(f.connects().iter().all(|c| !c.2), "never started");
    }
}

#[test]
fn failures_map_to_the_exit_statuses_of_8_4() {
    let cases: Vec<(MakeError, u8)> = vec![
        (
            Box::new(|| ClientError::Refused {
                reason: crabitty_session_proto::msg::RefuseReason::Version,
                message: "version 2 only".into(),
            }),
            exit_code::VERSION,
        ),
        (
            Box::new(|| {
                ClientError::Transport(TransportError::Ssh(SshFailure::Other {
                    message: "kex failed".into(),
                    exit: Some(255),
                }))
            }),
            exit_code::TRANSPORT,
        ),
        (
            Box::new(|| ClientError::Transport(TransportError::Ssh(SshFailure::CommandNotFound))),
            exit_code::TRANSPORT,
        ),
        (
            Box::new(|| {
                ClientError::Transport(TransportError::BadAlias(
                    crabitty_session_transport::BadAlias::LeadingDash,
                ))
            }),
            exit_code::USAGE,
        ),
        (Box::new(|| ClientError::Timeout), exit_code::TRANSPORT),
        (
            Box::new(|| ClientError::Transport(TransportError::Unsafe("/x".into()))),
            exit_code::FAILURE,
        ),
        (
            Box::new(|| ClientError::Daemon {
                code: ErrorCode::NotFound,
                message: "gone".into(),
            }),
            exit_code::NO_SESSION,
        ),
    ];
    for (make, code) in cases {
        let f = Fake::default();
        f.fail_connect(make);
        let r = run(&["ls", "-H", "box"], &f);
        assert_eq!(r.code, code, "{}", r.err);
        assert_eq!(f.connects()[0].0.as_deref(), Some("box"));
    }
    // The SSH exit status stays in the message.
    let f = Fake::default();
    f.fail_connect(|| {
        ClientError::Transport(TransportError::Ssh(SshFailure::Other {
            message: "kex failed".into(),
            exit: Some(255),
        }))
    });
    assert!(
        run(&["ls", "-H", "h"], &f)
            .err
            .contains("ssh exit status 255")
    );
}

// ------------------------------------------------------------------ kill and friends

#[test]
fn kill_resolves_the_target_and_sends_its_id() {
    let f = Fake::with(sessions());
    let r = run(&["kill", "-t", "we", "-y"], &f);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(
        f.sent(),
        [ControlMsg::KillSession {
            target: SessionTarget::Id(SessionId(3))
        }]
    );
    // Exact beats prefix.
    let f = Fake::with(sessions());
    assert_eq!(run(&["kill", "-t", "work", "-y"], &f).code, 0);
    assert_eq!(
        f.sent(),
        [ControlMsg::KillSession {
            target: SessionTarget::Id(SessionId(1))
        }]
    );
}

#[test]
fn unknown_and_ambiguous_targets_are_exit_3() {
    let f = Fake::with(sessions());
    let r = run(&["kill", "-t", "nope", "-y"], &f);
    assert_eq!(r.code, exit_code::NO_SESSION);
    assert!(r.err.contains("nope"));
    let r = run(&["kill", "-t", "wo", "-y"], &f);
    assert_eq!(r.code, exit_code::NO_SESSION);
    assert!(r.err.contains("work, worker"), "{}", r.err);
    // A dormant session is not a kill target.
    assert_eq!(
        run(&["kill", "-t", "old", "-y"], &f).code,
        exit_code::NO_SESSION
    );
    assert!(f.sent().is_empty());
}

#[test]
fn kill_asks_unless_y_and_refuses_without_a_terminal() {
    let f = Fake::with(sessions());
    let r = run(&["kill", "-t", "web"], &f);
    assert_eq!(r.code, exit_code::FAILURE);
    assert!(r.err.contains("-y"));
    assert!(f.sent().is_empty());
    let r = run_with(
        &["kill", "-t", "web"],
        &f,
        Term {
            interactive: true,
            answer: false,
            ..Term::default()
        },
    );
    assert_eq!(r.code, exit_code::FAILURE);
    assert_eq!(r.asked.len(), 1);
    assert!(r.asked[0].contains("web") && r.asked[0].contains("2 panes"));
    assert!(f.sent().is_empty());
    let r = run_with(
        &["kill", "-t", "web"],
        &f,
        Term {
            interactive: true,
            answer: true,
            ..Term::default()
        },
    );
    assert_eq!(r.code, 0);
    assert_eq!(f.sent().len(), 1);
}

#[test]
fn kill_server_and_sessiond_stop_confirm_then_send() {
    for args in [&["kill-server"][..], &["sessiond", "--stop"]] {
        let f = Fake::with(sessions());
        assert_eq!(run(args, &f).code, exit_code::FAILURE, "{args:?}");
        assert!(f.sent().is_empty());
        let r = run_with(
            args,
            &f,
            Term {
                interactive: true,
                answer: true,
                ..Term::default()
            },
        );
        assert_eq!(r.code, 0);
        assert!(r.asked[0].contains("all 3 sessions"), "{:?}", r.asked);
        assert_eq!(f.sent(), [ControlMsg::KillServer { confirm: true }]);
    }
    let f = Fake::with(sessions());
    assert_eq!(run(&["kill-server", "-y", "-H", "h"], &f).code, 0);
    assert_eq!(f.connects()[0].0.as_deref(), Some("h"));
}

/// On this computer `kill-server` and `sessiond --stop` are done when the
/// service's process has ended, which is after its answer: it is watched
/// from before the request and waited for. A process still there after
/// the wait is a failure that says so. Over SSH nothing can be watched,
/// and the command returns with the answer as before.
///
/// Broken, this shows a script that stops the service and starts it
/// again meeting the old one still running ("already running"), or an
/// installer that finds its programs in use right after the stop.
#[test]
fn kill_server_waits_until_the_local_service_has_ended() {
    for args in [&["kill-server", "-y"][..], &["sessiond", "--stop", "-y"]] {
        // It ended within the wait.
        let f = Fake::with(sessions());
        f.ends(true);
        let r = run(args, &f);
        assert_eq!(r.code, 0, "{args:?}: {}", r.err);
        assert!(r.err.is_empty(), "{}", r.err);
        let (watched, waits) = f.watched();
        assert_eq!(watched, [0], "watched before the request is sent");
        assert_eq!(waits, [std::time::Duration::from_secs(30)]);
        assert_eq!(f.sent(), [ControlMsg::KillServer { confirm: true }]);
        // It closed the connection before its answer was read: waited for
        // all the same.
        let f = Fake::with(sessions());
        f.ends(true);
        f.fail_control(|| {
            ClientError::Transport(crabitty_session_transport::TransportError::Io(
                std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "closed"),
            ))
        });
        assert_eq!(run(args, &f).code, 0, "{args:?}");
        assert_eq!(f.watched().1.len(), 1);
        // Still running after the wait.
        let f = Fake::with(sessions());
        f.ends(false);
        let r = run(args, &f);
        assert_eq!(r.code, exit_code::FAILURE, "{args:?}");
        assert!(
            r.err.contains(
                "the session daemon was told to stop, but it is still running after 30 seconds \
                 (process 4242)"
            ),
            "{}",
            r.err
        );
        // A refused request is not waited for.
        let f = Fake::with(sessions());
        f.ends(false);
        f.fail_control(|| ClientError::Timeout);
        assert_ne!(run(args, &f).code, 0);
        assert!(f.watched().1.is_empty(), "no wait after a failed request");
    }
    // Over SSH: nothing is watched, and the answer ends the command.
    let f = Fake::with(sessions());
    f.ends(false);
    assert_eq!(run(&["kill-server", "-y", "-H", "h"], &f).code, 0);
    assert_eq!(f.watched(), (Vec::new(), Vec::new()));
    // A port that cannot watch (no process id): as before.
    let f = Fake::with(sessions());
    assert_eq!(run(&["kill-server", "-y"], &f).code, 0);
    assert_eq!(f.watched(), (Vec::new(), Vec::new()));
}

/// The service stops as soon as it has answered: when it closed the
/// connection before the answer was read, the service on this computer has
/// stopped and the command succeeds. Over SSH a lost connection says
/// nothing about the service, and any other failure stands everywhere.
#[test]
fn kill_server_succeeds_when_the_local_service_closed_before_its_answer() {
    use crabitty_session_transport::TransportError;
    let closed = || {
        ClientError::Transport(TransportError::Io(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "the session daemon closed the connection",
        )))
    };
    let f = Fake::with(sessions());
    f.fail_control(closed);
    let r = run(&["kill-server", "-y"], &f);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(f.sent(), [ControlMsg::KillServer { confirm: true }]);
    let f = Fake::with(sessions());
    f.fail_control(closed);
    assert_ne!(run(&["kill-server", "-y", "-H", "h"], &f).code, 0);
    let f = Fake::with(sessions());
    f.fail_control(|| ClientError::Timeout);
    assert_ne!(run(&["kill-server", "-y"], &f).code, 0);
}

/// Sessions for `kill --idle`: two idle and detached ones, one with a
/// client, one with a running program, a tmux mirror and a dormant one.
fn idle_sessions() -> Vec<SessionInfo> {
    let idle = |id, name: &str, active: Option<u64>| SessionInfo {
        clients: 0,
        last_active_ms: active,
        ..info(id, name)
    };
    vec![
        idle(1, "logs", Some(NOW - 3 * 3_600_000)),
        idle(2, "api", None),
        info(3, "seen"),
        SessionInfo {
            running: true,
            ..idle(4, "build", Some(NOW))
        },
        SessionInfo {
            tmux: true,
            ..idle(5, "tmux:main", Some(NOW))
        },
        dormant(6, "old"),
    ]
}

#[test]
fn kill_idle_lists_asks_once_and_ends_only_the_idle_detached_sessions() {
    let f = Fake::with(idle_sessions());
    let r = run_with(
        &["kill", "--idle"],
        &f,
        Term {
            interactive: true,
            answer: true,
            ..Term::default()
        },
    );
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.asked, ["end these 2 sessions? [y/N] "]);
    assert_eq!(
        r.out,
        concat!(
            "sessions with no client and no running program:\n",
            "  api   idle time unknown\n",
            "  logs  idle 3h\n",
            "ended api\n",
            "ended logs\n",
        )
    );
    assert_eq!(
        f.sent(),
        [
            ControlMsg::KillIdleSession {
                target: SessionTarget::Id(SessionId(2))
            },
            ControlMsg::KillIdleSession {
                target: SessionTarget::Id(SessionId(1))
            },
        ]
    );
}

#[test]
fn kill_idle_names_what_the_daemon_kept_and_why() {
    let f = Fake::with(idle_sessions());
    f.reply(ControlMsg::Error {
        code: ErrorCode::Invalid,
        message: "a client is attached to it".into(),
        about: ErrorAbout::Session(SessionId(2)),
    })
    .reply(ControlMsg::Error {
        code: ErrorCode::NotFound,
        message: "no session with id 1".into(),
        about: ErrorAbout::Request,
    });
    let r = run(&["kill-session", "--idle", "-y"], &f);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.asked.is_empty());
    assert!(
        r.out.ends_with(
            "kept api: a client is attached to it\nskipped logs: it has ended already\n"
        ),
        "{}",
        r.out
    );
    // Any other refusal ends the command as `kill` would.
    let f = Fake::with(idle_sessions());
    f.reply(ControlMsg::Error {
        code: ErrorCode::Forbidden,
        message: "this needs the owner".into(),
        about: ErrorAbout::Request,
    });
    let r = run(&["kill", "--idle", "-y"], &f);
    assert_ne!(r.code, 0);
    assert!(r.err.contains("this needs the owner"), "{}", r.err);
    assert_eq!(f.sent().len(), 1);
}

#[test]
fn kill_idle_refuses_without_a_terminal_and_says_when_nothing_is_idle() {
    let f = Fake::with(idle_sessions());
    let r = run(&["kill", "--idle"], &f);
    assert_eq!(r.code, exit_code::FAILURE);
    assert!(r.err.contains("-y"), "{}", r.err);
    assert!(f.sent().is_empty());
    // A no at the question ends nothing.
    let r = run_with(
        &["kill", "--idle"],
        &f,
        Term {
            interactive: true,
            answer: false,
            ..Term::default()
        },
    );
    assert_eq!(r.code, exit_code::FAILURE);
    assert!(f.sent().is_empty());
    // Nothing to end: no question, exit 0.
    let f = Fake::with(sessions());
    let r = run(&["kill", "--idle", "-H", "box"], &f);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(
        r.out,
        "no session is idle and detached; nothing was ended\n"
    );
    assert!(f.sent().is_empty());
    assert_eq!(f.connects()[0].0.as_deref(), Some("box"));
}

#[test]
fn rename_resize_policy_and_resurrect() {
    let f = Fake::with(sessions());
    assert_eq!(run(&["rename", "-t", "web", "site"], &f).code, 0);
    assert_eq!(
        f.sent(),
        [ControlMsg::RenameSession {
            target: SessionTarget::Id(SessionId(3)),
            name: "site".into()
        }]
    );
    let f = Fake::with(sessions());
    assert_eq!(
        run(&["resize-policy", "-t", "web", "fixed:100x30"], &f).code,
        0
    );
    assert_eq!(
        f.sent(),
        [ControlMsg::SetSizePolicy {
            target: SessionTarget::Id(SessionId(3)),
            policy: SizePolicy::Fixed {
                cols: 100,
                rows: 30
            }
        }]
    );
    // resurrect starts the daemon (dormant sessions outlive it) and only
    // takes dormant sessions.
    // The daemon answers `Created` (I2c: the command expected `Done` and
    // failed against the real daemon).
    let f = Fake::with(sessions());
    f.reply(ControlMsg::Created {
        session: SessionId(4),
        name: "old".into(),
    });
    assert_eq!(run(&["resurrect", "-t", "old"], &f).code, 0);
    assert_eq!(f.connects(), [(None, None, true)]);
    assert_eq!(
        f.sent(),
        [ControlMsg::Resurrect {
            target: SessionTarget::Id(SessionId(4))
        }]
    );
    let f = Fake::with(sessions());
    let r = run(&["resurrect", "-t", "web"], &f);
    assert_eq!(r.code, exit_code::FAILURE);
    assert!(r.err.contains("not dormant"));
}

#[test]
fn detach_inside_a_pane_uses_the_panes_daemon() {
    let inside = SessionEnv {
        socket: PathBuf::from("/run/user/1000/a,b/sessiond.sock"),
        session: 42,
        epoch: 9,
    };
    let f = Fake::default();
    let r = run_with(
        &["detach"],
        &f,
        Term {
            inside: Some(inside.clone()),
            ..Term::default()
        },
    );
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(f.connects(), [(None, Some(inside.socket), false)]);
    assert_eq!(
        f.sent(),
        [ControlMsg::DetachClients {
            target: SessionTarget::Id(SessionId(42)),
            all_but_me: false
        }]
    );
    // Outside a pane (no variable, and the local daemon, asked without
    // being started, names no pane): a usage error.
    let f = Fake::default();
    f.reply(ControlMsg::Nowhere);
    assert_eq!(run(&["detach"], &f).code, exit_code::USAGE);
    assert_eq!(f.connects(), [(None, None, false)]);
    assert_eq!(f.sent(), [ControlMsg::WhereAmI]);
    // -s NAME: every client of that session.
    let f = Fake::with(sessions());
    assert_eq!(run(&["detach-client", "-s", "web"], &f).code, 0);
    assert_eq!(
        f.sent(),
        [ControlMsg::DetachClients {
            target: SessionTarget::Id(SessionId(3)),
            all_but_me: false
        }]
    );
}

#[test]
fn new_detached_creates_with_the_launch_fields() {
    let f = Fake::default();
    f.reply(ControlMsg::Created {
        session: SessionId(5),
        name: "x".into(),
    });
    let r = run(
        &[
            "new",
            "-d",
            "-s",
            "x",
            "-c",
            "proj",
            "--profile",
            "fish",
            "--",
            "htop",
            "-d",
            "5",
        ],
        &f,
    );
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(f.connects(), [(None, None, true)], "new starts the daemon");
    assert_eq!(
        f.sent(),
        [ControlMsg::NewSession {
            name: Some("x".into()),
            launch: Launch {
                profile: Some("fish".into()),
                // Joined with the local separator (`\` on Windows).
                cwd: Some(
                    std::path::Path::new("/home/u/src")
                        .join("proj")
                        .display()
                        .to_string()
                ),
                argv: Some(vec!["htop".into(), "-d".into(), "5".into()]),
            },
            size: None,
            attach: None,
        }]
    );
    // A remote host's directory stays as written; no name: the daemon
    // picks one.
    let f = Fake::default();
    f.reply(ControlMsg::Created {
        session: SessionId(1),
        name: "0".into(),
    });
    assert_eq!(run(&["new", "-d", "-H", "box", "-c", "~/x"], &f).code, 0);
    let ControlMsg::NewSession { name, launch, .. } = &f.sent()[0] else {
        panic!("{:?}", f.sent());
    };
    assert_eq!(name, &None);
    assert_eq!(launch.cwd.as_deref(), Some("~/x"));
    assert_eq!(f.connects()[0].0.as_deref(), Some("box"));
    // A duplicate name.
    let f = Fake::default();
    f.reply(ControlMsg::Error {
        code: ErrorCode::Exists,
        message: "x exists".into(),
        about: ErrorAbout::Request,
    });
    let r = run(&["new", "-d", "-s", "x"], &f);
    assert_eq!(r.code, exit_code::FAILURE);
    assert!(r.err.contains("duplicate"));
}

#[test]
fn hostile_replies_are_errors_and_their_text_is_sanitised() {
    let f = Fake::with(sessions());
    f.reply(ControlMsg::Pong { nonce: 1 });
    assert_eq!(
        run(&["kill", "-t", "web", "-y"], &f).code,
        exit_code::FAILURE
    );
    let f = Fake::with(sessions());
    f.reply(ControlMsg::Error {
        code: ErrorCode::Failed,
        message: "bad\u{1b}]52;c;AAAA\u{7}\u{202e}thing".into(),
        about: ErrorAbout::Request,
    });
    let r = run(&["kill", "-t", "web", "-y"], &f);
    assert_eq!(r.code, exit_code::FAILURE);
    assert!(
        !r.err.contains('\u{1b}') && !r.err.contains('\u{202e}'),
        "{:?}",
        r.err
    );
    // A NotFound error from the daemon (the session ended meanwhile).
    let f = Fake::with(sessions());
    f.reply(ControlMsg::Error {
        code: ErrorCode::NotFound,
        message: "no session 3".into(),
        about: ErrorAbout::Session(SessionId(3)),
    });
    assert_eq!(
        run(&["kill", "-t", "web", "-y"], &f).code,
        exit_code::NO_SESSION
    );
}

// ------------------------------------------------------------------ sessiond

#[test]
fn sessiond_status_and_verify_log() {
    let f = Fake::with(sessions());
    let r = run(&["sessiond", "--status"], &f);
    assert_eq!(r.code, 0);
    assert!(
        r.out.contains(
            "running at /run/user/1000/app/sessiond.sock: 3 sessions (1 dormant), 3 clients"
        ),
        "{}",
        r.out
    );
    let f = Fake::default();
    f.fail_connect(|| ClientError::Transport(TransportError::NotRunning));
    let r = run(&["sessiond", "--status"], &f);
    assert_eq!(r.code, exit_code::NOT_RUNNING);
    assert!(r.out.starts_with("not running"));

    let verdict = |ok| {
        ControlMsg::LogVerdict(LogVerdict {
            ok,
            records: 10,
            checkpoints: 2,
            signed_checkpoints: 1,
            first_bad: (!ok).then_some(7),
            message: String::new(),
        })
    };
    let f = Fake::default();
    f.reply(verdict(true));
    let r = run(&["sessiond", "--verify-log"], &f);
    assert_eq!(r.code, 0);
    assert!(
        r.out
            .starts_with("ok: 10 records, 2 checkpoints (1 signed)")
    );
    assert_eq!(f.sent(), [ControlMsg::VerifyLog]);
    let f = Fake::default();
    f.reply(verdict(false));
    let r = run(&["sessiond", "--verify-log"], &f);
    assert_eq!(r.code, exit_code::FAILURE);
    assert!(r.out.contains("first bad record 7"));
    assert_eq!(
        run(&["sessiond", "--upgrade"], &Fake::default()).code,
        exit_code::FAILURE
    );
}

#[test]
fn logind_settings_and_the_advice() {
    let conf =
        "[Login]\n#KillUserProcesses=no\nKillUserProcesses=yes\n[Other]\nKillUserProcesses=no\n";
    assert_eq!(run::kill_user_processes([conf].into_iter()), Some(true));
    let dropin = "[Login]\nKillUserProcesses=no\n";
    assert_eq!(
        run::kill_user_processes([conf, dropin].into_iter()),
        Some(false),
        "a later drop-in wins"
    );
    assert_eq!(run::kill_user_processes([""].into_iter()), None);
    let mut f = LogindFacts {
        kill_user_processes: Some(true),
        ..LogindFacts::default()
    };
    let note = run::logind_note(&f).unwrap();
    assert!(note.contains("enable-linger") && note.contains(crabitty_brand::SESSIOND_UNIT_NAME));
    f.linger = true;
    assert_eq!(run::logind_note(&f), None);
    f.linger = false;
    f.kill_user_processes = None;
    assert_eq!(run::logind_note(&f), None);
}

// ------------------------------------------------------------------ the rest

#[test]
fn tmux_adopt_and_notify() {
    let f = Fake::default();
    assert_eq!(run(&["tmux", "adopt", "-t", "main"], &f).code, 0);
    assert_eq!(
        f.sent(),
        [ControlMsg::TmuxAdopt {
            target: Some("main".into())
        }]
    );
    assert!(f.connects()[0].2, "adoption starts the daemon");
    let f = Fake::default();
    let r = run(&["notify", "test", "phone", "-H", "box"], &f);
    assert_eq!(r.code, 0);
    assert_eq!(
        f.sent(),
        [ControlMsg::NotifyTest {
            channel: "phone".into()
        }]
    );
    let f = Fake::default();
    assert_eq!(run(&["notify", "secret", "delete", "tok"], &f).code, 0);
    assert_eq!(f.sent(), [ControlMsg::SecretDelete { name: "tok".into() }]);
}

#[test]
fn secrets_come_from_standard_input_only() {
    let f = Fake::default();
    let r = run_with(
        &["notify", "secret", "set", "tok"],
        &f,
        Term {
            stdin: b"s3cret\r\n".to_vec(),
            ..Term::default()
        },
    );
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(
        f.sent(),
        [ControlMsg::SecretSet {
            name: "tok".into(),
            value: b"s3cret".to_vec()
        }]
    );
    assert!(!r.out.contains("s3cret") && !r.err.contains("s3cret"));
    // A terminal (echo would show it), an empty value, an oversize value.
    for (term, why) in [
        (
            Term {
                interactive: true,
                stdin: b"x\n".to_vec(),
                ..Term::default()
            },
            "terminal",
        ),
        (
            Term {
                stdin: b"\n".to_vec(),
                ..Term::default()
            },
            "empty",
        ),
        (
            Term {
                stdin: vec![b'a'; MAX_SECRET_BYTES + 1],
                ..Term::default()
            },
            "64 KiB",
        ),
    ] {
        let f = Fake::default();
        let r = run_with(&["notify", "secret", "set", "tok"], &f, term);
        assert_eq!(r.code, exit_code::FAILURE, "{why}");
        assert!(r.err.contains(why), "{why}: {}", r.err);
        assert!(f.sent().is_empty() && f.connects().is_empty(), "{why}");
    }
    // Exactly 64 KiB is accepted.
    let f = Fake::default();
    let r = run_with(
        &["notify", "secret", "set", "tok"],
        &f,
        Term {
            stdin: vec![b'a'; MAX_SECRET_BYTES],
            ..Term::default()
        },
    );
    assert_eq!(r.code, 0);
}

#[test]
fn events_tail_subscribes_and_prints_each_event() {
    let ev = r#"{"v":1,"id":"01J","type":"command.finished","time":"2026-11-16T14:03:07.412Z","origin":"daemon","session":{"id":7,"name":"deploy"}}"#;
    let f = Fake::default();
    f.0.lock().unwrap().events = [ev.to_owned(), "{\"odd\":\u{1b}1}".to_owned()].into();
    let r = run(&["events", "tail", "--json", "--type", "command.*"], &f);
    assert_eq!(r.code, 0);
    assert_eq!(
        f.sent(),
        [ControlMsg::EventsSubscribe {
            filter: vec!["command.*".into()]
        }]
    );
    let lines: Vec<&str> = r.out.lines().collect();
    assert_eq!(lines[0], ev);
    assert!(!lines[1].contains('\u{1b}'));
    // Without --json: time, type and session; every type without --type.
    let f = Fake::default();
    f.0.lock().unwrap().events = [ev.to_owned()].into();
    let r = run(&["events", "tail"], &f);
    assert_eq!(
        r.out,
        "2026-11-16T14:03:07.412Z command.finished session=deploy\n"
    );
    assert_eq!(
        f.sent(),
        [ControlMsg::EventsSubscribe {
            filter: vec!["*".into()]
        }]
    );
}

/// The prompt and command events of a shell go to a tail that names
/// them: the tail offers the feature they need and passes the pattern on.
#[test]
fn events_tail_can_name_the_prompt_and_command_events() {
    use crabitty_session_proto::features;
    assert_ne!(
        super::port::Live::new(true).features & features::COMMANDS,
        0
    );
    assert_eq!(
        super::port::Live::new(false).features & features::COMMANDS,
        0
    );
    let ev = r#"{"v":1,"id":"01J","type":"shell.command_ended","time":"2026-11-25T09:00:00.000Z","origin":"daemon","session":{"id":7,"name":"deploy"}}"#;
    let f = Fake::default();
    f.0.lock().unwrap().events = [ev.to_owned()].into();
    let r = run(&["events", "tail", "--type", "shell.*"], &f);
    assert_eq!(r.code, 0);
    assert_eq!(
        f.sent(),
        [ControlMsg::EventsSubscribe {
            filter: vec!["shell.*".into()]
        }]
    );
    assert_eq!(
        r.out,
        "2026-11-25T09:00:00.000Z shell.command_ended session=deploy\n"
    );
}

#[test]
fn client_commands_are_not_control_commands() {
    for args in [&["attach"][..], &["new"], &["tmux", "attach"]] {
        assert_eq!(
            run(args, &Fake::default()).code,
            exit_code::USAGE,
            "{args:?}"
        );
    }
}

#[test]
fn hook_env_prints_the_daemon_pane_of_an_adopted_tmux_pane() {
    let in_tmux = |pane| Term {
        tmux_pane: Some(pane),
        ..Term::default()
    };
    // Outside tmux: nothing is asked.
    let f = Fake::default();
    let r = run_with(&["hook-env"], &f, in_tmux(None));
    assert_eq!(r.code, exit_code::FAILURE);
    assert!(r.err.contains("TMUX_PANE"), "{}", r.err);
    assert!(f.connects().is_empty());
    // An adopted pane: the assignments, quoted, with the daemon's epoch.
    let f = Fake::default();
    f.reply(ControlMsg::TmuxPaneIs {
        session: Some(SessionId(4)),
        pane: Some(PaneId(9)),
    });
    let r = run_with(&["hook-env"], &f, in_tmux(Some(17)));
    assert_eq!(r.code, exit_code::SUCCESS, "{}", r.err);
    assert_eq!(f.sent(), [ControlMsg::TmuxPane { pane: 17 }]);
    assert_eq!(f.connects(), [(None, None, false)]);
    let s = crabitty_core::env::session_variable();
    let p = crabitty_core::env::pane_variable();
    assert_eq!(
        r.out,
        format!("{s}='/run/user/1000/app/sessiond.sock,4,99'; export {s}\n{p}='9'; export {p}\n")
    );
    // A tmux pane no adopted session shows.
    let f = Fake::default();
    f.reply(ControlMsg::TmuxPaneIs {
        session: None,
        pane: None,
    });
    let r = run_with(&["hook-env"], &f, in_tmux(Some(3)));
    assert_eq!(r.code, exit_code::FAILURE);
    assert!(r.out.is_empty());
    assert!(r.err.contains("not in a tmux session"), "{}", r.err);
}

#[test]
fn the_nesting_check_before_an_attach() {
    let inside = SessionEnv {
        socket: PathBuf::from("/run/user/1000/app/sessiond.sock"),
        session: 3,
        epoch: 1,
    };
    let here = PathBuf::from("/run/user/1000/app/sessiond.sock");
    let check = |args: &[&str], inside: Option<SessionEnv>| {
        let words: Vec<OsString> = args.iter().map(OsString::from).collect();
        let cmd = parse_session_command(&words).unwrap().unwrap();
        let f = Fake::with(sessions());
        let mut port = f.connect(None, None, false).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut ask = |_: &str| false;
        let mut stdin: &[u8] = &[];
        let mut con = Console {
            out: &mut out,
            err: &mut err,
            interactive: true,
            ask: &mut ask,
            stdin: &mut stdin,
            now_ms: NOW,
            inside,
            cwd: None,
        };
        let r = run::attach_nesting(&cmd, port.as_mut(), Some(&here), &mut con);
        (r, String::from_utf8(err).unwrap())
    };
    // The pane's own session: refused (exit 1).
    let (r, err) = check(&["attach", "-t", "web"], Some(inside.clone()));
    assert_eq!(r, Err(exit_code::FAILURE));
    assert!(err.contains("--nested"), "{err}");
    // Another session: a warning, then the attach goes ahead.
    let (r, err) = check(&["attach", "-t", "work"], Some(inside.clone()));
    assert_eq!(r, Ok(Some(SessionId(1))));
    assert!(err.contains("warning"));
    // --nested, or outside a pane: silent.
    let (r, err) = check(&["attach", "-t", "web", "--nested"], Some(inside.clone()));
    assert_eq!(r, Ok(Some(SessionId(3))));
    assert!(err.is_empty());
    let (r, err) = check(&["attach"], None);
    assert_eq!(
        r,
        Ok(Some(SessionId(3))),
        "the most recent session (a tie: the newest id)"
    );
    assert!(err.is_empty());
    // An unknown target: exit 3.
    let (r, _) = check(&["attach", "-t", "nope"], None);
    assert_eq!(r, Err(exit_code::NO_SESSION));
}

/// A shell a window handed over runs in a session pane without the session
/// variable: the local daemon is asked, and its answer stands in for the
/// variable.
#[test]
fn without_the_variable_the_nesting_check_asks_the_local_daemon() {
    let here = PathBuf::from("/run/user/1000/app/sessiond.sock");
    let variable = SessionEnv {
        socket: here.clone(),
        session: 3,
        epoch: 1,
    };
    let check = |args: &[&str], f: &Fake, daemon: Option<&Path>, inside: Option<SessionEnv>| {
        let words: Vec<OsString> = args.iter().map(OsString::from).collect();
        let cmd = parse_session_command(&words).unwrap().unwrap();
        let mut port = f.connect(None, None, false).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut ask = |_: &str| false;
        let mut stdin: &[u8] = &[];
        let mut con = Console {
            out: &mut out,
            err: &mut err,
            interactive: true,
            ask: &mut ask,
            stdin: &mut stdin,
            now_ms: NOW,
            inside,
            cwd: None,
        };
        let r = run::attach_nesting(&cmd, port.as_mut(), daemon, &mut con);
        (r, String::from_utf8(err).unwrap())
    };
    let in_web = || {
        let f = Fake::with(sessions());
        f.reply(ControlMsg::Here {
            session: SessionId(3),
            pane: PaneId(9),
        });
        f
    };
    // In a pane of the session it names: refused as with the variable.
    let f = in_web();
    let (r, err) = check(&["attach", "-t", "web"], &f, Some(&here), None);
    assert_eq!(r, Err(exit_code::FAILURE));
    assert!(err.contains("--nested"), "{err}");
    assert_eq!(f.sent(), [ControlMsg::WhereAmI]);
    // In a pane of another session: the warning, and the attach goes on.
    let f = in_web();
    let (r, err) = check(&["attach", "-t", "work"], &f, Some(&here), None);
    assert_eq!(r, Ok(Some(SessionId(1))));
    assert!(err.contains("warning"), "{err}");
    // A new session attached from a pane: the warning as well.
    let f = in_web();
    let (r, err) = check(&["new", "-s", "x"], &f, Some(&here), None);
    assert_eq!(r, Ok(None));
    assert!(err.contains("warning"), "{err}");
    // Outside every pane: silent.
    let f = Fake::with(sessions());
    f.reply(ControlMsg::Nowhere);
    let (r, err) = check(&["attach", "-t", "web"], &f, Some(&here), None);
    assert_eq!(r, Ok(Some(SessionId(3))));
    assert!(err.is_empty(), "{err}");
    assert_eq!(f.sent(), [ControlMsg::WhereAmI]);
    // A daemon that cannot be asked, one that refuses and one that answers
    // something else: unknown, so the attach goes on as it did before.
    let f = Fake::with(sessions());
    f.fail_control(|| ClientError::Unsupported("the daemon did not negotiate this feature"));
    let (r, err) = check(&["attach", "-t", "web"], &f, Some(&here), None);
    assert_eq!(r, Ok(Some(SessionId(3))));
    assert!(err.is_empty(), "{err}");
    for answer in [
        ControlMsg::Error {
            code: ErrorCode::Failed,
            message: "no".into(),
            about: ErrorAbout::Request,
        },
        ControlMsg::Done,
    ] {
        let f = Fake::with(sessions());
        f.reply(answer);
        let (r, err) = check(&["attach", "-t", "web"], &f, Some(&here), None);
        assert_eq!(r, Ok(Some(SessionId(3))));
        assert!(err.is_empty(), "{err}");
    }
    // Not asked: with --nested, of a daemon that is not the local one, and
    // when the variable is set (the variable wins).
    let f = in_web();
    let (r, _) = check(&["attach", "-t", "web", "--nested"], &f, Some(&here), None);
    assert_eq!(r, Ok(Some(SessionId(3))));
    assert!(f.sent().is_empty());
    let f = in_web();
    let (r, err) = check(&["attach", "-t", "web"], &f, None, None);
    assert_eq!(r, Ok(Some(SessionId(3))));
    assert!(err.is_empty() && f.sent().is_empty());
    let f = in_web();
    let (r, _) = check(&["attach", "-t", "work"], &f, Some(&here), Some(variable));
    assert_eq!(r, Ok(Some(SessionId(1))));
    assert!(f.sent().is_empty());
}

/// `detach` without `-s` and without the variable: the session the local
/// daemon places this process in.
#[test]
fn detach_without_the_variable_asks_the_local_daemon() {
    let f = Fake::default();
    f.reply(ControlMsg::Here {
        session: SessionId(7),
        pane: PaneId(2),
    });
    let r = run(&["detach"], &f);
    assert_eq!(r.code, 0, "{}", r.err);
    // The local daemon, never started for the question.
    assert_eq!(f.connects(), [(None, None, false)]);
    assert_eq!(
        f.sent(),
        [
            ControlMsg::WhereAmI,
            ControlMsg::DetachClients {
                target: SessionTarget::Id(SessionId(7)),
                all_but_me: false
            }
        ]
    );
    // No daemon, or one that cannot be asked: the usage error as before.
    let f = Fake::default();
    f.fail_connect(|| ClientError::Transport(TransportError::NotRunning));
    let r = run(&["detach"], &f);
    assert_eq!(r.code, exit_code::USAGE);
    assert!(r.err.contains("inside a session pane"), "{}", r.err);
    let f = Fake::default();
    f.fail_control(|| ClientError::Unsupported("the daemon did not negotiate this feature"));
    assert_eq!(run(&["detach"], &f).code, exit_code::USAGE);
    assert_eq!(f.sent(), [ControlMsg::WhereAmI]);
}

/// `<command> --help` or `-h`: the Phase 6 commands' own usage, the
/// session commands' lines of the launcher's usage; not a help request
/// without the option, after `--`, or among a hook's words.
#[test]
fn every_command_answers_help() {
    let w = |a: &[&str]| -> Vec<OsString> { a.iter().map(OsString::from).collect() };
    let b = crabitty_brand::BINARY_NAME;
    for (args, want) in [
        (
            &["devices", "--help"][..],
            format!("{b} devices role DEVICE"),
        ),
        (
            &["devices", "role", "phone", "-h"],
            format!("{b} devices role DEVICE"),
        ),
        (&["pair", "-h"], format!("{b} pair accept")),
        (
            &["remote", "add", "--help"],
            format!("{b} remote add ALIAS"),
        ),
        (&["service", "--help"], format!("{b} service set")),
        (&["sync", "join", "-h"], format!("{b} sync status")),
        (&["access", "--help"], format!("{b} access allow USER")),
        (
            &["access", "deny", "dana", "-h"],
            format!("{b} access deny USER"),
        ),
        (
            &["notify", "push", "--help"],
            format!("{b} notify push -H HOST"),
        ),
        (&["relay", "--help"], format!("{b} relay enroll URL")),
        (&["ls", "--help"], format!("usage: {b} ls")),
        (&["sessiond", "-h"], format!("usage: {b} sessiond")),
    ] {
        let u = super::help(&w(args)).unwrap_or_else(|| panic!("{args:?}: no usage"));
        assert!(u.contains(&want), "{args:?}: {u}");
        assert!(u.ends_with('\n'));
    }
    for args in [
        &["devices"][..],
        &["devices", "ls"],
        &["access"],
        &["access", "ls"],
        &["pair", "--role", "ro"],
        &["new", "-d", "--", "prog", "--help"],
        &["hook", "agents", "-h"],
        &["notify", "test", "x"],
    ] {
        assert_eq!(super::help(&w(args)), None, "{args:?}");
    }
}

#[test]
fn a_session_is_shown_in_a_window_only_from_inside_one() {
    use super::gui::{not_inside, open_as_window};
    // No instance, or one that does not find the asker in a window:
    // refused before anything is asked for.
    let f = Fake::default();
    assert_eq!(open_as_window(&f, "work", false, false), Err(not_inside()));
    f.gui(&["a"]);
    assert_eq!(open_as_window(&f, "work", false, false), Err(not_inside()));
    assert!(f.0.lock().unwrap().opened.is_empty());

    // Inside a window: the session by its name, on this machine, with the
    // client's role and view, never a new session.
    f.0.lock().unwrap().inside = true;
    assert_eq!(open_as_window(&f, "work", true, true), Ok(()));
    assert_eq!(open_as_window(&f, "work", false, false), Ok(()));
    {
        let s = f.0.lock().unwrap();
        assert_eq!(s.inside_asked, 4, "asked again at every request");
        assert_eq!(s.opened.len(), 2);
        let first = &s.opened[0];
        assert_eq!(first.session.as_deref(), Some("work"));
        assert!(first.read_only && first.independent);
        assert!(first.host.is_none() && !first.new && !first.tmux);
        assert!(first.command.is_empty() && first.activation_token.is_none());
        assert!(!s.opened[1].read_only && !s.opened[1].independent);
    }

    // A session whose name has not arrived is not asked for at all.
    assert!(open_as_window(&f, "", false, false).is_err());
    assert_eq!(f.0.lock().unwrap().opened.len(), 2);

    // The seam's own answers without an instance.
    assert!(!super::gui::NoGui.inside());
    assert!(
        super::gui::NoGui
            .open_session(&OpenSessionRequest::default())
            .is_err()
    );
}

#[test]
fn sessiond_start_says_how_the_service_was_found_or_started() {
    use super::control_tests::valid;
    for (how, word) in [
        (Started::AlreadyRunning, "already-running"),
        (Started::Unit, "unit"),
        (Started::TransientUnit, "transient-unit"),
        (Started::Agent, "agent"),
        (Started::TransientAgent, "transient-agent"),
        (Started::Detached, "detached"),
    ] {
        let f = Fake::default();
        f.0.lock().unwrap().started = Some(how);
        let r = run(&["sessiond", "--start", "--json"], &f);
        assert_eq!(r.code, exit_code::SUCCESS, "{}", r.err);
        // One line, `v` first, as the contract with programs says.
        assert_eq!(r.out, format!("{{\"v\":1,\"started\":\"{word}\"}}\n"));
        assert_eq!(valid(super::start::SCHEMA, &r.out)["started"], word);
        assert!(r.err.is_empty(), "{}", r.err);
        // The start itself, and no other connection.
        assert_eq!(f.0.lock().unwrap().starts, 1);
        assert!(f.connects().is_empty());

        let r = run(&["sessiond", "--start"], &f);
        assert_eq!(r.code, exit_code::SUCCESS);
        assert_eq!(r.out.trim_end(), super::start::sentence(how));
    }
    // Failures keep their exit statuses: a service that did not come up
    // is 4, with the error object on standard output under --json and a
    // sentence on standard error without it.
    let f = Fake::default();
    f.fail_connect(|| ClientError::Transport(TransportError::NotRunning));
    let r = run(&["sessiond", "--start", "--json"], &f);
    assert_eq!(r.code, exit_code::NOT_RUNNING);
    assert_eq!(
        valid(super::control::ERROR_SCHEMA, &r.out)["error"]["name"],
        "not_running"
    );
    let r = run(&["sessiond", "--start"], &f);
    assert_eq!(r.code, exit_code::NOT_RUNNING);
    assert!(r.out.is_empty());
    assert!(r.err.contains("not running"), "{}", r.err);
    // A service older than this command: 5.
    let f = Fake::default();
    f.fail_connect(|| ClientError::Refused {
        reason: crabitty_session_proto::msg::RefuseReason::Version,
        message: "too old".into(),
    });
    assert_eq!(run(&["sessiond", "--start"], &f).code, exit_code::VERSION);
}
