//! The commands that change sessions against a scripted service: what they
//! send, how they resolve their targets, what they print and their exit
//! statuses. The service's side is tested in the service crate
//! (`actor/manage/tests.rs`) and end to end in `tests/manage_commands.rs`.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crabitty_core::env::SessionEnv;
use crabitty_core::launch::{SessionCommand, exit_code, parse_session_command};
use crabitty_session_client::ClientError;
use crabitty_session_proto::automation::{ManageOp, PaneOnExit, SplitAxis};
use crabitty_session_proto::features;
use crabitty_session_proto::ids::{PaneId, SessionId, TabId};
use crabitty_session_proto::intent::SizePolicy;
use crabitty_session_proto::msg::{Area, ControlMsg, ErrorCode, SessionInfo, SessionTarget};
use crabitty_session_proto::overview::{TreePane, TreeSession, TreeTab};

use super::super::control::ERROR_SCHEMA;
use super::super::control_tests::valid;
use super::super::port::{Connector, Port};
use super::super::run::Console;
use super::{
    FORGET_SCHEMA, KILL_ALL_SCHEMA, KILL_SCHEMA, NEW_SCHEMA, NEW_TAB_SCHEMA, SPLIT_SCHEMA,
};

#[derive(Default)]
struct Script {
    features: u64,
    epoch: u64,
    list: Vec<SessionInfo>,
    tree: Vec<TreeSession>,
    replies: VecDeque<Result<ControlMsg, ClientError>>,
    sent: Vec<ControlMsg>,
    connects: Vec<(Option<String>, Option<PathBuf>, bool)>,
}

#[derive(Clone)]
struct Fake(Arc<Mutex<Script>>);

impl Fake {
    fn new(tree: Vec<TreeSession>) -> Self {
        let list = tree.iter().map(|s| s.info.clone()).collect();
        Self(Arc::new(Mutex::new(Script {
            features: features::OFFERED,
            epoch: 9,
            list,
            tree,
            ..Script::default()
        })))
    }

    fn reply(&self, m: ControlMsg) -> &Self {
        self.0.lock().unwrap().replies.push_back(Ok(m));
        self
    }

    fn refuse(&self, code: ErrorCode, message: &str) -> &Self {
        self.0
            .lock()
            .unwrap()
            .replies
            .push_back(Err(ClientError::Daemon {
                code,
                message: message.into(),
            }));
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
}

struct FakePort(Arc<Mutex<Script>>);

impl Port for FakePort {
    fn list(&mut self, dormant: bool) -> Result<Vec<SessionInfo>, ClientError> {
        let s = self.0.lock().unwrap();
        Ok(s.list
            .iter()
            .filter(|i| dormant || !i.dormant)
            .cloned()
            .collect())
    }

