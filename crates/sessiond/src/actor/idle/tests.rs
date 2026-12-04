//! Idle time and `KillIdleSession` through the daemon: scripted panes,
//! in-process connections, a private root per test.

use std::time::Duration;

use crabitty_session_proto::control::Rights;
use crabitty_session_proto::ids::{PaneId, SessionId};
use crabitty_session_proto::intent::Launch;
use crabitty_session_proto::msg::{
    Area, ClientKind, ControlMsg, ErrorAbout, ErrorCode, Role, SessionInfo, SessionTarget,
};

use super::{KEPT_CLIENT, KEPT_CONTROLLED, KEPT_RUNNING};
use crate::testing::{TestConn, TestDaemon, TestOptions, attach_params, eventually, private_root};

/// A step long enough for the wall clock to move past rounding.
const STEP: Duration = Duration::from_millis(40);

fn scripted() -> TestDaemon {
    TestDaemon::scripted().unwrap()
}

/// A detached session: its id and first pane.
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
    // Its one pane is the last one started.
    let p = *td.scripts().started().last().expect("a pane");
    (session, p)
}

fn list(c: &TestConn) -> Vec<SessionInfo> {
    c.send(ControlMsg::ListSessions { dormant: false });
    match c.expect("SessionList", |m| {
        matches!(m, ControlMsg::SessionList { .. })
    }) {
        ControlMsg::SessionList { sessions } => sessions,
        _ => unreachable!(),
    }
}

fn entry(c: &TestConn, sid: SessionId) -> SessionInfo {
    list(c)
        .into_iter()
        .find(|s| s.id == sid)
        .expect("the session is listed")
}

fn active(c: &TestConn, sid: SessionId) -> u64 {
    entry(c, sid).last_active_ms.expect("a known time")
}

/// Sends `KillIdleSession` for `sid`: `Ok` for `Done`, else the error's
/// code and message.
fn kill_idle(c: &TestConn, sid: SessionId) -> Result<(), (ErrorCode, String, ErrorAbout)> {
    c.send(ControlMsg::KillIdleSession {
        target: SessionTarget::Id(sid),
    });
    match c.expect("the answer", |m| {
        matches!(m, ControlMsg::Done | ControlMsg::Error { .. })
    }) {
        ControlMsg::Done => Ok(()),
        ControlMsg::Error {
            code,
            message,
            about,
        } => Err((code, message, about)),
        _ => unreachable!(),
    }
}

#[test]
fn the_last_activity_moves_with_output_input_attach_and_detach() {
    let td = scripted();
    let c = td.connect();
    let (sid, p) = detached(&td, &c, "s");
    let t0 = active(&c, sid);
    // Output of a pane.
    std::thread::sleep(STEP);
    td.scripts().output(p, b"hello\r\n");
    eventually("output counts", || active(&c, sid) >= t0 + 20);
    // Input to a pane, from an attached client.
    let a = td.connect();
    a.send(ControlMsg::Attach {
        target: SessionTarget::Id(sid),
        params: attach_params(80, 24),
    });
    a.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }));
    let t1 = active(&c, sid);
    std::thread::sleep(STEP);
    a.input(p, b"ls\r").unwrap();
    let t2 = active(&c, sid);
    assert!(t2 >= t1 + 20, "{t1} {t2}");
    // A detach.
    std::thread::sleep(STEP);
    a.send(ControlMsg::Detach);
    eventually("detached", || entry(&c, sid).clients == 0);
    let t3 = active(&c, sid);
    assert!(t3 >= t2 + 20, "{t2} {t3}");
    // An attach.
    std::thread::sleep(STEP);
    let b = td.connect();
    b.send(ControlMsg::Attach {
        target: SessionTarget::Id(sid),
        params: attach_params(80, 24),
    });
    b.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }));
    assert!(active(&c, sid) >= t3 + 20);
}

