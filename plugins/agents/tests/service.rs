//! The plugin's behaviour over a scripted host (`fake::FakeHost`): hook
//! calls, the permission broker's rules of spec 17.4 end to end through
//! the channel, transcript tailing, discovery, input, spawning, the hook
//! installation and demo mode. Files live under a private directory that
//! stands for `~`; nothing reads the user's agent directories.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use hermitty_plugin_agents::fake::FakeHost;
use hermitty_plugin_agents::schema::{Agent, ClientMsg, Outcome, ServerMsg, State};
use hermitty_plugin_agents::service::Service;
use hermitty_plugin_rpc::remote as rr;

const SID: &str = "5f2c1d7e-8a9b-4c3d-9e0f-1a2b3c4d5e6f";
const KEY: &str = "claude:5f2c1d7e-8a9b-4c3d-9e0f-1a2b3c4d5e6f";

struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn home() -> Dir {
    static N: AtomicU64 = AtomicU64::new(0);
    let d = std::env::temp_dir().join(format!(
        "agents-service-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Dir(d)
}

fn fixture(p: &str) -> Vec<u8> {
    std::fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(p),
    )
    .unwrap()
}

/// The transcript of the fixtures, placed under the fake home; the hook
/// fixtures name it with `/HOME/` as a placeholder.
fn transcript_path(home: &Path) -> PathBuf {
    home.join(".claude/projects/-home-user-parser")
        .join(format!("{SID}.jsonl"))
}

fn hook_payload(home: &Path, name: &str) -> Vec<u8> {
    hook_payload_with(home, name, "/HOME", "/HOME")
}

/// The fixture with `from` replaced by `to` first, then `/HOME` by the
/// fake home as a JSON string body (a Windows path's backslashes escaped).
fn hook_payload_with(home: &Path, name: &str, from: &str, to: &str) -> Vec<u8> {
    let home = home.to_str().unwrap().replace('\\', "\\\\");
    String::from_utf8(fixture(&format!("hooks/{name}")))
        .unwrap()
        .replace(from, to)
        .replace("/HOME", &home)
        .into_bytes()
}

struct World {
    _dir: Dir,
    h: FakeHost,
    svc: Service,
    next_call: u64,
}

impl World {
    fn new() -> Self {
        let dir = home();
        let mut h = FakeHost::new(&dir.0);
        h.panes = vec![pane(7, Some("claude"), Some("/home/user/parser"))];
        h.sessions = vec![rr::SessionInfo {
            id: 3,
            name: "work".into(),
            host: "h".into(),
            created: 0,
            panes: vec![7],
            clients: 1,
        }];
        let mut svc = Service::new("io.zerkersec.agents");
        svc.activate(&mut h).unwrap();
        Self {
            _dir: dir,
            h,
            svc,
            next_call: 100,
        }
    }

    fn home(&self) -> PathBuf {
        self.h.home.clone()
    }

    fn hook(&mut self, name: &str, verified: bool) -> (u64, rr::HookReply) {
        self.next_call += 1;
        let call = rr::HookCall {
            call_id: self.next_call,
            hook: "claude".into(),
            args: vec!["claude".into()],
            payload: hook_payload(&self.home(), name),
            pane: Some(7),
            verified,
        };
        let r = self.svc.on_hook(&mut self.h, call);
        (self.next_call, r)
    }

    fn open(&mut self, chan: u64, rw: bool) {
        self.svc.on_channel(
            &mut self.h,
            rr::ChannelEvent::Opened(rr::ChannelOpened {
                chan,
                client: chan,
                role: if rw {
                    rr::ClientRole::ReadWrite
                } else {
                    rr::ClientRole::ReadOnly
                },
                name: "agents".into(),
            }),
        );
    }

    fn say(&mut self, chan: u64, m: &ClientMsg) {
        self.svc
            .on_channel(&mut self.h, rr::ChannelEvent::Data(chan, m.encode()));
    }

    fn close(&mut self, chan: u64) {
        self.svc.on_channel(
            &mut self.h,
            rr::ChannelEvent::Closed(chan, rr::CloseReason::Normal),
        );
    }

    fn subscribe(&mut self, chan: u64) {
        self.say(
            chan,
            &ClientMsg::Subscribe {
                agent_session: KEY.into(),
                from: None,
            },
        );
    }

    fn tick(&mut self, ms: u64) {
        self.h.now += ms;
        self.svc.on_timer(&mut self.h);
    }

    fn permission_id(&mut self, chan: u64) -> u64 {
        self.h
            .take(chan)
            .into_iter()
            .find_map(|m| match m {
                ServerMsg::Permission { id, .. } => Some(id),
                _ => None,
            })
            .expect("a permission message")
    }
}

fn pane(id: u64, fg: Option<&str>, cwd: Option<&str>) -> rr::PaneInfo {
    rr::PaneInfo {
        id,
        tab: 1,
        window: 3,
        title: "t".into(),
        cwd: cwd.map(Into::into),
        foreground: fg.map(Into::into),
        profile: None,
        rows: 24,
        cols: 80,
        focused: false,
        integrated: true,
        opened_by_caller: false,
    }
}

fn result_of(msgs: &[ServerMsg], op: &str) -> Option<(bool, String)> {
    msgs.iter().rev().find_map(|m| match m {
        ServerMsg::Result { op: o, ok, message } if o == op => Some((*ok, message.clone())),
        _ => None,
    })
}

fn decided(h: &FakeHost) -> Vec<String> {
    h.events
        .iter()
        .filter(|(n, _)| n == "permission-decided")
        .map(|(_, d)| {
            let v: serde_json::Value = serde_json::from_str(d).unwrap();
            v["outcome"].as_str().unwrap().to_owned()
        })
        .collect()
}

#[test]
fn status_hooks_bind_the_pane_and_raise_events() {
    let mut w = World::new();
    w.open(1, true);
    let (_, r) = w.hook("claude-session-start.json", true);
    assert_eq!(r, rr::HookReply::None);
    let s = &w.svc.registry().sessions[KEY];
    assert_eq!(
        (s.pane, s.session, s.state),
        (Some(7), Some(3), State::Started)
    );
    w.hook("claude-user-prompt-submit.json", true);
    assert_eq!(w.svc.registry().sessions[KEY].state, State::Working);
    w.hook("claude-notification.json", true);
    w.hook("claude-stop.json", true);
    assert_eq!(w.svc.registry().sessions[KEY].state, State::Waiting);
    let names: Vec<&str> = w.h.events.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["waiting", "finished"]);
    let msgs = w.h.take(1);
    assert!(msgs.iter().any(|m| matches!(m, ServerMsg::Status { session } if session.key == KEY && session.state == State::Waiting && !session.read_only)));
    w.hook("claude-session-end.json", true);
    let s = &w.svc.registry().sessions[KEY];
    assert_eq!((s.pane, s.state), (None, State::Ended));
}

