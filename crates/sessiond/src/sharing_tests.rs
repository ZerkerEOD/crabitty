//! Sharing with other accounts, through the actor and the accept path:
//! what a change of the list does to connections that are in, the guests'
//! own limits beside the owner's, the owner's status request, and the
//! shared socket itself under a private base folder.
//!
//! The test account is the only one there is, so another account's uid
//! reaches the daemon in two ways: as an in-process connection whose peer
//! the test writes, or through `Acceptor::handle`, the accept path after
//! `accept`, which takes the peer's credentials as a value. What only a
//! real second account shows is listed in the package's report.

use std::collections::VecDeque;
use std::io::{Read as _, Write as _};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crabitty_config::sharing::{AccountState, ResolvedAccount, ShareRole, SharedAccount};
use crabitty_session_client::{Connection, HelloOptions};
use crabitty_session_proto::features;
use crabitty_session_proto::ids::{PaneId, SessionId};
use crabitty_session_proto::intent::Launch;
use crabitty_session_proto::msg::{
    ByeReason, ClientKind, ControlMsg, ErrorCode, Role, SessionTarget,
};
use crabitty_session_proto::sharing::{ShareAccountById, ShareAccountId, ShareSocket};
use crabitty_session_transport::share::PeerCred;
use crabitty_session_transport::{PeerInfo, PeerKind, Scope};

use crate::actor::InputRefusal;
use crate::msg::{AccessAction, ActorMsg};
use crate::sharing::{
    Accepted, Admit, AdmitTable, GUEST_PENDING, GUEST_PENDING_PER_UID, GUEST_PER_ACCOUNT, GUESTS,
    GUESTS_PER_SESSION, ListUpdate, SharePort, next_seq,
};
use crate::testing::{TestConn, TestDaemon, TestOptions, attach_params};

const SHORT: Duration = Duration::from_secs(5);

fn me() -> u32 {
    crate::hardening::current_euid().unwrap()
}

// ------------------------------------------------------------- helpers

fn entry(
    user: &str,
    uid: Option<u32>,
    role: ShareRole,
    sessions: Option<&[&str]>,
) -> ResolvedAccount {
    ResolvedAccount {
        user: user.into(),
        uid,
        id: uid.map(crabitty_config::sharing::AccountId::Uid),
        role,
        sessions: sessions.map(|s| s.iter().map(|n| (*n).to_owned()).collect()),
        state: if uid.is_some() {
            AccountState::Active
        } else {
            AccountState::NoSuchAccount
        },
    }
}

/// The list in force becomes `resolved` (as after an applied reload), and
/// the actor has applied it when this returns.
fn apply(td: &TestDaemon, owner: &TestConn, resolved: Vec<ResolvedAccount>) {
    td.handle().post(ActorMsg::Sharing(ListUpdate {
        seq: next_seq(),
        refresh: false,
        accounts: Vec::new(),
        resolved,
    }));
    sync(owner);
}

/// Waits until the actor has handled everything posted before.
fn sync(c: &TestConn) {
    static N: AtomicUsize = AtomicUsize::new(1);
    let nonce = N.fetch_add(1, Ordering::Relaxed) as u64;
    c.send(ControlMsg::Ping { nonce });
    c.expect(
        "Pong",
        |m| matches!(m, ControlMsg::Pong { nonce: n } if *n == nonce),
    );
}

fn peer(uid: u32, role: Role, scope: Scope) -> PeerInfo {
    PeerInfo {
        kind: PeerKind::Shared,
        admin: false,
        pid: Some(4242),
        uid: Some(uid),
        bridge_addr: None,
        device: None,
        role_ceiling: role,
        scope,
        account: Some("guest".into()),
        account_id: Some(crabitty_session_transport::AccountId::Uid(uid)),
        integrity: None,
    }
}

/// A connection of the account `uid` as the accept path would have made it
/// under `e`.
fn guest(td: &TestDaemon, uid: u32, role: Role, scope: Scope) -> TestConn {
    td.connect_with(
        ClientKind::Gui,
        features::OFFERED & crate::conn::GUEST_FEATURES,
        peer(uid, role, scope),
    )
}

fn names(s: &[&str]) -> Scope {
    Scope::Sessions(s.iter().map(|n| (*n).to_owned()).collect())
}

