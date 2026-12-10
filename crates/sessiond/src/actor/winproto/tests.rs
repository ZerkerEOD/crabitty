//! A window as a session, against a private service: the window's
//! environment for the panes it asks for and every refusal and limit of
//! it, a session from a whole layout, a tab that leaves its session, the
//! exit status of the last pane, and free names. Scripted panes unless a
//! test says otherwise; in-process connections; a private root per test.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use crabitty_session_proto::control::Rights;
use crabitty_session_proto::features;
use crabitty_session_proto::ids::{Instance, PaneId, SessionId, TabId};
use crabitty_session_proto::intent::{Axis, Intent, IntentOutcome, Launch, SizePolicy};
use crabitty_session_proto::layout::{LayoutDoc, Node, PaneFacts, Progress, TabDoc};
use crabitty_session_proto::msg::{
    Area, ByeReason, ClientKind, ControlMsg, ErrorCode, GoneReason, Message, Role, SessionTarget,
};
use crabitty_session_proto::window_session::{
    ENV_NAME_MAX, ENV_TOTAL_MAX, ENV_VALUE_MAX, ENV_VARS_MAX,
};
use crabitty_session_transport::{DeviceRef, PeerInfo, PeerKind, Scope};

use super::{ENV_REFUSED, ENV_ROOT_REFUSED};
use crate::msg::StreamCmd;
use crate::panes::ClientEnv;
use crate::testing::{
    TestConn, TestDaemon, TestEvent, TestOptions, attach_params, eventually, private_root,
};

fn scripted() -> TestDaemon {
    TestDaemon::start_with(TestOptions {
        scripted: true,
        config_toml: "shell.on_exit = \"close\"".into(),
        ..TestOptions::default()
    })
    .unwrap()
}