#[test]
fn a_program_runs_unless_the_shell_is_in_the_foreground_with_no_command() {
    let td = scripted();
    let c = td.connect();
    let (sid, p) = detached(&td, &c, "s");
    // A pane the daemon cannot tell about runs a program.
    td.scripts().set_program_running(p, None);
    assert!(entry(&c, sid).running);
    td.scripts().set_program_running(p, Some(true));
    assert!(entry(&c, sid).running);
    td.scripts().set_program_running(p, Some(false));
    assert!(!entry(&c, sid).running);
    // The shell integration reports a command in progress.
    td.scripts().output(
        p,
        b"\x1b]133;A\x07$ \x1b]133;B\x07sleep 300\r\n\x1b]133;C\x07",
    );
    eventually("a command in progress", || entry(&c, sid).running);
    td.scripts().output(p, b"\x1b]133;D;0\x07\x1b]133;A\x07$ ");
    eventually("back at the prompt", || !entry(&c, sid).running);
    // An ended pane runs nothing, whatever the system would say.
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        config_toml: "shell.on_exit = \"hold\"\n".into(),
        ..TestOptions::default()
    })
    .unwrap();
    let c = td.connect();
    let (sid, p) = detached(&td, &c, "s");
    td.scripts().set_program_running(p, None);
    assert!(entry(&c, sid).running);
    td.scripts().exit(p, 0);
    eventually("the ended pane", || !entry(&c, sid).running);
}

#[test]
fn kill_idle_session_ends_an_idle_detached_session_only() {
    let td = scripted();
    let c = td.connect();
    // Idle and detached: ended, with a record as for `kill`.
    let (idle, p) = detached(&td, &c, "idle");
    td.scripts().set_program_running(p, Some(false));
    assert_eq!(kill_idle(&c, idle), Ok(()));
    assert!(!list(&c).iter().any(|s| s.id == idle));
    eventually("its pane ended", || td.scripts().terminated(p));

    // A program runs, or the daemon cannot tell: kept.
    let (busy, p) = detached(&td, &c, "busy");
    td.scripts().set_program_running(p, Some(true));
    let e = kill_idle(&c, busy).unwrap_err();
    assert_eq!(
        e,
        (
            ErrorCode::Invalid,
            KEPT_RUNNING.to_owned(),
            ErrorAbout::Session(busy)
        )
    );
    td.scripts().set_program_running(p, None);
    assert_eq!(kill_idle(&c, busy).unwrap_err().1, KEPT_RUNNING);
    assert!(!td.scripts().terminated(p));

    // A client attached: kept.
    let (seen, p) = detached(&td, &c, "seen");
    td.scripts().set_program_running(p, Some(false));
    let w = td.connect();
    w.send(ControlMsg::Attach {
        target: SessionTarget::Id(seen),
        params: attach_params(80, 24),
    });
    w.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }));
    assert_eq!(kill_idle(&c, seen).unwrap_err().1, KEPT_CLIENT);
    // Detached again, it goes.
    w.send(ControlMsg::Detach);
    eventually("detached", || entry(&c, seen).clients == 0);
    assert_eq!(kill_idle(&c, seen), Ok(()));

    // A program connected through the commands: kept.
    let (held, p) = detached(&td, &c, "held");
    td.scripts().set_program_running(p, Some(false));
    let ctl = td.connect();
    ctl.send(ControlMsg::ControlOpen {
        session: SessionTarget::Id(held),
        token: None,
        want: Rights(Rights::READ_SCREEN),
        label: "a test".into(),
    });
    ctl.expect("ControlOpened", |m| {
        matches!(m, ControlMsg::ControlOpened { .. })
    });
    assert_eq!(kill_idle(&c, held).unwrap_err().1, KEPT_CONTROLLED);
    assert!(list(&c).iter().any(|s| s.id == held));
}

#[test]
fn kill_idle_session_is_refused_to_another_account_and_to_a_non_admin() {
    let td = scripted();
    let c = td.connect();
    let (sid, p) = detached(&td, &c, "shared");
    td.scripts().set_program_running(p, Some(false));
    let g = td.connect_guest(ClientKind::Test, Role::ReadWrite, &["shared"]);
    g.send(ControlMsg::KillIdleSession {
        target: SessionTarget::Id(sid),
    });
    match g.expect("Error", |m| matches!(m, ControlMsg::Error { .. })) {
        ControlMsg::Error { code, .. } => assert_eq!(code, ErrorCode::Forbidden),
        _ => unreachable!(),
    }
    let n = td.connect_peer(
        ClientKind::Test,
        crabitty_session_proto::features::OFFERED,
        Role::ReadWrite,
        false,
    );
    assert_eq!(kill_idle(&n, sid).unwrap_err().0, ErrorCode::Forbidden);
    // Still there, for its owner to end.
    assert_eq!(kill_idle(&c, sid), Ok(()));
}

