//! Managing layouts from a program that drives sessions, through the
//! actor: closes of panes, tabs and sessions with nobody attached, with a
//! client attached, of a held pane and of a parked one; new tabs and
//! splits that are shown or not; a new session with its ids, its fixed
//! size and its own end of panes; forgetting; and who may do it. Scripted
//! panes, in-process connections (the reader's tables are pinned in
//! `tests/guest_tables.rs`). A close with a grace ends real processes and
//! is tested end to end (`crates/session/tests/manage_commands.rs`).

use std::time::Duration;

use crabitty_session_proto::Message;
use crabitty_session_proto::automation::{GRACE_MAX_MS, ManageOp, PaneOnExit, SplitAxis};
use crabitty_session_proto::control::Rights;
use crabitty_session_proto::features;
use crabitty_session_proto::ids::{PaneId, SessionId, TabId};
use crabitty_session_proto::intent::{Intent, IntentOutcome, Launch, ParkReason, SizePolicy};
use crabitty_session_proto::layout::LayoutDoc;
use crabitty_session_proto::msg::{
    Area, ClientKind, ControlMsg, ErrorCode, Role, SessionInfo, SessionTarget,
};
use crabitty_session_proto::overview::TreeSession;

use super::{NO_SUCH_DORMANT, NO_SUCH_PANE, NOT_A_COMMAND};
use crate::actor::FORBIDDEN_ADMIN;
use crate::testing::{TestConn, TestDaemon, TestEvent, TestOptions, attach_params, eventually};

const QUIET: Duration = Duration::from_millis(300);

fn daemon(toml: &str) -> TestDaemon {
    TestDaemon::start_with(TestOptions {
        scripted: true,
        config_toml: format!("sessiond.control.default_rights = [\"read_screen\"]\n{toml}"),
        ..TestOptions::default()
    })
    .unwrap()
}

/// A command's connection of the owner.
fn ctl(td: &TestDaemon) -> TestConn {
    td.connect_as(ClientKind::Ctl, features::OFFERED, Role::ReadWrite)
}

type Answer = Result<ControlMsg, (ErrorCode, String)>;

fn ask(c: &TestConn, m: ControlMsg) -> Answer {
    c.send(m);
    match c.expect("the answer", |m| {
        matches!(
            m,
            ControlMsg::ManageDone { .. }
                | ControlMsg::Created2 { .. }
                | ControlMsg::ForgetDone { .. }
                | ControlMsg::Error { .. }
        )
    }) {
        ControlMsg::Error { code, message, .. } => Err((code, message)),
        m => Ok(m),
    }
}

/// A new session with its ids.
fn new2(
    c: &TestConn,
    name: &str,
    size: Option<Area>,
    on_exit: Option<PaneOnExit>,
) -> (SessionId, TabId, PaneId) {
    match ask(
        c,
        ControlMsg::NewSession2 {
            name: Some(name.into()),
            launch: Launch::default(),
            size,
            on_exit,
        },
    ) {
        Ok(ControlMsg::Created2 {
            session,
            name: got,
            tab,
            pane,
        }) => {
            assert_eq!(got, name);
            (session, tab, pane)
        }
        other => panic!("{other:?}"),
    }
}

/// `ManageDone`'s tab, pane and whether the session ended.
type Done = (Option<TabId>, Option<PaneId>, bool);

fn manage(c: &TestConn, session: SessionId, op: ManageOp) -> Result<Done, (ErrorCode, String)> {
    match ask(c, ControlMsg::ManageLayout { session, op })? {
        ControlMsg::ManageDone {
            session: s,
            tab,
            pane,
            session_ended,
        } => {
            assert_eq!(s, session);
            Ok((tab, pane, session_ended))
        }
        other => panic!("{other:?}"),
    }
}

fn split(c: &TestConn, session: SessionId, pane: PaneId, select: bool) -> (TabId, PaneId) {
    split_on(c, session, pane, SplitAxis::Beside, select)
}