#[test]
fn an_unverified_hook_reports_status_but_never_binds_or_holds() {
    let mut w = World::new();
    w.open(1, true);
    w.hook("claude-user-prompt-submit.json", false);
    assert_eq!(w.svc.registry().sessions[KEY].pane, None);
    w.subscribe(1);
    let (_, r) = w.hook("claude-permission-request.json", false);
    assert_eq!(r, rr::HookReply::None);
    assert_eq!(decided(&w.h), ["unverified"]);
}

#[test]
fn a_watched_request_is_held_and_answered_allow_then_deny() {
    let mut w = World::new();
    w.hook("claude-session-start.json", true);
    w.open(1, true);
    w.subscribe(1);
    w.h.take(1);
    let (call, r) = w.hook("claude-permission-request.json", true);
    assert_eq!(r, rr::HookReply::Pending);
    assert_eq!(w.svc.registry().sessions[KEY].state, State::Permission);
    let id = w.permission_id(1);
    w.say(1, &ClientMsg::Decide { id, allow: true });
    let (got, bytes) = w.h.replies.last().unwrap().clone();
    assert_eq!(got, call);
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["hookSpecificOutput"]["decision"]["behavior"], "allow");
    assert!(w.h.take(1).iter().any(
        |m| matches!(m, ServerMsg::PermissionClosed { id: i, outcome: Outcome::Allow } if *i == id)
    ));
    // A second answer finds nothing.
    w.say(1, &ClientMsg::Decide { id, allow: false });
    assert!(!result_of(&w.h.take(1), "decide").unwrap().0);
    // Deny.
    let (call, _) = w.hook("claude-permission-request.json", true);
    let id = w.permission_id(1);
    w.say(1, &ClientMsg::Decide { id, allow: false });
    let (got, bytes) = w.h.replies.last().unwrap().clone();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        (
            got,
            v["hookSpecificOutput"]["decision"]["behavior"].as_str()
        ),
        (call, Some("deny"))
    );
    assert_eq!(decided(&w.h), ["allow", "deny"]);
    assert_eq!(w.svc.registry().sessions[KEY].state, State::Working);
}