fn vars(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

/// Sends `ClientEnv`: `Ok` for `Done`, else the error's code and message.
fn send_env(c: &TestConn, v: Vec<(String, String)>) -> Result<(), (ErrorCode, String)> {
    c.send(ControlMsg::ClientEnv { vars: v });
    match c.expect("the answer", |m| {
        matches!(m, ControlMsg::Done | ControlMsg::Error { .. })
    }) {
        ControlMsg::Done => Ok(()),
        ControlMsg::Error { code, message, .. } => Err((code, message)),
        _ => unreachable!(),
    }
}

/// A detached session from `NewSession`: its id and its one pane.
fn detached(td: &TestDaemon, c: &TestConn, name: &str) -> (SessionId, PaneId) {
    c.send(ControlMsg::NewSession {
        name: Some(name.into()),
        launch: Launch::default(),
        size: Some(Area { cols: 80, rows: 24 }),
        attach: None,
    });
    let session = match c.expect("Created", |m| {
        matches!(m, ControlMsg::Created { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Created { session, .. } => session,
        other => panic!("{other:?}"),
    };
    let p = *td.scripts().started().last().expect("a pane");
    (session, p)
}

/// Attaches `c` to `target`: the session, its document.
fn attach(c: &TestConn, target: SessionTarget) -> (SessionId, LayoutDoc) {
    c.send(ControlMsg::Attach {
        target,
        params: attach_params(80, 24),
    });
    match c.expect("Attached", |m| {
        matches!(m, ControlMsg::Attached { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Attached {
            session, layout, ..
        } => (session, layout),
        other => panic!("{other:?}"),
    }
}

fn intent(c: &TestConn, id: u64, i: Intent) -> IntentOutcome {
    c.send(ControlMsg::Intent {
        id,
        rev: 0,
        intent: i,
    });
    match c.expect(
        "IntentResult",
        |m| matches!(m, ControlMsg::IntentResult { id: x, .. } if *x == id),
    ) {
        ControlMsg::IntentResult { outcome, .. } => outcome,
        _ => unreachable!(),
    }
}

fn env_of(td: &TestDaemon, p: PaneId) -> Option<Arc<ClientEnv>> {
    td.scripts().request(p).env
}

fn get(td: &TestDaemon, p: PaneId, k: &str) -> Option<String> {
    env_of(td, p)
        .and_then(|e| e.get(k))
        .map(|v| v.to_string_lossy().into_owned())
}

fn peer(kind: PeerKind, admin: bool, device: bool, ceiling: Role) -> PeerInfo {
    PeerInfo {
        kind,
        admin,
        pid: Some(std::process::id()),
        uid: crate::hardening::current_euid(),
        bridge_addr: None,
        device: device.then(|| DeviceRef {
            key_id: "0123456789abcdef0123456789abcdef".into(),
        }),
        role_ceiling: ceiling,
        scope: Scope::All,
        account: None,
        account_id: crate::hardening::current_euid()
            .map(crabitty_session_transport::AccountId::Uid),
        integrity: None,
    }
}

// ------------------------------------------------------------ environment

#[test]
fn the_panes_a_window_asks_for_get_its_environment_and_no_other() {
    let td = scripted();
    let a = td.connect();
    let b = td.connect();
    let cli = td.connect();
    send_env(
        &a,
        vars(&[
            ("PATH", "/home/alex/bin:/usr/bin"),
            ("WINDOW_A_ONLY", "a"),
            ("GSK_RENDERER", "ngl"),
        ]),
    )
    .unwrap();
    send_env(&b, vars(&[("PATH", "/b/bin"), ("WINDOW_B_ONLY", "b")])).unwrap();
    // A's session: its first pane has A's environment, nothing of B's,
    // never a toolkit variable.
    let (sa, pa) = detached(&td, &a, "a");
    assert_eq!(
        get(&td, pa, "PATH").as_deref(),
        Some("/home/alex/bin:/usr/bin")
    );
    assert_eq!(get(&td, pa, "WINDOW_A_ONLY").as_deref(), Some("a"));
    assert_eq!(get(&td, pa, "WINDOW_B_ONLY"), None);
    assert_eq!(get(&td, pa, "GSK_RENDERER"), None);
    // B's session has B's.
    let (_, pb) = detached(&td, &b, "b");
    assert_eq!(get(&td, pb, "PATH").as_deref(), Some("/b/bin"));
    assert_eq!(get(&td, pb, "WINDOW_A_ONLY"), None);
    // A command line sends nothing: the service's environment.
    let (_, pc) = detached(&td, &cli, "cli");
    assert!(env_of(&td, pc).is_none());
    // The session variables are the service's, whatever the window has.
    let r = td.scripts().request(pa);
    assert_eq!(r.session_env.session, sa.0);
    assert_eq!(r.session_env.socket, td.endpoint().path);

    // B attaches to A's session and adds a tab: B's environment; A's
    // first pane is not touched.
    attach(&b, SessionTarget::Id(sa));
    assert!(matches!(
        intent(&b, 1, Intent::NewTab(Launch::default())),
        IntentOutcome::Applied { .. }
    ));
    let pb2 = *td.scripts().started().last().unwrap();
    assert_eq!(get(&td, pb2, "PATH").as_deref(), Some("/b/bin"));
    assert_eq!(
        get(&td, pa, "PATH").as_deref(),
        Some("/home/alex/bin:/usr/bin")
    );
    // A client that sent nothing adds a tab: the session keeps A's
    // environment for it.
    let plain = td.connect();
    attach(&plain, SessionTarget::Id(sa));
    assert!(matches!(
        intent(&plain, 2, Intent::NewTab(Launch::default())),
        IntentOutcome::Applied { .. }
    ));
    let pp = *td.scripts().started().last().unwrap();
    assert_eq!(get(&td, pp, "WINDOW_A_ONLY").as_deref(), Some("a"));
    // A later `ClientEnv` replaces the earlier one whole.
    send_env(&a, vars(&[("ONLY_NOW", "1")])).unwrap();
    let (_, pa2) = detached(&td, &a, "a2");
    assert_eq!(get(&td, pa2, "ONLY_NOW").as_deref(), Some("1"));
    assert_eq!(get(&td, pa2, "WINDOW_A_ONLY"), None);
    let _ = td.stop();
}

#[test]
fn a_respawned_pane_keeps_the_sessions_environment() {
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        config_toml: "shell.on_exit = \"hold\"".into(),
        ..TestOptions::default()
    })
    .unwrap();
    let a = td.connect();
    send_env(&a, vars(&[("WINDOW_A_ONLY", "a")])).unwrap();
    let (sa, _) = detached(&td, &a, "a");
    let b = td.connect();
    send_env(&b, vars(&[("WINDOW_B_ONLY", "b")])).unwrap();
    attach(&b, SessionTarget::Id(sa));
    assert!(matches!(
        intent(&b, 1, Intent::NewTab(Launch::default())),
        IntentOutcome::Applied { .. }
    ));
    let p = *td.scripts().started().last().unwrap();
    assert_eq!(get(&td, p, "WINDOW_B_ONLY").as_deref(), Some("b"));
    // Its program ends and the pane is held; B restarts it: the session's
    // environment, not the asker's, as for any pane that exists.
    td.scripts().exit(p, 1);
    b.expect("the held pane", |m| {
        matches!(m, ControlMsg::LayoutUpdate { doc }
            if doc.panes.iter().any(|f| f.pane == p && f.exited.is_some()))
    });
    assert!(matches!(
        intent(&b, 2, Intent::RespawnPane { pane: p }),
        IntentOutcome::Applied { .. }
    ));
    assert_eq!(get(&td, p, "WINDOW_A_ONLY").as_deref(), Some("a"));
    assert_eq!(get(&td, p, "WINDOW_B_ONLY"), None);
    let _ = td.stop();
}

#[test]
fn a_real_pane_sees_the_window_environment_and_the_service_variables() {
    let td = TestDaemon::start_with(TestOptions::default()).unwrap();
    let dir = private_root().unwrap();
    let out = dir.join("env.txt");
    let p = crabitty_brand::ENV_PREFIX;
    let c = td.connect();
    let home = dir.to_string_lossy().into_owned();
    let mut sent = vars(&[
        ("PATH", "/usr/local/bin:/usr/bin:/bin:/winproto-marker"),
        ("HOME", &home),
        ("WINPROTO_UNLISTED", "yes it is here"),
        ("GSK_RENDERER", "ngl"),
        ("GDK_DEBUG", "portals"),
        (&format!("{p}_SESSION"), "/nowhere,1,2"),
        (&format!("{p}_PANE"), "999999"),
        (&format!("{p}_SESSIOND_SOCKET"), "/nowhere/socket"),
    ]);
    // The pane's program writes its environment to a file, and renames it
    // when it is whole: `sh` here, `cmd` on Windows (by its full path, as
    // the window's `PATH` above names no folder of Windows; a window on
    // Windows sends `SystemRoot`, which `cmd` needs).
    let argv = if cfg!(windows) {
        let system = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        sent.extend(vars(&[("SystemRoot", &system), ("USERPROFILE", &home)]));
        let out = out.to_string_lossy();
        vec![
            format!(r"{system}\System32\cmd.exe"),
            "/d".into(),
            "/c".into(),
            format!("set > {out}.part && move /y {out}.part {out} > nul"),
        ]
    } else {
        let script = format!(
            "env > '{0}.part' && mv '{0}.part' '{0}'",
            out.to_string_lossy()
        );
        vec!["/bin/sh".into(), "-c".into(), script]
    };
    send_env(&c, sent).unwrap();
    c.send(ControlMsg::NewSession {
        name: Some("real".into()),
        launch: Launch {
            profile: None,
            cwd: None,
            argv: Some(argv),
        },
        size: Some(Area { cols: 80, rows: 24 }),
        attach: None,
    });
    let session = match c.expect("Created", |m| {
        matches!(m, ControlMsg::Created { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Created { session, .. } => session,
        other => panic!("{other:?}"),
    };
    eventually("the pane wrote its environment", || out.exists());
    let text = std::fs::read_to_string(&out).unwrap();
    let env: Vec<(&str, &str)> = text
        .lines()
        .filter_map(|l| l.trim_end_matches('\r').split_once('='))
        .collect();
    let val = |k: &str| env.iter().find(|(n, _)| *n == k).map(|(_, v)| *v);
    assert_eq!(
        val("PATH"),
        Some("/usr/local/bin:/usr/bin:/bin:/winproto-marker")
    );
    assert_eq!(val("WINPROTO_UNLISTED"), Some("yes it is here"));
    assert_eq!(val("GSK_RENDERER"), None, "{text}");
    assert_eq!(val("GDK_DEBUG"), None, "{text}");
    // The session and pane variables are the service's own.
    let sess = val(&format!("{p}_SESSION")).expect("the session variable");
    assert!(sess.contains(&format!(",{},", session.0)), "{sess}");
    assert!(
        sess.starts_with(&*td.endpoint().path.to_string_lossy()),
        "{sess}"
    );
    assert_ne!(val(&format!("{p}_PANE")), Some("999999"));
    assert_ne!(
        val(&format!("{p}_SESSIOND_SOCKET")),
        Some("/nowhere/socket")
    );
    // Nothing of the test process's own environment that the window did
    // not send (cargo sets this one for a test run).
    if std::env::var_os("CARGO_PKG_NAME").is_some() {
        assert_eq!(val("CARGO_PKG_NAME"), None, "{text}");
    }
    let _ = std::fs::remove_dir_all(&dir);
    let _ = td.stop();
}

#[test]
fn only_the_accounts_own_local_window_may_send_its_environment() {
    let td = scripted();
    let env = || vars(&[("PATH", "/x"), ("REFUSED_MARK", "1")]);
    let refused = |c: &TestConn| {
        let (code, _) = send_env(c, env()).expect_err("refused");
        assert_eq!(code, ErrorCode::Forbidden);
    };
    let all = features::OFFERED;
    // A peer from another account, root as a guest among them.
    let guest = td.connect_guest(ClientKind::Gui, Role::ReadWrite, &["g"]);
    refused(&guest);
    let root = td.connect_with(ClientKind::Gui, all, PeerInfo::root_guest(Some(4243)));
    refused(&root);
    // The SSH bridge, a relay or broker connection, a dialled one, a
    // paired device (also an admin one, also on the local socket).
    for (kind, device) in [
        (PeerKind::Ssh, false),
        (PeerKind::Tls, true),
        (PeerKind::Broker, true),
        (PeerKind::Tls, false),
        (PeerKind::Local, true),
    ] {
        let c = td.connect_with(
            ClientKind::Gui,
            all,
            peer(kind, true, device, Role::ReadWrite),
        );
        let (code, message) = send_env(&c, env()).expect_err("refused");
        assert_eq!(code, ErrorCode::Forbidden, "{kind:?} {device}");
        assert_eq!(message, ENV_REFUSED, "{kind:?} {device}");
    }
    // A local peer that is no admin, and one with a read-only ceiling.
    let c = td.connect_peer(ClientKind::Gui, all, Role::ReadWrite, false);
    refused(&c);
    let c = td.connect_as(ClientKind::Gui, all, Role::ReadOnly);
    refused(&c);
    // A read-only attachment.
    let owner = td.connect();
    detached(&td, &owner, "work");
    let ro = td.connect();
    ro.send(ControlMsg::Attach {
        target: SessionTarget::Name("work".into()),
        params: crabitty_session_proto::msg::AttachParams {
            role: Role::ReadOnly,
            ..attach_params(80, 24)
        },
    });
    ro.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }));
    refused(&ro);
    // A control connection.
    let ctl = td.connect();
    ctl.send(ControlMsg::ControlOpen {
        session: SessionTarget::Name("work".into()),
        token: None,
        want: Rights(Rights::READ_SCREEN),
        label: "a program".into(),
    });
    ctl.expect("the open's answer", |m| {
        matches!(
            m,
            ControlMsg::ControlOpened { .. } | ControlMsg::Error { .. }
        )
    });
    refused(&ctl);
    // The owner's own window may.
    send_env(&owner, env()).unwrap();
    // A refused connection's later sessions get the service's environment.
    let n = td.connect_peer(ClientKind::Gui, all, Role::ReadWrite, false);
    refused(&n);
    let _ = td.stop();

    // A service that runs as root takes it from nobody, its owner's window
    // included, and its panes never get one.
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        as_root: true,
        ..TestOptions::default()
    })
    .unwrap();
    let c = td.connect();
    let (code, message) = send_env(&c, env()).expect_err("refused");
    assert_eq!(code, ErrorCode::Forbidden);
    assert_eq!(message, ENV_ROOT_REFUSED);
    let (_, p) = detached(&td, &c, "root");
    assert!(env_of(&td, p).is_none());
    let _ = td.stop();
}

#[test]
fn an_environment_over_a_limit_is_refused_whole() {
    let td = scripted();
    let c = td.connect();
    let code = |v: Vec<(String, String)>| send_env(&c, v).expect_err("refused").0;
    let many: Vec<(String, String)> = (0..=ENV_VARS_MAX)
        .map(|i| (format!("V{i}"), String::new()))
        .collect();
    assert_eq!(code(many), ErrorCode::Limit);
    assert_eq!(
        code(vec![("N".repeat(ENV_NAME_MAX + 1), String::new())]),
        ErrorCode::Limit
    );
    assert_eq!(
        code(vec![("A".into(), "v".repeat(ENV_VALUE_MAX + 1))]),
        ErrorCode::Limit
    );
    let per = ENV_TOTAL_MAX / 8;
    let mut total: Vec<(String, String)> = (0..8u8)
        .map(|i| (char::from(b'A' + i).to_string(), "v".repeat(per)))
        .collect();
    total[0].1.pop();
    assert_eq!(code(total), ErrorCode::Limit);
    for bad in [("", "v"), ("A=B", "v"), ("A\0", "v"), ("A", "v\0")] {
        assert_eq!(
            code(vars(&[("OK", "1"), bad])),
            ErrorCode::Invalid,
            "{bad:?}"
        );
    }
    // Nothing of a refused list is kept: the earlier one stays.
    send_env(&c, vars(&[("KEPT", "1")])).unwrap();
    assert_eq!(
        code(vec![
            ("KEPT".into(), "2".into()),
            ("".into(), String::new())
        ]),
        ErrorCode::Invalid
    );
    let (_, p) = detached(&td, &c, "s");
    assert_eq!(get(&td, p, "KEPT").as_deref(), Some("1"));
    // At the limits it is taken.
    let most: Vec<(String, String)> = (0..ENV_VARS_MAX)
        .map(|i| (format!("V{i}"), "x".into()))
        .collect();
    send_env(&c, most).unwrap();
    let _ = td.stop();
}

// ---------------------------------------------------- a session from a layout

fn facts(p: u64) -> PaneFacts {
    PaneFacts {
        pane: PaneId(p),
        instance: Instance(1),
        profile: None,
        program: String::new(),
        integrated: false,
        exited: None,
        command_since_ms: None,
        program_running: None,
        monitor_activity: false,
        monitor_silence_s: 0,
    }
}

/// Two tabs: a split of two panes (the second focused), and a third pane
/// alone; the second tab active. Ids are the client's own, far above what
/// the service's counters reach in a test run.
fn window_doc() -> LayoutDoc {
    LayoutDoc {
        rev: 9,
        daemon_now_ms: 0,
        session: SessionId(424_242),
        name: "ignored".into(),
        cols: 100,
        rows: 30,
        policy: SizePolicy::Smallest,
        tabs: vec![
            TabDoc {
                id: TabId(9_000_000_501),
                name: Some("build".into()),
                root: Node::Split {
                    axis: Axis::Horizontal,
                    ratio_bits: 0.5f32.to_bits(),
                    first: Box::new(Node::Leaf(PaneId(9_000_000_001))),
                    second: Box::new(Node::Leaf(PaneId(9_000_000_002))),
                },
                focused: PaneId(9_000_000_002),
                zoomed: None,
                history: vec![PaneId(9_000_000_001), PaneId(9_000_000_002)],
                bell: false,
                activity: false,
                progress: Progress::None,
            },
            TabDoc {
                id: TabId(9_000_000_502),
                name: None,
                root: Node::Leaf(PaneId(9_000_000_003)),
                focused: PaneId(9_000_000_003),
                zoomed: None,
                history: vec![],
                bell: false,
                activity: false,
                progress: Progress::None,
            },
        ],
        active_tab: TabId(9_000_000_502),
        tray: vec![],
        panes: vec![
            facts(9_000_000_001),
            facts(9_000_000_002),
            facts(9_000_000_003),
        ],
    }
}

fn launches() -> Vec<Launch> {
    ["one", "two", "three"]
        .into_iter()
        .map(|a| Launch {
            profile: None,
            cwd: None,
            argv: Some(vec!["/bin/echo".into(), a.into()]),
        })
        .collect()
}

/// Sends `NewSessionLayout`: the answer's fields, or the error's code.
fn from_layout(
    c: &TestConn,
    doc: LayoutDoc,
    name: Option<&str>,
    free_name: bool,
    launches: Vec<Launch>,
) -> Result<(SessionId, String, Vec<TabId>, Vec<PaneId>), ErrorCode> {
    c.send(ControlMsg::NewSessionLayout {
        layout: doc,
        name: name.map(str::to_owned),
        free_name,
        launches,
    });
    match c.expect("the answer", |m| {
        matches!(
            m,
            ControlMsg::SessionBuilt { .. } | ControlMsg::Error { .. }
        )
    }) {
        ControlMsg::SessionBuilt {
            session,
            name,
            tabs,
            panes,
        } => Ok((session, name, tabs, panes)),
        ControlMsg::Error { code, .. } => Err(code),
        _ => unreachable!(),
    }
}

#[test]
fn a_session_is_made_from_a_whole_layout_at_once() {
    let td = scripted();
    let c = td.connect();
    send_env(&c, vars(&[("FROM_LAYOUT_WINDOW", "1")])).unwrap();
    let before = td.scripts().started().len();
    let (sid, name, tabs, panes) =
        from_layout(&c, window_doc(), Some("restored"), false, launches()).unwrap();
    assert_eq!(name, "restored");
    assert_eq!(tabs.len(), 2);
    assert_eq!(panes.len(), 3);
    // Fresh ids, never the client's (the document's ids are far above
    // anything the service's own counter reaches in a test run, so an
    // equal number can only mean the client's id was taken over).
    for p in &panes {
        assert!(
            ![9_000_000_001, 9_000_000_002, 9_000_000_003].contains(&p.0),
            "{p:?}"
        );
    }
    assert!(!tabs.contains(&TabId(9_000_000_501)) && !tabs.contains(&TabId(9_000_000_502)));
    assert_ne!(sid, SessionId(424_242));
    // Every pane started at once, each with its own launch and the
    // window's environment, nothing more.
    assert_eq!(td.scripts().started().len(), before + 3);
    for (p, want) in panes.iter().zip(launches()) {
        let r = td.scripts().request(*p);
        assert_eq!(r.launch, want);
        assert_eq!(r.session, sid);
        assert_eq!(get(&td, *p, "FROM_LAYOUT_WINDOW").as_deref(), Some("1"));
    }
    // The document as a client sees it: tabs, the split, focus, the
    // active tab, in the ids of the answer.
    let viewer = td.connect();
    let (_, doc) = attach(&viewer, SessionTarget::Id(sid));
    assert_eq!(doc.name, "restored");
    assert_eq!(doc.tabs.iter().map(|t| t.id).collect::<Vec<_>>(), tabs);
    assert_eq!(doc.active_tab, tabs[1]);
    assert_eq!(doc.tabs[0].name.as_deref(), Some("build"));
    assert_eq!(doc.tabs[0].root.panes(), vec![panes[0], panes[1]]);
    assert!(matches!(
        doc.tabs[0].root,
        Node::Split {
            axis: Axis::Horizontal,
            ..
        }
    ));
    assert_eq!(doc.tabs[0].focused, panes[1]);
    assert_eq!(doc.tabs[1].root.panes(), vec![panes[2]]);
    let _ = td.stop();
}

/// Sends `NewSessionLayout2`: the answer's session and panes, or the
/// error's code.
fn from_layout_with_text(
    c: &TestConn,
    preludes: Vec<Vec<u8>>,
) -> Result<(SessionId, Vec<PaneId>), ErrorCode> {
    c.send(ControlMsg::NewSessionLayout2 {
        layout: window_doc(),
        name: Some("kept".into()),
        free_name: true,
        launches: launches(),
        preludes,
    });
    match c.expect("the answer", |m| {
        matches!(
            m,
            ControlMsg::SessionBuilt { .. } | ControlMsg::Error { .. }
        )
    }) {
        ControlMsg::SessionBuilt { session, panes, .. } => Ok((session, panes)),
        ControlMsg::Error { code, .. } => Err(code),
        _ => unreachable!(),
    }
}

#[test]
fn a_restored_window_s_panes_show_their_first_lines_as_text_only() {
    let td = scripted();
    let c = td.connect();
    let (sid, panes) = from_layout_with_text(
        &c,
        vec![
            b"\x1b[31mkept row one\x1b[m\r\n\x1b]0;stolen title\x07\x1b[?1049h".to_vec(),
            Vec::new(),
            b"\x1b[2mThe folder is gone.\x1b[0m\r\n".to_vec(),
        ],
    )
    .unwrap();
    assert_eq!(panes.len(), 3);
    eventually("the first lines on the panes' screens", || {
        shown(&td, panes[0], "kept row one") && shown(&td, panes[2], "The folder is gone.")
    });
    // Only text and colours were written: no title, no alternate screen.
    let h = td.handle().panes().get(panes[0]).expect("the pane");
    {
        let pane = h.pane();
        let t = pane.lock();
        assert!(!t.title().contains("stolen"));
        assert!(t.alternate_grid().is_none());
    }
    assert!(!shown(&td, panes[1], "kept row one"));
    // A client that attaches later sees the same rows.
    let viewer = td.connect();
    let (got, _) = attach(&viewer, SessionTarget::Id(sid));
    assert_eq!(got, sid);
    // A prelude count other than the launch count is refused, and starts
    // nothing.
    let before = td.scripts().started().len();
    assert_eq!(
        from_layout_with_text(&c, vec![Vec::new()]),
        Err(ErrorCode::Invalid)
    );
    assert_eq!(td.scripts().started().len(), before);
    let _ = td.stop();
}

#[test]
fn a_layout_that_cannot_be_used_is_refused_and_starts_nothing() {
    let td = scripted();
    let c = td.connect();
    // One launch short.
    let mut short = launches();
    short.pop();
    assert_eq!(
        from_layout(&c, window_doc(), None, false, short),
        Err(ErrorCode::Invalid)
    );
    // A focus outside its tab.
    let mut bad = window_doc();
    bad.tabs[1].focused = PaneId(9_000_000_001);
    assert_eq!(
        from_layout(&c, bad, None, false, launches()),
        Err(ErrorCode::Invalid)
    );
    // A pane in two tabs.
    let mut twice = window_doc();
    twice.tabs[1].root = Node::Leaf(PaneId(9_000_000_001));
    twice.tabs[1].focused = PaneId(9_000_000_001);
    assert_eq!(
        from_layout(&c, twice, None, false, launches()),
        Err(ErrorCode::Invalid)
    );
    // A bad name.
    assert_eq!(
        from_layout(&c, window_doc(), Some("a b"), false, launches()),
        Err(ErrorCode::Invalid)
    );
    assert!(td.scripts().started().is_empty());
    // Over the service's limits.
    let _ = td.stop();
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        limits: Some(crate::limits::DaemonLimits {
            panes_per_session: 2,
            ..crate::limits::DaemonLimits::default()
        }),
        ..TestOptions::default()
    })
    .unwrap();
    let c = td.connect();
    let before2 = td.scripts().started().len();
    assert_eq!(
        from_layout(&c, window_doc(), None, false, launches()),
        Err(ErrorCode::Limit)
    );
    assert_eq!(td.scripts().started().len(), before2);
    // A read-only peer may not make one; nor a guest.
    let ro = td.connect_as(ClientKind::Gui, features::OFFERED, Role::ReadOnly);
    assert_eq!(
        from_layout(&ro, window_doc(), None, false, launches()),
        Err(ErrorCode::Forbidden)
    );
    let g = td.connect_guest(ClientKind::Gui, Role::ReadWrite, &["x"]);
    assert_eq!(
        from_layout(&g, window_doc(), Some("x"), false, launches()),
        Err(ErrorCode::Forbidden)
    );
    assert_eq!(td.scripts().started().len(), before2);
    let _ = td.stop();
}

// ------------------------------------------------------ the name race

#[test]
fn twenty_windows_asking_for_one_name_at_once_get_twenty_names() {
    let td = scripted();
    let conns: Vec<TestConn> = (0..20).map(|_| td.connect()).collect();
    let one = |launch: Launch| {
        let mut d = window_doc();
        d.tabs.truncate(1);
        d.tabs[0].root = Node::Leaf(PaneId(1));
        d.tabs[0].focused = PaneId(1);
        d.tabs[0].history.clear();
        d.active_tab = d.tabs[0].id;
        d.panes = vec![facts(1)];
        (d, vec![launch])
    };
    // All sent before any answer is read.
    for c in &conns {
        let (doc, l) = one(Launch::default());
        c.send(ControlMsg::NewSessionLayout {
            layout: doc,
            name: Some("default".into()),
            free_name: true,
            launches: l,
        });
    }
    let mut names = BTreeSet::new();
    for c in &conns {
        match c.expect("SessionBuilt", |m| {
            matches!(
                m,
                ControlMsg::SessionBuilt { .. } | ControlMsg::Error { .. }
            )
        }) {
            ControlMsg::SessionBuilt { name, .. } => {
                assert!(names.insert(name.clone()), "{name} twice");
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(names.len(), 20);
    assert!(names.contains("default"));
    assert!(names.contains("default-2"));
    assert!(names.contains("default-20"));
    // Without the flag a taken name is refused.
    let (doc, l) = one(Launch::default());
    assert_eq!(
        from_layout(&conns[0], doc, Some("default"), false, l),
        Err(ErrorCode::Exists)
    );
    let _ = td.stop();
}

// ------------------------------------------------------ a tab leaves

/// Sends `BreakTab`: the answer's fields, or the error's code.
fn break_tab(
    c: &TestConn,
    tab: TabId,
    name: Option<&str>,
) -> Result<(SessionId, String, Vec<TabId>, Vec<PaneId>), ErrorCode> {
    c.send(ControlMsg::BreakTab {
        tab,
        name: name.map(str::to_owned),
        free_name: true,
    });
    match c.expect("the answer", |m| {
        matches!(
            m,
            ControlMsg::SessionBuilt { .. } | ControlMsg::Error { .. }
        )
    }) {
        ControlMsg::SessionBuilt {
            session,
            name,
            tabs,
            panes,
        } => Ok((session, name, tabs, panes)),
        ControlMsg::Error { code, .. } => Err(code),
        _ => unreachable!(),
    }
}

fn shown(td: &TestDaemon, p: PaneId, needle: &str) -> bool {
    td.handle().panes().get(p).is_some_and(|h| {
        let pane = h.pane();
        let t = pane.lock();
        (0..t.size().rows).any(|r| {
            t.grid()
                .active_row(r)
                .is_some_and(|row| row.text().contains(needle))
        })
    })
}

#[test]
fn a_tab_leaves_its_session_with_its_panes_running() {
    let td = scripted();
    let owner = td.connect();
    send_env(&owner, vars(&[("OLD_SESSION_ENV", "1")])).unwrap();
    let (old, _, tabs, panes) =
        from_layout(&owner, window_doc(), Some("work"), false, launches()).unwrap();
    // Output before the move.
    td.scripts().output(panes[0], b"before the move\r\n");
    eventually("the output", || shown(&td, panes[0], "before the move"));
    let instance = td.handle().panes().get(panes[0]).unwrap().instance();
    // Two windows on the old session: the one that moves the tab, and one
    // that watches.
    let mover = td.connect();
    attach(&mover, SessionTarget::Id(old));
    let watcher = td.connect();
    attach(&watcher, SessionTarget::Id(old));
    let _ = watcher.drain(Duration::from_millis(100));
    let (new, name, new_tabs, moved) = break_tab(&mover, tabs[0], Some("moved")).unwrap();
    assert_ne!(new, old);
    assert_eq!(name, "moved");
    assert_eq!(new_tabs, vec![tabs[0]], "the tab keeps its id");
    assert_eq!(moved, vec![panes[0], panes[1]], "the panes keep their ids");
    // The watcher sees the tab go: a document of one tab, and the moved
    // panes' streams end.
    let mut saw_doc = false;
    let mut gone = BTreeSet::new();
    for e in watcher.drain(Duration::from_millis(300)) {
        match e {
            TestEvent::Msg(Message::Control(ControlMsg::LayoutUpdate { doc })) => {
                // A document from before the move (the output's pass can
                // publish one late) still has both tabs; none may come
                // once the document without the tab was seen.
                if !saw_doc && doc.tabs.len() == 2 {
                    continue;
                }
                assert_eq!(doc.tabs.len(), 1);
                assert_eq!(doc.tabs[0].id, tabs[1]);
                assert!(!doc.panes.iter().any(|f| moved.contains(&f.pane)));
                saw_doc = true;
            }
            TestEvent::Stream(StreamCmd::Stop {
                pane,
                reason: GoneReason::Closed,
            }) => {
                gone.insert(pane);
            }
            _ => {}
        }
    }
    assert!(saw_doc, "the old session's clients see the tab go");
    assert_eq!(gone, moved.iter().copied().collect::<BTreeSet<_>>());
    // Nor do their keys reach the moved panes any more.
    assert!(!watcher.type_in(panes[0], b"x"));
    assert!(watcher.type_in(panes[2], b"x"));
    // The panes run on: not ended, the same instance, the earlier output
    // still there, new output arrives, keys reach them.
    for p in &moved {
        assert!(!td.scripts().terminated(*p), "{p:?}");
    }
    assert_eq!(
        td.handle().panes().get(panes[0]).unwrap().instance(),
        instance
    );
    td.scripts().output(panes[0], b"after the move\r\n");
    eventually("the new output", || shown(&td, panes[0], "after the move"));
    assert!(shown(&td, panes[0], "before the move"));
    // Nobody is attached to the new session until somebody attaches.
    let listed = |c: &TestConn| {
        c.send(ControlMsg::ListSessions { dormant: false });
        match c.expect("SessionList", |m| {
            matches!(m, ControlMsg::SessionList { .. })
        }) {
            ControlMsg::SessionList { sessions } => sessions,
            _ => unreachable!(),
        }
    };
    let entry = listed(&owner).into_iter().find(|s| s.id == new).unwrap();
    assert_eq!(entry.clients, 0);
    assert_eq!(entry.panes, 2);
    let joiner = td.connect();
    let (_, doc) = attach(&joiner, SessionTarget::Id(new));
    assert_eq!(doc.tabs.len(), 1);
    assert_eq!(doc.tabs[0].root.panes(), moved);
    assert_eq!(doc.tabs[0].name.as_deref(), Some("build"));
    assert_eq!(
        doc.tabs[0].focused, panes[1],
        "the focus moves with the tab"
    );
    assert!(joiner.type_in(panes[0], b"typed"));
    eventually("the keys", || {
        td.scripts().written(panes[0]).ends_with(b"typed")
    });
    // A pane the new session's clients add keeps the old session's
    // environment.
    assert!(matches!(
        intent(&joiner, 1, Intent::NewTab(Launch::default())),
        IntentOutcome::Applied { .. }
    ));
    let added = *td.scripts().started().last().unwrap();
    assert_eq!(get(&td, added, "OLD_SESSION_ENV").as_deref(), Some("1"));
    // The old session keeps its other tab.
    let entry = listed(&owner).into_iter().find(|s| s.id == old).unwrap();
    assert_eq!(entry.panes, 1);
    let _ = td.stop();
}

#[test]
fn the_last_tab_leaving_ends_its_old_session() {
    let td = scripted();
    let c = td.connect();
    let (old, p) = detached(&td, &c, "solo");
    let (_, doc) = attach(&c, SessionTarget::Id(old));
    let watcher = td.connect();
    attach(&watcher, SessionTarget::Id(old));
    let (new, _, _, moved) = break_tab(&c, doc.tabs[0].id, None).unwrap();
    assert_eq!(moved, vec![p]);
    // The old session's clients are told it ended.
    watcher.expect("the end", |m| {
        matches!(
            m,
            ControlMsg::Bye {
                reason: ByeReason::SessionEnded
            }
        )
    });
    assert!(!td.scripts().terminated(p));
    let other = td.connect();
    other.send(ControlMsg::ListSessions { dormant: false });
    let ControlMsg::SessionList { sessions } = other.expect("SessionList", |m| {
        matches!(m, ControlMsg::SessionList { .. })
    }) else {
        unreachable!()
    };
    let ids: Vec<SessionId> = sessions.iter().map(|s| s.id).collect();
    assert_eq!(ids, vec![new]);
    let _ = td.stop();
}

#[test]
fn a_tab_leaves_only_for_a_read_write_client_of_its_session() {
    let td = scripted();
    let owner = td.connect();
    let (_, _, tabs, _) =
        from_layout(&owner, window_doc(), Some("work"), false, launches()).unwrap();
    // Not attached.
    assert_eq!(break_tab(&owner, tabs[0], None), Err(ErrorCode::Invalid));
    // A read-only client.
    let ro = td.connect();
    ro.send(ControlMsg::Attach {
        target: SessionTarget::Name("work".into()),
        params: crabitty_session_proto::msg::AttachParams {
            role: Role::ReadOnly,
            ..attach_params(80, 24)
        },
    });
    ro.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }));
    assert_eq!(break_tab(&ro, tabs[0], None), Err(ErrorCode::Forbidden));
    // A guest, attached read-write to the session it was given.
    let g = td.connect_guest(ClientKind::Gui, Role::ReadWrite, &["work"]);
    attach(&g, SessionTarget::Name("work".into()));
    assert_eq!(break_tab(&g, tabs[0], None), Err(ErrorCode::Forbidden));
    // A tab of another session.
    let rw = td.connect();
    attach(&rw, SessionTarget::Name("work".into()));
    detached(&td, &owner, "other");
    assert_eq!(
        break_tab(&rw, TabId(u64::MAX - 1), None),
        Err(ErrorCode::NotFound)
    );
    // Nothing moved.
    rw.send(ControlMsg::ListSessions { dormant: false });
    let ControlMsg::SessionList { sessions } = rw.expect("SessionList", |m| {
        matches!(m, ControlMsg::SessionList { .. })
    }) else {
        unreachable!()
    };
    assert_eq!(sessions.len(), 2);
    let _ = td.stop();
}

// -------------------------------------------------- the last shell exits

#[test]
fn the_exit_status_of_the_last_pane_reaches_an_attached_client() {
    let td = scripted();
    let c = td.connect();
    let (sid, p) = detached(&td, &c, "solo");
    attach(&c, SessionTarget::Id(sid));
    let _ = c.drain(Duration::from_millis(100));
    td.scripts().exit(p, 3);
    let doc = match c.expect("the document with the exit", |m| {
        matches!(m, ControlMsg::LayoutUpdate { doc } if doc.panes.iter().any(|f| f.exited.is_some()))
    }) {
        ControlMsg::LayoutUpdate { doc } => doc,
        _ => unreachable!(),
    };
    let f = doc.panes.iter().find(|f| f.pane == p).unwrap();
    assert_eq!(f.exited.and_then(|e| e.code), Some(3));
    c.expect("the end", |m| {
        matches!(
            m,
            ControlMsg::Bye {
                reason: ByeReason::SessionEnded
            }
        )
    });
    // With two panes, the first to exit closes without such a document.
    let c = td.connect();
    let (sid, p1) = detached(&td, &c, "two");
    attach(&c, SessionTarget::Id(sid));
    assert!(matches!(
        intent(&c, 1, Intent::NewTab(Launch::default())),
        IntentOutcome::Applied { .. }
    ));
    let _ = c.drain(Duration::from_millis(100));
    td.scripts().exit(p1, 0);
    for e in c.drain(Duration::from_millis(300)) {
        if let TestEvent::Msg(Message::Control(ControlMsg::LayoutUpdate { doc })) = e {
            assert!(doc.panes.iter().all(|f| f.exited.is_none()), "{doc:?}");
        }
    }
    let _ = td.stop();
}

// ------------------------------------------------- a tab leaves: faults

/// Broken, this shows the last tab of a session with a parked pane broken
/// out by closing it: every parked pane's program ended (the old way went
/// through `CloseTab`), or the tab left with the parked panes stranded.
#[test]
fn the_last_tab_with_parked_panes_is_refused_and_ends_nothing() {
    let td = scripted();
    let c = td.connect();
    let (sid, p1) = detached(&td, &c, "solo");
    let (_, doc) = attach(&c, SessionTarget::Id(sid));
    assert!(matches!(
        intent(
            &c,
            1,
            Intent::Split {
                pane: p1,
                axis: Axis::Vertical,
                launch: Launch::default()
            }
        ),
        IntentOutcome::Applied { .. }
    ));
    let p2 = *td.scripts().started().last().unwrap();
    assert!(matches!(
        intent(
            &c,
            2,
            Intent::Park {
                pane: p2,
                reason: crabitty_session_proto::intent::ParkReason::User
            }
        ),
        IntentOutcome::Applied { .. }
    ));
    assert_eq!(
        break_tab(&c, doc.tabs[0].id, Some("out")),
        Err(ErrorCode::Invalid)
    );
    assert!(!td.scripts().terminated(p1));
    assert!(!td.scripts().terminated(p2));
    // The session is as it was.
    c.send(ControlMsg::ListSessions { dormant: false });
    let ControlMsg::SessionList { sessions } = c.expect("SessionList", |m| {
        matches!(m, ControlMsg::SessionList { .. })
    }) else {
        unreachable!()
    };
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].panes, 2);
    let _ = td.stop();
}