#[test]
fn the_last_activity_is_saved_and_shown_for_a_dormant_session() {
    let root = private_root().unwrap();
    let opts = TestOptions {
        scripted: true,
        services: true,
        config_toml: "sessiond.resurrect = \"ask\"\n".into(),
        root: Some(root),
        ..TestOptions::default()
    };
    let (sid, t) = {
        let td = TestDaemon::start_with(opts.clone()).unwrap();
        let c = td.connect();
        let (sid, p) = detached(&td, &c, "keep");
        std::thread::sleep(STEP);
        td.scripts().output(p, b"hello\r\n");
        eventually("output counts", || {
            entry(&c, sid).last_active_ms > Some(entry(&c, sid).created_ms + 20)
        });
        let t = active(&c, sid);
        // Stopped as by a signal: the session stays on disk, with its time.
        td.stop();
        (sid, t)
    };
    std::thread::sleep(STEP);
    let td = TestDaemon::start_with(opts).unwrap();
    let c = td.connect();
    c.send(ControlMsg::ListSessions { dormant: true });
    let ControlMsg::SessionList { sessions } = c.expect("SessionList", |m| {
        matches!(m, ControlMsg::SessionList { .. })
    }) else {
        unreachable!()
    };
    let d = sessions
        .iter()
        .find(|s| s.id == sid)
        .expect("the dormant session");
    assert!(d.dormant && !d.running, "{d:?}");
    let saved = d.last_active_ms.expect("a saved time");
    assert!(saved.abs_diff(t) <= 10, "{saved} {t}");
}

#[test]
fn a_session_started_with_a_program_of_its_own_runs_it_until_it_ends() {
    let td = scripted();
    let c = td.connect();
    c.send(ControlMsg::NewSession {
        name: Some("logs".into()),
        launch: Launch {
            argv: Some(vec!["tail".into(), "-f".into(), "/var/log/syslog".into()]),
            ..Launch::default()
        },
        size: Some(Area { cols: 80, rows: 24 }),
        attach: None,
    });
    let sid = match c.expect("Created", |m| {
        matches!(m, ControlMsg::Created { .. } | ControlMsg::Error { .. })
    }) {
        ControlMsg::Created { session, .. } => session,
        other => panic!("{other:?}"),
    };
    let p = *td.scripts().started().last().expect("a pane");
    // The program is the pane's own: the system sees no other one in the
    // foreground, and it still runs.
    td.scripts().set_program_running(p, Some(false));
    assert!(entry(&c, sid).running);
    assert_eq!(kill_idle(&c, sid).unwrap_err().1, KEPT_RUNNING);
    assert!(!td.scripts().terminated(p));
}

#[test]
fn a_bare_shell_is_a_shell_with_login_flags_at_most() {
    let v = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect::<Vec<String>>();
    for shell in [
        &[][..],
        &["/bin/bash"],
        &["-zsh"],
        &["fish", "-l"],
        &["bash", "--login", "-i"],
        // `cmd` with switches that run nothing: a shell at its prompt.
        &["cmd.exe", "/d"],
        &[
            r"C:\Windows\system32\CMD.EXE",
            "/D",
            "/Q",
            "/e:on",
            "/V:OFF",
            "/t:0a",
        ],
        &["cmd", "/u"],
    ] {
        assert!(super::bare_shell(&v(shell)), "{shell:?}");
    }
    for program in [
        &["sleep", "300"][..],
        &["sh", "-c", "sleep 300"],
        &["/usr/bin/tail", "-f", "x"],
        &["bash", "script.sh"],
        // `cmd` running a command, or with a switch only `cmd` knows given
        // to another shell.
        &["cmd.exe", "/d", "/c", "ping 127.0.0.1"],
        &["cmd.exe", "/k", "dir"],
        &["cmd.exe", "/s"],
        &["cmd.exe", "/e:"],
        &["cmd.exe", "script.cmd"],
        &["bash", "/d"],
    ] {
        assert!(!super::bare_shell(&v(program)), "{program:?}");
    }
}
