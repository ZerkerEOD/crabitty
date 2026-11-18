//! Exit test E7, `exit7_agents` (mobile spec 20.4, 9, 18.1, 18.3): the
//! real phone core and the real agents service plugin (the bundled
//! plugin started by the daemon's headless plugin host through the plugin
//! tool's sandbox launcher, with a private `~`), an admin phone paired
//! over loopback TLS.
//! - `the_phone_follows_the_demo_sessions_and_answers_as_admin`: the
//!   phone opens the `agents` channel on a connection without an
//!   attachment (feature bit 13; the daemon lists no attached client),
//!   sees the demo plugin's two sessions, follows one and receives its
//!   transcript, receives the demo permission request and answers it
//!   (closed `allow`, `decide` succeeded).
//! - `a_held_request_ends_no_watcher_when_the_channel_closes`: in a real
//!   shell pane a Claude Code `SessionStart` hook binds an agent session
//!   (the session executable's `ctl hook`, verified by the daemon), the
//!   phone follows it, a `PermissionRequest` hook is held while the admin
//!   phone watches and is offered to it; the phone closes its channel and
//!   the request ends with no decision: the hook returns without one and
//!   the plugin raises `permission-decided` with the no-watcher outcome.
//!
//! Needs the workspace binaries (`cargo build --workspace --bins`: the
//! plugin tool, the plugin's executable, the session executable); without
//! them, or where the sandbox cannot start a service plugin, each test
//! skips with a `skipping:` line.

// `testing`: the fakes of 11.5 (`cargo test --all-features`, as `just test` runs).
#![cfg(all(target_os = "linux", feature = "testing"))]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod exit7_common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use exit7_common::{
    AgentsWorld, Phone, SLOW, T, agents_plugin_dir, agents_world, invite, open_agents, skip, until,
    until_some, wait, workspace_binary,
};
use hermitty_mobile_core::testing::{AgentsEvent, RecordingAgentsEvents};
use hermitty_mobile_core::{DeviceRole, PermissionOutcome};
use hermitty_session_proto::intent::Launch;
use hermitty_session_proto::msg::ControlMsg;
use hermitty_sessiond::testing::attach_params;

#[test]
fn the_phone_follows_the_demo_sessions_and_answers_as_admin() {
    const TEST: &str = "exit7_agents demo";
    let Some(w) = agents_world(TEST, true, "demo = true") else {
        return;
    };
    let local = w.td().connect();
    let inv = invite(&local, DeviceRole::Admin, true, false, false);
    let phone = Phone::new("e7 admin");
    let host = phone.pair(&inv.uri);
    let ev = Arc::new(RecordingAgentsEvents::default());
    let ch = match open_agents(&phone, &host.id, ev.clone()) {
        Ok(c) => c,
        Err(why) => {
            skip(TEST, &why);
            return;
        }
    };
    // Without an attachment: the daemon has no session, no attached
    // client.
    assert!(
        wait(phone.core.sessions(host.id.clone()))
            .unwrap()
            .iter()
            .all(|s| s.clients == 0)
    );
    let sessions = until_some("both demo sessions", SLOW, || {
        let s = ch.sessions();
        (s.len() >= 2).then_some(s)
    });
    let claude = sessions
        .iter()
        .find(|s| s.id.ends_with("demo-claude"))
        .expect("the Claude demo session")
        .clone();
    assert!(sessions.iter().any(|s| s.id.ends_with("demo-codex")));
    assert!(ch.can_decide(), "an admin phone may decide");

    ch.subscribe(claude.id.clone());
    ev.0.wait_for(SLOW, |e| {
        matches!(e, AgentsEvent::Transcript(id, entries, _) if *id == claude.id && !entries.is_empty())
    })
    .expect("the transcript");
    let t = ch.transcript(claude.id.clone());
    assert!(
        t.iter().any(|e| e.text.contains("line endings")),
        "the demo transcript: {t:?}"
    );
    let req = until_some("the demo permission request", SLOW, || {
        ev.0.snapshot().iter().find_map(|e| match e {
            AgentsEvent::Permission(p) => Some(p.clone()),
            _ => None,
        })
    });
    assert_eq!(req.agent_session, claude.id);
    assert_eq!(req.tool, "Bash");
    assert!(req.can_answer);
    ch.decide(req.id.clone(), true).expect("decided");
    ev.0.wait_for(SLOW, |e| {
        *e == AgentsEvent::PermissionClosed(req.id.clone(), PermissionOutcome::Allow)
    })
    .expect("closed allow");
    ev.0.wait_for(
        SLOW,
        |e| matches!(e, AgentsEvent::Result(op, true, _) if op == "decide"),
    )
    .expect("a successful decide");
    ch.close_channel();
}

// ------------------------------------------------------------- real hooks

const SID: &str = "5f2c1d7e-8a9b-4c3d-9e0f-1a2b3c4d5e6f";
const KEY: &str = "claude:5f2c1d7e-8a9b-4c3d-9e0f-1a2b3c4d5e6f";

fn quote(p: &Path) -> String {
    let s = p.to_str().unwrap();
    assert!(!s.contains('\''), "{s}");
    format!("'{s}'")
}

