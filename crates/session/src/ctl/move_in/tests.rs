//! The moves between sessions against a scripted daemon: what they send,
//! how they resolve their sources and targets, the daemon's question, an
//! older daemon, what they print and their exit statuses. The daemon's
//! side is tested in the daemon crate.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crabitty_core::env::SessionEnv;
use crabitty_core::launch::{exit_code, parse_session_command};
use crabitty_session_client::ClientError;
use crabitty_session_proto::features;
use crabitty_session_proto::ids::{PaneId, SessionId, TabId};
use crabitty_session_proto::intent::{Axis, SizePolicy};
use crabitty_session_proto::move_in::{MoveInto, MoveOutcome, MoveWhat};
use crabitty_session_proto::msg::{ControlMsg, ErrorAbout, ErrorCode, SessionInfo};
use crabitty_session_proto::overview::{TreePane, TreeSession, TreeTab};

use super::super::control::ERROR_SCHEMA;
use super::super::control_tests::valid;
use super::super::port::{Connector, Port};
use super::super::run::Console;
use super::{DETACH_PANE_SCHEMA, MOVE_SCHEMA, older};

#[derive(Default)]
struct Script {
    features: u64,
    epoch: u64,
    tree: Vec<TreeSession>,
    /// What `next` gives after a `send`, in order.
    answers: VecDeque<ControlMsg>,
    /// Every message sent (`send` and `control`), tree requests too.
    sent: Vec<ControlMsg>,
    connects: Vec<(Option<String>, Option<PathBuf>, bool)>,
}

#[derive(Clone)]
struct Fake(Arc<Mutex<Script>>);

impl Fake {
    fn new(tree: Vec<TreeSession>) -> Self {
        Self(Arc::new(Mutex::new(Script {
            features: features::OFFERED,
            epoch: 9,
            tree,
            ..Script::default()
        })))
    }

    fn answer(&self, m: ControlMsg) -> &Self {
        self.0.lock().unwrap().answers.push_back(m);
        self
    }

    /// What was sent, the tree requests left out.
    fn sent(&self) -> Vec<ControlMsg> {
        self.0
            .lock()
            .unwrap()
            .sent
            .iter()
            .filter(|m| !matches!(m, ControlMsg::TreeRequest { .. }))
            .cloned()
            .collect()
    }

    fn all_sent(&self) -> usize {
        self.0.lock().unwrap().sent.len()
    }
}

struct FakePort(Arc<Mutex<Script>>);

impl Port for FakePort {
    fn list(&mut self, _dormant: bool) -> Result<Vec<SessionInfo>, ClientError> {
        let s = self.0.lock().unwrap();
        Ok(s.tree.iter().map(|t| t.info.clone()).collect())
    }

    fn control(&mut self, c: ControlMsg) -> Result<ControlMsg, ClientError> {
        let mut s = self.0.lock().unwrap();
        s.sent.push(c.clone());
        match c {
            ControlMsg::TreeRequest { .. } => Ok(ControlMsg::SessionTree {
                sessions: s.tree.clone(),
                truncated: false,
            }),
            other => panic!("not a request of a move: {other:?}"),
        }
    }

    fn send(&mut self, c: ControlMsg) -> Result<(), ClientError> {
        self.0.lock().unwrap().sent.push(c);
        Ok(())
    }

    fn next(&mut self, _deadline: std::time::Instant) -> Result<Option<ControlMsg>, ClientError> {
        Ok(self.0.lock().unwrap().answers.pop_front())
    }

    fn next_event(&mut self) -> Result<Option<String>, ClientError> {
        Ok(None)
    }

    fn daemon_epoch(&self) -> u64 {
        self.0.lock().unwrap().epoch
    }

    fn features(&self) -> u64 {
        self.0.lock().unwrap().features
    }
}