#[test]
fn read_only_watchers_neither_hold_nor_answer() {
    let mut w = World::new();
    w.hook("claude-session-start.json", true);
    w.open(1, false);
    w.subscribe(1);
    // Only a read-only watcher: no decision at once.
    let (_, r) = w.hook("claude-permission-request.json", true);
    assert_eq!(r, rr::HookReply::None);
    assert_eq!(decided(&w.h), ["no-watcher"]);
    // With a read-write watcher it is held; the read-only answer is dropped.
    w.open(2, true);
    w.subscribe(2);
    w.h.take(1);
    w.hook("claude-permission-request.json", true);
    let id = w.permission_id(1);
    w.say(1, &ClientMsg::Decide { id, allow: true });
    assert!(
        w.h.replies.is_empty(),
        "a read-only answer never reaches the agent"
    );
    assert_eq!(w.svc.broker().pending().count(), 1);
    // Read-only clients can send nothing that acts.
    w.say(
        1,
        &ClientMsg::Prompt {
            agent_session: KEY.into(),
            text: "rm -rf /".into(),
        },
    );
    w.say(1, &ClientMsg::Demo { on: true });
    assert!(w.h.typed.is_empty());
    assert!(!w.svc.registry().sessions.keys().any(|k| k.contains("demo")));
}

#[test]
fn without_a_watcher_there_is_no_decision_at_once() {
    let mut w = World::new();
    w.hook("claude-session-start.json", true);
    w.open(1, true); // connected, but not watching this session
    let (call, r) = w.hook("claude-permission-request.json", true);
    assert_eq!(r, rr::HookReply::None);
    assert!(w.h.replies.is_empty() && !w.h.released.contains(&call));
    assert_eq!(decided(&w.h), ["no-watcher"]);
}

#[test]
fn the_timeout_and_the_last_watcher_leaving_give_no_decision() {
    let mut w = World::new();
    w.h.settings = vec![("permission_timeout".into(), "2".into())];
    w.svc = Service::new("io.zerkersec.agents");
    w.svc.activate(&mut w.h).unwrap();
    w.hook("claude-session-start.json", true);
    w.open(1, true);
    w.subscribe(1);
    let (call, _) = w.hook("claude-permission-request.json", true);
    w.tick(1_900);
    assert!(w.h.released.is_empty());
    w.tick(200);
    assert_eq!(w.h.released, [call]);
    assert!(w.h.replies.is_empty(), "never allowed by default");
    // Last read-write watcher leaves.
    let (call, _) = w.hook("claude-permission-request.json", true);
    w.close(1);
    assert_eq!(w.h.released.last(), Some(&call));
    assert_eq!(decided(&w.h), ["timeout", "no-watcher"]);
    // Unsubscribing does the same.
    w.open(2, true);
    w.subscribe(2);
    let (call, _) = w.hook("claude-permission-request.json", true);
    w.say(
        2,
        &ClientMsg::Unsubscribe {
            agent_session: KEY.into(),
        },
    );
    assert_eq!(w.h.released.last(), Some(&call));
}

