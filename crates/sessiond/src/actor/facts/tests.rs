//! The tree with every pane's process facts through the daemon: what an
//! owner's connection is told, what a peer from another account is told,
//! a held pane, and that a tree writes nothing to the access log.
//! Scripted panes, in-process connections, a private root per test.

use std::sync::{Arc, Mutex};

use crabitty_session_proto::automation::{TreePane2, TreeSession2};
use crabitty_session_proto::ids::{PaneId, SessionId};
use crabitty_session_proto::intent::Launch;
use crabitty_session_proto::layout::{ExitDoc, LayoutDoc};
use crabitty_session_proto::msg::{ClientKind, ControlMsg, Role};
use crabitty_session_proto::overview::TreePane;

use super::fit2;
use crate::actor::Ports;
use crate::msg::{AccessRecord, LaunchFacts, Persist};
use crate::testing::{TestConn, TestDaemon, TestOptions, abs, abs_path, attach_params, eventually};

/// An access log in memory.
#[derive(Default)]
struct Log(Mutex<Vec<AccessRecord>>);

impl Persist for Log {
    fn layout_changed(&self, _s: SessionId, _doc: &LayoutDoc, _launch: &[LaunchFacts]) {}
    fn access(&self, r: AccessRecord) {
        self.0.lock().unwrap().push(r);
    }
}

fn daemon(toml: &str) -> (TestDaemon, Arc<Log>) {
    let log = Arc::new(Log::default());
    let persist: Arc<dyn Persist> = log.clone();
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        config_toml: toml.into(),
        ports: Ports {
            persist: Some(persist),
            ..Ports::default()
        },
        ..TestOptions::default()
    })
    .unwrap();
    (td, log)
}

/// A new session with `c` attached: its id and first pane.
fn session(c: &TestConn, name: &str) -> (SessionId, PaneId) {
    session_in(c, name, Launch::default())
}

