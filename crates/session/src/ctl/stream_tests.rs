//! `stream`: its targets, its lines and its exit statuses against a
//! scripted port, then end to end against a daemon with scripted panes on
//! its private socket: frames as the screen changes and none while it does
//! not, a reader that stops reading, the end of a pane by its cause, two
//! sessions in one stream, and the limit.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use crabitty_core::launch::{SessionCommand, StreamArgs, exit_code, parse_session_command};
use crabitty_session_client::ClientError;
use crabitty_session_proto::automation::{ScreenEnd, ScreenPart, StyledRow, WatchTarget};
use crabitty_session_proto::features;
use crabitty_session_proto::ids::{Instance, PaneId, SessionId, TabId};
use crabitty_session_proto::intent::SizePolicy;
use crabitty_session_proto::layout::ExitDoc;
use crabitty_session_proto::msg::{ByeReason, ControlMsg, ErrorAbout, ErrorCode, SessionInfo};
use crabitty_session_proto::overview::{TreePane, TreeSession, TreeTab};

use super::super::control_tests::{daemon, detached, valid};
use super::super::port::{Connector, Live, Port};
use super::super::run::Console;
use super::{SCHEMA, go};

// ------------------------------------------------------------ scripted

fn args(words: &[&str]) -> StreamArgs {
    let mut all = vec![OsString::from("stream")];
    all.extend(words.iter().map(OsString::from));
    match parse_session_command(&all) {
        Some(Ok(SessionCommand::Stream(a))) => a,
        other => panic!("{words:?}: {other:?}"),
    }
}

fn info(id: u64, name: &str) -> SessionInfo {
    SessionInfo {
        id: SessionId(id),
        name: name.into(),
        tabs: 2,
        panes: 3,
        cols: 80,
        rows: 24,
        policy: SizePolicy::Smallest,
        clients: 0,
        created_ms: id,
        last_attached_ms: None,
        dormant: false,
        tmux: false,
        last_active_ms: None,
        running: false,
    }
}

fn pane(id: u64, focused: bool) -> TreePane {
    TreePane {
        pane: PaneId(id),
        title: String::new(),
        cwd: None,
        program: String::new(),
        cols: 80,
        rows: 24,
        focused,
        running: None,
        exited: false,
        command_since_ms: None,
    }
}

/// `work` (id 1): tab 1 (active) with panes 10 and 11 (focused), tab 2
/// with pane 12, and the parked pane 13. `web` (id 2): pane 20.
fn tree() -> Vec<TreeSession> {
    vec![
        TreeSession {
            info: info(1, "work"),
            tabs: vec![
                TreeTab {
                    tab: TabId(5),
                    name: None,
                    active: true,
                    panes: vec![pane(10, false), pane(11, true)],
                },
                TreeTab {
                    tab: TabId(6),
                    name: None,
                    active: false,
                    panes: vec![pane(12, true)],
                },
            ],
            parked: vec![pane(13, false)],
        },
        TreeSession {
            info: info(2, "web"),
            tabs: vec![TreeTab {
                tab: TabId(7),
                name: None,
                active: true,
                panes: vec![pane(20, true)],
            }],
            parked: Vec::new(),
        },
    ]
}

#[derive(Default)]
struct Script {
    features: u64,
    incoming: VecDeque<ControlMsg>,
    sent: Vec<ControlMsg>,
    connects: usize,
}

#[derive(Clone)]
struct Fake(Arc<Mutex<Script>>);

impl Fake {
    fn new(incoming: Vec<ControlMsg>) -> Self {
        Self(Arc::new(Mutex::new(Script {
            features: features::OFFERED,
            incoming: incoming.into(),
            ..Script::default()
        })))
    }

    fn sent(&self) -> Vec<ControlMsg> {
        self.0.lock().unwrap().sent.clone()
    }
}

struct FakePort(Arc<Mutex<Script>>);

