//! `ctl hook-env` live (remote-sessions spec 17.6, 8.1): the session
//! executable this package builds, run as a child of this test with
//! `TMUX_PANE` set, asks a test daemon over the real client library
//! (`Connection::control(TmuxPane)`) which daemon pane shows that tmux
//! pane. The daemon has adopted a session of the scripted fake tmux
//! (`tmux::fake`; no real tmux runs) whose pane process (`pane_pid`) is
//! this test, so the child's parent chain reaches it as it would from a
//! shell inside the pane. Every directory is private to the test.

#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use hermitty_session_proto::msg::{ControlMsg, SessionTarget};
use hermitty_sessiond::testing::{TestDaemon, TestOptions, attach_params};
use hermitty_sessiond::tmux::adopt::{TmuxIo, TmuxSettings};
use hermitty_sessiond::tmux::fake::{FakeConn, FakeTmux};

/// The session executable cargo built for these tests.
fn session_exe() -> PathBuf {
    let me = std::env::current_exe().unwrap();
    let dir = me.parent().unwrap();
    let dir = if dir.ends_with("deps") {
        dir.parent().unwrap()
    } else {
        dir
    };
    let exe = dir.join(format!(
        "{}{}",
        hermitty_brand::SESSION_BINARY_NAME,
        std::env::consts::EXE_SUFFIX
    ));
    assert!(exe.is_file(), "no session executable at {}", exe.display());
    exe
}

fn env_name(name: &str) -> String {
    format!("{}_{name}", hermitty_brand::ENV_PREFIX)
}

/// `ctl hook-env` with `TMUX_PANE=%<pane>` against the daemon at `socket`:
/// exit code, standard output, standard error.
fn hook_env(socket: &Path, pane: u32) -> (Option<i32>, String, String) {
    let out = Command::new(session_exe())
        .args(["ctl", "hook-env"])
        .env_remove(env_name("SESSION"))
        .env_remove(env_name("PANE"))
        .env(env_name("SESSIOND_SOCKET"), socket)
        .env("TMUX_PANE", format!("%{pane}"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn hook_env_names_the_daemon_pane_of_an_adopted_tmux_pane() {
    let mut t = FakeTmux::new();
    let (_, _, theirs) = t.add_session("work", 80, 24);
    // The pane's process is this test: its children run "inside" it.
    t.panes.get_mut(&theirs).unwrap().pid = Some(std::process::id());
    t.attach(None);
    let conn = FakeConn::new(t);
    let c = conn.clone();
    let spawn = Arc::new(move || {
        let (r, w) = c.ends();
        let c2 = c.clone();
        Ok(TmuxIo {
            reader: Box::new(r),
            writer: Box::new(w),
            stop: Box::new(move || c2.close()),
        })
    });
    let td = TestDaemon::start_with(TestOptions {
        tmux: TmuxSettings {
            pause_after_s: 5,
            spawn: Some(spawn),
            ..TmuxSettings::default()
        },
        ..TestOptions::default()
    })
    .unwrap();
    // Before any adoption: exit 1, nothing printed.
    let (code, out, err) = hook_env(&td.socket, theirs);
    assert_eq!(code, Some(1), "{err}");
    assert!(out.is_empty(), "{out}");
    let c = td.connect();
    c.send(ControlMsg::TmuxAdopt {
        target: Some("work".into()),
    });
    c.expect("done", |m| matches!(m, ControlMsg::Done));
    // Attaching waits until the actor has taken the pane in.
    c.send(ControlMsg::Attach {
        target: SessionTarget::Name("tmux:work".into()),
        params: attach_params(80, 24),
    });
    let ControlMsg::Attached { layout, .. } =
        c.expect("attached", |m| matches!(m, ControlMsg::Attached { .. }))
    else {
        unreachable!()
    };
    let ours = layout.tabs[0].focused;
    let (code, out, err) = hook_env(&td.socket, theirs);
    assert_eq!(code, Some(0), "{err}");
    let s = hermitty_core::env::session_variable();
    let p = hermitty_core::env::pane_variable();
    let session_line = out
        .lines()
        .find(|l| l.starts_with(&format!("{s}=")))
        .unwrap_or_else(|| panic!("no {s} in {out:?}"));
    assert!(
        session_line.contains(&format!(",{},", layout.session.0)),
        "{session_line}"
    );
    assert!(
        session_line.contains(&td.socket.display().to_string()),
        "{session_line}"
    );
    assert!(
        out.contains(&format!("{p}='{}'; export {p}\n", ours.0)),
        "{out}"
    );
    // A tmux pane no adopted session shows.
    let (code, out, err) = hook_env(&td.socket, theirs + 1000);
    assert_eq!(code, Some(1), "{err}");
    assert!(out.is_empty(), "{out}");
    assert!(err.contains("not in a tmux session"), "{err}");
}