/// [`session`] whose first pane starts with `launch`.
fn session_in(c: &TestConn, name: &str, launch: Launch) -> (SessionId, PaneId) {
    c.send(ControlMsg::NewSession {
        name: Some(name.into()),
        launch,
        size: None,
        attach: Some(attach_params(80, 24)),
    });
    match c.expect("Attached", |m| {
        matches!(m, ControlMsg::Attached { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Attached { session, panes, .. } => (session, panes[0].pane),
        other => panic!("{other:?}"),
    }
}

fn tree2(c: &TestConn) -> Vec<TreeSession2> {
    c.send(ControlMsg::TreeRequest2 { dormant: false });
    match c.expect("SessionTree2", |m| {
        matches!(
            m,
            ControlMsg::SessionTree2 { .. } | ControlMsg::Error { .. }
        )
    }) {
        ControlMsg::SessionTree2 {
            sessions,
            truncated,
        } => {
            assert!(!truncated);
            sessions
        }
        other => panic!("{other:?}"),
    }
}

fn pane_of(sessions: &[TreeSession2], p: PaneId) -> Option<TreePane2> {
    sessions
        .iter()
        .flat_map(|s| s.tabs.iter().flat_map(|t| t.panes.iter()))
        .find(|x| x.pane.pane == p)
        .cloned()
}

#[test]
fn a_live_pane_has_its_folder_program_and_size_and_no_exit() {
    let (td, log) = daemon("");
    let owner = td.connect();
    let (sid, p) = session(&owner, "work");
    td.scripts().set_program_running(p, Some(false));
    td.scripts()
        .set_process_cwd(p, Some(abs_path("/srv/project")));
    td.scripts().output(p, b"\x1b]2;my title\x07$ ");
    eventually("the title", || {
        pane_of(&tree2(&owner), p).is_some_and(|f| f.pane.title == "my title")
    });
    let before = log.0.lock().unwrap().len();
    let sessions = tree2(&owner);
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].info.id, sid);
    let f = pane_of(&sessions, p).expect("the pane");
    // A scripted pane has no process: no id, and its name only because
    // nothing else runs in it.
    assert_eq!(f.pid, None);
    assert_eq!(f.pane.cwd.as_deref(), Some(abs("/srv/project").as_str()));
    assert_eq!(f.pane.program, "script");
    assert_eq!(f.pane.running, Some(false));
    assert!(f.pane.focused);
    assert_eq!((f.pane.cols, f.pane.rows), (80, 24));
    assert_eq!(f.exit, None);
    assert!(!f.held && !f.pane.exited);
    // Nothing is written to the access log for a tree.
    assert_eq!(log.0.lock().unwrap().len(), before);
}

/// A shell that started in a folder and moved without telling (no shell
/// integration) is listed where it is now, as the service saves it; where
/// the system does not tell, or tells a folder since removed, the folder
/// it started in.
#[test]
fn a_pane_is_listed_where_its_program_is_now_not_where_it_started() {
    let (td, _) = daemon("");
    let owner = td.connect();
    let launch = Launch {
        cwd: Some(abs("/srv/start")),
        ..Launch::default()
    };
    let (_, p) = session_in(&owner, "work", launch);
    assert_eq!(
        td.scripts().request(p).cwd.as_deref(),
        Some(abs_path("/srv/start").as_path())
    );
    // A connection per tree: each one has the tree's rate to itself.
    let cwd = || pane_of(&tree2(&td.connect()), p).unwrap().pane.cwd;
    assert_eq!(cwd().as_deref(), Some(abs("/srv/start").as_str()));
    td.scripts()
        .set_process_cwd(p, Some(abs_path("/srv/moved")));
    assert_eq!(cwd().as_deref(), Some(abs("/srv/moved").as_str()));
    if cfg!(target_os = "linux") {
        td.scripts()
            .set_process_cwd(p, Some(abs_path("/srv/moved (deleted)")));
        assert_eq!(cwd().as_deref(), Some(abs("/srv/start").as_str()));
    }
    td.scripts().set_process_cwd(p, None);
    assert_eq!(cwd().as_deref(), Some(abs("/srv/start").as_str()));
}

/// A new tab without a folder of its own starts where the focused pane's
/// program is now, not where that pane started.
#[test]
fn a_new_tab_inherits_the_folder_the_program_is_in_now() {
    use crabitty_session_proto::intent::{Intent, IntentOutcome};
    let (td, _) = daemon("");
    let owner = td.connect();
    let launch = Launch {
        cwd: Some(abs("/srv/start")),
        ..Launch::default()
    };
    let (_, p) = session_in(&owner, "work", launch);
    let new_tab = |id: u64| {
        owner.send(ControlMsg::Intent {
            id,
            rev: 0,
            intent: Intent::NewTab(Launch::default()),
        });
        match owner.expect(
            "IntentResult",
            |m| matches!(m, ControlMsg::IntentResult { id: x, .. } if *x == id),
        ) {
            ControlMsg::IntentResult { outcome, .. } => {
                assert!(
                    matches!(outcome, IntentOutcome::Applied { .. }),
                    "{outcome:?}"
                );
            }
            _ => unreachable!(),
        }
        let q = *td.scripts().started().last().unwrap();
        td.scripts().request(q).cwd
    };
    td.scripts()
        .set_process_cwd(p, Some(abs_path("/srv/moved")));
    assert_eq!(
        new_tab(1).as_deref(),
        Some(abs_path("/srv/moved").as_path())
    );
}

#[test]
fn a_program_that_runs_or_is_unknown_is_not_named_from_the_start() {
    let (td, _) = daemon("");
    let owner = td.connect();
    let (_, p) = session(&owner, "work");
    for running in [Some(true), None] {
        td.scripts().set_program_running(p, running);
        let f = pane_of(&tree2(&owner), p).unwrap();
        // The system tells no name here; the started program's would be
        // a guess.
        assert_eq!(f.pane.program, "", "{running:?}");
        assert_eq!(f.pane.running, running);
    }
}

#[test]
fn a_held_pane_says_how_its_program_ended() {
    let (td, _) = daemon("shell.on_exit = \"hold\"\n");
    let owner = td.connect();
    let (_, p) = session(&owner, "work");
    td.scripts().exit(p, 3);
    eventually("the held pane", || {
        pane_of(&tree2(&owner), p).is_some_and(|f| f.held)
    });
    let f = pane_of(&tree2(&owner), p).unwrap();
    assert_eq!(
        f.exit,
        Some(ExitDoc {
            code: Some(3),
            signal: None
        })
    );
    assert!(f.pane.exited);
    // The program that ended is the one the pane started.
    assert_eq!(f.pane.program, "script");
    assert_eq!(f.pane.running, Some(false));
}

#[test]
fn a_guest_sees_only_its_sessions_and_no_process_id_or_folder() {
    let (td, _) = daemon("");
    let owner = td.connect();
    let (shared, p) = session(&owner, "shared");
    let owner2 = td.connect();
    let (_, q) = session(&owner2, "private");
    for x in [p, q] {
        td.scripts().set_program_running(x, Some(false));
        td.scripts()
            .set_process_cwd(x, Some(abs_path("/home/owner")));
    }
    let guest = td.connect_guest(ClientKind::Ctl, Role::ReadOnly, &["shared"]);
    let sessions = tree2(&guest);
    assert_eq!(
        sessions.iter().map(|s| s.info.id).collect::<Vec<_>>(),
        [shared]
    );
    assert!(pane_of(&sessions, q).is_none());
    let f = pane_of(&sessions, p).unwrap();
    assert_eq!((f.pid, f.pane.cwd.as_deref()), (None, None));
    assert_eq!(f.pane.program, "script");
    // The owner is told the folder.
    let f = pane_of(&tree2(&owner), p).unwrap();
    assert_eq!(f.pane.cwd.as_deref(), Some(abs("/home/owner").as_str()));
}

#[test]
fn over_the_cap_folders_and_programs_go_before_sessions() {
    use crabitty_session_proto::intent::SizePolicy;
    use crabitty_session_proto::msg::SessionInfo;
    let pane = |n: u64| TreePane2 {
        pane: TreePane {
            pane: PaneId(n),
            title: "t".into(),
            cwd: Some("/x".repeat(2000)),
            program: "prog".into(),
            cols: 80,
            rows: 24,
            focused: true,
            running: Some(false),
            exited: false,
            command_since_ms: None,
        },
        pid: Some(7),
        exit: None,
        held: false,
    };
    let session = |id: u64| TreeSession2 {
        info: SessionInfo {
            id: SessionId(id),
            name: format!("s{id}"),
            tabs: 1,
            panes: 1,
            cols: 80,
            rows: 24,
            policy: SizePolicy::Smallest,
            clients: 0,
            created_ms: 0,
            last_attached_ms: None,
            dormant: false,
            tmux: false,
            last_active_ms: None,
            running: false,
        },
        tabs: vec![crabitty_session_proto::automation::TreeTab2 {
            tab: crabitty_session_proto::ids::TabId(1),
            name: None,
            active: true,
            panes: vec![pane(id)],
        }],
        parked: Vec::new(),
    };
    let all: Vec<TreeSession2> = (1..=4).map(session).collect();
    let (kept, cut) = fit2(all.clone(), usize::MAX);
    assert!(!cut);
    assert_eq!(kept, all);
    // Room for every session without its folders.
    let (kept, cut) = fit2(all.clone(), 2000);
    assert!(cut);
    assert_eq!(kept.len(), 4);
    assert!(kept.iter().all(|s| s.tabs[0].panes[0].pane.cwd.is_none()));
    assert!(kept.iter().all(|s| s.tabs[0].panes[0].pid == Some(7)));
    // Less: sessions go from the end.
    let (kept, cut) = fit2(all, 120);
    assert!(cut);
    assert!(kept.len() < 4);
    assert!(
        crabitty_session_proto::automation::tree2_body_len(&kept, true) <= 120,
        "{kept:?}"
    );
}