impl Connector for Fake {
    fn connect(
        &self,
        host: Option<&str>,
        endpoint: Option<&Path>,
        autostart: bool,
    ) -> Result<Box<dyn Port>, ClientError> {
        self.0.lock().unwrap().connects.push((
            host.map(str::to_owned),
            endpoint.map(Path::to_path_buf),
            autostart,
        ));
        Ok(Box::new(FakePort(Arc::clone(&self.0))))
    }

    fn local_endpoint(&self) -> Option<PathBuf> {
        None
    }
}

fn pane(id: u64, focused: bool) -> TreePane {
    TreePane {
        pane: PaneId(id),
        title: String::new(),
        cwd: None,
        program: "sh".into(),
        cols: 40,
        rows: 24,
        focused,
        running: None,
        exited: false,
        command_since_ms: None,
    }
}

/// Session `id` named `name`: tab `id*10+1` (panes `id*100+1`, and `+2`,
/// focused), tab `id*10+2` (active, pane `+3`), parked pane `+9`.
fn session(id: u64, name: &str, last: u64) -> TreeSession {
    TreeSession {
        info: SessionInfo {
            id: SessionId(id),
            name: name.into(),
            tabs: 2,
            panes: 4,
            cols: 80,
            rows: 24,
            policy: SizePolicy::Smallest,
            clients: 0,
            created_ms: 1,
            last_attached_ms: Some(last),
            dormant: false,
            tmux: false,
            last_active_ms: None,
            running: false,
        },
        tabs: vec![
            TreeTab {
                tab: TabId(id * 10 + 1),
                name: None,
                active: false,
                panes: vec![pane(id * 100 + 1, false), pane(id * 100 + 2, true)],
            },
            TreeTab {
                tab: TabId(id * 10 + 2),
                name: None,
                active: true,
                panes: vec![pane(id * 100 + 3, true)],
            },
        ],
        parked: vec![pane(id * 100 + 9, false)],
    }
}

/// `work` (1, most recently used) and `build` (2).
fn two() -> Fake {
    Fake::new(vec![session(1, "work", 9), session(2, "build", 5)])
}

/// Inside session `id` of the daemon of epoch `epoch`.
fn inside(id: u64, epoch: u64) -> SessionEnv {
    SessionEnv {
        socket: PathBuf::from("/run/s.sock"),
        session: id,
        epoch,
    }
}

/// How the console of a run behaves.
#[derive(Clone, Copy, Default)]
struct Term {
    /// Standard input is a terminal.
    interactive: bool,
    /// What the person answers a question.
    answer: bool,
}

struct Ran {
    code: u8,
    out: String,
    err: String,
    asked: Vec<String>,
}

/// The command's words parsed as the launcher does, run in `inside` with
/// the pane `here` (the pane variable), on a console as `term` says.
fn run_with(
    c: &Fake,
    words: &[&str],
    inside: Option<SessionEnv>,
    here: Option<u64>,
    term: Term,
) -> Ran {
    let args: Vec<OsString> = words.iter().map(OsString::from).collect();
    let cmd = match parse_session_command(&args) {
        Some(Ok(c)) => c,
        other => panic!("{words:?}: {other:?}"),
    };
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut input: &[u8] = &[];
    let mut asked = Vec::new();
    let mut ask = |q: &str| {
        asked.push(q.to_owned());
        term.answer
    };
    let mut con = Console {
        out: &mut out,
        err: &mut err,
        interactive: term.interactive,
        ask: &mut ask,
        stdin: &mut input,
        now_ms: 0,
        inside,
        cwd: None,
    };
    let code = super::run_here(&cmd, c, &mut con, here);
    drop(con);
    Ran {
        code,
        out: String::from_utf8(out).unwrap(),
        err: String::from_utf8(err).unwrap(),
        asked,
    }
}

fn run(c: &Fake, words: &[&str]) -> Ran {
    run_with(c, words, None, None, Term::default())
}

fn done(session: u64, name: &str, tabs: &[u64], panes: &[u64], ended: bool) -> MoveOutcome {
    MoveOutcome::Done {
        session: SessionId(session),
        name: name.into(),
        tabs: tabs.iter().copied().map(TabId).collect(),
        panes: panes.iter().copied().map(PaneId).collect(),
        source_ended: ended,
    }
}