fn split_on(
    c: &TestConn,
    session: SessionId,
    pane: PaneId,
    axis: SplitAxis,
    select: bool,
) -> (TabId, PaneId) {
    let (tab, made, ended) = manage(
        c,
        session,
        ManageOp::Split {
            pane,
            axis,
            launch: Launch::default(),
            select,
        },
    )
    .unwrap();
    assert!(!ended);
    (tab.unwrap(), made.unwrap())
}

fn tree(c: &TestConn, sid: SessionId) -> Option<TreeSession> {
    c.send(ControlMsg::TreeRequest { dormant: false });
    match c.expect("SessionTree", |m| {
        matches!(m, ControlMsg::SessionTree { .. })
    }) {
        ControlMsg::SessionTree { sessions, .. } => sessions.into_iter().find(|s| s.info.id == sid),
        _ => unreachable!(),
    }
}

fn panes_of(t: &TreeSession) -> Vec<PaneId> {
    t.tabs
        .iter()
        .flat_map(|x| x.panes.iter().map(|p| p.pane))
        .collect()
}

fn list(c: &TestConn) -> Vec<SessionInfo> {
    c.send(ControlMsg::ListSessions { dormant: true });
    match c.expect("SessionList", |m| {
        matches!(m, ControlMsg::SessionList { .. })
    }) {
        ControlMsg::SessionList { sessions } => sessions,
        _ => unreachable!(),
    }
}