fn new_session(c: &TestConn, name: &str) -> SessionId {
    c.send(ControlMsg::NewSession {
        name: Some(name.into()),
        launch: Launch::default(),
        size: Some(crabitty_session_proto::msg::Area { cols: 80, rows: 24 }),
        attach: None,
    });
    match c.expect("Created", |m| {
        matches!(m, ControlMsg::Created { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Created { session, .. } => session,
        other => panic!("{other:?}"),
    }
}

/// Attaches (asking for read-write): the session and its first pane, or
/// the error.
fn try_attach(c: &TestConn, name: &str) -> Result<(SessionId, PaneId), (ErrorCode, String)> {
    c.send(ControlMsg::Attach {
        target: SessionTarget::Name(name.into()),
        params: attach_params(80, 24),
    });
    match c.expect("Attached", |m| {
        matches!(m, ControlMsg::Attached { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Attached { session, panes, .. } => Ok((session, panes[0].pane)),
        ControlMsg::Error { code, message, .. } => Err((code, message)),
        other => panic!("{other:?}"),
    }
}

fn attach(c: &TestConn, name: &str) -> (SessionId, PaneId) {
    try_attach(c, name).unwrap_or_else(|e| panic!("attach {name}: {e:?}"))
}

fn listed(c: &TestConn) -> Vec<String> {
    c.send(ControlMsg::ListSessions { dormant: false });
    match c.expect("SessionList", |m| {
        matches!(m, ControlMsg::SessionList { .. })
    }) {
        ControlMsg::SessionList { sessions } => {
            let mut v: Vec<String> = sessions.into_iter().map(|s| s.name).collect();
            v.sort();
            v
        }
        _ => unreachable!(),
    }
}

/// Told `Kicked`, then closed.
fn kicked(c: &TestConn) {
    c.expect("Bye", |m| {
        matches!(
            m,
            ControlMsg::Bye {
                reason: ByeReason::Kicked
            }
        )
    });
    assert!(c.closed_within(SHORT));
}

/// Still in: it answers.
fn alive(c: &TestConn) {
    sync(c);
}

/// The owner's status. The owner (`td.connect()`) negotiated
/// `ACCOUNT_IDS`, so the answer names accounts by identifier; every
/// account of these tests has a uid, and it is given back by uid.
fn status(
    owner: &TestConn,
) -> (
    ShareSocket,
    Vec<crabitty_session_proto::sharing::ShareAccount>,
) {
    let (socket, accounts) = status_by_id(owner);
    let accounts = accounts
        .into_iter()
        .map(|a| match a.id {
            ShareAccountId::Uid(uid) => crabitty_session_proto::sharing::ShareAccount {
                uid,
                connections: a.connections,
                attached: a.attached,
            },
            ShareAccountId::Sid(s) => panic!("an account by identifier {s}"),
        })
        .collect();
    (socket, accounts)
}

/// The status of an owner that negotiated `ACCOUNT_IDS` (`SharingStatus2`,
/// or `SharingStatus3` with `SHARE_APPLIED`).
fn status_by_id(owner: &TestConn) -> (ShareSocket, Vec<ShareAccountById>) {
    owner.send(ControlMsg::SharingStatusRequest);
    match owner.expect("SharingStatus2", |m| {
        matches!(
            m,
            ControlMsg::SharingStatus2 { .. }
                | ControlMsg::SharingStatus3 { .. }
                | ControlMsg::SharingStatus { .. }
        )
    }) {
        ControlMsg::SharingStatus2 { socket, accounts }
        | ControlMsg::SharingStatus3 {
            socket, accounts, ..
        } => (socket, accounts),
        other => panic!("the earlier answer to a client with ACCOUNT_IDS: {other:?}"),
    }
}

/// A port that records what the actor asks of it.
#[derive(Default)]
struct FakePort {
    tables: Mutex<Vec<Arc<AdmitTable>>>,
    opens: AtomicUsize,
    closes: AtomicUsize,
    fail: Mutex<VecDeque<String>>,
}

impl SharePort for FakePort {
    fn resolve(&self, accounts: &[SharedAccount]) -> Vec<ResolvedAccount> {
        crabitty_config::sharing::resolve_list(accounts, me(), &mut |u| {
            Ok(u.strip_prefix('#').and_then(|n| n.parse().ok()))
        })
    }
    fn set_table(&self, t: Arc<AdmitTable>) {
        self.tables.lock().unwrap().push(t);
    }
    fn open(&self, _h: &crate::actor::ActorHandle) -> Result<String, String> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        match self.fail.lock().unwrap().pop_front() {
            Some(r) => Err(r),
            None => Ok("/fake/s".into()),
        }
    }
    fn close(&self) {
        self.closes.fetch_add(1, Ordering::SeqCst);
    }
}

fn with_port(port: &Arc<FakePort>, limits: Option<crate::limits::DaemonLimits>) -> TestDaemon {
    TestDaemon::start_with(TestOptions {
        scripted: true,
        limits,
        ports: crate::actor::Ports {
            share: Some(Arc::clone(port) as Arc<dyn SharePort>),
            ..crate::actor::Ports::default()
        },
        ..TestOptions::default()
    })
    .unwrap()
}

// ------------------------------------------------------ the list in force

#[test]
fn another_account_comes_in_only_under_an_entry() {
    let port = Arc::new(FakePort::default());
    let td = with_port(&port, None);
    let owner = td.connect();
    new_session(&owner, "work");
    new_session(&owner, "build");
    // No list: closed at its hello.
    let g = guest(&td, 61_001, Role::ReadOnly, Scope::All);
    assert!(g.closed_within(SHORT));
    // An entry for every session: every live session, as the entry says
    // (the scope its transport claimed is replaced by the entry's).
    apply(
        &td,
        &owner,
        vec![entry("dana", Some(61_001), ShareRole::ReadOnly, None)],
    );
    let g = guest(&td, 61_001, Role::ReadOnly, names(&["nothing"]));
    assert_eq!(listed(&g), ["build", "work"]);
    // A role above the entry's in its threads' copy: closed.
    let g = guest(&td, 61_001, Role::ReadWrite, Scope::All);
    assert!(g.closed_within(SHORT));
    // The socket was asked for once, with a table that holds the uid.
    assert_eq!(port.opens.load(Ordering::SeqCst), 1);
    let last = port.tables.lock().unwrap().last().cloned().unwrap();
    assert_eq!(last.uids(), [61_001]);
}

#[test]
fn every_row_of_the_reload_table() {
    let port = Arc::new(FakePort::default());
    let td = with_port(&port, None);
    let owner = td.connect();
    new_session(&owner, "work");
    new_session(&owner, "build");
    let rw = ShareRole::ReadWrite;
    let ro = ShareRole::ReadOnly;

    // Removed.
    apply(&td, &owner, vec![entry("dana", Some(61_001), ro, None)]);
    let g = guest(&td, 61_001, Role::ReadOnly, Scope::All);
    attach(&g, "work");
    apply(&td, &owner, Vec::new());
    kicked(&g);
    // The socket goes with the last entry.
    assert_eq!(port.closes.load(Ordering::SeqCst), 1);

    // No longer resolves; resolves to another uid; its lookup failed.
    for after in [
        entry("dana", None, ro, None),
        entry("dana", Some(61_002), ro, None),
        ResolvedAccount {
            state: AccountState::LookupFailed,
            ..entry("dana", None, ro, None)
        },
    ] {
        apply(&td, &owner, vec![entry("dana", Some(61_001), ro, None)]);
        let g = guest(&td, 61_001, Role::ReadOnly, Scope::All);
        attach(&g, "work");
        apply(&td, &owner, vec![after.clone()]);
        kicked(&g);
    }

    // Lowered: closed; the next connection gets the new ceiling.
    apply(&td, &owner, vec![entry("sam", Some(61_003), rw, None)]);
    let g = guest(&td, 61_003, Role::ReadWrite, Scope::All);
    let (_, pane) = attach(&g, "work");
    assert_eq!(g.input(pane, b"x"), Ok(()));
    apply(&td, &owner, vec![entry("sam", Some(61_003), ro, None)]);
    kicked(&g);
    let g = guest(&td, 61_003, Role::ReadOnly, Scope::All);
    let (_, pane) = attach(&g, "work");
    assert_eq!(g.input(pane, b"x"), Err(InputRefusal::ReadOnly));

    // Narrowed: the connection attached outside the new scope goes, the
    // others take the new scope.
    apply(
        &td,
        &owner,
        vec![entry("kim", Some(61_004), ro, Some(&["work", "build"]))],
    );
    let a = guest(&td, 61_004, Role::ReadOnly, names(&["work", "build"]));
    let b = guest(&td, 61_004, Role::ReadOnly, names(&["work", "build"]));
    let idle = guest(&td, 61_004, Role::ReadOnly, names(&["work", "build"]));
    attach(&a, "work");
    attach(&b, "build");
    apply(
        &td,
        &owner,
        vec![entry("kim", Some(61_004), ro, Some(&["build"]))],
    );
    kicked(&a);
    alive(&b);
    assert_eq!(listed(&idle), ["build"]);
    assert_eq!(
        try_attach(&idle, "work").unwrap_err(),
        (
            ErrorCode::NotFound,
            crate::sessions::NO_SUCH_SESSION.to_owned()
        )
    );

    // Raised: the connection stays, and its next attach has the new role.
    apply(&td, &owner, vec![entry("lee", Some(61_005), ro, None)]);
    let g = guest(&td, 61_005, Role::ReadOnly, Scope::All);
    let watching = guest(&td, 61_005, Role::ReadOnly, Scope::All);
    let (_, pane) = attach(&watching, "work");
    apply(&td, &owner, vec![entry("lee", Some(61_005), rw, None)]);
    alive(&watching);
    // Attached before: stays read-only.
    assert_eq!(watching.input(pane, b"x"), Err(InputRefusal::ReadOnly));
    let (_, pane) = attach(&g, "work");
    assert_eq!(g.input(pane, b"x"), Ok(()));

    // Widened: the same connection sees more.
    apply(
        &td,
        &owner,
        vec![entry("ann", Some(61_006), ro, Some(&["work"]))],
    );
    let g = guest(&td, 61_006, Role::ReadOnly, names(&["work"]));
    assert_eq!(listed(&g), ["work"]);
    apply(&td, &owner, vec![entry("ann", Some(61_006), ro, None)]);
    assert_eq!(listed(&g), ["build", "work"]);
}

#[test]
fn an_older_list_or_a_lookup_of_another_list_changes_nothing() {
    let port = Arc::new(FakePort::default());
    let td = with_port(&port, None);
    let owner = td.connect();
    new_session(&owner, "work");
    let older = next_seq();
    let accounts = vec![SharedAccount {
        user: "#61001".into(),
        role: ShareRole::ReadOnly,
        sessions: None,
    }];
    td.handle().post(ActorMsg::Sharing(ListUpdate {
        seq: next_seq(),
        refresh: false,
        accounts: accounts.clone(),
        resolved: vec![entry("#61001", Some(61_001), ShareRole::ReadOnly, None)],
    }));
    sync(&owner);
    let g = guest(&td, 61_001, Role::ReadOnly, Scope::All);
    alive(&g);
    // A list read from an older configuration arrives late: dropped.
    td.handle().post(ActorMsg::Sharing(ListUpdate {
        seq: older,
        refresh: false,
        accounts: Vec::new(),
        resolved: Vec::new(),
    }));
    // A lookup again of a list that is not the one in force: dropped.
    td.handle().post(ActorMsg::Sharing(ListUpdate {
        seq: next_seq(),
        refresh: true,
        accounts: Vec::new(),
        resolved: Vec::new(),
    }));
    sync(&owner);
    alive(&g);
    // A lookup again of the list in force that no longer finds the name:
    // applied, the account goes.
    td.handle().post(ActorMsg::Sharing(ListUpdate {
        seq: next_seq(),
        refresh: true,
        accounts,
        resolved: vec![entry("#61001", None, ShareRole::ReadOnly, None)],
    }));
    kicked(&g);
}

/// The accounts the daemon admits become `want` (a lookup posts from a
/// thread of its own).
fn admitted_become(owner: &TestConn, want: &[u32]) {
    let until = std::time::Instant::now() + SHORT;
    loop {
        let got: Vec<u32> = status(owner).1.iter().map(|a| a.uid).collect();
        if got == want {
            return;
        }
        assert!(std::time::Instant::now() < until, "{got:?}, not {want:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_reload_while_the_daemon_starts_is_not_lost() {
    let port = Arc::new(FakePort::default());
    let td = with_port(&port, None);
    let owner = td.connect();
    let list = |uid: u32| {
        vec![SharedAccount {
            user: format!("#{uid}"),
            role: ShareRole::ReadOnly,
            sessions: None,
        }]
    };
    let watch = || crate::sharing::ShareWatch::new(Arc::clone(&port) as Arc<dyn SharePort>);
    // The start read a list; a reload brings another before the actor can
    // be reached: the start's first lookup is of the reload's list.
    let w = watch();
    let actor = std::sync::OnceLock::new();
    let read = next_seq();
    w.reloaded(&actor, list(61_902));
    assert_eq!(status(&owner).1, Vec::new(), "nothing posted yet");
    let _ = actor.set(td.handle().clone());
    w.started(td.handle(), read, list(61_901));
    admitted_become(&owner, &[61_902]);
    // With the actor reachable the watcher posts the list itself, and
    // nothing waits for a start.
    w.reloaded(&actor, list(61_903));
    admitted_become(&owner, &[61_903]);
    w.started(td.handle(), read, list(61_901));
    sync(&owner);
    std::thread::sleep(Duration::from_millis(200));
    admitted_become(&owner, &[61_903]);
    // No reload while it started: the list the daemon was started with.
    let w = watch();
    w.started(td.handle(), next_seq(), list(61_904));
    admitted_become(&owner, &[61_904]);
}

// ---------------------------------------------------------------- limits

#[test]
fn guests_have_their_own_connection_limits_and_take_none_of_the_owners() {
    let port = Arc::new(FakePort::default());
    let limits = crate::limits::DaemonLimits {
        clients: 2,
        ..crate::limits::DaemonLimits::default()
    };
    let td = with_port(&port, Some(limits));
    // The owner's connections, without the control calls (a connection
    // that could open a control attachment may come in past a full
    // client limit for that, which is not what this counts).
    let owner = || {
        td.connect_as(
            ClientKind::Test,
            features::OFFERED & !features::CONTROL,
            Role::ReadWrite,
        )
    };
    let first = owner();
    let accounts: Vec<ResolvedAccount> = (0..5)
        .map(|i| {
            entry(
                &format!("u{i}"),
                Some(61_100 + i),
                ShareRole::ReadOnly,
                None,
            )
        })
        .collect();
    apply(&td, &first, accounts);
    // Four per account; the fifth of one account is refused.
    let mut held = Vec::new();
    for _ in 0..GUEST_PER_ACCOUNT {
        let g = guest(&td, 61_100, Role::ReadOnly, Scope::All);
        alive(&g);
        held.push(g);
    }
    let over = guest(&td, 61_100, Role::ReadOnly, Scope::All);
    let e = over.expect("Error", |m| matches!(m, ControlMsg::Error { .. }));
    assert!(
        matches!(
            e,
            ControlMsg::Error {
                code: ErrorCode::Limit,
                ..
            }
        ),
        "{e:?}"
    );
    assert!(over.closed_within(SHORT));
    // Sixteen in all.
    for uid in 61_101..61_100 + (GUESTS / GUEST_PER_ACCOUNT) as u32 {
        for _ in 0..GUEST_PER_ACCOUNT {
            let g = guest(&td, uid, Role::ReadOnly, Scope::All);
            alive(&g);
            held.push(g);
        }
    }
    assert_eq!(held.len(), GUESTS);
    let over = guest(&td, 61_104, Role::ReadOnly, Scope::All);
    assert!(over.closed_within(SHORT));
    // The owner still has both of its places, and only those.
    let second = owner();
    alive(&second);
    let third = owner();
    let e = third.expect("Error", |m| matches!(m, ControlMsg::Error { .. }));
    assert!(
        matches!(
            e,
            ControlMsg::Error {
                code: ErrorCode::Limit,
                ..
            }
        ),
        "{e:?}"
    );
    // And the guests that are in stay in.
    for g in &held {
        alive(g);
    }
}

#[test]
fn guests_have_their_own_limit_on_a_session() {
    let port = Arc::new(FakePort::default());
    let limits = crate::limits::DaemonLimits {
        clients_per_session: GUESTS_PER_SESSION as u32 + 1,
        ..crate::limits::DaemonLimits::default()
    };
    let td = with_port(&port, Some(limits));
    let owner = td.connect();
    new_session(&owner, "work");
    apply(
        &td,
        &owner,
        (0..3)
            .map(|i| {
                entry(
                    &format!("u{i}"),
                    Some(61_200 + i),
                    ShareRole::ReadOnly,
                    None,
                )
            })
            .collect(),
    );
    let mut held = Vec::new();
    for i in 0..GUESTS_PER_SESSION {
        let g = guest(
            &td,
            61_200 + (i / GUEST_PER_ACCOUNT) as u32,
            Role::ReadOnly,
            Scope::All,
        );
        attach(&g, "work");
        held.push(g);
    }
    let over = guest(&td, 61_202, Role::ReadOnly, Scope::All);
    let (code, message) = try_attach(&over, "work").unwrap_err();
    assert_eq!(code, ErrorCode::Limit);
    assert!(message.contains("other accounts"), "{message}");
    // The owner attaches: guests do not count against its clients.
    attach(&owner, "work");
    // A guest counts everyone: with the session full, it is refused.
    held.pop().unwrap().close();
    sync(&owner);
    let late = guest(&td, 61_202, Role::ReadOnly, Scope::All);
    let owner2 = td.connect();
    attach(&owner2, "work");
    assert_eq!(try_attach(&late, "work").unwrap_err().0, ErrorCode::Limit);
}

#[test]
fn a_guest_does_not_keep_an_idle_daemon_alive() {
    let port = Arc::new(FakePort::default());
    let mut td = TestDaemon::start_with(TestOptions {
        scripted: true,
        exit_when_idle: Some(Duration::from_millis(300)),
        tick: Duration::from_millis(50),
        ports: crate::actor::Ports {
            share: Some(Arc::clone(&port) as Arc<dyn SharePort>),
            ..crate::actor::Ports::default()
        },
        ..TestOptions::default()
    })
    .unwrap();
    td.handle().post(ActorMsg::Sharing(ListUpdate {
        seq: next_seq(),
        refresh: false,
        accounts: Vec::new(),
        resolved: vec![entry("dana", Some(61_300), ShareRole::ReadOnly, None)],
    }));
    let g = guest(&td, 61_300, Role::ReadOnly, Scope::All);
    alive(&g);
    assert!(td.wait_stopped(Duration::from_secs(10)).is_some());
    // On the way out the shared socket was removed.
    assert!(port.closes.load(Ordering::SeqCst) >= 1);
}

// ---------------------------------------------------------------- status

#[test]
fn the_owner_asks_for_the_state_and_nobody_else_may() {
    let port = Arc::new(FakePort::default());
    port.fail
        .lock()
        .unwrap()
        .push_back("/b/x exists and is not ours".into());
    let td = with_port(&port, None);
    let owner = td.connect();
    // No list: off.
    assert_eq!(status(&owner), (ShareSocket::Off, Vec::new()));
    // The socket could not be made: the reason is kept; the private socket
    // and the actor run on.
    apply(
        &td,
        &owner,
        vec![entry("dana", Some(61_400), ShareRole::ReadWrite, None)],
    );
    let (socket, accounts) = status(&owner);
    assert_eq!(
        socket,
        ShareSocket::Failed {
            reason: "/b/x exists and is not ours".into()
        }
    );
    assert_eq!(accounts.len(), 1);
    // A later change of the list tries again.
    apply(
        &td,
        &owner,
        vec![
            entry("dana", Some(61_400), ShareRole::ReadWrite, None),
            entry("sam", Some(61_401), ShareRole::ReadOnly, None),
        ],
    );
    new_session(&owner, "build");
    let g = guest(&td, 61_400, Role::ReadWrite, Scope::All);
    let idle = guest(&td, 61_400, Role::ReadWrite, Scope::All);
    alive(&idle);
    attach(&g, "build");
    let (socket, accounts) = status(&owner);
    assert_eq!(
        socket,
        ShareSocket::Listening {
            path: "/fake/s".into()
        }
    );
    assert_eq!(accounts.len(), 2);
    let dana = &accounts[0];
    assert_eq!((dana.uid, dana.connections), (61_400, 2));
    assert_eq!(dana.attached.len(), 1);
    assert_eq!(dana.attached[0].session, "build");
    assert_eq!(dana.attached[0].role, Role::ReadWrite);
    assert_eq!(dana.attached[0].pid, Some(4242));
    assert!(dana.attached[0].since_ms > 0);
    assert_eq!((accounts[1].uid, accounts[1].connections), (61_401, 0));
    // A device that may write but is no admin, and a guest: refused.
    let device = td.connect_peer(ClientKind::Gui, features::OFFERED, Role::ReadWrite, false);
    device.send(ControlMsg::SharingStatusRequest);
    let e = device.expect("Error", |m| matches!(m, ControlMsg::Error { .. }));
    assert!(
        matches!(
            e,
            ControlMsg::Error {
                code: ErrorCode::Forbidden,
                ..
            }
        ),
        "{e:?}"
    );
    g.send(ControlMsg::SharingStatusRequest);
    match g.expect("Error", |m| matches!(m, ControlMsg::Error { .. })) {
        ControlMsg::Error { code, message, .. } => {
            assert_eq!(code, ErrorCode::Forbidden);
            assert_eq!(message, crate::conn::GUEST_REFUSED);
        }
        _ => unreachable!(),
    }
}

/// Broken, an owner whose command reads accounts by identifier would get
/// the answer by uid (an account named by a Windows security identifier
/// would be missing), or an older command would be sent a kind it cannot
/// read.
#[test]
fn the_status_names_accounts_by_identifier_only_to_an_owner_that_asked_for_it() {
    const SID: &str = "S-1-5-21-1-2-3-1001";
    let port = Arc::new(FakePort::default());
    let td = with_port(&port, None);
    let owner = td.connect();
    let older = td.connect_as(
        ClientKind::Ctl,
        features::OFFERED & !features::ACCOUNT_IDS,
        Role::ReadWrite,
    );
    let by_sid = ResolvedAccount {
        user: "dana".into(),
        uid: None,
        id: Some(crabitty_config::sharing::AccountId::Sid(SID.into())),
        role: ShareRole::ReadOnly,
        sessions: None,
        state: AccountState::Active,
    };
    apply(
        &td,
        &owner,
        vec![
            by_sid,
            entry("sam", Some(61_401), ShareRole::ReadOnly, None),
        ],
    );
    new_session(&owner, "build");
    let mut p = peer(0, Role::ReadOnly, Scope::All);
    p.uid = None;
    p.account = Some("dana".into());
    p.account_id = Some(crabitty_session_transport::AccountId::Sid(SID.into()));
    let g = td.connect_with(
        ClientKind::Gui,
        features::OFFERED & crate::conn::GUEST_FEATURES,
        p,
    );
    attach(&g, "build");
    // By identifier: both accounts, the one named by its identifier with
    // its connection and attachment (accounts by uid sort first).
    let (_, accounts) = status_by_id(&owner);
    assert_eq!(accounts.len(), 2, "{accounts:?}");
    assert_eq!(accounts[0].id, ShareAccountId::Uid(61_401));
    assert_eq!(accounts[0].connections, 0);
    assert_eq!(accounts[1].id, ShareAccountId::Sid(SID.into()));
    assert_eq!(accounts[1].connections, 1);
    assert_eq!(accounts[1].attached.len(), 1);
    assert_eq!(accounts[1].attached[0].session, "build");
    // By uid, to the older command: the account with a uid only.
    older.send(ControlMsg::SharingStatusRequest);
    match older.expect("SharingStatus", |m| {
        matches!(
            m,
            ControlMsg::SharingStatus { .. } | ControlMsg::SharingStatus2 { .. }
        )
    }) {
        ControlMsg::SharingStatus { accounts, .. } => {
            assert_eq!(accounts.len(), 1, "{accounts:?}");
            assert_eq!(accounts[0].uid, 61_401);
        }
        other => panic!("the new answer to a command without the bit: {other:?}"),
    }
}

// ------------------------------------------------- the socket, for real

/// A private base folder (0700) in place of `/tmp`, removed when dropped.
struct Base(PathBuf);

impl Base {
    fn new() -> Self {
        use std::os::unix::fs::DirBuilderExt as _;
        let root = crate::testing::private_root().unwrap();
        let p = root.join("b");
        std::fs::DirBuilder::new().mode(0o700).create(&p).unwrap();
        Self(p)
    }

    fn dir(&self) -> PathBuf {
        crabitty_session_transport::share::dir_for(&self.0, me())
    }
}

impl Drop for Base {
    fn drop(&mut self) {
        if let Some(root) = self.0.parent() {
            let _ = std::fs::remove_dir_all(root);
        }
    }
}

fn real(base: &Base, limits: Option<crate::limits::DaemonLimits>) -> TestDaemon {
    TestDaemon::start_with(TestOptions {
        scripted: true,
        limits,
        share_base: Some(base.0.clone()),
        share_resolver: Some(Arc::new(|a: &[SharedAccount]| {
            crabitty_config::sharing::resolve_list(a, me(), &mut |u| {
                Ok(u.strip_prefix('#').and_then(|n| n.parse().ok()))
            })
        })),
        ..TestOptions::default()
    })
    .unwrap()
}

/// What the accept path does with a connection whose peer is `uid`; the
/// other end of it.
fn accept_as(td: &TestDaemon, uid: u32) -> (Accepted, UnixStream) {
    let (a, b) = UnixStream::pair().unwrap();
    let got =
        td.share()
            .unwrap()
            .acceptor()
            .handle(td.handle(), a, Ok(PeerCred { uid, pid: Some(77) }));
    (got, b)
}

/// The other end saw nothing but the close.
fn closed_unread(mut b: UnixStream) {
    // macOS refuses the option (`EINVAL`) once the other end has closed;
    // a read then ends at once anyway.
    let _ = b.set_read_timeout(Some(SHORT));
    let mut got = Vec::new();
    b.read_to_end(&mut got).unwrap();
    assert!(got.is_empty(), "{got:?}");
}

fn hello(b: UnixStream) -> Result<Connection, crabitty_session_client::ClientError> {
    let t =
        crabitty_session_transport::share::guest_transport(b, peer(0, Role::ReadOnly, Scope::All));
    Connection::open(t, HelloOptions::new(ClientKind::Test, "0.0.0"))
}

#[test]
fn the_socket_lives_while_the_list_admits_someone() {
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
    let base = Base::new();
    let td = real(&base, None);
    let owner = td.connect();
    // Empty: no folder, no socket.
    assert!(std::fs::symlink_metadata(base.dir()).is_err());
    apply(
        &td,
        &owner,
        vec![entry("#61500", Some(61_500), ShareRole::ReadOnly, None)],
    );
    let path = base.dir().join("s");
    let (socket, _) = status(&owner);
    assert_eq!(
        socket,
        ShareSocket::Listening {
            path: path.display().to_string()
        }
    );
    let m = std::fs::symlink_metadata(&path).unwrap();
    assert!(m.file_type().is_socket());
    assert_eq!(m.mode() & 0o777, 0o666);
    assert_eq!(
        std::fs::symlink_metadata(base.dir()).unwrap().mode() & 0o777,
        0o711
    );
    // The owner's own uid through it: closed unread (the owner has the
    // private socket).
    let mut own = UnixStream::connect(&path).unwrap();
    own.set_read_timeout(Some(SHORT)).unwrap();
    let mut got = Vec::new();
    let _ = own.read_to_end(&mut got);
    assert!(got.is_empty());
    // A listed account in, then the last entry goes: the guest is told,
    // the socket and its folder are removed.
    let (Accepted::Served(_), b) = accept_as(&td, 61_500) else {
        panic!("listed");
    };
    let mut c = hello(b).unwrap();
    assert_eq!(c.list(false).unwrap().len(), 0);
    apply(&td, &owner, Vec::new());
    assert!(c.list(false).is_err());
    assert!(std::fs::symlink_metadata(base.dir()).is_err());
    assert_eq!(status(&owner).0, ShareSocket::Off);
    // Again, then the daemon stops: removed on the way out.
    apply(
        &td,
        &owner,
        vec![entry("#61500", Some(61_500), ShareRole::ReadOnly, None)],
    );
    assert!(std::fs::symlink_metadata(&path).is_ok());
    td.stop();
    assert!(std::fs::symlink_metadata(base.dir()).is_err());
}

#[test]
fn a_squatted_folder_fails_sharing_and_nothing_else() {
    let base = Base::new();
    std::fs::write(base.dir(), b"mine").unwrap();
    let td = real(&base, None);
    let owner = td.connect();
    apply(
        &td,
        &owner,
        vec![entry("#61600", Some(61_600), ShareRole::ReadOnly, None)],
    );
    match status(&owner).0 {
        ShareSocket::Failed { reason } => {
            assert!(
                reason.ends_with("exists and is not a private folder of yours"),
                "{reason}"
            );
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(std::fs::read(base.dir()).unwrap(), b"mine", "left alone");
    // The private socket works on.
    let t = crabitty_session_transport::connect_local(
        &td.endpoint(),
        crabitty_session_transport::Autostart::Never,
    )
    .unwrap();
    let mut c = Connection::open(t, HelloOptions::new(ClientKind::Test, "0.0.0")).unwrap();
    assert!(c.server().admin);
    assert!(c.list(false).is_ok());
    // Once the name is free, a change of the list makes the socket.
    std::fs::remove_file(base.dir()).unwrap();
    apply(
        &td,
        &owner,
        vec![
            entry("#61600", Some(61_600), ShareRole::ReadOnly, None),
            entry("#61601", Some(61_601), ShareRole::ReadOnly, None),
        ],
    );
    assert!(matches!(status(&owner).0, ShareSocket::Listening { .. }));
}

#[test]
fn the_accept_path_decides_by_the_peers_uid_before_reading() {
    let base = Base::new();
    let td = real(&base, None);
    let owner = td.connect();
    new_session(&owner, "work");
    new_session(&owner, "secret");
    apply(
        &td,
        &owner,
        vec![entry(
            "#61700",
            Some(61_700),
            ShareRole::ReadOnly,
            Some(&["work"]),
        )],
    );
    let acceptor = td.share().unwrap().acceptor();
    // The owner, root, an unlisted account: closed, nothing written.
    for (uid, why) in [
        (me(), Admit::Owner),
        (0, Admit::Root),
        (61_799, Admit::Unlisted),
    ] {
        let (got, b) = accept_as(&td, uid);
        assert_eq!(got, Accepted::Closed(why));
        closed_unread(b);
    }
    assert_eq!(acceptor.unlisted.load(Ordering::Relaxed), 1);
    // No credentials: closed.
    let (a, b) = UnixStream::pair().unwrap();
    assert_eq!(
        acceptor.handle(td.handle(), a, Err(std::io::Error::other("none"))),
        Accepted::NoCredentials
    );
    closed_unread(b);
    // Listed: the hello offers the guest features only, no admin, the
    // entry's role; it sees its sessions only.
    let (Accepted::Served(_), b) = accept_as(&td, 61_700) else {
        panic!("listed");
    };
    let mut c = hello(b).unwrap();
    let s = c.server().clone();
    assert!(!s.admin);
    assert_eq!(s.role_ceiling, Role::ReadOnly);
    assert_eq!(s.features & !crate::conn::GUEST_FEATURES, 0);
    assert_eq!(s.features & features::SHARING, 0);
    // The control calls are offered: on its sessions, with its entry's role.
    assert_eq!(s.features & features::CONTROL, features::CONTROL);
    let got: Vec<String> = c.list(false).unwrap().into_iter().map(|s| s.name).collect();
    assert_eq!(got, ["work"]);
    // The bridge preamble from another account: closed, no hello.
    let (Accepted::Served(_), mut b) = accept_as(&td, 61_700) else {
        panic!("listed");
    };
    b.write_all(&crabitty_session_transport::preamble::encode(Some(
        "10.0.0.1 1 10.0.0.2 22",
    )))
    .unwrap();
    closed_unread(b);
}

#[test]
fn guests_wait_for_their_hello_in_their_own_slots() {
    let base = Base::new();
    let td = real(&base, None);
    let owner = td.connect();
    apply(
        &td,
        &owner,
        (0..5)
            .map(|i| {
                entry(
                    &format!("#{}", 61_800 + i),
                    Some(61_800 + i),
                    ShareRole::ReadOnly,
                    None,
                )
            })
            .collect(),
    );
    // Connections that say nothing hold their slot.
    let mut silent = Vec::new();
    for _ in 0..GUEST_PENDING_PER_UID {
        let (got, b) = accept_as(&td, 61_800);
        assert!(matches!(got, Accepted::Served(_)));
        silent.push(b);
    }
    // A third of the same account is refused before its hello.
    let (_, mut b) = accept_as(&td, 61_800);
    // macOS refuses the option (`EINVAL`) once the other end has closed;
    // a read then ends at once anyway.
    let _ = b.set_read_timeout(Some(SHORT));
    let mut got = Vec::new();
    let _ = b.read_to_end(&mut got);
    assert!(!got.is_empty(), "a Refused before the close");
    // Eight in all.
    for uid in 61_801..61_800 + (GUEST_PENDING / GUEST_PENDING_PER_UID) as u32 {
        for _ in 0..GUEST_PENDING_PER_UID {
            let (got, b) = accept_as(&td, uid);
            assert!(matches!(got, Accepted::Served(_)));
            silent.push(b);
        }
    }
    assert_eq!(silent.len(), GUEST_PENDING);
    let (_, mut b) = accept_as(&td, 61_804);
    // macOS refuses the option (`EINVAL`) once the other end has closed;
    // a read then ends at once anyway.
    let _ = b.set_read_timeout(Some(SHORT));
    let mut got = Vec::new();
    let _ = b.read_to_end(&mut got);
    assert!(!got.is_empty(), "a Refused before the close");
    // The owner is not kept out: its own connections come in on the
    // private socket while every guest slot is held.
    for _ in 0..3 {
        let t = crabitty_session_transport::connect_local(
            &td.endpoint(),
            crabitty_session_transport::Autostart::Never,
        )
        .unwrap();
        let mut c = Connection::open(t, HelloOptions::new(ClientKind::Test, "0.0.0")).unwrap();
        assert!(c.list(false).is_ok());
    }
    drop(silent);
}

// ------------------------------------------------------------- the log

/// An access log in memory.
#[derive(Default)]
struct Log(Mutex<Vec<crate::msg::AccessRecord>>);

impl crate::msg::Persist for Log {
    fn layout_changed(
        &self,
        _s: SessionId,
        _doc: &crabitty_session_proto::layout::LayoutDoc,
        _launch: &[crate::msg::LaunchFacts],
    ) {
    }
    fn access(&self, r: crate::msg::AccessRecord) {
        self.0.lock().unwrap().push(r);
    }
}

impl Log {
    /// The records of `action`, as `(uid, detail)`; every one of them is
    /// marked `shared`.
    fn of(&self, action: AccessAction) -> Vec<(Option<u32>, String)> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.action == action)
            .inspect(|r| assert_eq!(r.transport, PeerKind::Shared, "{r:?}"))
            .map(|r| (r.uid, r.detail.clone().unwrap_or_default()))
            .collect()
    }

    fn clear(&self) {
        self.0.lock().unwrap().clear();
    }
}

fn logged(port: &Arc<FakePort>) -> (TestDaemon, Arc<Log>) {
    let log = Arc::new(Log::default());
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        ports: crate::actor::Ports {
            share: Some(Arc::clone(port) as Arc<dyn SharePort>),
            persist: Some(Arc::clone(&log) as Arc<dyn crate::msg::Persist>),
            ..crate::actor::Ports::default()
        },
        ..TestOptions::default()
    })
    .unwrap();
    (td, log)
}

#[test]
fn the_list_in_force_is_logged_at_start_and_on_every_change() {
    let port = Arc::new(FakePort::default());
    let (td, log) = logged(&port);
    let owner = td.connect();
    new_session(&owner, "work");
    let ro = ShareRole::ReadOnly;
    let rw = ShareRole::ReadWrite;
    // The first list is the list at start; an entry that counts for
    // nobody is not named.
    apply(
        &td,
        &owner,
        vec![
            entry("dana", Some(61_001), ro, None),
            entry("kim", None, ro, None),
        ],
    );
    assert_eq!(
        log.of(AccessAction::ShareAllow),
        [(Some(61_001), "at start: dana read-only all".to_owned())]
    );
    assert_eq!(
        log.of(AccessAction::ShareSocket),
        [(None, "listening /fake/s".to_owned())]
    );
    let g = guest(&td, 61_001, Role::ReadOnly, Scope::All);
    attach(&g, "work");
    log.clear();

    // Raised and narrowed: both; the connection stays.
    apply(
        &td,
        &owner,
        vec![entry("dana", Some(61_001), rw, Some(&["work"]))],
    );
    alive(&g);
    assert_eq!(
        log.of(AccessAction::ShareAllow),
        [(Some(61_001), "dana read-write sessions work".to_owned())]
    );
    assert_eq!(
        log.of(AccessAction::ShareDeny),
        [(
            Some(61_001),
            "dana every session to some; closed 0".to_owned()
        )]
    );
    log.clear();

    // Lowered: the connection is closed and counted.
    apply(
        &td,
        &owner,
        vec![entry("dana", Some(61_001), ro, Some(&["work"]))],
    );
    kicked(&g);
    assert_eq!(
        log.of(AccessAction::ShareDeny),
        [(
            Some(61_001),
            "dana role read-write to read-only; closed 1".to_owned()
        )]
    );
    assert_eq!(
        log.of(AccessAction::Detach),
        [(Some(61_001), "dana: role lowered".to_owned())]
    );
    assert!(log.of(AccessAction::ShareAllow).is_empty());
    log.clear();

    // The name resolves to another uid: the old one is denied, the new
    // one allowed.
    apply(
        &td,
        &owner,
        vec![entry("dana", Some(61_002), ro, Some(&["work"]))],
    );
    assert_eq!(
        log.of(AccessAction::ShareDeny),
        [(
            Some(61_001),
            "dana now resolves to uid 61002; closed 0".to_owned()
        )]
    );
    assert_eq!(
        log.of(AccessAction::ShareAllow),
        [(Some(61_002), "dana read-only sessions work".to_owned())]
    );
    log.clear();

    // The same list again: nothing.
    apply(
        &td,
        &owner,
        vec![entry("dana", Some(61_002), ro, Some(&["work"]))],
    );
    assert!(log.0.lock().unwrap().is_empty());

    // Empty: denied, and the socket goes.
    apply(&td, &owner, Vec::new());
    assert_eq!(
        log.of(AccessAction::ShareDeny),
        [(
            Some(61_002),
            "dana removed from the list; closed 0".to_owned()
        )]
    );
    assert_eq!(
        log.of(AccessAction::ShareSocket),
        [(None, "removed".to_owned())]
    );
}

#[test]
fn a_socket_that_cannot_be_made_is_logged_once_per_reason() {
    let port = Arc::new(FakePort::default());
    port.fail
        .lock()
        .unwrap()
        .push_back("the folder is not ours".into());
    let (td, log) = logged(&port);
    let owner = td.connect();
    apply(
        &td,
        &owner,
        vec![entry("dana", Some(61_001), ShareRole::ReadOnly, None)],
    );
    assert_eq!(
        log.of(AccessAction::ShareSocket),
        [(None, "the folder is not ours".to_owned())]
    );
}

#[test]
fn a_guests_attach_and_detach_records_keep_its_account_and_say_why() {
    let port = Arc::new(FakePort::default());
    let (td, log) = logged(&port);
    let owner = td.connect();
    new_session(&owner, "work");
    new_session(&owner, "build");
    apply(
        &td,
        &owner,
        vec![entry(
            "dana",
            Some(61_001),
            ShareRole::ReadWrite,
            Some(&["work", "build"]),
        )],
    );
    let detaches = || log.of(AccessAction::Detach);

    // Attached, then left.
    let g = guest(&td, 61_001, Role::ReadWrite, names(&["work", "build"]));
    let (sid, _) = attach(&g, "work");
    sync(&owner);
    let attached: Vec<crate::msg::AccessRecord> = log
        .0
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.action == AccessAction::Attach)
        .cloned()
        .collect();
    assert_eq!(attached.len(), 1);
    let a = &attached[0];
    assert_eq!(
        (a.transport, a.uid, a.role, a.session, a.detail.as_deref()),
        (
            PeerKind::Shared,
            Some(61_001),
            Some(Role::ReadWrite),
            Some(sid),
            Some("dana")
        )
    );
    g.send(ControlMsg::Detach);
    g.expect("Bye", |m| matches!(m, ControlMsg::Bye { .. }));
    sync(&owner);
    assert_eq!(detaches(), [(Some(61_001), "dana: left".to_owned())]);
    log.clear();

    // Kicked by the owner.
    let g = guest(&td, 61_001, Role::ReadWrite, names(&["work", "build"]));
    attach(&g, "work");
    owner.send(ControlMsg::DetachClients {
        target: SessionTarget::Name("work".into()),
        all_but_me: false,
    });
    sync(&owner);
    assert_eq!(detaches(), [(Some(61_001), "dana: kicked".to_owned())]);
    log.clear();

    // Renamed out of its scope.
    let g = guest(&td, 61_001, Role::ReadWrite, names(&["work", "build"]));
    attach(&g, "build");
    owner.send(ControlMsg::RenameSession {
        target: SessionTarget::Name("build".into()),
        name: "other".into(),
    });
    kicked(&g);
    sync(&owner);
    assert_eq!(
        detaches(),
        [(Some(61_001), "dana: out of scope after rename".to_owned())]
    );
    log.clear();

    // Its connection lost: the attachment waits for a resume, and its
    // record, written when the session ends, still names the account.
    let g = guest(&td, 61_001, Role::ReadWrite, names(&["work", "build"]));
    attach(&g, "work");
    g.drop_transport();
    sync(&owner);
    assert!(detaches().is_empty(), "it may still come back");
    owner.send(ControlMsg::KillSession {
        target: SessionTarget::Name("work".into()),
    });
    sync(&owner);
    assert_eq!(
        detaches(),
        [(Some(61_001), "dana: the session ended".to_owned())]
    );
    log.clear();

    // Removed from the list while attached.
    new_session(&owner, "work");
    let g = guest(&td, 61_001, Role::ReadWrite, names(&["work", "build"]));
    attach(&g, "work");
    apply(&td, &owner, Vec::new());
    kicked(&g);
    assert_eq!(
        detaches(),
        [(Some(61_001), "dana: removed from the list".to_owned())]
    );
    // The owner's own detach is written as before, without an account.
    log.clear();
    let o2 = td.connect();
    attach(&o2, "work");
    o2.send(ControlMsg::Detach);
    sync(&owner);
    let own: Vec<crate::msg::AccessRecord> = log
        .0
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.action == AccessAction::Detach)
        .cloned()
        .collect();
    assert_eq!(own.len(), 1);
    assert_ne!(own[0].transport, PeerKind::Shared);
    assert_eq!(own[0].detail, None);
}

#[test]
fn a_guest_that_probes_is_logged_at_most_once_a_minute() {
    let port = Arc::new(FakePort::default());
    let (td, log) = logged(&port);
    let owner = td.connect();
    new_session(&owner, "work");
    new_session(&owner, "secret");
    apply(
        &td,
        &owner,
        vec![entry(
            "dana",
            Some(61_001),
            ShareRole::ReadOnly,
            Some(&["work"]),
        )],
    );
    let g = guest(&td, 61_001, Role::ReadOnly, names(&["work"]));
    // A name that does not exist is no refusal: nothing.
    assert!(try_attach(&g, "missing").is_err());
    sync(&owner);
    assert!(log.of(AccessAction::Refused).is_empty());
    // A session it may not see: the same answer to it, one record.
    for _ in 0..50 {
        assert_eq!(
            try_attach(&g, "secret").unwrap_err(),
            (
                ErrorCode::NotFound,
                crate::sessions::NO_SUCH_SESSION.to_owned()
            )
        );
    }
    // A read-only guest's intent, and a kind its reader refused: counted
    // with the rest.
    attach(&g, "work");
    g.send(ControlMsg::Intent {
        id: 1,
        rev: 0,
        intent: crabitty_session_proto::intent::Intent::Equalize {
            tab: crabitty_session_proto::ids::TabId(0),
        },
    });
    td.handle()
        .post(ActorMsg::GuestRefused(g.id, "KillSession"));
    sync(&owner);
    let r = log.of(AccessAction::Refused);
    assert_eq!(
        r,
        [(
            Some(61_001),
            "dana: asked for a session outside its scope".to_owned()
        )]
    );
    // Nothing the guest typed is in it.
    assert!(
        log.0.lock().unwrap().iter().all(|r| !r
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains("secret"))
    );
}

fn real_logged(base: &Base) -> (TestDaemon, Arc<Log>) {
    let log = Arc::new(Log::default());
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        share_base: Some(base.0.clone()),
        share_resolver: Some(Arc::new(|a: &[SharedAccount]| {
            crabitty_config::sharing::resolve_list(a, me(), &mut |u| {
                Ok(u.strip_prefix('#').and_then(|n| n.parse().ok()))
            })
        })),
        ports: crate::actor::Ports {
            persist: Some(Arc::clone(&log) as Arc<dyn crate::msg::Persist>),
            ..crate::actor::Ports::default()
        },
        ..TestOptions::default()
    })
    .unwrap();
    (td, log)
}

#[test]
fn a_thousand_unlisted_connections_make_one_record() {
    let base = Base::new();
    let (td, log) = real_logged(&base);
    let owner = td.connect();
    apply(
        &td,
        &owner,
        vec![entry("#61900", Some(61_900), ShareRole::ReadOnly, None)],
    );
    let path = crabitty_session_transport::share::socket_for(&base.0, me());
    assert_eq!(
        log.of(AccessAction::ShareSocket),
        [(None, format!("listening {}", path.display()))]
    );
    for i in 0..1000u32 {
        let uid = match i {
            0..600 => 61_901,
            600..900 => 61_902,
            _ => 61_910 + i % 10,
        };
        let (got, b) = accept_as(&td, uid);
        assert_eq!(got, Accepted::Closed(Admit::Unlisted));
        drop(b);
    }
    sync(&owner);
    // Nothing per connection.
    assert!(log.of(AccessAction::ShareRefused).is_empty());
    // The socket goes with the list; what was counted is written once.
    apply(&td, &owner, Vec::new());
    let r = log.of(AccessAction::ShareRefused);
    assert_eq!(
        r,
        [(
            None,
            "1000 connections; uids 61901 x600, 61902 x300, 61910 x10, 61911 x10, \
             61912 x10, 61913 x10, 61914 x10, 61915 x10, +4 more"
                .to_owned()
        )]
    );
    assert!(r[0].1.len() <= crate::access_log::DETAIL_MAX);
    assert_eq!(
        log.of(AccessAction::ShareSocket).last().unwrap(),
        &(None, "removed".to_owned())
    );
}

// ------------------------------------------------------------- root

/// Root's connection on the private socket, as the session listener makes
/// it of uid 0.
fn root(td: &TestDaemon) -> TestConn {
    td.connect_with(
        ClientKind::Gui,
        features::OFFERED & crate::conn::GUEST_FEATURES,
        PeerInfo::root_guest(Some(4243)),
    )
}

/// Root is a guest that no list names and no change of the list removes:
/// it stays through every change, counts as one account in the guests'
/// limits, is listed in the owner's status while it is connected, and its
/// records name it.
#[test]
fn root_is_kept_by_every_list_counted_as_one_account_and_named_root() {
    let port = Arc::new(FakePort::default());
    let (td, log) = logged(&port);
    let owner = td.connect();
    new_session(&owner, "work");
    new_session(&owner, "build");
    let r = root(&td);
    assert_eq!(listed(&r), ["build", "work"]);
    attach(&r, "work");
    sync(&owner);
    assert_eq!(log.of(AccessAction::Attach), [(Some(0), "root".to_owned())]);
    // A list that admits someone, a list that narrows that account, and
    // an empty list: root is in no table and stays.
    apply(
        &td,
        &owner,
        vec![entry("dana", Some(61_500), ShareRole::ReadWrite, None)],
    );
    alive(&r);
    apply(
        &td,
        &owner,
        vec![entry(
            "dana",
            Some(61_500),
            ShareRole::ReadOnly,
            Some(&["build"]),
        )],
    );
    alive(&r);
    apply(&td, &owner, Vec::new());
    alive(&r);
    // The owner's status names root (uid 0) while it is connected.
    let (_, accounts) = status(&owner);
    assert_eq!(accounts.len(), 1);
    assert_eq!((accounts[0].uid, accounts[0].connections), (0, 1));
    assert_eq!(accounts[0].attached.len(), 1);
    assert_eq!(accounts[0].attached[0].session, "work");
    assert_eq!(accounts[0].attached[0].role, Role::ReadWrite);
    assert_eq!(accounts[0].attached[0].pid, Some(4243));
    // Root and a listed account side by side: root first.
    apply(
        &td,
        &owner,
        vec![entry("dana", Some(61_500), ShareRole::ReadOnly, None)],
    );
    let (_, accounts) = status(&owner);
    let uids: Vec<u32> = accounts.iter().map(|a| a.uid).collect();
    assert_eq!(uids, [0, 61_500]);
    // One account in the guests' limit per account: the first ones in,
    // the next refused with the guests' own limit.
    let more: Vec<TestConn> = (1..GUEST_PER_ACCOUNT).map(|_| root(&td)).collect();
    for c in &more {
        alive(c);
    }
    let over = root(&td);
    let e = over.expect("Error", |m| matches!(m, ControlMsg::Error { .. }));
    assert!(
        matches!(
            e,
            ControlMsg::Error {
                code: ErrorCode::Limit,
                ..
            }
        ),
        "{e:?}"
    );
    assert!(over.closed_within(SHORT));
    drop(more);
    // It leaves: the record names it and says why.
    log.clear();
    r.send(ControlMsg::Detach);
    r.expect("Bye", |m| matches!(m, ControlMsg::Bye { .. }));
    sync(&owner);
    assert_eq!(
        log.of(AccessAction::Detach),
        [(Some(0), "root: left".to_owned())]
    );
}