fn moved(call: u32, outcome: MoveOutcome) -> ControlMsg {
    ControlMsg::MovedIn { call, outcome }
}

/// The move a `MoveIn` asked for: (into, what, select, confirmed).
fn move_of(m: &ControlMsg) -> (MoveInto, MoveWhat, bool, bool) {
    match m {
        ControlMsg::MoveIn {
            into,
            what,
            select,
            confirmed,
            ..
        } => (*into, *what, *select, *confirmed),
        other => panic!("{other:?}"),
    }
}

// ------------------------------------------------------------ join

// Broken, this would show `join` moving the wrong session, into the wrong
// one, or printing something other than its schema's line.
#[test]
fn join_moves_a_whole_session_and_prints_where_it_went() {
    let f = two();
    f.answer(moved(
        1,
        done(1, "work", &[21, 22], &[201, 202, 203, 209], true),
    ));
    let r = run(&f, &["join", "build", "-t", "work", "--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(
        move_of(&f.sent()[0]),
        (
            MoveInto::Session(SessionId(1)),
            MoveWhat::Session(SessionId(2)),
            true,
            false
        )
    );
    assert_eq!(r.out.lines().count(), 1);
    let v = valid(MOVE_SCHEMA, &r.out);
    assert_eq!(
        v,
        serde_json::json!({
            "v": 1,
            "moved": "session",
            "session": {"id": 1, "name": "work"},
            "tabs": [21, 22],
            "panes": [201, 202, 203, 209],
            "source_ended": true,
        })
    );
    // Without --json nothing is printed.
    let f = two();
    f.answer(moved(1, done(1, "work", &[21], &[201], true)));
    let r = run(&f, &["join", "=build", "-t", "$1"]);
    assert_eq!((r.code, r.out.as_str()), (0, ""), "{}", r.err);
}

// Broken, this would show `join` without -t guessing a session (the most
// recently used) instead of the one it runs in, or not saying that -t is
// needed.
#[test]
fn join_without_a_target_takes_this_session_or_says_to_name_one() {
    let f = two();
    f.answer(moved(1, done(2, "build", &[11, 12], &[], true)));
    let r = run_with(
        &f,
        &["join", "work"],
        Some(inside(2, 9)),
        None,
        Term::default(),
    );
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(move_of(&f.sent()[0]).0, MoveInto::Session(SessionId(2)));
    // On the daemon of the session variable.
    assert_eq!(
        f.0.lock().unwrap().connects[0],
        (None, Some(PathBuf::from("/run/s.sock")), false)
    );
    // Outside a session, or with a variable of another life of the
    // daemon: a usage error that names -t, and nothing is moved.
    for here in [None, Some(inside(2, 3))] {
        let f = two();
        let r = run_with(&f, &["join", "work", "--json"], here, None, Term::default());
        assert_eq!(r.code, exit_code::USAGE);
        let v = valid(ERROR_SCHEMA, &r.out);
        assert_eq!(v["error"]["name"], "usage");
        let m = v["error"]["message"].as_str().unwrap();
        assert!(m.contains("-t DST"), "{m}");
        assert!(f.sent().is_empty());
    }
    // SRC and DST the same: refused here.
    let f = two();
    let r = run(&f, &["join", "work", "-t", "work"]);
    assert_eq!(r.code, exit_code::USAGE);
    assert!(r.err.contains("already in session work"), "{}", r.err);
    assert!(f.sent().is_empty());
    // An unknown session: 3, before anything is sent.
    let f = two();
    let r = run(&f, &["join", "nosuch", "-t", "work"]);
    assert_eq!(r.code, exit_code::NO_SESSION);
    assert!(f.sent().is_empty());
}

// ------------------------------------------------------------ move-tab

// Broken, this would show `move-tab` moving another tab than the one
// named: a session's active tab, a tab by position, by id in any session,
// or by position in the session it runs in.
#[test]
fn move_tab_resolves_every_form_of_its_source() {
    for (src, here, tab) in [
        ("build", None, 22),
        ("build:1", None, 21),
        ("build:@21", None, 21),
        ("@21", None, 21),
        (":1", Some(inside(2, 9)), 21),
    ] {
        let f = two();
        f.answer(moved(1, done(1, "work", &[tab], &[], false)));
        let r = run_with(
            &f,
            &["move-tab", "-s", src, "-t", "work", "--json"],
            here,
            None,
            Term::default(),
        );
        assert_eq!(r.code, 0, "{src}: {}", r.err);
        assert_eq!(
            move_of(&f.sent()[0]).1,
            MoveWhat::Tab {
                session: SessionId(2),
                tab: TabId(tab)
            },
            "{src}"
        );
        assert_eq!(valid(MOVE_SCHEMA, &r.out)["moved"], "tab");
    }
    // `:1` outside a session: name the session.
    let f = two();
    let r = run(&f, &["move-tab", "-s", ":1", "-t", "work"]);
    assert_eq!(r.code, exit_code::USAGE);
    assert!(r.err.contains("-s SESSION:N"), "{}", r.err);
    // No such tab: 3; the tab already in DST: 2.
    let f = two();
    assert_eq!(
        run(&f, &["move-tab", "-s", "build:7", "-t", "work"]).code,
        exit_code::NO_SESSION
    );
    let r = run(&f, &["move-tab", "-s", "@11", "-t", "work"]);
    assert_eq!(r.code, exit_code::USAGE);
    assert!(f.sent().is_empty());
}

// ------------------------------------------------------------ move-pane

// Broken, this would show `move-pane` moving another pane, splitting
// beside another pane than the one named, or along the wrong axis.
#[test]
fn move_pane_sends_the_pane_where_it_goes_and_the_side() {
    for (words, pane, beside, axis) in [
        (
            &["move-pane", "-s", "%202", "-t", "work"][..],
            202,
            None,
            None,
        ),
        (
            &["join-pane", "-s", "build:1.1", "-t", "work:%103", "-h"],
            201,
            Some(103),
            Some(Axis::Horizontal),
        ),
        (
            &["move-pane", "-s", "%209", "-t", "work:1", "-v"],
            209,
            Some(102),
            Some(Axis::Vertical),
        ),
        (
            &["move-pane", "-s", "%203", "-t", "%101"],
            203,
            Some(101),
            None,
        ),
    ] {
        let f = two();
        f.answer(moved(1, done(1, "work", &[11], &[pane], false)));
        let r = run(&f, words);
        assert_eq!(r.code, 0, "{words:?}: {}", r.err);
        assert_eq!(
            move_of(&f.sent()[0]),
            (
                MoveInto::Session(SessionId(1)),
                MoveWhat::Pane {
                    session: SessionId(2),
                    pane: PaneId(pane),
                    beside: beside.map(PaneId),
                    axis,
                },
                true,
                false
            ),
            "{words:?}"
        );
    }
    // Into its own session: refused here (2).
    let f = two();
    let r = run(&f, &["move-pane", "-s", "%101", "-t", "work", "--json"]);
    assert_eq!(r.code, exit_code::USAGE);
    assert_eq!(valid(ERROR_SCHEMA, &r.out)["error"]["name"], "usage");
    assert!(f.sent().is_empty());
}

// ------------------------------------------------------------ detach-pane

// Broken, this would show `detach-pane` breaking out another pane than
// the one named or the one it runs in, or not printing the new session's
// name.
#[test]
fn detach_pane_makes_a_session_of_the_pane_and_prints_its_name() {
    let f = two();
    f.answer(moved(1, done(5, "logs", &[51], &[202], false)));
    let r = run(&f, &["detach-pane", "-t", "%202", "-n", "logs"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(
        f.sent(),
        [ControlMsg::BreakPane {
            call: 1,
            pane: PaneId(202),
            name: Some("logs".into()),
            free_name: false
        }]
    );
    assert_eq!(r.out, "logs\n");
    // The pane this runs in, with --json.
    let f = two();
    f.answer(moved(1, done(6, "3", &[61], &[102], false)));
    let r = run_with(
        &f,
        &["detach-pane", "--json"],
        Some(inside(1, 9)),
        Some(102),
        Term::default(),
    );
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(matches!(
        f.sent()[0],
        ControlMsg::BreakPane {
            pane: PaneId(102),
            name: None,
            ..
        }
    ));
    assert_eq!(
        valid(DETACH_PANE_SCHEMA, &r.out),
        serde_json::json!({"v": 1, "session": {"id": 6, "name": "3"}, "tab": 61, "pane": 102})
    );
    // Outside a session: name the pane (2). A pane variable that is not
    // in this session: 3.
    let f = two();
    let r = run_with(&f, &["detach-pane"], None, Some(102), Term::default());
    assert_eq!(r.code, exit_code::USAGE);
    assert!(r.err.contains("-t %ID"), "{}", r.err);
    let r = run_with(
        &f,
        &["detach-pane"],
        Some(inside(2, 9)),
        Some(102),
        Term::default(),
    );
    assert_eq!(r.code, exit_code::NO_SESSION, "{}", r.err);
    assert!(f.sent().is_empty());
    // A question the daemon asks of a break cannot be answered: 1.
    let f = two();
    f.answer(moved(
        1,
        MoveOutcome::NeedsConfirm("The pane is shown elsewhere.".into()),
    ));
    let r = run(&f, &["detach-pane", "-t", "%202"]);
    assert_eq!(r.code, exit_code::FAILURE);
    assert!(r.err.contains("shown elsewhere"), "{}", r.err);
}

// ------------------------------------------------------------ the question

// Broken, this would show a move the daemon wants confirmed done without
// the person's word, asked without a terminal, or asked again after -y.
#[test]
fn the_daemons_question_is_asked_on_a_terminal_and_refused_without_one() {
    let question = || {
        moved(
            1,
            MoveOutcome::NeedsConfirm("A whole session moves.".into()),
        )
    };
    // No terminal, no -y: refused (1), one request sent, nothing moved.
    let f = two();
    f.answer(question());
    let r = run(&f, &["join", "build", "-t", "work", "--json"]);
    assert_eq!(r.code, exit_code::FAILURE);
    let v = valid(ERROR_SCHEMA, &r.out);
    let m = v["error"]["message"].as_str().unwrap();
    assert!(
        m.contains("A whole session moves.") && m.contains("pass -y"),
        "{m}"
    );
    assert_eq!(f.sent().len(), 1);
    assert!(r.asked.is_empty());
    // A terminal and yes: the same move again, confirmed, as call 2.
    let f = two();
    f.answer(question())
        .answer(moved(2, done(1, "work", &[21], &[201], true)));
    let r = run_with(
        &f,
        &["join", "build", "-t", "work"],
        None,
        None,
        Term {
            interactive: true,
            answer: true,
        },
    );
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.asked, ["A whole session moves. Go ahead? [y/N] "]);
    let sent = f.sent();
    assert_eq!(sent.len(), 2);
    assert!(!move_of(&sent[0]).3 && move_of(&sent[1]).3);
    assert!(matches!(sent[1], ControlMsg::MoveIn { call: 2, .. }));
    // A terminal and no: cancelled (1), nothing more sent.
    let f = two();
    f.answer(question());
    let r = run_with(
        &f,
        &["join", "build", "-t", "work"],
        None,
        None,
        Term {
            interactive: true,
            answer: false,
        },
    );
    assert_eq!(r.code, exit_code::FAILURE);
    assert!(r.err.contains("cancelled"), "{}", r.err);
    assert_eq!(f.sent().len(), 1);
    // -y confirms from the start: one request, no question.
    let f = two();
    f.answer(moved(1, done(1, "work", &[21], &[201], true)));
    let r = run(&f, &["join", "build", "-t", "work", "-y"]);
    assert_eq!(r.code, 0);
    assert!(move_of(&f.sent()[0]).3);
    assert!(r.asked.is_empty());
}

// ------------------------------------------------------------ the daemon

// Broken, this would show an older daemon asked a move it cannot do (or a
// half-done move), or a person given a sentence other than the one that
// says to restart it, or an exit status other than "version".
#[test]
fn an_older_daemon_is_told_in_one_sentence_before_anything_is_sent() {
    assert_eq!(
        older(None),
        "The daemon on this computer is older and cannot move tabs between sessions; restart it \
         to update."
    );
    assert_eq!(
        older(Some("box")),
        "The daemon on box is older and cannot move tabs between sessions; restart it to update."
    );
    for (words, host) in [
        (&["join", "build", "-t", "work"][..], None),
        (&["move-tab", "-s", "build:1", "-t", "work"], None),
        (&["move-pane", "-s", "%202", "-t", "work"], None),
        (&["detach-pane", "-t", "%202"], None),
        (&["join", "build", "-t", "work", "-H", "box"], Some("box")),
        (
            &["move-pane", "-s", "%2", "-t", "w", "-H", "box", "--json"],
            Some("box"),
        ),
    ] {
        let f = two();
        f.0.lock().unwrap().features = features::OFFERED & !features::MOVE_IN;
        let r = run(&f, words);
        assert_eq!(r.code, exit_code::VERSION, "{words:?}");
        let said = if words.contains(&"--json") {
            let v = valid(ERROR_SCHEMA, &r.out);
            v["error"]["message"].as_str().unwrap().to_owned()
        } else {
            r.err.clone()
        };
        assert!(said.contains(&older(host)), "{words:?}: {said}");
        // Not even the tree was asked for.
        assert_eq!(f.all_sent(), 0, "{words:?}");
    }
}

// Broken, this would show the daemon's refusal of a move lose its exit
// status, an answer to another call taken for this one, or a closed
// connection or a silent daemon read as success.
#[test]
fn the_daemons_refusals_keep_their_exit_statuses() {
    for (code, exit) in [
        (ErrorCode::Forbidden, exit_code::REFUSED),
        (ErrorCode::NotFound, exit_code::NO_SESSION),
        (ErrorCode::Invalid, exit_code::USAGE),
        (ErrorCode::Unsupported, exit_code::VERSION),
        (ErrorCode::Limit, exit_code::REFUSED),
    ] {
        let f = two();
        f.answer(moved(
            1,
            MoveOutcome::Refused {
                code,
                text: "No.\u{1b}[2J".into(),
            },
        ));
        let r = run(&f, &["move-tab", "-s", "build", "-t", "work", "--json"]);
        assert_eq!(r.code, exit, "{code:?}");
        let v = valid(ERROR_SCHEMA, &r.out);
        assert_eq!(v["error"]["message"], "No.[2J", "{code:?}");
    }
    // An answer of another call is passed over; an `Error` ends the wait.
    let f = two();
    f.answer(moved(7, done(1, "work", &[], &[], false)))
        .answer(ControlMsg::Error {
            code: ErrorCode::Forbidden,
            message: "a read-only attachment cannot move tabs".into(),
            about: ErrorAbout::Request,
        });
    let r = run(&f, &["move-tab", "-s", "build", "-t", "work"]);
    assert_eq!(r.code, exit_code::REFUSED);
    assert!(r.err.contains("read-only"), "{}", r.err);
    // The connection closes: a failure. No answer in time: 8.
    let f = two();
    f.answer(ControlMsg::Bye {
        reason: crabitty_session_proto::msg::ByeReason::ServerExit,
    });
    assert_eq!(
        run(&f, &["move-tab", "-s", "build", "-t", "work"]).code,
        exit_code::FAILURE
    );
    let f = two();
    let r = run(&f, &["move-tab", "-s", "build", "-t", "work", "--json"]);
    assert_eq!(r.code, exit_code::TIMED_OUT);
    assert_eq!(valid(ERROR_SCHEMA, &r.out)["error"]["name"], "timeout");
}