/// Broken, this shows a screen watch of a pane whose tab left ended when
/// the old session ended (the watch kept the old session), or a frame
/// after the move naming the old session.
#[test]
fn a_screen_watch_of_a_tab_that_left_survives_the_old_session_s_end() {
    use crabitty_session_proto::automation::{ScreenEnd, WatchTarget};
    let td = scripted();
    let c = td.connect();
    let (old, p) = detached(&td, &c, "solo");
    let watcher = td.connect();
    watcher.send(ControlMsg::ScreenWatch {
        watch: 1,
        panes: vec![WatchTarget {
            session: old,
            pane: p,
        }],
        styled: false,
        history: 0,
        interval_ms: 50,
    });
    watcher.expect(
        "the first frame",
        |m| matches!(m, ControlMsg::ScreenFrame { pane, .. } if *pane == p),
    );
    let (_, doc) = attach(&c, SessionTarget::Id(old));
    let (new, _, _, moved) = break_tab(&c, doc.tabs[0].id, Some("out")).unwrap();
    assert_eq!(moved, vec![p]);
    td.scripts().output(p, b"after the break\r\n");
    let mut framed = false;
    for e in watcher.drain(Duration::from_millis(500)) {
        if let TestEvent::Msg(Message::Control(m)) = e {
            match m {
                ControlMsg::ScreenGone { reason, .. } => {
                    assert!(
                        !matches!(reason, ScreenEnd::SessionEnded | ScreenEnd::Closed),
                        "{reason:?}"
                    );
                }
                ControlMsg::ScreenFrame { session, .. } => {
                    assert_eq!(session, new);
                    framed = true;
                }
                _ => {}
            }
        }
    }
    assert!(framed);
    let _ = td.stop();
}