#[test]
fn an_answer_after_the_hosts_deadline_is_reported() {
    let mut w = World::new();
    w.hook("claude-session-start.json", true);
    w.open(1, true);
    w.subscribe(1);
    w.h.take(1);
    let (call, _) = w.hook("claude-permission-request.json", true);
    let id = w.permission_id(1);
    w.h.gone_calls.push(call);
    w.say(1, &ClientMsg::Decide { id, allow: true });
    let (ok, msg) = result_of(&w.h.take(1), "decide").unwrap();
    assert!(!ok && msg.contains("already ended"), "{msg}");
}

#[test]
fn transcripts_tail_and_reach_watchers() {
    let mut w = World::new();
    let path = transcript_path(&w.home());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let full = fixture("claude/session.jsonl");
    let cut = full.iter().position(|b| *b == b'\n').unwrap() + 1;
    std::fs::write(&path, &full[..cut]).unwrap();
    w.hook("claude-session-start.json", true);
    w.open(1, true);
    w.subscribe(1);
    let first: Vec<_> =
        w.h.take(1)
            .into_iter()
            .filter_map(|m| match m {
                ServerMsg::Transcript { entries, from, .. } => Some((from, entries.len())),
                _ => None,
            })
            .collect();
    assert_eq!(first, [(0, 1)]);
    // The rest is appended; a watched transcript is read within a tick.
    std::fs::write(&path, &full).unwrap();
    w.tick(500);
    let more: Vec<_> =
        w.h.take(1)
            .into_iter()
            .filter_map(|m| match m {
                ServerMsg::Transcript { entries, from, .. } => Some((from, entries)),
                _ => None,
            })
            .collect();
    assert_eq!(more.len(), 1);
    assert_eq!(more[0].0, 1);
    assert_eq!(more[0].1.len(), 9);
    // A transcript path outside what the broker grants is not read.
    let mut w = World::new();
    let call = hook_payload_with(
        &w.home(),
        "claude-session-start.json",
        &format!("/HOME/.claude/projects/-home-user-parser/{SID}.jsonl"),
        "/etc/shadow.jsonl",
    );
    w.svc.on_hook(
        &mut w.h,
        rr::HookCall {
            call_id: 1,
            hook: "claude".into(),
            args: vec![],
            payload: call,
            pane: Some(7),
            verified: true,
        },
    );
    assert!(w.svc.registry().sessions[KEY].tail.as_ref().unwrap().failed);
}

#[test]
fn prompts_and_spawns() {
    let mut w = World::new();
    w.hook("claude-session-start.json", true);
    w.open(1, true);
    w.say(
        1,
        &ClientMsg::Prompt {
            agent_session: KEY.into(),
            text: "run\n the\u{1b}[2J tests".into(),
        },
    );
    assert_eq!(w.h.typed, [(7, "run the[2J tests\r".to_owned())]);
    // A session without a pane takes no input.
    w.hook("claude-session-end.json", true);
    w.say(
        1,
        &ClientMsg::Prompt {
            agent_session: KEY.into(),
            text: "x".into(),
        },
    );
    assert!(!result_of(&w.h.take(1), "prompt").unwrap().0);
    // Spawning is refused outside the workspaces, allowed within.
    let spawn = |cwd: &str| ClientMsg::Spawn {
        agent: Agent::Codex,
        session: 3,
        cwd: cwd.into(),
    };
    w.say(1, &spawn("/home/user/parser"));
    assert!(w.h.opened.is_empty());
    w.h.settings = vec![("workspaces".into(), "[\"/home/user\"]".into())];
    w.svc = Service::new("io.zerkersec.agents");
    w.svc.activate(&mut w.h).unwrap();
    w.open(2, true);
    w.say(2, &spawn("/home/user/../../etc"));
    w.say(2, &spawn("/home/user/parser"));
    assert_eq!(
        w.h.opened,
        [(
            3,
            vec!["codex".to_owned()],
            Some("/home/user/parser".to_owned())
        )]
    );
}

