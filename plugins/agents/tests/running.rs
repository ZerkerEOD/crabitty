//! Which agents run, where, and which transcript is whose, over a scripted
//! host (`fake::FakeHost`) with a scripted process list. Every transcript
//! here is made up and lives under a private folder that stands for `~`;
//! nothing reads the user's agent folders.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use crabitty_plugin_agents::fake::FakeHost;
use crabitty_plugin_agents::host::ProcessInfo;
use crabitty_plugin_agents::live::StartUnit;
use crabitty_plugin_agents::schema::{Agent, ClientMsg, ServerMsg, SessionView, State};
use crabitty_plugin_agents::service::{CONFIRM_MS, HOOK_GRACE_MS, PEEK_BYTES, Service};
use crabitty_plugin_rpc::remote as rr;

/// "Now" of the fake clock at the start of every test.
const T0: u64 = 1_800_000_000_000;
const A: &str = "0b8c7c2e-3f1a-4c55-9d7e-1a2b3c4d5e6f";
const B: &str = "7d2e9a10-1b2c-4d3e-8f4a-5b6c7d8e9f00";

struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn home() -> Dir {
    static N: AtomicU64 = AtomicU64::new(0);
    let d = std::env::temp_dir().join(format!(
        "agents-running-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Dir(d)
}

fn pane(id: u64, tab: u64) -> rr::PaneInfo {
    rr::PaneInfo {
        id,
        tab,
        window: 3,
        title: "t".into(),
        cwd: None,
        foreground: Some("bash".into()),
        profile: None,
        rows: 24,
        cols: 80,
        focused: false,
        integrated: true,
        opened_by_caller: false,
    }
}

/// A running program; `started_ms` in the macOS unit (microseconds), which
/// these tests read times in.
fn proc(
    pid: u32,
    name: &str,
    started_ms: u64,
    cwd: Option<&str>,
    ancestors: &[u32],
) -> ProcessInfo {
    ProcessInfo {
        pid,
        parent: ancestors.first().copied().unwrap_or(0),
        started: started_ms * 1000,
        cwd: cwd.map(Into::into),
        name: name.into(),
        ancestors: ancestors.to_vec(),
    }
}

struct World {
    _dir: Dir,
    h: FakeHost,
    svc: Service,
    next_chan: u64,
}

impl World {
    /// Pane 7 (tab 1, its shell pid 70) and pane 8 (tab 2, pid 80) in
    /// session 3 "work"; an empty process list; times read as on macOS.
    fn new(settings: &[(&str, &str)]) -> Self {
        let dir = home();
        let mut h = FakeHost::new(&dir.0);
        h.now = T0;
        h.panes = vec![pane(7, 1), pane(8, 2)];
        h.pane_pids.insert(7, 70);
        h.pane_pids.insert(8, 80);
        h.sessions = vec![rr::SessionInfo {
            id: 3,
            name: "work".into(),
            host: "h".into(),
            created: 0,
            panes: vec![7, 8],
            clients: 1,
        }];
        h.procs = Some(Vec::new());
        h.settings = settings
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        let mut svc = Service::new("io.zerkersec.agents");
        svc.set_start_unit(StartUnit::MacMicros);
        svc.activate(&mut h).unwrap();
        Self {
            _dir: dir,
            h,
            svc,
            next_chan: 1,
        }
    }

    /// A made-up Claude Code transcript of `id` recorded in `cwd`, last
    /// written at `ms`, `pad` bytes of further lines after its head.
    fn claude(&self, cwd: &str, id: &str, ms: u64, pad: usize) -> String {
        let dir = cwd
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect::<String>();
        let path = format!("~/.claude/projects/{dir}/{id}.jsonl");
        let mut body = serde_json::json!({
            "type": "user",
            "message": {"content": "hello"},
            "sessionId": id,
            "cwd": cwd,
        })
        .to_string();
        body.push('\n');
        while body.len() < pad {
            body.push_str("{\"type\":\"assistant\",\"message\":{\"content\":\"more text\"}}\n");
        }
        self.h.write_file(&path, body.as_bytes(), ms);
        path
    }

    /// A made-up Codex rollout of `id` recorded in `cwd`.
    fn codex(&self, day: &str, cwd: &str, id: &str, ms: u64) -> String {
        let path = format!("~/.codex/sessions/{day}/rollout-2027-01-15T09-00-00-{id}.jsonl");
        let body = serde_json::json!({
            "timestamp": "2027-01-15T09:00:00.000Z",
            "type": "session_meta",
            "payload": {"id": id, "cwd": cwd},
        })
        .to_string()
            + "\n";
        self.h.write_file(&path, body.as_bytes(), ms);
        path
    }

    fn tick(&mut self, ms: u64) {
        self.h.now += ms;
        self.svc.on_timer(&mut self.h);
    }

    fn open(&mut self, chan: u64) {
        self.svc.on_channel(
            &mut self.h,
            rr::ChannelEvent::Opened(rr::ChannelOpened {
                chan,
                client: chan,
                role: rr::ClientRole::ReadWrite,
                name: "agents".into(),
            }),
        );
    }

    fn say(&mut self, chan: u64, m: &ClientMsg) {
        self.svc
            .on_channel(&mut self.h, rr::ChannelEvent::Data(chan, m.encode()));
    }

    /// The list a newly connected client gets now (the first such client
    /// is channel 1).
    fn listed(&mut self) -> Vec<SessionView> {
        let chan = self.next_chan;
        self.next_chan += 1;
        self.open(chan);
        self.say(chan, &ClientMsg::List);
        self.h
            .take(chan)
            .into_iter()
            .rev()
            .find_map(|m| match m {
                ServerMsg::Sessions { sessions } => Some(sessions),
                _ => None,
            })
            .expect("a sessions message")
    }

    fn view(&mut self, key: &str) -> SessionView {
        self.listed()
            .into_iter()
            .find(|v| v.key == key)
            .unwrap_or_else(|| panic!("{key} is listed"))
    }
}

fn key(agent: Agent, id: &str) -> String {
    format!("{}:{id}", agent.name())
}

/// Broken, an agent in a pane would be listed without being tied to its
/// transcript, two agents in one folder would trade transcripts from one
/// scan to the next, or a second agent would be handed the first one's.
#[test]
fn two_agents_in_one_folder_are_told_apart_and_never_swap() {
    let mut w = World::new(&[]);
    let ka = key(Agent::Claude, A);
    let kb = key(Agent::Claude, B);
    // A started long ago in pane 7 and wrote its transcript.
    w.claude("/w/p", A, T0 - 50_000, 0);
    w.h.procs = Some(vec![proc(
        700,
        "claude",
        T0 - 100_000,
        Some("/w/p"),
        &[70, 1],
    )]);
    w.tick(5_000);
    let a = w.view(&ka);
    assert!(a.running && !a.outside, "{a:?}");
    assert_eq!((a.pane, a.session, a.tab), (Some(7), Some(3), Some(1)));
    assert_eq!(a.session_name.as_deref(), Some("work"));
    assert_eq!(a.pid, Some(700));
    assert!(a.transcript);
    // B starts later in another terminal, in the same folder; both write.
    let b_start = w.h.now + 1_000;
    w.h.now += 10_000;
    w.claude("/w/p", B, w.h.now, 0);
    w.h.touch(&format!("~/.claude/projects/-w-p/{A}.jsonl"), w.h.now + 500);
    w.h.procs = Some(vec![
        proc(700, "claude", T0 - 100_000, Some("/w/p"), &[70, 1]),
        proc(900, "claude", b_start, Some("/w/p"), &[890, 1]),
    ]);
    for _ in 0..3 {
        w.tick(5_000);
        let a = w.view(&ka);
        let b = w.view(&kb);
        assert_eq!((a.pane, a.pid), (Some(7), Some(700)), "A keeps its own");
        assert!(b.running && b.outside, "{b:?}");
        assert_eq!(b.pid, Some(900));
        w.h.touch(&format!("~/.claude/projects/-w-p/{B}.jsonl"), w.h.now);
    }
    // A plugin that sees both for the first time, with both transcripts
    // written after both started, cannot tell them apart: it guesses
    // nothing, and neither transcript is offered for resuming.
    w.svc = Service::new("io.zerkersec.agents");
    w.svc.set_start_unit(StartUnit::MacMicros);
    w.svc.activate(&mut w.h).unwrap();
    w.tick(5_000);
    let l = w.listed();
    let running: Vec<&SessionView> = l.iter().filter(|v| v.running).collect();
    assert_eq!(running.len(), 2, "{l:?}");
    assert!(running.iter().all(|v| !v.transcript), "{running:?}");
    assert!(
        l.iter()
            .any(|v| v.key == "claude:pane-7" && v.pane == Some(7))
    );
    assert!(l.iter().any(|v| v.key == "claude:pid-900" && v.outside));
    for k in [&ka, &kb] {
        let v = l.iter().find(|v| &v.key == k).expect("listed as recent");
        assert!(!v.running && v.may_run, "{v:?}");
    }
}

/// Broken, an agent running in another terminal would not be listed as
/// running, would be offered for input, or would lack its pid.
#[test]
fn an_agent_outside_the_panes_runs_read_only_with_its_pid() {
    let mut w = World::new(&[]);
    w.claude("/w/o", A, T0 - 1_000, 0);
    w.h.procs = Some(vec![proc(
        900,
        "claude",
        T0 - 60_000,
        Some("/w/o"),
        &[800, 1],
    )]);
    w.tick(5_000);
    let k = key(Agent::Claude, A);
    let v = w.view(&k);
    assert!(
        v.running && v.outside && v.read_only && v.transcript,
        "{v:?}"
    );
    assert_eq!((v.pid, v.pane, v.session), (Some(900), None, None));
    w.say(
        1,
        &ClientMsg::Prompt {
            agent_session: k,
            text: "hi".into(),
        },
    );
    assert!(
        w.h.typed.is_empty(),
        "no input to a terminal that is not a pane"
    );
}

/// Broken, a Windows program whose folder cannot be read would be tied to
/// some transcript (a guess), not listed, or a transcript that may be its
/// own would be offered for resuming; one written before it started
/// would wrongly be held back.
#[test]
fn a_program_without_a_folder_runs_without_a_transcript() {
    let mut w = World::new(&[]);
    w.svc.set_start_unit(StartUnit::WindowsFiletime);
    let start_ms = T0 - 10_000;
    let filetime = (start_ms + 11_644_473_600_000) * 10_000;
    let mut p = proc(4242, "claude", 0, None, &[1]);
    p.started = filetime;
    w.h.procs = Some(vec![p]);
    w.claude(r"C:\Users\u\proj", A, T0 - 1_000, 0);
    w.claude(r"C:\Users\u\old", B, T0 - 3 * 3_600_000, 0);
    w.tick(5_000);
    let l = w.listed();
    let run = l
        .iter()
        .find(|v| v.key == "claude:pid-4242")
        .expect("listed");
    assert!(run.running && run.outside && !run.transcript);
    assert_eq!(run.pid, Some(4242));
    let after = l.iter().find(|v| v.key == key(Agent::Claude, A)).unwrap();
    assert!(!after.running && after.may_run, "may be the running one's");
    let before = l.iter().find(|v| v.key == key(Agent::Claude, B)).unwrap();
    assert!(!before.may_run, "written before it started: not its own");
    assert_eq!(before.cwd.as_deref(), Some(r"C:\Users\u\old"));
}

/// Broken, transcripts older than the setting would be listed, more than
/// the setting's count would be, a stopped agent whose file grew old would
/// stay for good, or the group could not be turned off.
#[test]
fn recent_has_a_cut_off_a_cap_and_rows_expire() {
    let mut w = World::new(&[("recent_hours", "1"), ("recent_max", "2")]);
    let ids = [
        "11111111-0000-4000-8000-000000000001",
        "11111111-0000-4000-8000-000000000002",
        "11111111-0000-4000-8000-000000000003",
        "11111111-0000-4000-8000-000000000004",
    ];
    w.claude("/w/a", ids[0], T0 - 60_000, 0);
    w.claude("/w/b", ids[1], T0 - 120_000, 0);
    w.claude("/w/c", ids[2], T0 - 1_800_000, 0);
    w.claude("/w/d", ids[3], T0 - 7_200_000, 0);
    w.tick(5_000);
    let l = w.listed();
    let keys: Vec<&str> = l.iter().map(|v| v.key.as_str()).collect();
    assert_eq!(
        keys,
        [
            key(Agent::Claude, ids[0]).as_str(),
            key(Agent::Claude, ids[1]).as_str()
        ],
        "newest first, at most two"
    );
    assert!(l.iter().all(|v| !v.running && v.transcript && !v.may_run));
    let old = key(Agent::Claude, ids[3]);
    assert!(
        !w.svc.registry().sessions.contains_key(&old),
        "older than the cut-off"
    );
    // An hour later the rest is older than the cut-off: it leaves.
    w.tick(3_600_000);
    assert!(
        w.svc.registry().sessions.is_empty(),
        "{:?}",
        w.svc.registry().sessions.keys().collect::<Vec<_>>()
    );
    // Off: nothing is listed, even what is recent.
    let mut w = World::new(&[("recent_hours", "0")]);
    w.claude("/w/a", ids[0], T0 - 60_000, 0);
    w.tick(5_000);
    assert!(w.listed().is_empty());
}

/// Broken, the time shown and ordered by would become the time the plugin
/// read a file instead of the file's own, a transcript nobody watches
/// would be read in full or again and again, or a watched one not at all.
#[test]
fn file_times_are_kept_and_unwatched_transcripts_are_not_read() {
    let mut w = World::new(&[]);
    let m = T0 - 600_000;
    let path = w.claude("/w/big", A, m, 3 * PEEK_BYTES);
    let k = key(Agent::Claude, A);
    w.tick(5_000);
    assert_eq!(w.view(&k).updated_ms, m);
    let reads = w.h.read_paths.iter().filter(|p| **p == path).count();
    assert_eq!(reads, 1, "one look at its head");
    assert!(w.h.read_bytes <= PEEK_BYTES as u64, "{}", w.h.read_bytes);
    assert_eq!(w.view(&k).cwd.as_deref(), Some("/w/big"));
    for _ in 0..5 {
        w.tick(61_000);
    }
    let again = w.h.read_paths.iter().filter(|p| **p == path).count();
    assert_eq!(again, 1, "not polled while it neither runs nor is watched");
    // Watched: read, and its time is still the file's.
    w.say(
        1,
        &ClientMsg::Subscribe {
            agent_session: k.clone(),
            from: None,
        },
    );
    assert!(w.h.read_paths.iter().filter(|p| **p == path).count() > 1);
    assert_eq!(w.view(&k).updated_ms, m);
}

/// Broken, an agent that exited would still be listed as running (and
/// counted, and offered input), or a pane a hook bound would outlive its
/// agent.
#[test]
fn an_exited_agent_stops_at_once_and_moves_to_recent() {
    let mut w = World::new(&[]);
    w.claude("/w/p", A, T0 - 1_000, 0);
    w.h.procs = Some(vec![proc(700, "claude", T0 - 100_000, Some("/w/p"), &[70])]);
    w.tick(5_000);
    let k = key(Agent::Claude, A);
    assert!(w.view(&k).running);
    w.h.procs = Some(Vec::new());
    w.tick(5_000);
    let v = w.view(&k);
    assert!(!v.running && v.pane.is_none() && v.pid.is_none(), "{v:?}");
    assert_eq!(v.state, State::Ended);
    // A pane a verified hook bound: kept for a moment (the hook is the
    // exact source), then let go once no agent program runs there.
    let payload = serde_json::json!({
        "session_id": B,
        "cwd": "/w/q",
        "hook_event_name": "UserPromptSubmit",
        "prompt": "x",
    })
    .to_string();
    w.svc.on_hook(
        &mut w.h,
        rr::HookCall {
            call_id: 1,
            hook: "claude".into(),
            args: vec![],
            payload: payload.into_bytes(),
            pane: Some(8),
            verified: true,
        },
    );
    let kb = key(Agent::Claude, B);
    w.tick(5_000);
    assert_eq!(w.view(&kb).pane, Some(8), "within the hook's grace");
    w.tick(HOOK_GRACE_MS);
    let v = w.view(&kb);
    assert!(!v.running && v.pane.is_none(), "{v:?}");
}

/// Broken, a Codex agent in a pane would show twice (a placeholder and a
/// row from its rollout file), or twice again for npm's two programs.
#[test]
fn a_codex_pane_is_one_row() {
    let mut w = World::new(&[]);
    let id = "0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b";
    w.codex("2027/01/15", "/w/c", id, T0 - 2_000);
    w.h.procs = Some(vec![
        proc(500, "codex", T0 - 60_000, Some("/w/c"), &[70, 1]),
        proc(501, "codex", T0 - 59_000, Some("/w/c"), &[500, 70, 1]),
    ]);
    w.tick(5_000);
    let l = w.listed();
    let codex: Vec<&SessionView> = l.iter().filter(|v| v.agent == Agent::Codex).collect();
    assert_eq!(codex.len(), 1, "{l:?}");
    assert_eq!(codex[0].key, key(Agent::Codex, id));
    assert_eq!((codex[0].pane, codex[0].pid), (Some(7), Some(500)));
    assert!(codex[0].running && codex[0].transcript);
}

/// Broken, a Windows agent named `claude.exe` or started through
/// `codex.cmd` would never be found by a host without the process list.
#[test]
fn windows_program_names_are_agents() {
    for (n, a) in [
        ("claude", Agent::Claude),
        ("claude.exe", Agent::Claude),
        ("Claude.EXE", Agent::Claude),
        ("codex.cmd", Agent::Codex),
        ("codex.bat", Agent::Codex),
    ] {
        assert_eq!(Agent::from_name(n), Some(a), "{n}");
    }
    for n in ["node", "claude.js", "claudex", "codex.ps1", ""] {
        assert_eq!(Agent::from_name(n), None, "{n}");
    }
    let mut w = World::new(&[]);
    w.h.procs = None;
    w.h.panes[0].foreground = Some("claude.exe".into());
    w.h.panes[0].cwd = Some(r"C:\w".into());
    w.tick(5_000);
    let v = w.view("claude:pane-7");
    assert!(v.running && v.pane == Some(7) && !v.transcript);
}

/// Broken, a start asked from another device would run outside the
/// `workspaces` setting (or never inside it on Windows). The person's own
/// window never asks the daemon to start anything (the GUI part opens the
/// agent itself), so this rule is only another device's.
#[test]
fn a_start_from_another_device_keeps_to_the_workspaces() {
    let spawn = |cwd: &str| ClientMsg::Spawn {
        agent: Agent::Claude,
        session: 3,
        cwd: cwd.into(),
    };
    let mut w = World::new(&[]);
    w.open(1);
    w.say(1, &spawn("/w/p"));
    assert!(w.h.opened.is_empty(), "an empty list refuses every start");
    let mut w = World::new(&[("workspaces", r#"['C:\w\*']"#)]);
    w.open(1);
    w.say(1, &spawn(r"C:\w\p"));
    w.say(1, &spawn(r"C:\other"));
    assert_eq!(
        w.h.opened,
        [(3, vec!["claude".to_owned()], Some(r"C:\w\p".to_owned()))]
    );
}

/// A helper that another tool starts outside the panes for an instant,
/// again and again (an agent's own command line asked for a list every
/// few seconds), is never counted as a running agent, on a system that
/// tells start times as a time and on one that does not. Broken, the
/// number of agents would go up and down each time a scan met a helper.
#[test]
fn a_helper_that_runs_for_an_instant_is_never_an_agent() {
    for unit in [StartUnit::MacMicros, StartUnit::LinuxTicks] {
        let mut w = World::new(&[]);
        w.svc.set_start_unit(unit);
        let steady = proc(900, "claude", T0 - 60_000, Some("/w/o"), &[800, 1]);
        // The steady agent is known first (on a system without start
        // times as a time, that takes the two looks).
        w.h.procs = Some(vec![steady.clone()]);
        w.tick(5_000);
        w.tick(CONFIRM_MS);
        let running = |w: &mut World| w.listed().iter().filter(|v| v.running).count();
        assert_eq!(running(&mut w), 1, "{unit:?}");
        for n in 0..6u32 {
            // A scan meets a helper that started this instant ...
            let helper = proc(
                5_000 + n,
                "claude",
                w.h.now + 4_990,
                Some("/w/o"),
                &[4_000, 1],
            );
            w.h.procs = Some(vec![steady.clone(), helper]);
            w.tick(5_000);
            assert_eq!(running(&mut w), 1, "{unit:?}: a helper counted, round {n}");
            // ... and it is gone at the look that follows soon.
            w.h.procs = Some(vec![steady.clone()]);
            w.tick(CONFIRM_MS);
            assert_eq!(running(&mut w), 1, "{unit:?}: round {n}");
        }
    }
}

/// A program outside the panes that goes on running is listed at the
/// look that follows its first sighting, two seconds later, not a whole
/// scan later. Broken, a real agent in another terminal would never be
/// listed, or only after a long wait.
#[test]
fn a_new_program_outside_the_panes_is_listed_two_seconds_later() {
    for unit in [StartUnit::MacMicros, StartUnit::LinuxTicks] {
        let mut w = World::new(&[]);
        w.svc.set_start_unit(unit);
        w.tick(5_000);
        w.h.procs = Some(vec![proc(
            900,
            "claude",
            w.h.now + 4_900,
            Some("/w/o"),
            &[800, 1],
        )]);
        w.tick(5_000);
        assert!(
            !w.listed().iter().any(|v| v.running),
            "{unit:?}: counted in its first instant"
        );
        w.tick(CONFIRM_MS);
        let l = w.listed();
        let v = l
            .iter()
            .find(|v| v.running)
            .unwrap_or_else(|| panic!("{unit:?}: {l:?}"));
        assert!(v.outside, "{unit:?}: {v:?}");
        assert_eq!(v.pid, Some(900), "{unit:?}");
    }
}
