//! The open windows that are not sessions yet, end to end: the real
//! session executable (`ls`, `promote`, `attach -t`) against the real
//! daemon and against a window instance this test stands in for.
//!
//! The stand-in serves the instance's real local socket (the server of
//! the IPC crate, at the endpoint the private root's environment names)
//! and decides as a shell does, with the core's own functions: which
//! window a request means, and whether the request comes from inside it
//! (the peer's process id as the socket reports it, and its parents as
//! the system tells them). It has no real windows: a hand-over makes the
//! session in the daemon with `new -d`, which is all the commands can
//! see of one.
//!
//! Linux and macOS: the stand-in pane is a `/bin/sh`, and the parents of a
//! process are read from `/proc` on Linux and from the process table on
//! macOS (Windows finds a pane's programs by its job, which a stand-in
//! without real panes has not got). Every process gets the private root's
//! environment (home, the five XDG directories, the daemon's socket) and
//! nothing else; the instance's socket lies in the root's runtime
//! directory.
#![cfg(any(target_os = "linux", target_os = "macos"))]

#[macro_use]
mod support;

use std::ffi::OsString;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crabitty_core::instance::reach::{self, WindowFacts};
use crabitty_core::layout::WindowId;
use crabitty_ipc::{
    IpcError, Listener, PromoteWindow, Replier, Response, ServeOptions, WindowsRequest,
};

use support::Root;

/// Exit statuses (spec 8.4).
const OK: i32 = 0;
const FAILURE: i32 = 1;
const NO_SESSION: i32 = 3;
const NOT_RUNNING: i32 = 4;

const MARK: &str = "open window, not a session yet";

/// What the stand-in does with a hand-over it accepted.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Outcome {
    /// The session is made and its name answered.
    Session,
    /// The hand-over fails before its end; the window stays as it was.
    Fails(String),
    /// The outcome stays unknown: the request is kept unanswered.
    Unknown,
}

struct State {
    windows: Vec<WindowFacts>,
    outcome: Outcome,
    asks: Vec<PromoteWindow>,
    kept: Vec<Replier>,
}