impl Port for FakePort {
    fn list(&mut self, _: bool) -> Result<Vec<SessionInfo>, ClientError> {
        Ok(tree().into_iter().map(|s| s.info).collect())
    }
    fn control(&mut self, c: ControlMsg) -> Result<ControlMsg, ClientError> {
        self.0.lock().unwrap().sent.push(c.clone());
        Ok(match c {
            ControlMsg::TreeRequest { .. } => ControlMsg::SessionTree {
                sessions: tree(),
                truncated: false,
            },
            _ => ControlMsg::Done,
        })
    }
    fn next_event(&mut self) -> Result<Option<String>, ClientError> {
        Ok(None)
    }
    fn features(&self) -> u64 {
        self.0.lock().unwrap().features
    }
    fn send(&mut self, c: ControlMsg) -> Result<(), ClientError> {
        self.0.lock().unwrap().sent.push(c);
        Ok(())
    }
    fn next(&mut self, _: std::time::Instant) -> Result<Option<ControlMsg>, ClientError> {
        match self.0.lock().unwrap().incoming.pop_front() {
            Some(m) => Ok(Some(m)),
            // A script that ran out: the service went away.
            None => Err(ClientError::Transport(
                crabitty_session_transport::TransportError::Io(std::io::Error::other("closed")),
            )),
        }
    }
}

impl Connector for Fake {
    fn connect(
        &self,
        _: Option<&str>,
        _: Option<&Path>,
        autostart: bool,
    ) -> Result<Box<dyn Port>, ClientError> {
        assert!(!autostart, "stream never starts the service");
        self.0.lock().unwrap().connects += 1;
        Ok(Box::new(FakePort(Arc::clone(&self.0))))
    }
    fn local_endpoint(&self) -> Option<PathBuf> {
        None
    }
}

struct Ran {
    code: u8,
    lines: Vec<serde_json::Value>,
}

fn run_with(c: &dyn Connector, words: &[&str]) -> Ran {
    let a = args(words);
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
    let stop = AtomicBool::new(false);
    let code = go(&a, c, &mut con, &stop);
    let text = String::from_utf8(out).unwrap();
    let lines = text.lines().map(|l| valid(schema_of(l), l)).collect();
    Ran { code, lines }
}

/// The schema a line follows: the error object's or the stream's.
fn schema_of(line: &str) -> &'static str {
    if line.contains("\"error\":") {
        super::super::control::ERROR_SCHEMA
    } else {
        SCHEMA
    }
}

fn row(t: &str) -> StyledRow {
    StyledRow {
        text: t.into(),
        wrapped: false,
        ansi: Some(format!("\x1b[0;32m{t}\x1b[m")),
    }
}

fn part(t: &str, history: &[&str]) -> ScreenPart {
    ScreenPart {
        rows: vec![row(t), row("")],
        history: history.iter().map(|h| row(h)).collect(),
        cursor: (1, 0),
        size: (80, 2),
        alt_screen: false,
        modes: Default::default(),
    }
}

fn frame(session: u64, pane: u64, seq: u64, p: ScreenPart) -> ControlMsg {
    ControlMsg::ScreenFrame {
        watch: 1,
        session: SessionId(session),
        pane: PaneId(pane),
        instance: Instance(1),
        seq,
        changed: None,
        part: p,
    }
}

fn gone(session: u64, pane: u64, reason: ScreenEnd) -> ControlMsg {
    ControlMsg::ScreenGone {
        watch: 1,
        session: SessionId(session),
        pane: PaneId(pane),
        reason,
    }
}

#[test]
fn targets_resolve_in_one_tree_and_a_missing_one_watches_nothing() {
    let f = Fake::new(vec![
        gone(1, 11, ScreenEnd::Closed),
        gone(1, 12, ScreenEnd::Closed),
        gone(1, 13, ScreenEnd::Closed),
        gone(1, 10, ScreenEnd::Closed),
        gone(2, 20, ScreenEnd::Closed),
    ]);
    let r = run_with(
        &f,
        &[
            "--json",
            "-t",
            "work",
            "-t",
            "work:2",
            "-t",
            "work:%13",
            "-t",
            "=work:1.1",
            "-t",
            "$2",
            "-t",
            "wor:1.%11",
        ],
    );
    assert_eq!(r.code, exit_code::SUCCESS);
    let sent = f.sent();
    assert!(matches!(
        sent[0],
        ControlMsg::TreeRequest { dormant: false }
    ));
    let ControlMsg::ScreenWatch {
        watch,
        panes,
        styled,
        history,
        interval_ms,
    } = &sent[1]
    else {
        panic!("{sent:?}");
    };
    assert_eq!((*watch, *styled, *history, *interval_ms), (1, false, 0, 0));
    let want: Vec<WatchTarget> = [(1, 11), (1, 12), (1, 13), (1, 10), (2, 20)]
        .into_iter()
        .map(|(s, p)| WatchTarget {
            session: SessionId(s),
            pane: PaneId(p),
        })
        .collect();
    // The same pane named twice is watched once.
    assert_eq!(panes, &want);
    assert_eq!(r.lines.len(), 5);
    assert!(
        r.lines
            .iter()
            .all(|l| l["kind"] == "gone" && l["reason"] == "closed")
    );

    for bad in ["nope", "work:3", "work:1.3", "work:%99", "web:@6"] {
        let f = Fake::new(Vec::new());
        let r = run_with(&f, &["--json", "-t", "web", "-t", bad]);
        assert_eq!(r.code, exit_code::NO_SESSION, "{bad}");
        assert_eq!(r.lines[0]["error"]["name"], "not_found", "{bad}");
        assert!(
            !f.sent()
                .iter()
                .any(|m| matches!(m, ControlMsg::ScreenWatch { .. })),
            "{bad}"
        );
    }
}