// ------------------------------------------------------ a pane leaves

/// Sends `BreakPane`: the answer.
fn break_pane(
    c: &TestConn,
    call: u32,
    pane: PaneId,
    name: Option<&str>,
) -> crabitty_session_proto::move_in::MoveOutcome {
    c.send(ControlMsg::BreakPane {
        call,
        pane,
        name: name.map(str::to_owned),
        free_name: false,
    });
    match c.expect(
        "MovedIn",
        |m| matches!(m, ControlMsg::MovedIn { call: x, .. } if *x == call),
    ) {
        ControlMsg::MovedIn { outcome, .. } => outcome,
        _ => unreachable!(),
    }
}

/// Broken, this shows a pane that leaves its session from a window ended
/// or restarted, with another id, not in a session of its own with one
/// tab, still in the old session, or answered other than with `MovedIn`.
#[test]
fn a_pane_leaves_its_window_s_session_as_a_session_of_its_own() {
    use crabitty_session_proto::move_in::MoveOutcome;
    let td = scripted();
    let c = td.connect();
    let (old, p1) = detached(&td, &c, "work");
    attach(&c, SessionTarget::Id(old));
    assert!(matches!(
        intent(
            &c,
            1,
            Intent::Split {
                pane: p1,
                axis: Axis::Vertical,
                launch: Launch::default()
            }
        ),
        IntentOutcome::Applied { .. }
    ));
    let p2 = *td.scripts().started().last().unwrap();
    let instance = td.handle().panes().get(p2).unwrap().instance();
    let o = break_pane(&c, 5, p2, Some("alone"));
    let MoveOutcome::Done {
        session,
        name,
        tabs,
        panes,
        source_ended,
    } = o
    else {
        panic!("{o:?}")
    };
    assert_ne!(session, old);
    assert_eq!(name, "alone");
    assert_eq!(tabs.len(), 1);
    assert_eq!(panes, vec![p2]);
    assert!(!source_ended);
    assert!(!td.scripts().terminated(p2));
    assert_eq!(td.handle().panes().get(p2).unwrap().instance(), instance);
    let viewer = td.connect();
    let (_, doc) = attach(&viewer, SessionTarget::Id(session));
    assert_eq!(doc.tabs.len(), 1);
    assert_eq!(doc.tabs[0].id, tabs[0]);
    assert_eq!(doc.tabs[0].root.panes(), vec![p2]);
    // The old session keeps the other pane; the window's keys no longer
    // reach the one that left.
    assert!(!c.type_in(p2, b"x"));
    assert!(c.type_in(p1, b"x"));
    // A name that is taken is refused without the free-name flag, in the
    // answer; nothing moved.
    let o = break_pane(&c, 6, p1, Some("alone"));
    assert!(
        matches!(
            o,
            MoveOutcome::Refused {
                code: ErrorCode::Exists,
                ..
            }
        ),
        "{o:?}"
    );
    // A pane of another session, from this window: not found.
    let o = break_pane(&c, 7, p2, None);
    assert!(
        matches!(
            o,
            MoveOutcome::Refused {
                code: ErrorCode::NotFound,
                ..
            }
        ),
        "{o:?}"
    );
    let _ = td.stop();
}