/// A client attached to `sid`, and its first document.
fn viewer(td: &TestDaemon, sid: SessionId) -> (TestConn, LayoutDoc) {
    let v = td.connect();
    v.send(ControlMsg::Attach {
        target: SessionTarget::Id(sid),
        params: attach_params(80, 24),
    });
    match v.expect("Attached", |m| {
        matches!(m, ControlMsg::Attached { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Attached { layout, .. } => (v, layout),
        other => panic!("{other:?}"),
    }
}

/// The newest document `v` was sent since the last call, waiting for one
/// that `f` accepts.
fn doc_where(v: &TestConn, what: &str, f: impl Fn(&LayoutDoc) -> bool) -> LayoutDoc {
    loop {
        match v.recv_control(Duration::from_secs(10)) {
            Some(ControlMsg::LayoutUpdate { doc }) if f(&doc) => {
                // Later documents of the same change, if any.
                let mut last = doc;
                for e in v.drain(QUIET) {
                    if let TestEvent::Msg(Message::Control(ControlMsg::LayoutUpdate { doc })) = e {
                        last = doc;
                    }
                }
                return last;
            }
            Some(_) => {}
            None => panic!("no document with {what}"),
        }
    }
}

fn doc_panes(d: &LayoutDoc) -> Vec<PaneId> {
    d.tabs.iter().flat_map(|t| t.root.panes()).collect()
}

// --------------------------------------------------------------- closing

#[test]
fn a_pane_closes_with_nobody_attached_and_the_last_one_ends_the_session() {
    let td = daemon("");
    let c = ctl(&td);
    let (sid, tab, p1) = new2(&c, "solo", None, None);
    let (t2, p2) = split(&c, sid, p1, true);
    assert_eq!(t2, tab);
    // The pane goes; its tab stays and is named.
    assert_eq!(
        manage(
            &c,
            sid,
            ManageOp::ClosePane {
                pane: p2,
                grace_ms: 0
            }
        ),
        Ok((Some(tab), Some(p2), false))
    );
    assert!(td.scripts().terminated(p2));
    assert_eq!(panes_of(&tree(&c, sid).unwrap()), [p1]);
    // Again: no such pane (3 for the command).
    let gone = manage(
        &c,
        sid,
        ManageOp::ClosePane {
            pane: p2,
            grace_ms: 0,
        },
    );
    assert_eq!(gone, Err((ErrorCode::NotFound, NO_SUCH_PANE.into())));
    // The last pane takes its tab and the session.
    assert_eq!(
        manage(
            &c,
            sid,
            ManageOp::ClosePane {
                pane: p1,
                grace_ms: 0
            }
        ),
        Ok((None, Some(p1), true))
    );
    assert!(tree(&c, sid).is_none());
    assert!(list(&c).iter().all(|s| s.id != sid));
    // A grace over its cap is refused before anything closes.
    let (sid, _, p) = new2(&c, "again", None, None);
    let over = manage(
        &c,
        sid,
        ManageOp::ClosePane {
            pane: p,
            grace_ms: GRACE_MAX_MS + 1,
        },
    );
    assert_eq!(over.unwrap_err().0, ErrorCode::Invalid);
    assert_eq!(panes_of(&tree(&c, sid).unwrap()), [p]);
}

// Broken, a program that asks for a tab or a split gets the id of a pane in
// which nothing runs, as if it had worked, or the session keeps that pane.
#[test]
fn a_program_that_cannot_start_leaves_the_session_as_it_was() {
    let td = daemon("");
    let c = ctl(&td);
    let (sid, tab, p1) = new2(&c, "kept", None, None);
    let (_, p2) = split(&c, sid, p1, true);
    let (v, before) = viewer(&td, sid);
    for (op, what) in [
        (
            ManageOp::NewTab {
                launch: Launch::default(),
                title: Some("never".into()),
                select: true,
            },
            "the tab did not open: no such program",
        ),
        (
            ManageOp::Split {
                pane: p1,
                axis: SplitAxis::Below,
                launch: Launch::default(),
                select: true,
            },
            "the pane was not split: no such program",
        ),
    ] {
        td.scripts().fail_next_spawn("no such program");
        assert_eq!(
            manage(&c, sid, op),
            Err((ErrorCode::Failed, what.to_owned()))
        );
        assert_eq!(panes_of(&tree(&c, sid).unwrap()), [p1, p2], "{what}");
    }
    // The next one works, and the viewer sees the old panes and that one.
    let (tab2, p3, _) = manage(
        &c,
        sid,
        ManageOp::NewTab {
            launch: Launch::default(),
            title: None,
            select: false,
        },
    )
    .unwrap();
    let doc = doc_where(&v, "the third pane", |d| {
        doc_panes(d).contains(&p3.unwrap())
    });
    assert_eq!(doc_panes(&doc), [p1, p2, p3.unwrap()]);
    assert_eq!(doc.tabs.len(), 2);
    assert_eq!((doc.active_tab, before.active_tab), (tab, tab));
    assert_ne!(tab2, Some(tab));
}

#[test]
fn an_attached_client_sees_the_pane_and_the_tab_go_as_at_a_persons_close() {
    let td = daemon("");
    let c = ctl(&td);
    let (sid, tab1, p1) = new2(&c, "seen", None, None);
    let (_, p2) = split(&c, sid, p1, true);
    let (v, doc) = viewer(&td, sid);
    assert_eq!(doc_panes(&doc).len(), 2);
    manage(
        &c,
        sid,
        ManageOp::ClosePane {
            pane: p2,
            grace_ms: 0,
        },
    )
    .unwrap();
    let doc = doc_where(&v, "one pane", |d| doc_panes(d) == [p1]);
    assert_eq!(doc.tabs.len(), 1);
    // The viewer is still attached: a tab added from outside shows up.
    let (tab2, p3, _) = manage(
        &c,
        sid,
        ManageOp::NewTab {
            launch: Launch::default(),
            title: None,
            select: true,
        },
    )
    .unwrap();
    let doc = doc_where(&v, "two tabs", |d| d.tabs.len() == 2);
    assert_eq!(doc.active_tab, tab2.unwrap());
    assert!(doc_panes(&doc).contains(&p3.unwrap()));
    // The tab goes as a whole.
    assert_eq!(
        manage(
            &c,
            sid,
            ManageOp::CloseTab {
                tab: tab2.unwrap(),
                grace_ms: 0
            }
        ),
        Ok((tab2, None, false))
    );
    let doc = doc_where(&v, "one tab", |d| d.tabs.len() == 1);
    assert_eq!(doc.active_tab, tab1);
    // The session as a whole: the viewer is told it ended.
    assert_eq!(
        manage(&c, sid, ManageOp::CloseSession { grace_ms: 0 }),
        Ok((None, None, true))
    );
    eventually("the viewer's farewell", || {
        v.drain(Duration::from_millis(50)).iter().any(|e| {
            matches!(
                e,
                TestEvent::Msg(Message::Control(ControlMsg::Bye { .. })) | TestEvent::Closed
            )
        })
    });
    assert!(tree(&c, sid).is_none());
}

#[test]
fn a_held_pane_and_a_parked_pane_close_too() {
    let td = daemon("shell.on_exit = \"hold\"\n");
    let c = ctl(&td);
    let (sid, tab, p1) = new2(&c, "kept", None, None);
    let (_, p2) = split(&c, sid, p1, true);
    // Held: its program ended and the pane stays.
    td.scripts().exit(p2, 3);
    eventually("the held pane", || {
        tree(&c, sid).is_some_and(|t| t.tabs[0].panes.iter().any(|p| p.pane == p2 && p.exited))
    });
    assert_eq!(
        manage(
            &c,
            sid,
            ManageOp::ClosePane {
                pane: p2,
                grace_ms: 0
            }
        ),
        Ok((Some(tab), Some(p2), false))
    );
    assert_eq!(panes_of(&tree(&c, sid).unwrap()), [p1]);
    // Parked by a person: closed from outside it leaves the tray.
    let (_, p3) = split(&c, sid, p1, true);
    let (v, _) = viewer(&td, sid);
    v.send(ControlMsg::Intent {
        id: 1,
        rev: 0,
        intent: Intent::Park {
            pane: p3,
            reason: ParkReason::User,
        },
    });
    v.expect("the park", |m| {
        matches!(
            m,
            ControlMsg::IntentResult {
                outcome: IntentOutcome::Applied { .. },
                ..
            }
        )
    });
    assert_eq!(tree(&c, sid).unwrap().parked.len(), 1);
    assert_eq!(
        manage(
            &c,
            sid,
            ManageOp::ClosePane {
                pane: p3,
                grace_ms: 0
            }
        ),
        Ok((None, Some(p3), false))
    );
    let t = tree(&c, sid).unwrap();
    assert!(t.parked.is_empty());
    assert_eq!(panes_of(&t), [p1]);
    assert!(td.scripts().terminated(p3));
}

// --------------------------------------------------------------- new tab, split

#[test]
fn a_new_tab_goes_last_with_its_title_and_shows_only_when_asked() {
    let td = daemon("");
    let c = ctl(&td);
    let (sid, tab1, _) = new2(&c, "tabs", None, None);
    let (v, _) = viewer(&td, sid);
    let (t2, _, _) = manage(
        &c,
        sid,
        ManageOp::NewTab {
            launch: Launch::default(),
            title: None,
            select: true,
        },
    )
    .unwrap();
    let doc = doc_where(&v, "two tabs", |d| d.tabs.len() == 2);
    assert_eq!(doc.active_tab, t2.unwrap());
    // Back on the first tab, then a tab added without being shown: it is
    // the last one, has its name, and the client's tab stays.
    v.send(ControlMsg::Intent {
        id: 2,
        rev: 0,
        intent: Intent::GotoTab { tab: tab1 },
    });
    let _ = doc_where(&v, "the first tab", |d| d.active_tab == tab1);
    let (t3, p3, ended) = manage(
        &c,
        sid,
        ManageOp::NewTab {
            launch: Launch::default(),
            title: Some("logs".into()),
            select: false,
        },
    )
    .unwrap();
    assert!(!ended);
    let doc = doc_where(&v, "three tabs", |d| d.tabs.len() == 3);
    assert_eq!(doc.active_tab, tab1);
    let last = doc.tabs.last().unwrap();
    assert_eq!((Some(last.id), last.name.as_deref()), (t3, Some("logs")));
    assert_eq!(last.root.panes(), [p3.unwrap()]);
    // The ids are the ones the tree lists.
    let t = tree(&c, sid).unwrap();
    assert_eq!(t.tabs.last().map(|x| x.tab), t3);
    assert!(panes_of(&t).contains(&p3.unwrap()));
}

#[test]
fn a_split_shows_and_focuses_only_when_asked() {
    let td = daemon("");
    let c = ctl(&td);
    let (sid, tab1, p1) = new2(&c, "splits", None, None);
    let (v, _) = viewer(&td, sid);
    // Shown: the new pane has the focus.
    let (_, p2) = split(&c, sid, p1, true);
    let doc = doc_where(&v, "two panes", |d| doc_panes(d).len() == 2);
    assert_eq!(doc.tabs[0].focused, p2);
    // Not shown: the focus stays on p2.
    let (_, p3) = split_on(&c, sid, p1, SplitAxis::Below, false);
    let doc = doc_where(&v, "three panes", |d| doc_panes(d).len() == 3);
    assert_eq!(doc.tabs[0].focused, p2);
    // A split of a pane in a hidden tab, not shown: the active tab and that
    // tab's focus stay.
    let (tab2, _, _) = manage(
        &c,
        sid,
        ManageOp::NewTab {
            launch: Launch::default(),
            title: None,
            select: true,
        },
    )
    .unwrap();
    let _ = doc_where(&v, "two tabs", |d| d.tabs.len() == 2);
    let (t, p4) = split(&c, sid, p3, false);
    assert_ne!(p4, p3);
    assert_eq!(t, tab1);
    let doc = doc_where(&v, "four panes in the first tab", |d| {
        d.tabs[0].root.panes().len() == 4
    });
    assert_eq!(doc.active_tab, tab2.unwrap());
    assert_eq!(doc.tabs[0].focused, p2);
    assert!(doc.tabs[0].root.panes().contains(&p4));
    // Shown: its tab comes forward with the new pane focused.
    let (_, p5) = split_on(&c, sid, p1, SplitAxis::Below, true);
    let doc = doc_where(&v, "the first tab shown", |d| d.active_tab == tab1);
    assert_eq!(doc.tabs[0].focused, p5);
    // A parked pane cannot be split.
    v.send(ControlMsg::Intent {
        id: 3,
        rev: 0,
        intent: Intent::Park {
            pane: p5,
            reason: ParkReason::User,
        },
    });
    let _ = doc_where(&v, "the parked pane", |d| !d.tray.is_empty());
    let r = manage(
        &c,
        sid,
        ManageOp::Split {
            pane: p5,
            axis: SplitAxis::Below,
            launch: Launch::default(),
            select: true,
        },
    );
    assert_eq!(r.unwrap_err().0, ErrorCode::Invalid);
}

// --------------------------------------------------------------- new session

#[test]
fn a_new_session_has_its_ids_its_fixed_size_and_holds_its_panes() {
    let td = daemon("");
    let c = ctl(&td);
    let (sid, tab, p1) = new2(
        &c,
        "agent",
        Some(Area {
            cols: 220,
            rows: 60,
        }),
        Some(PaneOnExit::Hold),
    );
    let t = tree(&c, sid).unwrap();
    assert_eq!(t.tabs[0].tab, tab);
    assert_eq!(panes_of(&t), [p1]);
    let info = list(&c).into_iter().find(|s| s.id == sid).unwrap();
    assert_eq!(
        (info.cols, info.rows, info.policy),
        (
            220,
            60,
            SizePolicy::Fixed {
                cols: 220,
                rows: 60
            }
        )
    );
    // A smaller window attached does not change it.
    let (_v, doc) = viewer(&td, sid);
    assert_eq!((doc.cols, doc.rows), (220, 60));
    // The service holds on exit nowhere else (`shell.on_exit` is close),
    // but this session's panes stay, a later split's too.
    let (_, p2) = split(&c, sid, p1, false);
    td.scripts().exit(p1, 0);
    td.scripts().exit(p2, 1);
    eventually("both panes held", || {
        tree(&c, sid).is_some_and(|t| {
            let all: Vec<_> = t.tabs.iter().flat_map(|x| x.panes.iter()).collect();
            all.len() == 2 && all.iter().all(|p| p.exited)
        })
    });

    // hold-on-error: a clean end closes, a failure holds.
    let (sid, _, q1) = new2(&c, "careful", None, Some(PaneOnExit::HoldOnError));
    let (_, q2) = split(&c, sid, q1, false);
    td.scripts().exit(q2, 0);
    eventually("the clean pane gone", || {
        tree(&c, sid).is_some_and(|t| panes_of(&t) == [q1])
    });
    td.scripts().exit(q1, 2);
    eventually("the failed pane held", || {
        tree(&c, sid).is_some_and(|t| t.tabs[0].panes[0].exited)
    });

    // A size out of range and a taken name are refused.
    let bad = ask(
        &c,
        ControlMsg::NewSession2 {
            name: None,
            launch: Launch::default(),
            size: Some(Area { cols: 0, rows: 5 }),
            on_exit: None,
        },
    );
    assert_eq!(bad.unwrap_err().0, ErrorCode::Invalid);
    let taken = ask(
        &c,
        ControlMsg::NewSession2 {
            name: Some("agent".into()),
            launch: Launch::default(),
            size: None,
            on_exit: None,
        },
    );
    assert_eq!(taken.unwrap_err().0, ErrorCode::Exists);
}

// --------------------------------------------------------------- forget

#[test]
fn forget_never_touches_a_live_session() {
    let td = daemon("");
    let c = ctl(&td);
    let (sid, _, _) = new2(&c, "live", None, None);
    for target in [
        SessionTarget::Id(sid),
        SessionTarget::Name("live".into()),
        SessionTarget::Name("=live".into()),
        SessionTarget::MostRecent,
    ] {
        assert_eq!(
            ask(&c, ControlMsg::ForgetDormant { target }),
            Err((ErrorCode::NotFound, NO_SUCH_DORMANT.into()))
        );
    }
    assert!(tree(&c, sid).is_some());
}

// --------------------------------------------------------------- who may

#[test]
fn only_the_owners_commands_and_admin_devices_may_manage() {
    let td = daemon("");
    let c = ctl(&td);
    let (sid, _, p1) = new2(&c, "shared", None, None);
    let close = ManageOp::ClosePane {
        pane: p1,
        grace_ms: 0,
    };
    let requests = || {
        [
            ControlMsg::ManageLayout {
                session: sid,
                op: close.clone(),
            },
            ControlMsg::NewSession2 {
                name: None,
                launch: Launch::default(),
                size: None,
                on_exit: None,
            },
            ControlMsg::ForgetDormant {
                target: SessionTarget::Name("x".into()),
            },
        ]
    };
    let refused = |who: &TestConn, message: &str| {
        for m in requests() {
            let r = ask(who, m.clone());
            assert_eq!(r, Err((ErrorCode::Forbidden, message.into())), "{m:?}");
        }
    };
    // A read-write device that is not an admin.
    let device = td.connect_peer(ClientKind::Ctl, features::OFFERED, Role::ReadWrite, false);
    refused(&device, FORBIDDEN_ADMIN);
    // Another account's peer, read-write (root as a guest is one too).
    let guest = td.connect_guest(ClientKind::Ctl, Role::ReadWrite, &["shared"]);
    let r = ask(&guest, requests()[0].clone());
    assert_eq!(r.unwrap_err().0, ErrorCode::Forbidden);
    // A read-only connection of the owner.
    let ro = td.connect_as(ClientKind::Ctl, features::OFFERED, Role::ReadOnly);
    let r = ask(&ro, requests()[0].clone());
    assert_eq!(r.unwrap_err().0, ErrorCode::Forbidden);
    // A connection that is not a command's (a window's, a test's).
    refused(&td.connect(), NOT_A_COMMAND);
    // A command's connection with a control attachment open (a token's
    // program, the MCP server).
    let side = ctl(&td);
    side.send(ControlMsg::ControlOpen {
        session: SessionTarget::Id(sid),
        token: None,
        want: Rights(Rights::READ_SCREEN),
        label: "a test".into(),
    });
    side.expect("the open", |m| {
        matches!(m, ControlMsg::ControlOpened { .. })
    });
    // The actor refuses a control connection before the request reaches
    // the handler; the handler's own check stands behind it.
    refused(&side, crate::conn::CONTROL_REFUSED);
    // Nothing changed.
    assert_eq!(panes_of(&tree(&c, sid).unwrap()), [p1]);
}

// ------------------------------------------------------------ the grace

/// A stand-in for a pane's session token: what each look finds, and what
/// was asked of it.
struct FakeHeld {
    left: Vec<u32>,
    looks: std::cell::Cell<u32>,
    ends: std::cell::Cell<u32>,
}

impl FakeHeld {
    fn new(left: &[u32]) -> Self {
        Self {
            left: left.to_vec(),
            looks: std::cell::Cell::new(0),
            ends: std::cell::Cell::new(0),
        }
    }
}

impl super::Held for FakeHeld {
    fn groups(&self) -> std::io::Result<Vec<u32>> {
        self.looks.set(self.looks.get() + 1);
        Ok(self.left.clone())
    }

    fn terminate(&self) -> std::io::Result<usize> {
        self.ends.set(self.ends.get() + 1);
        Ok(self.left.len())
    }
}

/// The scripted panes of the tests above have no process, so a close
/// with a grace makes no reap there (it is run end to end with real
/// processes in `crates/session/tests/manage_commands.rs`). This pins
/// what can be pinned without one. Broken, this shows a close with a
/// grace keeping bare process ids instead of the tokens made while the
/// panes lived (then this test does not compile), or a look or an end
/// that does not go through the held tokens, an end before the grace is
/// over, or no end when it is.
#[test]
fn a_close_with_a_grace_looks_and_ends_through_the_tokens_it_holds() {
    use std::time::Instant;

    use super::{Reap, Step, reap_step};
    // What a reap holds: tokens of the panes' sessions.
    fn held(r: &Reap) -> &[crabitty_pty::SessionToken] {
        &r.sessions
    }
    let _ = held;

    let now = Instant::now();
    let later = now + Duration::from_secs(5);
    // Empty: answered, nothing ended.
    let empty = [FakeHeld::new(&[]), FakeHeld::new(&[])];
    assert_eq!(reap_step(&empty, later, now), Step::Answer);
    assert!(
        empty
            .iter()
            .all(|h| h.looks.get() == 1 && h.ends.get() == 0)
    );
    // Something still runs within the grace: wait, nothing ended.
    let running = [FakeHeld::new(&[]), FakeHeld::new(&[4242])];
    assert_eq!(reap_step(&running, later, now), Step::Wait);
    assert!(running.iter().all(|h| h.ends.get() == 0));
    assert_eq!(running[1].looks.get(), 1);
    // The grace is over: every held token ends what is left, once.
    assert_eq!(reap_step(&running, now, later), Step::Answer);
    assert!(
        running.iter().all(|h| h.ends.get() == 1),
        "not ended through each token"
    );
}

// ------------------------------------------------------------ pane moves

/// Broken, this shows a pane move from a command that ended or restarted
/// a program, changed an id, did not reach an attached client, answered
/// with another tab than the one the pane is in afterwards, or a refusal
/// that changed the layout or came back without its sentence.
#[test]
fn panes_move_to_a_tab_into_a_tab_and_swap_from_a_command() {
    let td = daemon("");
    let c = ctl(&td);
    let (sid, tab, p1) = new2(&c, "moves", None, None);
    let (_, p2) = split(&c, sid, p1, true);
    let (v, _) = viewer(&td, sid);
    // A pane to a tab of its own.
    let (t2, pane, ended) = manage(&c, sid, ManageOp::PaneToTab { pane: p2 }).unwrap();
    assert_eq!(pane, Some(p2));
    assert!(!ended);
    let t2 = t2.unwrap();
    assert_ne!(t2, tab);
    let d = doc_where(&v, "two tabs", |d| d.tabs.len() == 2);
    assert_eq!(d.tabs[1].id, t2);
    assert_eq!(d.tabs[1].root.panes(), vec![p2]);
    assert_eq!(d.active_tab, t2);
    // Back beside p1, stacked.
    let (t, _, _) = manage(
        &c,
        sid,
        ManageOp::JoinPane {
            pane: p2,
            tab,
            beside: Some(p1),
            axis: Some(SplitAxis::Below),
        },
    )
    .unwrap();
    assert_eq!(t, Some(tab));
    let d = doc_where(&v, "one tab", |d| d.tabs.len() == 1);
    assert_eq!(doc_panes(&d), vec![p1, p2]);
    // Swapped with the pane above it.
    manage(
        &c,
        sid,
        ManageOp::SwapPane {
            pane: p2,
            dir: crabitty_session_proto::intent::Dir::Up,
        },
    )
    .unwrap();
    let d = doc_where(&v, "swapped", |d| doc_panes(d) == vec![p2, p1]);
    assert_eq!(d.tabs[0].focused, p2);
    // Refusals: each with its sentence, nothing changed.
    let refusals = [
        (
            ManageOp::SwapPane {
                pane: p2,
                dir: crabitty_session_proto::intent::Dir::Up,
            },
            ErrorCode::Failed,
            "above",
        ),
        (
            ManageOp::JoinPane {
                pane: p2,
                tab,
                beside: None,
                axis: None,
            },
            ErrorCode::Failed,
            "already in that tab",
        ),
        (
            ManageOp::JoinPane {
                pane: p2,
                tab: TabId(u64::MAX),
                beside: None,
                axis: None,
            },
            ErrorCode::NotFound,
            "no such tab",
        ),
        (
            ManageOp::PaneToTab {
                pane: PaneId(u64::MAX),
            },
            ErrorCode::NotFound,
            NO_SUCH_PANE,
        ),
    ];
    for (op, code, words) in refusals {
        let r = manage(&c, sid, op.clone());
        let Err((got, m)) = r else {
            panic!("{op:?}: {r:?}")
        };
        assert_eq!(got, code, "{op:?}");
        assert!(m.contains(words), "{op:?}: {m}");
    }
    let t = tree(&c, sid).unwrap();
    assert_eq!(panes_of(&t), vec![p2, p1]);
    for p in [p1, p2] {
        assert!(!td.scripts().terminated(p), "{p:?}");
    }
    // The pane alone in its tab cannot become a tab again.
    manage(&c, sid, ManageOp::PaneToTab { pane: p2 }).unwrap();
    let r = manage(&c, sid, ManageOp::PaneToTab { pane: p2 });
    assert!(
        matches!(&r, Err((ErrorCode::Failed, m)) if m.contains("only pane of its tab")),
        "{r:?}"
    );
}