#[test]
fn an_older_service_fails_with_exit_5_before_anything_is_sent() {
    let f = Fake::new(Vec::new());
    f.0.lock().unwrap().features = features::OFFERED & !features::AUTOMATION;
    let r = run_with(&f, &["--json", "-t", "work"]);
    assert_eq!(r.code, exit_code::VERSION);
    assert_eq!(r.lines.len(), 1);
    assert_eq!(r.lines[0]["error"]["name"], "unsupported");
    assert!(f.sent().is_empty(), "{:?}", f.sent());
    // A service that has the bit and not the handling says so: also 5.
    let f = Fake::new(vec![ControlMsg::Error {
        code: ErrorCode::Unsupported,
        message: "not yet".into(),
        about: ErrorAbout::Request,
    }]);
    assert_eq!(
        run_with(&f, &["--json", "-t", "work"]).code,
        exit_code::VERSION
    );
}

#[test]
fn each_frame_is_a_line_acknowledged_after_it_was_written() {
    let f = Fake::new(vec![
        frame(1, 11, 1, part("one", &["old 1", "old 2"])),
        frame(1, 11, 2, part("two", &[])),
        gone(
            1,
            11,
            ScreenEnd::Exited {
                exit: Some(ExitDoc {
                    code: Some(2),
                    signal: None,
                }),
            },
        ),
        // A frame of a pane it never asked for is not printed.
        frame(1, 99, 1, part("other", &[])),
        gone(1, 11, ScreenEnd::SessionEnded),
    ]);
    let r = run_with(&f, &["--json", "-t", "work", "--styled", "--history", "5"]);
    assert_eq!(r.code, exit_code::SUCCESS);
    let kinds: Vec<&str> = r
        .lines
        .iter()
        .map(|l| l["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["screen", "screen", "exited", "gone"]);
    let first = &r.lines[0];
    assert_eq!(first["session"], 1);
    assert_eq!(first["pane"], 11);
    assert_eq!(first["seq"], 1);
    assert_eq!(first["rows"][0]["text"], "one");
    assert_eq!(first["rows"][0]["ansi"], "\u{1b}[0;32mone\u{1b}[m");
    assert_eq!(first["history"][1]["text"], "old 2");
    // `screen_row` once the shared form of a screen names it so; `row`
    // before.
    let cursor = &first["cursor"];
    let row = cursor.get("screen_row").or_else(|| cursor.get("row"));
    assert_eq!(row, Some(&serde_json::json!(1)));
    assert_eq!(cursor["col"], 0);
    assert_eq!(first["untrusted"], serde_json::json!(["rows", "history"]));
    // History in the first frame only.
    assert!(r.lines[1].get("history").is_none());
    assert_eq!(r.lines[2]["exit_code"], 2);
    assert!(r.lines[2]["exit_signal"].is_null());
    assert_eq!(r.lines[3]["reason"], "session_ended");
    // One acknowledgement for each printed frame, in order.
    let acks: Vec<(u64, u64)> = f
        .sent()
        .iter()
        .filter_map(|m| match m {
            ControlMsg::ScreenAck { pane, seq, .. } => Some((pane.0, *seq)),
            _ => None,
        })
        .collect();
    assert_eq!(acks, [(11, 1), (11, 2)]);
    let ControlMsg::ScreenWatch {
        styled, history, ..
    } = &f.sent()[1]
    else {
        panic!()
    };
    assert!(*styled);
    assert_eq!(*history, 5);
}

#[test]
fn a_refusal_or_the_end_of_the_service_fails_with_its_status() {
    let refused = |code: ErrorCode| {
        Fake::new(vec![ControlMsg::Error {
            code,
            message: "no".into(),
            about: ErrorAbout::Request,
        }])
    };
    let r = run_with(&refused(ErrorCode::Limit), &["--json", "-t", "work"]);
    assert_eq!(r.code, exit_code::REFUSED);
    assert_eq!(r.lines[0]["error"]["name"], "limit");
    let r = run_with(&refused(ErrorCode::Forbidden), &["--json", "-t", "work"]);
    assert_eq!(r.code, exit_code::REFUSED);
    let f = Fake::new(vec![
        frame(1, 11, 1, part("one", &[])),
        ControlMsg::Bye {
            reason: ByeReason::ServerExit,
        },
    ]);
    let r = run_with(&f, &["--json", "-t", "work"]);
    assert_eq!(r.code, exit_code::FAILURE);
    assert_eq!(r.lines[0]["kind"], "screen");
    assert_eq!(r.lines[1]["error"]["name"], "closed");
    // Gone without a word.
    let f = Fake::new(vec![frame(1, 11, 1, part("one", &[]))]);
    let r = run_with(&f, &["--json", "-t", "work"]);
    assert_ne!(r.code, exit_code::SUCCESS);
    assert!(r.lines[1].get("error").is_some());
}

// ------------------------------------------------- against a daemon

/// Standard output of a stream on a thread: each line on a channel; while
/// the gate is shut, a write waits as a full pipe makes it wait.
struct Lines {
    tx: Sender<String>,
    buf: Vec<u8>,
    gate: Arc<(Mutex<bool>, Condvar)>,
}

impl Write for Lines {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        let (open, cv) = &*self.gate;
        let mut g = open.lock().unwrap();
        while !*g {
            g = cv.wait(g).unwrap();
        }
        drop(g);
        self.buf.extend_from_slice(b);
        while let Some(i) = self.buf.iter().position(|c| *c == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=i).collect();
            let _ = self
                .tx
                .send(String::from_utf8_lossy(&line).trim_end().to_owned());
        }
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A stream running against the daemon at `socket`.
struct Streaming {
    lines: Receiver<String>,
    stop: Arc<AtomicBool>,
    gate: Arc<(Mutex<bool>, Condvar)>,
    done: Receiver<u8>,
}

impl Streaming {
    fn start(socket: &Path, words: &[&str]) -> Self {
        let a = args(words);
        let connector = Live {
            endpoint: Some(socket.to_path_buf()),
            ..Live::new(false)
        };
        let (tx, lines) = channel();
        let stop = Arc::new(AtomicBool::new(false));
        let gate = Arc::new((Mutex::new(true), Condvar::new()));
        let (s, g) = (Arc::clone(&stop), Arc::clone(&gate));
        let (end, done) = channel();
        std::thread::spawn(move || {
            let mut out = Lines {
                tx,
                buf: Vec::new(),
                gate: g,
            };
            let mut err = Vec::new();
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
            let _ = end.send(go(&a, &connector, &mut con, &s));
        });
        Self {
            lines,
            stop,
            gate,
            done,
        }
    }

    /// The next line, checked against the schema.
    fn line(&self) -> serde_json::Value {
        let l = self
            .lines
            .recv_timeout(Duration::from_secs(20))
            .expect("a line within 20 s");
        valid(schema_of(&l), &l)
    }

    /// The lines that came until none came for `quiet`.
    fn quiet(&self, quiet: Duration) -> Vec<serde_json::Value> {
        let mut out = Vec::new();
        while let Ok(l) = self.lines.recv_timeout(quiet) {
            out.push(valid(schema_of(&l), &l));
        }
        out
    }

    fn stall(&self, stalled: bool) {
        let (open, cv) = &*self.gate;
        *open.lock().unwrap() = !stalled;
        cv.notify_all();
    }

    fn code(self) -> u8 {
        self.done
            .recv_timeout(Duration::from_secs(20))
            .expect("the stream ends within 20 s")
    }

    fn stop(self) -> u8 {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        self.stall(false);
        self.code()
    }
}

impl Drop for Streaming {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        self.stall(false);
    }
}

fn texts(l: &serde_json::Value) -> String {
    l["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["text"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn frames_come_as_the_screen_changes_and_none_while_it_does_not() {
    let td = daemon("");
    let p = detached(&td, "work");
    for i in 0..30 {
        td.scripts()
            .output(p, format!("earlier {i}\r\n").as_bytes());
    }
    let s = Streaming::start(
        &td.socket,
        &["--json", "-t", "work", "--history", "3", "--interval", "50"],
    );
    let first = s.line();
    assert_eq!(
        (first["kind"].as_str(), first["seq"].as_u64()),
        (Some("screen"), Some(1))
    );
    assert_eq!(first["pane"], p.0);
    assert!(texts(&first).contains("earlier 29"));
    assert_eq!(first["history"].as_array().map(Vec::len), Some(3));
    // Nothing changes: nothing comes.
    assert!(s.quiet(Duration::from_millis(400)).is_empty());
    let mut seq = 1;
    for i in 0..3 {
        td.scripts().output(p, format!("now {i}\r\n").as_bytes());
        let l = s.line();
        assert!(l["seq"].as_u64().unwrap() > seq, "{l}");
        seq = l["seq"].as_u64().unwrap();
        assert!(texts(&l).contains(&format!("now {i}")), "{l}");
        assert!(l.get("history").is_none());
    }
    assert!(s.quiet(Duration::from_millis(400)).is_empty());
    assert_eq!(s.stop(), exit_code::SUCCESS);
}

#[test]
fn a_reader_that_stops_reading_gets_the_latest_screen_and_not_the_ones_between() {
    let td = daemon("");
    let p = detached(&td, "work");
    let s = Streaming::start(&td.socket, &["--json", "-t", "work", "--interval", "50"]);
    assert_eq!(s.line()["seq"], 1);
    // The reader stops: the stream's write of its next line waits, so it
    // acknowledges nothing.
    s.stall(true);
    for i in 0..20 {
        td.scripts().output(p, format!("step {i}\r\n").as_bytes());
        std::thread::sleep(Duration::from_millis(60));
    }
    // Twenty changes later, it reads again.
    s.stall(false);
    let got = s.quiet(Duration::from_millis(600));
    // The frames sent while it did not read (two at most, the one being
    // written included), then the newest screen.
    assert!(
        !got.is_empty() && got.len() <= 3,
        "{} lines: {got:?}",
        got.len()
    );
    assert!(texts(got.last().unwrap()).contains("step 19"), "{got:?}");
    let seqs: Vec<u64> = got.iter().map(|l| l["seq"].as_u64().unwrap()).collect();
    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "{seqs:?}");
    assert_eq!(s.stop(), exit_code::SUCCESS);
}

#[test]
fn the_end_of_each_pane_is_told_and_the_stream_ends_when_all_are_gone() {
    let td = daemon("shell.on_exit = \"hold\"\n");
    let held = detached(&td, "held");
    let closed = detached(&td, "closed");
    let s = Streaming::start(
        &td.socket,
        &["--json", "-t", "held", "-t", "closed", "--interval", "50"],
    );
    let mut first = vec![s.line(), s.line()];
    first.sort_by_key(|l| l["pane"].as_u64());
    assert_eq!(first[0]["pane"], held.0.min(closed.0));
    // Two sessions in one stream: both panes' frames.
    td.scripts().exit(held, 0);
    let l = loop {
        let l = s.line();
        if l["kind"] != "screen" {
            break l;
        }
    };
    assert_eq!(
        (l["kind"].as_str(), l["pane"].as_u64()),
        (Some("exited"), Some(held.0))
    );
    assert_eq!(l["exit_code"], 0);
    let c = td.connect();
    c.send(ControlMsg::KillSession {
        target: crabitty_session_proto::msg::SessionTarget::Name("closed".into()),
    });
    let l = s.line();
    assert_eq!(
        (l["kind"].as_str(), l["reason"].as_str(), l["pane"].as_u64()),
        (Some("gone"), Some("session_ended"), Some(closed.0))
    );
    // The held pane is still followed; nothing more comes of it.
    assert!(s.quiet(Duration::from_millis(400)).is_empty());
    c.send(ControlMsg::KillSession {
        target: crabitty_session_proto::msg::SessionTarget::Name("held".into()),
    });
    let l = s.line();
    assert_eq!(l["reason"], "session_ended");
    // Every pane is gone: the stream ends by itself, with 0.
    assert_eq!(s.code(), exit_code::SUCCESS);
}

#[test]
fn the_limit_of_watchers_refuses_with_exit_7() {
    let td = daemon("sessiond.limits.screen_watch.connections = 1\n");
    let _p = detached(&td, "work");
    let first = Streaming::start(&td.socket, &["--json", "-t", "work"]);
    assert_eq!(first.line()["seq"], 1);
    let second = Streaming::start(&td.socket, &["--json", "-t", "work"]);
    let l = second.line();
    assert_eq!(l["error"]["name"], "limit");
    assert_eq!(second.code(), exit_code::REFUSED);
    assert_eq!(first.stop(), exit_code::SUCCESS);
}