/// Broken, this shows the command line's form (a management connection
/// attached to nothing) refused, a non-admin or read-only one allowed, a
/// guest or a read-only attachment allowed, or a question asked (the
/// command line cannot answer one).
#[test]
fn a_pane_leaves_from_the_command_line_and_only_for_who_may() {
    use crabitty_session_proto::move_in::MoveOutcome;
    let td = scripted();
    let owner = td.connect();
    let (old, p1) = detached(&td, &owner, "work");
    let w = td.connect();
    attach(&w, SessionTarget::Id(old));
    assert!(matches!(
        intent(&w, 1, Intent::NewTab(Launch::default())),
        IntentOutcome::Applied { .. }
    ));
    let p2 = *td.scripts().started().last().unwrap();
    // A peer that may write but is no admin, a read-only peer.
    let n = td.connect_peer(ClientKind::Test, features::OFFERED, Role::ReadWrite, false);
    assert!(matches!(
        break_pane(&n, 1, p2, None),
        MoveOutcome::Refused {
            code: ErrorCode::Forbidden,
            ..
        }
    ));
    let r = td.connect_as(ClientKind::Test, features::OFFERED, Role::ReadOnly);
    assert!(matches!(
        break_pane(&r, 2, p2, None),
        MoveOutcome::Refused {
            code: ErrorCode::Forbidden,
            ..
        }
    ));
    // A read-only attachment of the session.
    let ro = td.connect();
    ro.send(ControlMsg::Attach {
        target: SessionTarget::Id(old),
        params: crabitty_session_proto::msg::AttachParams {
            role: Role::ReadOnly,
            ..attach_params(80, 24)
        },
    });
    ro.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }));
    assert!(matches!(
        break_pane(&ro, 3, p2, None),
        MoveOutcome::Refused {
            code: ErrorCode::Forbidden,
            ..
        }
    ));
    // A guest: its kind list refuses the kind.
    let g = td.connect_guest(ClientKind::Gui, Role::ReadWrite, &["work"]);
    attach(&g, SessionTarget::Name("work".into()));
    g.send(ControlMsg::BreakPane {
        call: 4,
        pane: p2,
        name: None,
        free_name: false,
    });
    assert!(matches!(
        g.expect("the refusal", |m| matches!(
            m,
            ControlMsg::Error { .. } | ControlMsg::MovedIn { .. }
        )),
        ControlMsg::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));
    // A pane that does not exist.
    assert!(matches!(
        break_pane(&owner, 5, PaneId(u64::MAX - 9), None),
        MoveOutcome::Refused {
            code: ErrorCode::NotFound,
            ..
        }
    ));
    assert!(!td.scripts().terminated(p2));
    // The owner's management connection, attached to nothing: the pane's
    // own session, done at once.
    let o = break_pane(&owner, 6, p2, Some("cli"));
    assert!(
        matches!(&o, MoveOutcome::Done { name, panes, source_ended: false, .. }
            if name == "cli" && *panes == vec![p2]),
        "{o:?}"
    );
    // The last pane of a session leaves: the old session goes, the pane
    // runs on.
    let o = break_pane(&owner, 7, p1, Some("last"));
    assert!(
        matches!(
            o,
            MoveOutcome::Done {
                source_ended: true,
                ..
            }
        ),
        "{o:?}"
    );
    assert!(!td.scripts().terminated(p1));
    let _ = td.stop();
}