#[test]
fn the_process_scan_and_the_file_scan_find_sessions() {
    let mut w = World::new();
    let path = transcript_path(&w.home());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, fixture("claude/session.jsonl")).unwrap();
    let codex = w.home().join(".codex/sessions/2026/11/17");
    std::fs::create_dir_all(&codex).unwrap();
    std::fs::write(
        codex.join("rollout-2026-11-17T09-00-00-0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b.jsonl"),
        fixture("codex/rollout.jsonl"),
    )
    .unwrap();
    // The fake clock: "now" is the files' time.
    w.h.now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    w.tick(5_000);
    let s = &w.svc.registry().sessions[KEY];
    assert_eq!(
        (s.pane, s.session),
        (Some(7), Some(3)),
        "pane 7 runs claude in that directory"
    );
    // A client connects: the recent files are listed, the rollout read-only
    // (sent with the next call: the host takes a channel's messages only
    // after its `opened` handler returned).
    w.open(1, true);
    assert!(w.h.take(1).is_empty());
    w.tick(0);
    let msgs = w.h.take(1);
    let Some(ServerMsg::Sessions { sessions }) = msgs
        .iter()
        .rev()
        .find(|m| matches!(m, ServerMsg::Sessions { .. }))
    else {
        panic!("{msgs:?}")
    };
    let codex = sessions
        .iter()
        .find(|s| s.agent == Agent::Codex)
        .expect("rollout found");
    assert!(codex.read_only);
    assert_eq!(codex.session_id, "0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b");
    // The pane stops running claude: the binding goes.
    w.h.panes = vec![pane(7, Some("bash"), None)];
    w.tick(5_000);
    assert_eq!(w.svc.registry().sessions[KEY].pane, None);
    // A pane running an agent with no transcript gets a placeholder that a
    // verified hook replaces.
    w.h.panes = vec![pane(7, Some("claude"), Some("/elsewhere"))];
    w.tick(5_000);
    assert!(w.svc.registry().sessions.contains_key("claude:pane-7"));
    w.hook("claude-user-prompt-submit.json", true);
    assert!(!w.svc.registry().sessions.contains_key("claude:pane-7"));
    assert_eq!(w.svc.registry().sessions[KEY].pane, Some(7));
}

#[test]
fn hook_installation_is_a_reviewed_diff() {
    let mut w = World::new();
    w.h.settings = vec![("launcher".into(), "\"/opt/app/bin/launcher\"".into())];
    w.svc = Service::new("io.zerkersec.agents");
    w.svc.activate(&mut w.h).unwrap();
    w.open(1, true);
    w.open(2, false);
    w.say(
        1,
        &ClientMsg::InstallPreview {
            agent: Agent::Claude,
            remove: false,
        },
    );
    let token =
        w.h.take(1)
            .into_iter()
            .find_map(|m| match m {
                ServerMsg::InstallDiff {
                    diff,
                    token,
                    note,
                    path,
                    ..
                } => {
                    assert_eq!(path, "~/.claude/settings.json");
                    assert!(diff.contains("+    \"PermissionRequest\": ["), "{diff}");
                    assert!(diff.contains("/opt/app/bin/launcher hook io.zerkersec.agents claude"));
                    assert!(note.contains("130 s"));
                    Some(token)
                }
                _ => None,
            })
            .unwrap();
    assert!(w.h.written.is_empty(), "a preview writes nothing");
    // A read-only client cannot apply.
    w.say(
        2,
        &ClientMsg::InstallApply {
            agent: Agent::Claude,
            remove: false,
            token: token.clone(),
        },
    );
    assert!(w.h.written.is_empty());
    // The file changes after the preview: refused.
    let settings = w.home().join(".claude/settings.json");
    std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
    std::fs::write(&settings, "{\"model\": \"x\"}\n").unwrap();
    w.say(
        1,
        &ClientMsg::InstallApply {
            agent: Agent::Claude,
            remove: false,
            token: token.clone(),
        },
    );
    assert!(!result_of(&w.h.take(1), "install_apply").unwrap().0);
    assert!(w.h.written.is_empty());
    // Preview again and apply.
    w.say(
        1,
        &ClientMsg::InstallPreview {
            agent: Agent::Claude,
            remove: false,
        },
    );
    let token =
        w.h.take(1)
            .into_iter()
            .find_map(|m| match m {
                ServerMsg::InstallDiff { token, .. } => Some(token),
                _ => None,
            })
            .unwrap();
    w.say(
        1,
        &ClientMsg::InstallApply {
            agent: Agent::Claude,
            remove: false,
            token,
        },
    );
    assert!(result_of(&w.h.take(1), "install_apply").unwrap().0);
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&settings).unwrap()).unwrap();
    assert_eq!(v["model"], "x");
    assert_eq!(
        v["hooks"]["PermissionRequest"][0]["hooks"][0]["timeout"],
        130
    );
    // Codex: a foreign notify program is never replaced.
    let cfg = w.home().join(".codex/config.toml");
    std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
    std::fs::write(&cfg, "notify = [\"python3\", \"/x.py\"]\n").unwrap();
    w.say(
        1,
        &ClientMsg::InstallPreview {
            agent: Agent::Codex,
            remove: false,
        },
    );
    let m = w.h.take(1);
    assert!(m.iter().any(|m| matches!(m, ServerMsg::InstallDiff { token, note, .. } if token.is_empty() && note.contains("another notify program"))));
}