/// A hook running in the pane, its files.
struct Running {
    out: PathBuf,
    rc: PathBuf,
}

impl Running {
    fn done(&self) -> bool {
        self.rc.is_file()
    }

    fn wait(&self, limit: Duration) -> (i32, Vec<u8>) {
        let end = Instant::now() + limit;
        loop {
            if let Ok(s) = std::fs::read_to_string(&self.rc) {
                return (
                    s.trim().parse().unwrap(),
                    std::fs::read(&self.out).unwrap_or_default(),
                );
            }
            assert!(Instant::now() < end, "the hook did not end");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Types `ctl hook <id> claude <fixture>` into the pane, in the
/// background (`/HOME` in the fixture is the private home).
fn claude_hook(
    w: &AgentsWorld,
    c: &hermitty_sessiond::testing::TestConn,
    pane: hermitty_session_proto::ids::PaneId,
    exe: &Path,
    fixture: &str,
    tag: u32,
) -> Running {
    let work = w.dir.path("w");
    let payload = std::fs::read_to_string(
        agents_plugin_dir()
            .join("tests/fixtures/hooks")
            .join(fixture),
    )
    .unwrap()
    .replace("/HOME", w.home.to_str().unwrap());
    let (input, out, rc, script) = (
        work.join(format!("{tag}.in")),
        work.join(format!("{tag}.out")),
        work.join(format!("{tag}.rc")),
        work.join(format!("{tag}.sh")),
    );
    std::fs::write(&input, payload).unwrap();
    std::fs::write(
        &script,
        format!(
            "exec {exe} ctl hook {id} claude <{i} >{o} 2>/dev/null\n",
            exe = quote(exe),
            id = w.id,
            i = quote(&input),
            o = quote(&out),
        ),
    )
    .unwrap();
    let line = format!(
        "{{ sh {s}; echo $? >{r}.t; mv {r}.t {r}; }} &\n",
        s = quote(&script),
        r = quote(&rc),
    );
    c.input(pane, line.as_bytes()).unwrap();
    Running { out, rc }
}

#[test]
fn a_held_request_ends_no_watcher_when_the_channel_closes() {
    const TEST: &str = "exit7_agents no-watcher";
    let exe = match workspace_binary(hermitty_brand::SESSION_BINARY_NAME) {
        Ok(e) => e,
        Err(why) => {
            skip(TEST, &why);
            return;
        }
    };
    let Some(w) = agents_world(TEST, false, "permission_timeout = 120") else {
        return;
    };
    // The local client's real shell pane, where the agent "runs".
    let c = w.td().connect();
    c.send(ControlMsg::NewSession {
        name: Some("agents".into()),
        launch: Launch::default(),
        size: None,
        attach: Some(attach_params(80, 24)),
    });
    let ControlMsg::Attached { panes, .. } =
        c.expect("Attached", |m| matches!(m, ControlMsg::Attached { .. }))
    else {
        unreachable!()
    };
    let pane = panes[0].pane;

    let inv = invite(&c, DeviceRole::Admin, true, false, false);
    let phone = Phone::new("e7 watcher");
    let host = phone.pair(&inv.uri);
    let ev = Arc::new(RecordingAgentsEvents::default());
    let ch = match open_agents(&phone, &host.id, ev.clone()) {
        Ok(ch) => ch,
        Err(why) => {
            skip(TEST, &why);
            return;
        }
    };
    until("an admin channel", SLOW, || ch.can_decide());

    // The agent session starts in the pane; the phone follows it.
    let r = claude_hook(&w, &c, pane, &exe, "claude-session-start.json", 1);
    assert_eq!(r.wait(SLOW), (0, Vec::new()), "status hooks never decide");
    until("the agent session listed", SLOW, || {
        ch.sessions().iter().any(|s| s.id == KEY)
    });
    ch.subscribe(KEY.into());
    std::thread::sleep(Duration::from_millis(300));

    // A permission request: held while the admin phone watches.
    let r = claude_hook(&w, &c, pane, &exe, "claude-permission-request.json", 2);
    let req = until_some("the request offered to the phone", SLOW, || {
        ev.0.snapshot().iter().find_map(|e| match e {
            AgentsEvent::Permission(p) if p.agent_session == KEY => Some(p.clone()),
            _ => None,
        })
    });
    assert_eq!(req.tool, "Bash");
    std::thread::sleep(Duration::from_millis(500));
    assert!(!r.done(), "held while the admin phone watches");

    // The phone goes away: no watcher, no decision.
    ch.close_channel();
    let (code, out) = r.wait(SLOW);
    assert_eq!((code, out.as_slice()), (0, b"".as_slice()), "no decision");
    let decided = until_some("the permission-decided event", T, || {
        w.events("permission-decided").into_iter().last()
    });
    assert!(
        decided["outcome"]
            .as_str()
            .is_some_and(|o| o.contains("watcher")),
        "the no-watcher outcome: {decided}"
    );
    assert!(
        !ev.0.snapshot().iter().any(|e| matches!(
            e,
            AgentsEvent::PermissionClosed(_, PermissionOutcome::Allow | PermissionOutcome::Deny)
        )),
        "nothing decided"
    );
    let _ = SID;
}