/// A connection's facts as a window names them, with `marks`.
fn layout_remote(
    marks: crabitty_session_proto::remote::SshMarks,
) -> crabitty_session_proto::remote::RemoteSpawn {
    crabitty_session_proto::remote::RemoteSpawn {
        alias: "web".into(),
        wsl_distro: None,
        marks,
        target: Some("me@web.example:22".into()),
        jump: None,
        group: Some("Clients".into()),
        source: "dev.example.ssh".into(),
    }
}

/// Broken, this shows a session layout's pane that the window named as a
/// connection started without its facts, started with command marks (a
/// pane started from saved state never sends them), another pane given
/// them, a refused or out-of-range entry taken, or the names kept past
/// another request of the connection.
#[test]
fn a_session_layouts_connections_start_plain_with_their_facts() {
    use crabitty_core::remote_launch::RemoteMarks;
    use crabitty_session_proto::remote::SshMarks;
    let td = scripted();
    let c = td.connect();
    let mut bad = layout_remote(SshMarks::Posix);
    bad.alias = "-oProxyCommand=sh".into();
    c.send(ControlMsg::LayoutRemotes {
        remotes: vec![
            (1, layout_remote(SshMarks::Posix)),
            (2, bad),
            (7, layout_remote(SshMarks::Posix)),
        ],
    });
    let (_, _, _, panes) = from_layout(&c, window_doc(), Some("far"), false, launches()).unwrap();
    let fact = td
        .scripts()
        .request(panes[1])
        .remote
        .expect("the connection");
    assert_eq!(fact.alias, "web");
    assert_eq!(fact.marks, RemoteMarks::Plain);
    assert_eq!(fact.group.as_deref(), Some("Clients"));
    assert!(td.scripts().request(panes[0]).remote.is_none());
    assert!(td.scripts().request(panes[2]).remote.is_none(), "refused");

    // Another request in between drops them.
    c.send(ControlMsg::LayoutRemotes {
        remotes: vec![(0, layout_remote(SshMarks::Posix))],
    });
    c.send(ControlMsg::ListSessions { dormant: false });
    c.expect("the list", |m| matches!(m, ControlMsg::SessionList { .. }));
    let (_, _, _, later) = from_layout(&c, window_doc(), Some("near"), false, launches()).unwrap();
    assert!(td.scripts().request(later[0]).remote.is_none());
    let _ = td.stop();
}