    fn control(&mut self, c: ControlMsg) -> Result<ControlMsg, ClientError> {
        let mut s = self.0.lock().unwrap();
        s.sent.push(c.clone());
        if let ControlMsg::TreeRequest { .. } = c {
            return Ok(ControlMsg::SessionTree {
                sessions: s.tree.clone(),
                truncated: false,
            });
        }
        s.replies
            .pop_front()
            .unwrap_or_else(|| panic!("no reply scripted for {c:?}"))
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

fn info(id: u64, name: &str, dormant: bool, last: u64) -> SessionInfo {
    SessionInfo {
        id: SessionId(id),
        name: name.into(),
        tabs: 2,
        panes: 3,
        cols: 80,
        rows: 24,
        policy: SizePolicy::Smallest,
        clients: 0,
        created_ms: 1,
        last_attached_ms: Some(last),
        dormant,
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
        program: "sh".into(),
        cols: 40,
        rows: 24,
        focused,
        running: None,
        exited: false,
        command_since_ms: None,
    }
}

/// Session `id` named `name`: tab `id*10+1` (panes `id*100+1`, focused,
/// and `+2`), tab `id*10+2` (active, pane `+3`), parked pane `+9`.
fn session(id: u64, name: &str, last: u64) -> TreeSession {
    TreeSession {
        info: info(id, name, false, last),
        tabs: vec![
            TreeTab {
                tab: TabId(id * 10 + 1),
                name: None,
                active: false,
                panes: vec![pane(id * 100 + 1, true), pane(id * 100 + 2, false)],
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

fn two() -> Fake {
    Fake::new(vec![session(1, "work", 5), session(2, "play", 9)])
}

/// The command's words parsed as the launcher does, run with a console
/// that is not a terminal (and runs in `inside`, when given).
fn run(c: &Fake, words: &[&str], inside: Option<SessionEnv>) -> (u8, String, String) {
    let args: Vec<OsString> = words.iter().map(OsString::from).collect();
    let cmd = match parse_session_command(&args) {
        Some(Ok(c)) => c,
        other => panic!("{words:?}: {other:?}"),
    };
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut input: &[u8] = &[];
    let mut no = |_: &str| false;
    let mut con = Console {
        out: &mut out,
        err: &mut err,
        interactive: false,
        ask: &mut no,
        stdin: &mut input,
        now_ms: 0,
        inside,
        cwd: Some(PathBuf::from("/home/me")),
    };
    let code = match &cmd {
        SessionCommand::Kill { .. }
        | SessionCommand::Forget { .. }
        | SessionCommand::KillAll { .. }
        | SessionCommand::NewTab(_)
        | SessionCommand::Split(_)
        | SessionCommand::New(_) => super::run(&cmd, c, &mut con),
        other => panic!("{other:?}"),
    };
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

fn done(session: u64, tab: Option<u64>, pane: Option<u64>, ended: bool) -> ControlMsg {
    ControlMsg::ManageDone {
        session: SessionId(session),
        tab: tab.map(TabId),
        pane: pane.map(PaneId),
        session_ended: ended,
    }
}

fn op_of(m: &ControlMsg) -> (SessionId, ManageOp) {
    match m {
        ControlMsg::ManageLayout { session, op } => (*session, op.clone()),
        other => panic!("{other:?}"),
    }
}

// ------------------------------------------------------------ kill

#[test]
fn kill_resolves_panes_tabs_and_sessions_and_says_what_closed() {
    // A pane by position: the second pane of the first tab of `work`.
    let f = two();
    f.reply(done(1, Some(11), Some(102), false));
    let (code, out, err) = run(&f, &["kill", "-t", "work:1.2", "-y", "--json"], None);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        op_of(&f.sent()[0]),
        (
            SessionId(1),
            ManageOp::ClosePane {
                pane: PaneId(102),
                grace_ms: 0
            }
        )
    );
    let v = valid(KILL_SCHEMA, &out);
    assert_eq!(out.lines().count(), 1);
    assert_eq!(
        v,
        serde_json::json!({"v":1,"closed":"pane","session":1,"tab":11,"pane":102,"session_ended":false})
    );

    // A pane id without a session is found in any session, a parked one
    // too; a tab by id the same way.
    let f = two();
    f.reply(done(2, None, Some(209), false));
    let (code, _, err) = run(&f, &["kill", "-t", "%209", "-y"], None);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        op_of(&f.sent()[0]).1,
        ManageOp::ClosePane {
            pane: PaneId(209),
            grace_ms: 0
        }
    );
    let f = two();
    f.reply(done(2, Some(21), None, false));
    let (code, out, _) = run(
        &f,
        &["kill", "-t", "@21", "-y", "--json", "--grace", "2s"],
        None,
    );
    assert_eq!(code, 0);
    assert_eq!(
        op_of(&f.sent()[0]),
        (
            SessionId(2),
            ManageOp::CloseTab {
                tab: TabId(21),
                grace_ms: 2000
            }
        )
    );
    assert_eq!(valid(KILL_SCHEMA, &out)["closed"], "tab");

    // A whole session with --json goes as a close of the session.
    let f = two();
    f.reply(done(1, None, None, true));
    let (code, out, _) = run(&f, &["kill", "-t", "=work", "-y", "--json"], None);
    assert_eq!(code, 0);
    assert_eq!(
        op_of(&f.sent()[0]),
        (SessionId(1), ManageOp::CloseSession { grace_ms: 0 })
    );
    let v = valid(KILL_SCHEMA, &out);
    assert_eq!(
        (v["closed"].as_str(), v["session_ended"].as_bool()),
        (Some("session"), Some(true))
    );
    assert!(v["tab"].is_null() && v["pane"].is_null());

    // A pane position without a tab is in the active tab.
    let f = two();
    f.reply(done(2, Some(22), Some(203), true));
    let (code, _, _) = run(&f, &["kill", "-t", "play:%203", "-y"], None);
    assert_eq!(code, 0);
}

#[test]
fn kill_without_a_session_takes_this_one_else_the_most_recent() {
    let inside = |epoch| SessionEnv {
        socket: PathBuf::from("/run/s.sock"),
        session: 1,
        epoch,
    };
    // Inside `work`: tab 2 is `work`'s, on the service of the variable.
    let f = two();
    f.reply(done(1, Some(12), None, false));
    let (code, _, err) = run(&f, &["kill", "-t", ":2", "-y"], Some(inside(9)));
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        op_of(&f.sent()[0]),
        (
            SessionId(1),
            ManageOp::CloseTab {
                tab: TabId(12),
                grace_ms: 0
            }
        )
    );
    assert_eq!(
        f.0.lock().unwrap().connects[0],
        (None, Some(PathBuf::from("/run/s.sock")), false)
    );
    // A variable of another life of the service names nothing: the most
    // recently used session (`play`).
    let f = two();
    f.reply(done(2, Some(22), None, false));
    let (code, _, _) = run(&f, &["kill", "-t", ":2", "-y"], Some(inside(3)));
    assert_eq!(code, 0);
    assert_eq!(op_of(&f.sent()[0]).0, SessionId(2));
    // A session named on the command line: the user's own service.
    let f = two();
    f.reply(done(2, Some(21), None, false));
    let (code, _, _) = run(&f, &["kill", "-t", "play:1", "-y"], Some(inside(9)));
    assert_eq!(code, 0);
    assert_eq!(f.0.lock().unwrap().connects[0], (None, None, false));
}

#[test]
fn kill_refusals_and_missing_targets_keep_their_exit_statuses() {
    // No terminal and no -y: nothing is sent (exit 1).
    let f = two();
    let (code, out, _) = run(&f, &["kill", "-t", "work:1.1", "--json"], None);
    assert_eq!(code, exit_code::FAILURE);
    assert_eq!(valid(ERROR_SCHEMA, &out)["error"]["name"], "failed");
    assert!(f.sent().is_empty());
    // No such pane, tab or session: 3, before anything is sent.
    for t in ["work:1.7", "work:5", "nosuch", "%999", "@999"] {
        let f = two();
        let (code, _, _) = run(&f, &["kill", "-t", t, "-y"], None);
        assert_eq!(code, exit_code::NO_SESSION, "{t}");
        assert!(f.sent().is_empty(), "{t}");
    }
    // The service refuses: forbidden is 7, gone is 3.
    let f = two();
    f.refuse(
        ErrorCode::Forbidden,
        "only the owner or an admin device can do this",
    );
    let (code, out, _) = run(&f, &["kill", "-t", "work:1.1", "-y", "--json"], None);
    assert_eq!(code, exit_code::REFUSED);
    let v = valid(ERROR_SCHEMA, &out);
    assert_eq!(v["error"]["name"], "forbidden");
    let f = two();
    f.refuse(ErrorCode::NotFound, "no such pane in that session");
    let (code, _, _) = run(&f, &["kill", "-t", "work:1.1", "-y"], None);
    assert_eq!(code, exit_code::NO_SESSION);
    // The answer comes late: timed out is 8.
    let f = two();
    f.0.lock()
        .unwrap()
        .replies
        .push_back(Err(ClientError::Timeout));
    let (code, out, _) = run(
        &f,
        &["kill", "-t", "work", "-y", "--grace", "1s", "--json"],
        None,
    );
    assert_eq!(code, exit_code::TIMED_OUT);
    assert_eq!(valid(ERROR_SCHEMA, &out)["error"]["name"], "timeout");
}

#[test]
fn an_older_service_is_refused_before_anything_is_sent() {
    for words in [
        &["kill", "-t", "work:1.1", "-y"][..],
        &["kill", "-t", "work", "-y", "--json"],
        &["forget", "-t", "old", "-y"],
        &["new-tab", "-t", "work"],
        &["split", "-t", "work"],
        &["new", "-d", "--json"],
        &["new", "-d", "--size", "80x24"],
    ] {
        let f = two();
        f.0.lock().unwrap().features = features::OFFERED & !features::AUTOMATION;
        let (code, out, err) = run(&f, words, None);
        assert_eq!(code, exit_code::VERSION, "{words:?}");
        // On standard error, or in the JSON error with --json.
        assert!(
            err.contains("older than this command") || out.contains("older than this command"),
            "{words:?}: {out}{err}"
        );
        assert!(f.0.lock().unwrap().sent.is_empty(), "{words:?}");
    }
}

// ------------------------------------------------------------ forget

#[test]
fn forget_looks_among_the_dormant_sessions_only() {
    let f = two();
    {
        let mut s = f.0.lock().unwrap();
        s.list.push(info(7, "old", true, 1));
        // A dormant session named as a live one.
        s.list.push(info(8, "work", true, 1));
    }
    f.reply(ControlMsg::ForgetDone {
        session: SessionId(8),
        name: "work".into(),
    });
    let (code, out, err) = run(&f, &["forget", "-t", "=work", "-y", "--json"], None);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        f.sent(),
        [ControlMsg::ForgetDormant {
            target: SessionTarget::Id(SessionId(8))
        }]
    );
    let v = valid(FORGET_SCHEMA, &out);
    assert_eq!(v["forgot"], serde_json::json!({"id": 8, "name": "work"}));
    // `play` is live only: no match (3).
    let (code, out, _) = run(
        &f,
        &["kill", "--dormant", "-t", "play", "-y", "--json"],
        None,
    );
    assert_eq!(code, exit_code::NO_SESSION);
    assert_eq!(valid(ERROR_SCHEMA, &out)["error"]["name"], "not_found");
    // It starts the service: dormant sessions outlive it.
    assert!(f.0.lock().unwrap().connects.iter().all(|c| c.2));
}

// ------------------------------------------------------------ new

#[test]
fn new_with_an_answer_sends_its_size_and_end_and_prints_the_ids() {
    let f = two();
    f.reply(ControlMsg::Created2 {
        session: SessionId(5),
        name: "agent".into(),
        tab: TabId(51),
        pane: PaneId(501),
    });
    let (code, out, err) = run(
        &f,
        &[
            "new",
            "-d",
            "-s",
            "agent",
            "--json",
            "--size",
            "220x60",
            "--on-exit",
            "hold",
            "-c",
            "src",
            "--",
            "top",
        ],
        None,
    );
    assert_eq!(code, 0, "{err}");
    let ControlMsg::NewSession2 {
        name,
        launch,
        size,
        on_exit,
    } = &f.sent()[0]
    else {
        panic!("{:?}", f.sent())
    };
    assert_eq!(name.as_deref(), Some("agent"));
    // Joined the way this system joins folders (`\` on Windows).
    let src = Path::new("/home/me").join("src");
    assert_eq!(launch.cwd.as_deref(), src.to_str());
    assert_eq!(launch.argv, Some(vec!["top".to_owned()]));
    assert_eq!(
        *size,
        Some(Area {
            cols: 220,
            rows: 60
        })
    );
    assert_eq!(*on_exit, Some(PaneOnExit::Hold));
    let v = valid(NEW_SCHEMA, &out);
    assert_eq!(
        v,
        serde_json::json!({"v":1,"session":{"id":5,"name":"agent"},"tab":51,"pane":501})
    );
    // Without --json nothing is printed; it is started on demand.
    let f = two();
    f.reply(ControlMsg::Created2 {
        session: SessionId(6),
        name: "1".into(),
        tab: TabId(61),
        pane: PaneId(601),
    });
    let (code, out, _) = run(&f, &["new", "-d", "--on-exit", "hold-on-error"], None);
    assert_eq!((code, out.as_str()), (0, ""));
    assert!(f.0.lock().unwrap().connects[0].2);
}

// ------------------------------------------------------------ new-tab, split

#[test]
fn new_tab_and_split_send_their_change_and_print_the_ids() {
    let f = two();
    f.reply(done(2, Some(23), Some(204), false));
    let (code, out, err) = run(
        &f,
        &[
            "new-tab", "-t", "play", "-d", "--title", "logs", "--json", "--", "tail", "-f", "x",
        ],
        None,
    );
    assert_eq!(code, 0, "{err}");
    let (sid, op) = op_of(&f.sent()[0]);
    assert_eq!(sid, SessionId(2));
    let ManageOp::NewTab {
        launch,
        title,
        select,
    } = op
    else {
        panic!("{op:?}")
    };
    assert_eq!(title.as_deref(), Some("logs"));
    assert!(!select);
    assert_eq!(launch.argv.unwrap(), ["tail", "-f", "x"]);
    assert_eq!(
        valid(NEW_TAB_SCHEMA, &out),
        serde_json::json!({"v":1,"session":2,"tab":23,"pane":204})
    );

    // Without a target the most recently used session (`play`).
    let f = two();
    f.reply(done(2, Some(23), Some(204), false));
    let (code, out, _) = run(&f, &["new-window"], None);
    assert_eq!((code, out.as_str()), (0, ""));
    assert!(matches!(
        op_of(&f.sent()[0]),
        (SessionId(2), ManageOp::NewTab { select: true, .. })
    ));

    // A split of a pane by position, beside, kept out of view.
    let f = two();
    f.reply(done(1, Some(11), Some(105), false));
    let (code, out, _) = run(
        &f,
        &[
            "split", "-t", "work:1.2", "-h", "-d", "-c", "/srv", "--json",
        ],
        None,
    );
    assert_eq!(code, 0);
    let ManageOp::Split {
        pane,
        axis,
        launch,
        select,
    } = op_of(&f.sent()[0]).1
    else {
        panic!()
    };
    assert_eq!(
        (pane, axis, select),
        (PaneId(102), SplitAxis::Beside, false)
    );
    assert_eq!(launch.cwd.as_deref(), Some("/srv"));
    assert_eq!(
        valid(SPLIT_SCHEMA, &out),
        serde_json::json!({"v":1,"session":1,"tab":11,"pane":105})
    );
    // A session alone: its active tab's focused pane, below.
    let f = two();
    f.reply(done(1, Some(12), Some(106), false));
    run(&f, &["split-window", "-t", "work"], None);
    assert!(matches!(
        op_of(&f.sent()[0]).1,
        ManageOp::Split {
            pane: PaneId(103),
            axis: SplitAxis::Below,
            select: true,
            ..
        }
    ));
    // A parked pane cannot be split; the service says so (2).
    let f = two();
    f.refuse(
        ErrorCode::Invalid,
        "this pane is parked: a parked pane cannot be split",
    );
    let (code, _, err) = run(&f, &["split", "-t", "%109"], None);
    assert_eq!(code, exit_code::USAGE, "{err}");
}

// ------------------------------------------------------------ kill --all

// Broken, this would show `kill --all` ending sessions without the
// person's word (no terminal and no -y), ending the session this command
// runs in before the others (its end takes the command's terminal away),
// hiding what runs and who is attached, or printing something other than
// its schema's one line.
#[test]
fn kill_all_lists_asks_and_ends_every_session_this_one_last() {
    // No terminal, no -y: the list, then refused (1); nothing ended.
    let f = two();
    {
        let mut s = f.0.lock().unwrap();
        s.tree[0].tabs[0].panes[0].running = Some(true);
        s.tree[0].tabs[0].panes[0].program = "vim".into();
        s.list[0].clients = 2;
    }
    let (code, out, err) = run(&f, &["kill", "--all"], None);
    assert_eq!(code, exit_code::FAILURE);
    assert!(err.contains("pass -y"), "{err}");
    assert!(out.starts_with("these sessions will end:\n"), "{out}");
    assert!(out.contains("runs vim; 2 clients attached"), "{out}");
    assert!(out.contains("nothing runs but shells; detached"), "{out}");
    assert!(f.sent().is_empty());

    // -y inside `play` (2): `work` first, `play` last; with --json the
    // list goes to standard error and the one JSON line to standard
    // output.
    let f = two();
    f.reply(ControlMsg::Done).reply(ControlMsg::Done);
    let inside = SessionEnv {
        socket: PathBuf::from("/run/s.sock"),
        session: 2,
        epoch: 9,
    };
    let (code, out, err) = run(&f, &["kill", "--all", "-y", "--json"], Some(inside));
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        f.sent(),
        [
            ControlMsg::KillSession {
                target: SessionTarget::Id(SessionId(1))
            },
            ControlMsg::KillSession {
                target: SessionTarget::Id(SessionId(2))
            },
        ]
    );
    assert_eq!(out.lines().count(), 1);
    assert_eq!(
        valid(KILL_ALL_SCHEMA, &out),
        serde_json::json!({
            "v": 1,
            "ended": [{"id": 1, "name": "work"}, {"id": 2, "name": "play"}],
            "already_ended": [],
        })
    );
    assert!(err.contains("(this command runs in it)"), "{err}");
    // It never starts a daemon to end its sessions.
    assert!(f.0.lock().unwrap().connects.iter().all(|c| !c.2));

    // One that ended meanwhile is said so (by name order: `play` first).
    let f = two();
    f.refuse(ErrorCode::NotFound, "no such session")
        .reply(ControlMsg::Done);
    let (code, out, err) = run(&f, &["kill", "--all", "-y"], None);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("play had ended already"), "{out}");
    assert!(out.contains("ended work"), "{out}");

    // A refusal stops it with its own status.
    let f = two();
    f.refuse(
        ErrorCode::Forbidden,
        "only the owner or an admin device can do this",
    );
    let (code, out, _) = run(&f, &["kill", "--all", "-y", "--json"], None);
    assert_eq!(code, exit_code::REFUSED);
    assert_eq!(valid(ERROR_SCHEMA, &out)["error"]["name"], "forbidden");
    assert_eq!(f.sent().len(), 1);

    // Nothing to end.
    let f = Fake::new(Vec::new());
    let (code, out, _) = run(&f, &["kill", "--all"], None);
    assert_eq!(
        (code, out.as_str()),
        (0, "no session is running; nothing was ended\n")
    );
    let (code, out, _) = run(&f, &["kill", "--all", "--json"], None);
    assert_eq!(code, 0);
    assert_eq!(valid(KILL_ALL_SCHEMA, &out)["ended"], serde_json::json!([]));
}

// Broken, this would show the question of `kill --all` not saying how many
// sessions end, or a "no" on the terminal ending them all the same.
#[test]
fn kill_all_asks_how_many_end_and_a_no_ends_none() {
    let args: Vec<OsString> = ["kill", "--all"].iter().map(OsString::from).collect();
    let Some(Ok(cmd)) = parse_session_command(&args) else {
        panic!()
    };
    for (answer, sent) in [(false, 0), (true, 2)] {
        let f = two();
        f.reply(ControlMsg::Done).reply(ControlMsg::Done);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut input: &[u8] = &[];
        let mut asked = Vec::new();
        let mut ask = |q: &str| {
            asked.push(q.to_owned());
            answer
        };
        let mut con = Console {
            out: &mut out,
            err: &mut err,
            interactive: true,
            ask: &mut ask,
            stdin: &mut input,
            now_ms: 0,
            inside: None,
            cwd: None,
        };
        let code = super::run(&cmd, &f, &mut con);
        drop(con);
        assert_eq!(code, if answer { 0 } else { exit_code::FAILURE });
        assert_eq!(asked, ["End all 2 sessions? [y/N] "]);
        assert_eq!(f.sent().len(), sent);
    }
}