#[test]
fn demo_mode_is_scripted_and_inert() {
    let mut w = World::new();
    w.open(1, true);
    w.say(1, &ClientMsg::Demo { on: true });
    let key = "claude:demo-claude";
    assert!(w.svc.registry().sessions[key].demo);
    w.h.take(1);
    w.say(
        1,
        &ClientMsg::Subscribe {
            agent_session: key.into(),
            from: None,
        },
    );
    let msgs = w.h.take(1);
    let id = msgs
        .iter()
        .find_map(|m| match m {
            ServerMsg::Permission { id, .. } => Some(*id),
            _ => None,
        })
        .unwrap();
    assert!(
        msgs.iter()
            .any(|m| matches!(m, ServerMsg::Transcript { entries, .. } if entries.len() == 8))
    );
    w.say(
        1,
        &ClientMsg::Prompt {
            agent_session: key.into(),
            text: "hi".into(),
        },
    );
    w.say(1, &ClientMsg::Decide { id, allow: true });
    assert!(
        w.h.typed.is_empty() && w.h.replies.is_empty(),
        "demo reaches no program"
    );
    let r = result_of(&w.h.take(1), "decide").unwrap();
    assert!(r.0 && r.1.contains("demo"));
    w.say(1, &ClientMsg::Demo { on: false });
    assert!(!w.svc.registry().sessions.contains_key(key));
}

#[test]
fn junk_on_the_channel_is_answered_not_acted_on() {
    let mut w = World::new();
    w.open(1, true);
    w.svc.on_channel(
        &mut w.h,
        rr::ChannelEvent::Data(1, b"{\"type\":\"rm\"}".to_vec()),
    );
    w.svc
        .on_channel(&mut w.h, rr::ChannelEvent::Data(1, vec![b'x'; 70_000]));
    let r = w.h.take(1);
    assert_eq!(
        r.iter()
            .filter(|m| matches!(m, ServerMsg::Result { ok: false, .. }))
            .count(),
        2
    );
    // A channel of another name is closed.
    w.svc.on_channel(
        &mut w.h,
        rr::ChannelEvent::Opened(rr::ChannelOpened {
            chan: 9,
            client: 9,
            role: rr::ClientRole::ReadWrite,
            name: "other".into(),
        }),
    );
    assert_eq!(w.h.closed, [9]);
    // Data from a channel that never opened is ignored.
    w.svc.on_channel(
        &mut w.h,
        rr::ChannelEvent::Data(55, ClientMsg::Demo { on: true }.encode()),
    );
    assert!(!w.svc.registry().sessions.keys().any(|k| k.contains("demo")));
}