/// The stand-in window instance of one root.
struct Desk {
    state: Arc<Mutex<State>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

/// A process that is no parent of any command of the test: what a pane
/// of a window the commands do not run in has.
struct Stranger(Child);

impl Stranger {
    fn new() -> Self {
        Self(
            Command::new("/bin/sh")
                .args(["-c", "exec sleep 600"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("a child process"),
        )
    }

    fn pid(&self) -> u32 {
        self.0.id()
    }
}

impl Drop for Stranger {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn window(id: u64, name: &str, pids: &[u32]) -> WindowFacts {
    WindowFacts {
        id: WindowId(id),
        name: name.to_owned(),
        session: false,
        tabs: 1,
        panes: 2,
        title: format!("title of {name}"),
        pids: pids.to_vec(),
    }
}

/// Binds the instance's socket, trying again for a moment while its lock
/// is held. A stand-in that was just closed can leave the lock held for
/// an instant: a process another test of this binary is starting carries
/// a copy of the lock's descriptor from its fork until its exec closes
/// it.
fn bind_soon(endpoint: &std::path::Path) -> Listener {
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        match Listener::bind_at(endpoint) {
            Ok(listener) => return listener,
            Err(IpcError::InstanceRunning) if Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => panic!("bind the instance's socket: {e:?}"),
        }
    }
}

impl Desk {
    /// Serves the instance's socket of `root` with `windows`. `reply_in`
    /// is how long the server waits for a hand-over's outcome.
    fn start(root: &Root, windows: Vec<WindowFacts>, reply_in: Option<Duration>) -> Self {
        let run = root.dir.join("run");
        let endpoint = crabitty_ipc::endpoint_from(&|k| {
            (k == "XDG_RUNTIME_DIR").then(|| OsString::from(&run))
        })
        .expect("the instance's endpoint");
        let (wake_tx, wake) = channel::<()>();
        let wake_tx = Mutex::new(wake_tx);
        let server = bind_soon(&endpoint)
            .serve_with(
                env!("CARGO_PKG_VERSION"),
                ServeOptions {
                    sessions: false,
                    windows: true,
                    promote_reply: reply_in,
                    ..ServeOptions::default()
                },
                move || {
                    let _ = wake_tx.lock().expect("wake").send(());
                },
            )
            .expect("serve the instance's socket");
        let state = Arc::new(Mutex::new(State {
            windows,
            outcome: Outcome::Session,
            asks: Vec::new(),
            kept: Vec::new(),
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let (bin, env, home) = (root.bin.clone(), root.env(), root.dir.join("home"));
        let (st, halt) = (Arc::clone(&state), Arc::clone(&stop));
        let thread = std::thread::spawn(move || {
            while !halt.load(Ordering::Relaxed) {
                match wake.recv_timeout(Duration::from_millis(20)) {
                    Ok(()) | Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                while let Some(inc) = server.try_next_windows() {
                    let mut s = st.lock().expect("state");
                    let ask = match &inc.request {
                        WindowsRequest::List => {
                            inc.reply(reach::listing(&s.windows));
                            continue;
                        }
                        WindowsRequest::Inside => {
                            let peer = inc.peer_pid;
                            inc.reply(reach::inside(&s.windows, peer, &reach::parent_of));
                            continue;
                        }
                        WindowsRequest::Promote(ask) => ask.clone(),
                    };
                    s.asks.push(ask.clone());
                    let picked = reach::pick(
                        &s.windows,
                        ask.window.as_deref(),
                        ask.nested,
                        inc.peer_pid,
                        &reach::parent_of,
                    );
                    let id = match picked {
                        Ok(id) => id,
                        Err(why) => {
                            inc.reply(Response::Failed(why));
                            continue;
                        }
                    };
                    match s.outcome.clone() {
                        Outcome::Fails(why) => inc.reply(Response::Failed(why)),
                        Outcome::Unknown => s.kept.push(inc.replier()),
                        Outcome::Session => {
                            let w = s
                                .windows
                                .iter_mut()
                                .find(|w| w.id == id)
                                .expect("the picked window");
                            let name = ask.name.clone().unwrap_or_else(|| w.name.clone());
                            let made = Command::new(&bin)
                                .env_clear()
                                .envs(env.iter().cloned())
                                .args(["ctl", "new", "-d", "-s", &name])
                                .current_dir(&home)
                                .stdin(Stdio::null())
                                .output()
                                .expect("new -d");
                            if made.status.success() {
                                // The window is that session's from now on.
                                w.session = true;
                                w.name.clone_from(&name);
                                inc.reply(Response::Promoted(name));
                            } else {
                                inc.reply(Response::Failed(
                                    String::from_utf8_lossy(&made.stderr).trim().to_owned(),
                                ));
                            }
                        }
                    }
                }
            }
            server.shutdown();
        });
        Self {
            state,
            stop,
            thread: Some(thread),
        }
    }

    fn outcome(&self, o: Outcome) {
        self.state.lock().expect("state").outcome = o;
    }

    /// The hand-overs asked so far, oldest first; the list is emptied.
    fn asks(&self) -> Vec<PromoteWindow> {
        std::mem::take(&mut self.state.lock().expect("state").asks)
    }

    /// The names of the windows that are not sessions.
    fn plain(&self) -> Vec<String> {
        let s = self.state.lock().expect("state");
        s.windows
            .iter()
            .filter(|w| !w.session)
            .map(|w| w.name.clone())
            .collect()
    }

    /// Stops serving and removes the socket.
    fn close(mut self) {
        self.halt();
    }

    fn halt(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        self.halt();
    }
}

/// The names in the windows list of `ls --json`, validated.
fn json_windows(root: &Root) -> Vec<serde_json::Value> {
    let out = root.ctl(&["ls", "--json"]);
    assert_eq!(out.code, OK, "{out}");
    let v = support::validate_ls_json(&out.stdout);
    v["windows"].as_array().cloned().expect("a windows list")
}

fn names(list: &[serde_json::Value]) -> Vec<String> {
    list.iter()
        .map(|w| w["name"].as_str().expect("a name").to_owned())
        .collect()
}

/// The rows of `ls` after the header: (name, the rest).
fn table(root: &Root) -> Vec<(String, String)> {
    let out = root.ctl(&["ls"]);
    assert_eq!(out.code, OK, "{out}");
    out.stdout
        .lines()
        .skip(1)
        .map(|l| {
            let (name, rest) = l.split_once(' ').unwrap_or((l, ""));
            (name.to_owned(), rest.trim().to_owned())
        })
        .collect()
}

#[test]
fn ls_lists_the_open_windows_with_and_without_an_instance() {
    let mut root = Root::new("");
    root.start_daemon();
    let far = Stranger::new();

    // No instance: the list is the sessions', and the JSON has an empty
    // list of windows.
    let out = root.ctl(&["ls"]);
    assert_eq!(
        (out.code, out.stdout.as_str()),
        (OK, "no sessions\n"),
        "{out}"
    );
    assert!(json_windows(&root).is_empty());

    // An instance without a window: the same.
    let desk = Desk::start(&root, Vec::new(), None);
    assert_eq!(root.ctl(&["ls"]).stdout, "no sessions\n");
    assert!(json_windows(&root).is_empty());
    desk.close();

    // One window.
    let desk = Desk::start(&root, vec![window(1, "desk-1", &[far.pid()])], None);
    let rows = table(&root);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].0, "desk-1");
    assert!(rows[0].1.ends_with(MARK), "{rows:?}");
    let w = json_windows(&root);
    assert_eq!(names(&w), ["desk-1"]);
    assert_eq!(w[0]["kind"], "window");
    assert_eq!(
        (w[0]["tabs"].as_u64(), w[0]["panes"].as_u64()),
        (Some(1), Some(2))
    );
    assert_eq!(w[0]["title"], "title of desk-1");
    desk.close();

    // Several windows and a session: the session first and unmarked, the
    // windows after it by name. A window that is a session's is not
    // listed as a window.
    let out = root.ctl(&["new", "-d", "-s", "work"]);
    assert_eq!(out.code, OK, "{out}");
    let mut held = window(4, "held", &[far.pid()]);
    held.session = true;
    let desk = Desk::start(
        &root,
        vec![
            window(2, "logs-2", &[far.pid()]),
            window(1, "desk-1", &[far.pid()]),
            held,
        ],
        None,
    );
    let rows = table(&root);
    let listed: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
    assert_eq!(listed, ["work", "desk-1", "logs-2"]);
    assert!(!rows[0].1.contains(MARK), "{rows:?}");
    assert!(
        rows[1].1.ends_with(MARK) && rows[2].1.ends_with(MARK),
        "{rows:?}"
    );
    assert_eq!(names(&json_windows(&root)), ["desk-1", "logs-2"]);
    let sessions = root.sessions(&[]);
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["name"], "work");
    assert_eq!(sessions[0]["kind"], "session");
    // Another host's list has none of this desktop's windows.
    let out = root.ctl(&["ls", "-H", "testhost", "--json"]);
    assert_eq!(out.code, OK, "{out}");
    let v = support::validate_ls_json(&out.stdout);
    assert_eq!(v["windows"].as_array().map(Vec::len), Some(0), "{out}");

    // Without the daemon the windows are listed and the status says that
    // it is not running.
    root.term_daemon();
    let out = root.ctl(&["ls"]);
    assert_eq!(out.code, NOT_RUNNING, "{out}");
    assert!(
        out.stdout.contains("desk-1") && out.stdout.contains(MARK),
        "{out}"
    );
    let out = root.ctl(&["ls", "--json"]);
    assert_eq!(out.code, NOT_RUNNING, "{out}");
    let v = support::validate_ls_json(&out.stdout);
    assert_eq!(
        names(v["windows"].as_array().expect("windows")),
        ["desk-1", "logs-2"]
    );
    desk.close();
    // And without either: no list, the same status.
    let out = root.ctl(&["ls"]);
    assert_eq!((out.code, out.stdout.as_str()), (NOT_RUNNING, ""), "{out}");
}

#[test]
fn promote_hands_the_named_window_over() {
    let mut root = Root::new("");
    root.start_daemon();
    let far = Stranger::new();

    // No instance: nothing to hand over.
    let out = root.ctl(&["promote", "-t", "desk-1"]);
    assert_eq!(out.code, FAILURE, "{out}");
    assert!(out.stderr.contains("window was found"), "{out}");
    assert_eq!(out.stdout, "");

    let desk = Desk::start(
        &root,
        vec![
            window(1, "desk-1", &[far.pid()]),
            window(2, "logs-2", &[far.pid()]),
            window(3, "logs-3", &[far.pid()]),
        ],
        None,
    );

    // Under another name, and the window closes: the session's name is
    // the answer.
    let out = root.ctl(&["promote", "-t", "desk-1", "--name", "work", "--close"]);
    assert_eq!((out.code, out.stdout.as_str()), (OK, "work\n"), "{out}");
    assert_eq!(
        desk.asks(),
        [PromoteWindow {
            window: Some("desk-1".into()),
            keep_open: false,
            name: Some("work".into()),
            nested: true,
        }]
    );
    assert!(root.session("work").is_some());
    assert_eq!(names(&json_windows(&root)), ["logs-2", "logs-3"]);

    // That window is a session now, and its old name is no window's.
    let out = root.ctl(&["promote", "-t", "work"]);
    assert_eq!(out.code, FAILURE, "{out}");
    assert!(out.stderr.contains("work is already a session"), "{out}");
    let out = root.ctl(&["promote", "-t", "desk-1"]);
    assert_eq!(out.code, FAILURE, "{out}");
    assert!(
        out.stderr.contains("no open window is named desk-1"),
        "{out}"
    );
    desk.asks();

    // A prefix of several windows hands none over; of one, that one, and
    // the window stays open unless asked.
    let out = root.ctl(&["promote", "-t", "logs"]);
    assert_eq!(out.code, FAILURE, "{out}");
    assert!(out.stderr.contains("candidates: logs-2, logs-3"), "{out}");
    assert!(desk.asks().is_empty());
    let out = root.ctl(&["promote", "-t", "logs-2"]);
    assert_eq!((out.code, out.stdout.as_str()), (OK, "logs-2\n"), "{out}");
    let out = root.ctl(&["promote", "-t", "lo"]);
    assert_eq!((out.code, out.stdout.as_str()), (OK, "logs-3\n"), "{out}");
    let asks = desk.asks();
    assert_eq!(asks.len(), 2, "{asks:?}");
    assert!(
        asks.iter().all(|a| a.keep_open && a.name.is_none()),
        "{asks:?}"
    );
    assert_eq!(asks[1].window.as_deref(), Some("logs-3"));
    assert!(desk.plain().is_empty());
    let all = root.sessions(&[]);
    assert_eq!(names(&all), ["logs-2", "logs-3", "work"]);
}

#[test]
fn promote_that_fails_or_stays_unknown_says_so_and_changes_nothing() {
    let mut root = Root::new("");
    root.start_daemon();
    let far = Stranger::new();
    let desk = Desk::start(
        &root,
        vec![window(1, "desk-1", &[far.pid()])],
        Some(Duration::from_millis(400)),
    );

    // A failure before the end: the reason, and the window as it was.
    desk.outcome(Outcome::Fails(
        "the session service refused the window".into(),
    ));
    let out = root.ctl(&["promote", "-t", "desk-1", "--name", "work"]);
    assert_eq!(out.code, FAILURE, "{out}");
    assert_eq!(out.stdout, "");
    assert!(
        out.stderr
            .contains("the session service refused the window"),
        "{out}"
    );
    assert_eq!(names(&json_windows(&root)), ["desk-1"]);
    assert!(root.sessions(&[]).is_empty());

    // An outcome that stays unknown: a plain reason after the wait, not
    // a hang and not a success.
    desk.outcome(Outcome::Unknown);
    let out = root.ctl(&["promote", "-t", "desk-1"]);
    assert_eq!(out.code, FAILURE, "{out}");
    assert_eq!(out.stdout, "");
    assert!(out.stderr.contains("is not known yet"), "{out}");
    assert_eq!(names(&json_windows(&root)), ["desk-1"]);

    // The same window is handed over once the instance can.
    desk.outcome(Outcome::Session);
    let out = root.ctl(&["promote", "-t", "desk-1"]);
    assert_eq!((out.code, out.stdout.as_str()), (OK, "desk-1\n"), "{out}");
}

/// Without `-t` the instance finds the window from the asking process:
/// the commands of this test are children of the test process, which
/// stands for a pane's shell here.
#[test]
fn promote_without_a_name_means_the_window_the_command_runs_in() {
    let mut root = Root::new("");
    root.start_daemon();
    let far = Stranger::new();
    let me = std::process::id();

    // The command runs in no window of the instance.
    let desk = Desk::start(&root, vec![window(1, "far-1", &[far.pid()])], None);
    let out = root.ctl(&["promote"]);
    assert_eq!(out.code, FAILURE, "{out}");
    assert!(
        out.stderr.contains("does not run inside an open window"),
        "{out}"
    );
    assert_eq!(desk.plain(), ["far-1"]);
    desk.close();

    let desk = Desk::start(
        &root,
        vec![
            window(1, "far-1", &[far.pid()]),
            window(2, "home-2", &[far.pid(), me]),
        ],
        None,
    );
    let out = root.ctl(&["promote", "--name", "mine"]);
    assert_eq!((out.code, out.stdout.as_str()), (OK, "mine\n"), "{out}");
    assert_eq!(
        desk.asks(),
        [PromoteWindow {
            window: None,
            keep_open: true,
            name: Some("mine".into()),
            nested: true,
        }]
    );
    assert_eq!(desk.plain(), ["far-1"]);
    // The window the command runs in is a session now.
    let out = root.ctl(&["promote"]);
    assert_eq!(out.code, FAILURE, "{out}");
    assert!(out.stderr.contains("mine is already a session"), "{out}");
}

#[test]
fn attach_on_an_open_window_hands_it_over_and_attaches() {
    needs_tools!();
    let mut root = Root::new("");
    root.start_daemon();
    let far = Stranger::new();
    let me = std::process::id();
    let desk = Desk::start(
        &root,
        vec![window(1, "far-1", &[far.pid()]), window(2, "home-2", &[me])],
        None,
    );

    // A window the client does not run in: handed over, kept open, and
    // the session attached.
    let a = root.client(&["attach", "-t", "far-1"], 80, 24);
    a.attached("far-1");
    assert_eq!(
        desk.asks(),
        [PromoteWindow {
            window: Some("far-1".into()),
            keep_open: true,
            name: None,
            nested: false,
        }]
    );
    a.shows("$");
    a.type_line("echo in-$((6*7))");
    a.shows("in-42");
    a.prefix('d');
    assert_eq!(a.restored(), OK);
    // A second attach is an ordinary one: the session exists.
    let a = root.client(&["attach", "-t", "far-1"], 80, 24);
    a.attached("far-1");
    a.prefix('d');
    assert_eq!(a.restored(), OK);
    assert!(desk.asks().is_empty());

    // The window the client runs in (the client is a grandchild of the
    // process that stands for the pane's shell): refused as recursion,
    // and the window stays as it was.
    let a = root.client(&["attach", "-t", "home-2"], 200, 24);
    assert_eq!(a.restored(), FAILURE);
    a.shows("(recursion)");
    a.shows("--nested");
    assert_eq!(desk.plain(), ["home-2"]);
    assert!(root.session("home-2").is_none());
    assert_eq!(desk.asks().len(), 1);

    // With `--nested` it is done anyway.
    let a = root.client(&["attach", "-t", "home-2", "--nested"], 80, 24);
    a.attached("home-2");
    let asks = desk.asks();
    assert_eq!(asks.len(), 1, "{asks:?}");
    assert!(asks[0].nested && asks[0].keep_open, "{asks:?}");
    a.prefix('d');
    assert_eq!(a.restored(), OK);

    // A name that is neither a session's nor a window's: as before.
    let a = root.client(&["attach", "-t", "nosuch"], 80, 24);
    assert_eq!(a.restored(), NO_SESSION);
    assert!(desk.asks().is_empty());
}
