//! The kept record of runs, the `runs` channel, command marks, the three
//! agents known by less than the first two, and settings that change while
//! the plugin runs (ADR 0167), over a scripted host. The files of Copilot
//! CLI and Antigravity are made up from their published formats.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use crabitty_plugin_agents::events::{self, Event, Finished};
use crabitty_plugin_agents::fake::FakeHost;
use crabitty_plugin_agents::host::ProcessInfo;
use crabitty_plugin_agents::live::StartUnit;
use crabitty_plugin_agents::runs::Kept;
use crabitty_plugin_agents::runs_schema::{
    self as rs, Run, RunState, RunsReply, RunsRequest, StartFrom,
};
use crabitty_plugin_agents::schema::{Agent, ClientMsg, ServerMsg, SessionView, State};
use crabitty_plugin_agents::service::{MARKS_A_MINUTE, Service};
use crabitty_plugin_rpc::call::Response;
use crabitty_plugin_rpc::remote as rr;
use crabitty_plugin_rpc::value::Value;

const T0: u64 = 1_800_000_000_000;
const DAY: u64 = 86_400_000;
const A: &str = "0b8c7c2e-3f1a-4c55-9d7e-1a2b3c4d5e6f";
const B: &str = "7d2e9a10-1b2c-4d3e-8f4a-5b6c7d8e9f00";
/// The `runs` channel of the tests.
const RUNS: u64 = 50;

struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn dir() -> Dir {
    static N: AtomicU64 = AtomicU64::new(0);
    let d = std::env::temp_dir().join(format!(
        "agents-kept-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Dir(d)
}

fn pane(id: u64) -> rr::PaneInfo {
    rr::PaneInfo {
        id,
        tab: id,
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

/// A running program. `raw`: its start in the unit of the test's system.
fn proc(pid: u32, name: &str, raw: u64, cwd: &str, ancestors: &[u32]) -> ProcessInfo {
    ProcessInfo {
        pid,
        parent: ancestors.first().copied().unwrap_or(0),
        started: raw,
        cwd: Some(cwd.into()),
        name: name.into(),
        ancestors: ancestors.to_vec(),
    }
}

struct World {
    dir: Dir,
    h: FakeHost,
    svc: Service,
    unit: StartUnit,
    next_chan: u64,
}

impl World {
    /// Pane 7 (its shell pid 70) and pane 8 (pid 80) in session 3; no
    /// program runs; start times as Linux gives them (no time of day).
    fn new(settings: &[(&str, &str)]) -> Self {
        Self::on(StartUnit::LinuxTicks, settings)
    }

    fn on(unit: StartUnit, settings: &[(&str, &str)]) -> Self {
        let dir = dir();
        let mut h = FakeHost::new(dir.0.join("home"));
        std::fs::create_dir_all(&h.home).unwrap();
        h.now = T0;
        h.panes = vec![pane(7), pane(8)];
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
        let mut w = Self {
            dir,
            h,
            svc: Service::new("io.zerkersec.agents"),
            unit,
            next_chan: 1,
        };
        w.start();
        w
    }

    /// A new plugin process over the same data folder.
    fn start(&mut self) {
        self.svc = Service::new("io.zerkersec.agents");
        self.svc.set_start_unit(self.unit);
        self.svc.set_record_dir(self.dir.0.join("data/runs"));
        self.svc.activate(&mut self.h).unwrap();
    }

    fn tick(&mut self, ms: u64) {
        self.h.now += ms;
        self.svc.on_timer(&mut self.h);
    }

    /// A command starts in a pane of this computer, through the plugin's
    /// RPC dispatch.
    fn typed(&mut self, pane: u64, line: &str, cwd: Option<&str>) {
        let ev = rr::CommandStart {
            pane,
            tab: 1,
            window: 3,
            command_line: Some(line.into()),
            cwd: cwd.map(Into::into),
            started: self.h.now,
        };
        let args = (vec![rr::TerminalEvent::CommandStarted(ev)],).to_bytes();
        let r = self
            .svc
            .handle(&mut self.h, rr::names::ON_TERMINAL_EVENTS, &args);
        assert_eq!(r, Response::Returned(Vec::new()));
    }

    fn event(&mut self, e: Event) {
        let r = self
            .svc
            .handle(&mut self.h, "guest.on-events", &events::encode_batch(&[e]));
        assert_eq!(r, Response::Returned(Vec::new()));
    }

    /// The command that started at `started` ends now.
    fn ended(&mut self, pane: u64, line: &str, cwd: Option<&str>, started: u64) {
        self.event(Event::Finished(Finished {
            pane,
            window: 3,
            command_line: Some(line.into()),
            cwd: cwd.map(Into::into),
            started: Some(started),
            finished: self.h.now,
        }));
    }

    fn set(&mut self, settings: &[(&str, &str)]) {
        self.h.settings = settings
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        self.event(Event::SettingsChanged);
    }

    fn kept(&self) -> Vec<Kept> {
        let mut v: Vec<Kept> = self.svc.record().runs().values().cloned().collect();
        v.sort_by_key(|k| k.started_ms);
        v
    }

    fn open(&mut self, chan: u64, name: &str, role: rr::ClientRole) {
        self.svc.on_channel(
            &mut self.h,
            rr::ChannelEvent::Opened(rr::ChannelOpened {
                chan,
                client: chan,
                role,
                name: name.into(),
            }),
        );
    }

    fn ask(&mut self, r: &RunsRequest) -> RunsReply {
        self.svc
            .on_channel(&mut self.h, rr::ChannelEvent::Data(RUNS, r.encode()));
        let mut got = self.h.take_runs(RUNS);
        assert_eq!(got.len(), 1, "one answer: {got:?}");
        got.remove(0)
    }

    fn page(
        &mut self,
        under: Option<&str>,
        since_ms: Option<u64>,
        after: Option<String>,
        limit: u16,
    ) -> (Vec<Run>, Option<String>) {
        let r = RunsRequest::Runs {
            under: under.map(Into::into),
            since_ms,
            after,
            limit,
        };
        match self.ask(&r) {
            RunsReply::Runs { runs, next, .. } => (runs, next),
            other => panic!("{other:?}"),
        }
    }

    /// Every run, asked for as the command line does.
    fn runs(&mut self) -> Vec<Run> {
        self.open(RUNS, "runs", rr::ClientRole::ReadWrite);
        self.page(None, None, None, 100).0
    }

    /// The list a client of `schema` gets (`None`: it says nothing, as an
    /// old one that only asks).
    fn listed(&mut self, schema: Option<u16>) -> Vec<SessionView> {
        let chan = self.next_chan;
        self.next_chan += 1;
        self.open(chan, "agents", rr::ClientRole::ReadWrite);
        if let Some(schema) = schema {
            self.say(chan, &ClientMsg::Hello { schema });
        }
        self.say(chan, &ClientMsg::List);
        self.h
            .take(chan)
            .into_iter()
            .rev()
            .find_map(|m| match m {
                ServerMsg::Sessions { sessions } => Some(sessions),
                _ => None,
            })
            .expect("a list")
    }

    fn say(&mut self, chan: u64, m: &ClientMsg) {
        self.svc
            .on_channel(&mut self.h, rr::ChannelEvent::Data(chan, m.encode()));
    }

    /// A made-up Claude Code session file whose first record is of `first`
    /// (RFC 3339), last written at `ms`.
    fn claude(&self, cwd: &str, id: &str, first: &str, ms: u64) {
        let dir: String = cwd
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let body = serde_json::json!({
            "type": "user", "message": {"content": "hello"},
            "sessionId": id, "cwd": cwd, "timestamp": first,
        });
        self.h.write_file(
            &format!("~/.claude/projects/{dir}/{id}.jsonl"),
            format!("{body}\n").as_bytes(),
            ms,
        );
    }

    fn copilot(&self, cwd: &str, id: &str, ms: u64) {
        let body = serde_json::json!({
            "type": "session.start",
            "data": {"sessionId": id, "startTime": "2027-01-15T07:00:00Z", "context": {"cwd": cwd}},
        });
        self.h.write_file(
            &format!("~/.copilot/session-state/{id}/events.jsonl"),
            format!("{body}\n").as_bytes(),
            ms,
        );
    }

    fn conversations(&self, map: &[(&str, &str)], ms: u64) {
        let m: serde_json::Map<String, serde_json::Value> = map
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).into()))
            .collect();
        self.h.write_file(
            "~/.gemini/antigravity-cli/cache/last_conversations.json",
            &serde_json::to_vec(&m).unwrap(),
            ms,
        );
    }
}

/// Broken, an agent would not be found by its program, would stand under
/// another's name, or its start and end would not be recorded: each of the
/// five, in a pane.
#[test]
fn each_agent_is_a_run_from_its_start_to_its_end() {
    for a in Agent::KNOWN {
        let mut w = World::new(&[]);
        w.tick(5_000);
        w.typed(7, &format!("{} --flag secret", a.name()), Some("/w/p"));
        let start = w.h.now;
        w.h.procs = Some(vec![proc(700, a.name(), 9, "/w/p", &[70, 1])]);
        w.tick(5_000);
        let l = w.listed(Some(2));
        assert_eq!(l.len(), 1, "{a:?}: {l:?}");
        assert!(l[0].running && l[0].agent == a, "{:?}", l[0]);
        let r = w.runs();
        assert_eq!(r.len(), 1, "{a:?}: {r:?}");
        assert_eq!(
            (r[0].agent.as_str(), r[0].title.as_str()),
            (a.name(), a.title())
        );
        assert_eq!(
            (r[0].started_ms, r[0].start_from),
            (start, StartFrom::Command)
        );
        assert_eq!((r[0].cwd.as_str(), r[0].in_pane), ("/w/p", true));
        assert_eq!((r[0].state, r[0].ended_ms), (RunState::Working, None));
        assert_eq!(r[0].resume, None, "it runs");
        w.tick(1_000);
        w.ended(7, a.name(), Some("/w/p"), start);
        let end = w.h.now;
        w.h.procs = Some(Vec::new());
        w.tick(5_000);
        let r = w.runs();
        assert_eq!(r.len(), 1, "one run: {r:?}");
        assert_eq!((r[0].state, r[0].ended_ms), (RunState::Ended, Some(end)));
        assert!(r[0].end_known);
        // Only the program's name was kept of what was typed.
        for f in std::fs::read_dir(w.dir.0.join("data/runs")).unwrap() {
            let text = std::fs::read_to_string(f.unwrap().path()).unwrap();
            assert!(
                !text.contains("secret") && !text.contains("--flag"),
                "{text}"
            );
        }
    }
}

/// Broken, npm's two programs of Copilot CLI would be two agents.
#[test]
fn copilot_below_its_loader_is_one_agent() {
    let mut w = World::new(&[]);
    w.h.procs = Some(vec![
        proc(500, "copilot", 5, "/w/c", &[70, 1]),
        proc(501, "copilot", 6, "/w/c", &[500, 70, 1]),
    ]);
    w.tick(5_000);
    assert_eq!(w.listed(Some(2)).len(), 1);
    assert_eq!(w.kept().len(), 1);
    assert_eq!(w.kept()[0].pid, Some(500));
}

/// Broken, opencode's shared program in the background would be shown as
/// an agent in whatever folder it was first started in.
#[test]
fn opencode_counts_in_panes_only() {
    let mut w = World::new(&[]);
    w.h.procs = Some(vec![
        proc(900, "opencode", 5, "/w/first", &[1]),
        proc(700, "opencode.exe", 6, "/w/p", &[70, 1]),
    ]);
    for _ in 0..3 {
        w.tick(5_000);
    }
    let l = w.listed(Some(2));
    assert_eq!(l.len(), 1, "{l:?}");
    assert_eq!((l[0].agent, l[0].pane), (Agent::Opencode, Some(7)));
    assert_eq!(l[0].agent_name.as_deref(), Some("opencode"));
    assert_eq!(l[0].state, State::Working);
    assert_eq!(w.kept().len(), 1);
}

/// Broken, an older window or the phone app would get a row it cannot
/// decode and show nothing at all, or a newer one would miss the row.
#[test]
fn an_old_client_never_sees_a_new_agent() {
    let mut w = World::new(&[("also_count", r#"["aider"]"#)]);
    w.typed(8, "aider", Some("/w/a"));
    w.h.procs = Some(vec![
        proc(700, "claude", 5, "/w/p", &[70, 1]),
        proc(900, "copilot", 5, "/w/q", &[1]),
    ]);
    w.tick(5_000);
    w.tick(5_000);
    for old in [None, Some(0), Some(1)] {
        let l = w.listed(old);
        assert_eq!(
            l.iter().map(|v| v.agent).collect::<Vec<_>>(),
            [Agent::Claude],
            "{old:?}"
        );
    }
    let l = w.listed(Some(9));
    assert_eq!(l.len(), 3, "{l:?}");
    let aider = l.iter().find(|v| v.agent == Agent::Other).unwrap();
    assert_eq!(aider.agent_name.as_deref(), Some("aider"));
    assert!(aider.running && aider.pane == Some(8));
    // Changes too, and a row that is not shown cannot be watched.
    w.open(40, "agents", rr::ClientRole::ReadWrite);
    w.tick(0);
    w.h.take(40);
    let key = l
        .iter()
        .find(|v| v.agent == Agent::Copilot)
        .unwrap()
        .key
        .clone();
    w.say(
        40,
        &ClientMsg::Subscribe {
            agent_session: key,
            from: None,
        },
    );
    w.h.procs = Some(Vec::new());
    w.tick(5_000);
    for m in w.h.take(40) {
        match m {
            ServerMsg::Sessions { sessions } => {
                assert!(sessions.iter().all(|s| s.agent.in_schema_1()));
            }
            ServerMsg::Status { session } => assert!(session.agent.in_schema_1()),
            ServerMsg::Result { op, ok, .. } => assert!(op == "subscribe" && !ok),
            other => panic!("{other:?}"),
        }
    }
}

/// Broken, a Copilot session could not be resumed, or would be tied to a
/// program in another folder; a file that is not understood would stop the
/// scan.
#[test]
fn a_copilot_session_is_found_by_its_folder() {
    let mut w = World::new(&[]);
    w.tick(5_000);
    w.h.procs = Some(vec![proc(700, "copilot", 5, "/w/c", &[70, 1])]);
    w.tick(5_000);
    w.copilot("/w/other", B, w.h.now + 1_000);
    w.h.write_file(
        "~/.copilot/session-state/broken/events.jsonl",
        b"{\"type\":\"something\"}\n",
        w.h.now + 1_000,
    );
    w.tick(5_000);
    assert!(w.kept()[0].sessions.is_empty(), "another folder's");
    assert_eq!(w.svc.not_understood(), 1);
    w.copilot("/w/c", A, w.h.now + 1_000);
    w.tick(5_000);
    assert_eq!(w.kept()[0].sessions, [A]);
    w.h.procs = Some(Vec::new());
    w.tick(5_000);
    let r = w.runs();
    let want = vec!["copilot".to_owned(), format!("--resume={A}")];
    assert_eq!(r[0].resume, Some(want));
}

/// Broken, an Antigravity run would be given the conversation of a run
/// before it, or none although a new one was begun.
#[test]
fn an_antigravity_conversation_is_the_folders_new_one() {
    let mut w = World::new(&[]);
    w.conversations(&[("/w/g", A)], T0 - 1_000);
    w.tick(5_000);
    w.h.procs = Some(vec![proc(700, "agy", 5, "/w/g", &[70, 1])]);
    w.tick(5_000);
    assert!(w.kept()[0].sessions.is_empty(), "the one of before");
    w.conversations(&[("/w/g", B)], w.h.now + 1_000);
    w.tick(5_000);
    assert_eq!(w.kept()[0].sessions, [B]);
    w.h.procs = Some(Vec::new());
    w.tick(5_000);
    let want = ["agy", "--conversation", B].map(str::to_owned).to_vec();
    assert_eq!(w.runs()[0].resume, Some(want));
    // A run that began none is resumed with its folder's newest.
    w.h.procs = Some(vec![proc(701, "agy", 8, "/w/g", &[70, 1])]);
    w.tick(5_000);
    assert_eq!(
        w.runs().iter().filter(|r| r.resume.is_some()).count(),
        0,
        "an agent runs in that folder"
    );
    w.h.procs = Some(Vec::new());
    w.tick(5_000);
    let r = w.runs();
    let newest = r.iter().max_by_key(|r| r.started_ms).unwrap();
    assert!(newest.session_ids.is_empty());
    assert_eq!(newest.resume.as_ref().unwrap()[2], B);
}

/// Broken, a program the plugin does not know could not be counted, one
/// that was not named would be, or its run would not end with its command.
#[test]
fn also_count_programs_are_runs_by_their_marks() {
    let mut w = World::new(&[("also_count", r#"["aider"]"#)]);
    w.typed(7, "/opt/bin/aider --yes", Some("/w/a"));
    w.typed(8, "vim", Some("/w/a"));
    let start = w.h.now;
    w.tick(5_000);
    let r = w.runs();
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!(
        (r[0].agent.as_str(), r[0].title.as_str()),
        ("aider", "aider")
    );
    assert_eq!(r[0].state, RunState::Working);
    assert_eq!(w.listed(Some(2)).len(), 1);
    w.ended(7, "/opt/bin/aider --yes", Some("/w/a"), start);
    let r = w.runs();
    assert_eq!(
        (r[0].state, r[0].ended_ms),
        (RunState::Ended, Some(w.h.now))
    );
    assert_eq!(r[0].resume, None);
    assert!(w.listed(Some(2)).is_empty(), "the row goes at once");
    // Without a folder of this computer (over ssh) it is no run of it.
    w.typed(7, "aider", None);
    w.tick(5_000);
    assert_eq!(w.kept().len(), 1);
    // Its pane closes; or the next command starts, its end was missed.
    w.typed(7, "aider", Some("/w/b"));
    w.typed(8, "aider", Some("/w/c"));
    w.tick(1_000);
    w.typed(7, "ls", Some("/w/b"));
    w.h.panes.retain(|p| p.id != 8);
    w.tick(5_000);
    assert!(w.kept().iter().all(|k| !k.open()), "{:?}", w.kept());
    assert_eq!(w.kept().len(), 3);
}

/// Broken, a command that ends between two scans would leave no run, one
/// told end first would leave two, or a typed name that started no agent
/// would be recorded.
#[test]
fn short_commands_are_runs_from_their_marks() {
    let mut w = World::new(&[]);
    w.tick(5_000);
    let start = w.h.now;
    w.typed(7, "claude -p hi", Some("/w/p"));
    w.h.now += 700;
    w.ended(7, "claude -p hi", Some("/w/p"), start);
    w.tick(5_000);
    let k = w.kept();
    assert_eq!(k.len(), 1, "{k:?}");
    assert_eq!((k[0].started_ms, k[0].ended_ms), (start, Some(start + 700)));
    assert_eq!(k[0].start_from, StartFrom::Command);
    // The two kinds of events come on their own ways: the end first.
    let start = w.h.now;
    w.h.now += 300;
    w.ended(8, "codex --version", Some("/w/q"), start);
    let now = std::mem::replace(&mut w.h.now, start);
    w.typed(8, "codex --version", Some("/w/q"));
    w.h.now = now;
    w.tick(5_000);
    w.tick(20_000);
    assert_eq!(w.kept().len(), 2, "{:?}", w.kept());
    // A shell function of that name that starts something else: a scan
    // after it finds no such program.
    let start = w.h.now;
    w.typed(7, "claude", Some("/w/p"));
    w.tick(5_000);
    w.ended(7, "claude", Some("/w/p"), start);
    w.tick(5_000);
    assert_eq!(w.kept().len(), 2, "{:?}", w.kept());
}

/// Marks are printed by whatever runs in a pane. Broken, one that lies
/// would end a run that goes on, or a flood of them would push the real
/// runs out of the record.
#[test]
fn forged_marks_end_nothing_and_are_few() {
    let mut w = World::new(&[]);
    w.tick(5_000);
    let start = w.h.now;
    w.typed(7, "claude", Some("/w/p"));
    w.h.procs = Some(vec![proc(700, "claude", 5, "/w/p", &[70, 1])]);
    w.tick(5_000);
    w.ended(7, "claude", Some("/w/p"), start);
    w.typed(7, "ls", Some("/w/p"));
    w.tick(5_000);
    w.tick(5_000);
    assert_eq!(w.kept().len(), 1);
    assert!(w.kept()[0].open(), "its program runs: {:?}", w.kept());
    for i in 0..500 {
        let s = w.h.now;
        w.typed(8, "codex", Some("/w/x"));
        w.ended(8, "codex", Some("/w/x"), s);
        if i % 50 == 0 {
            w.tick(5_000);
        }
    }
    w.tick(5_000);
    let minutes = 2;
    assert!(
        w.kept().len() <= 1 + (MARKS_A_MINUTE * minutes) as usize,
        "{}",
        w.kept().len()
    );
}

/// Broken, a run's start would come from the worst source instead of the
/// best, or a session that was resumed would date its program back to the
/// day the session began.
#[test]
fn the_start_comes_from_the_best_source() {
    // The daemon started after the agent: the session's first record says
    // more than the first look.
    let mut w = World::new(&[]);
    w.claude("/w/p", A, "2027-01-15T07:30:00Z", T0 + 4_000);
    let hook = |w: &mut World, id: &str| {
        let payload = serde_json::json!({
            "session_id": id, "cwd": "/w/p", "hook_event_name": "SessionStart",
        });
        w.svc.on_hook(
            &mut w.h,
            rr::HookCall {
                call_id: 1,
                hook: "claude".into(),
                args: vec![],
                payload: payload.to_string().into_bytes(),
                pane: Some(7),
                verified: true,
            },
        );
    };
    w.h.procs = Some(vec![proc(700, "claude", 5, "/w/p", &[70, 1])]);
    w.tick(3_000);
    w.h.touch(&format!("~/.claude/projects/-w-p/{A}.jsonl"), w.h.now + 10);
    w.tick(5_000);
    let k = &w.kept()[0];
    assert_eq!(k.start_from, StartFrom::File, "{k:?}");
    assert_eq!(k.started_ms, T0 - 30 * 60_000);
    // Resumed later in a new program: seen between two scans, so not the
    // session's own start.
    w.h.procs = Some(Vec::new());
    w.tick(5_000);
    w.h.procs = Some(vec![proc(701, "claude", 9, "/w/p", &[70, 1])]);
    w.tick(5_000);
    w.h.touch(&format!("~/.claude/projects/-w-p/{A}.jsonl"), w.h.now + 10);
    w.tick(5_000);
    let k = w.kept().pop().unwrap();
    assert_eq!((k.start_from, k.pid), (StartFrom::Seen, Some(701)));
    assert_eq!(k.sessions, [A]);
    // A start hook a moment later is the better source.
    w.h.procs = Some(Vec::new());
    w.tick(5_000);
    w.tick(1_000);
    hook(&mut w, B);
    let at = w.h.now;
    w.h.procs = Some(vec![proc(702, "claude", 12, "/w/p", &[70, 1])]);
    w.tick(5_000);
    let k = w.kept().pop().unwrap();
    assert_eq!((k.start_from, k.started_ms), (StartFrom::Hook, at));
    assert_eq!(k.sessions, [B]);
    // One program, another session: still one run.
    let runs = w.kept().len();
    hook(&mut w, "third");
    w.tick(5_000);
    assert_eq!(w.kept().len(), runs);
    assert_eq!(w.kept().pop().unwrap().sessions, [B, "third"]);
    // Where the system tells the start as a time, that is it.
    let mut w = World::on(StartUnit::MacMicros, &[]);
    w.h.procs = Some(vec![proc(
        700,
        "codex",
        (T0 - DAY) * 1000,
        "/w/p",
        &[70, 1],
    )]);
    w.tick(5_000);
    assert_eq!(w.kept()[0].started_ms, T0 - DAY);
}

/// Broken, a restart of the session daemon would end every run or record
/// each a second time, or a run that ended meanwhile would go on for ever.
#[test]
fn a_restart_goes_on_with_what_still_runs() {
    let mut w = World::new(&[("also_count", r#"["aider"]"#)]);
    let list = vec![
        proc(700, "claude", 5, "/w/p", &[70, 1]),
        proc(900, "codex", 6, "/w/o", &[1]),
        proc(901, "codex", 7, "/w/gone", &[1]),
    ];
    w.h.procs = Some(list.clone());
    w.typed(8, "aider", Some("/w/a"));
    w.tick(5_000);
    w.tick(5_000);
    assert_eq!(w.kept().len(), 4, "{:?}", w.kept());
    let before = w.kept();
    let last = w.h.now;
    w.svc.deactivate(&mut w.h);
    w.h.now += 3_600_000;
    // One is gone; another program has the number of the third.
    w.h.procs = Some(vec![
        list[0].clone(),
        list[1].clone(),
        proc(901, "codex", 99, "/w/new", &[80, 1]),
    ]);
    w.start();
    // The first question comes before the first timer: nothing of before
    // is called running that is not.
    let r = w.runs();
    let by = |cwd: &str| {
        r.iter()
            .find(|r| r.cwd == cwd)
            .unwrap_or_else(|| panic!("{cwd}"))
    };
    for cwd in ["/w/p", "/w/o"] {
        assert_eq!(by(cwd).state, RunState::Working, "{cwd}");
        let old = before.iter().find(|k| k.cwd == cwd).unwrap();
        assert_eq!((&by(cwd).id, by(cwd).started_ms), (&old.id, old.started_ms));
    }
    for cwd in ["/w/gone", "/w/a"] {
        assert_eq!(by(cwd).state, RunState::Ended, "{cwd}");
        assert!(!by(cwd).end_known, "{cwd}");
        assert_eq!(by(cwd).ended_ms, Some(last), "the last time it was seen");
        assert_eq!(by(cwd).changed_ms, w.h.now, "that is news");
    }
    assert_eq!(by("/w/new").state, RunState::Working);
    assert_eq!(r.len(), 5);
}

/// Broken, a list that does not answer once would end every run.
#[test]
fn a_list_that_fails_once_ends_nothing() {
    let mut w = World::new(&[]);
    w.h.procs = Some(vec![proc(700, "claude", 5, "/w/p", &[70, 1])]);
    w.tick(5_000);
    let list = w.h.procs.take();
    w.tick(5_000);
    assert!(w.kept().len() == 1 && w.kept()[0].open());
    w.h.procs = list;
    w.tick(5_000);
    assert!(w.kept().len() == 1 && w.kept()[0].open(), "{:?}", w.kept());
}

/// Broken, the folder would be compared as text or as a pattern, a list in
/// pages would lose, repeat or never end, or give more than was asked for.
#[test]
fn runs_are_listed_by_folder_time_and_pages() {
    let mut w = World::new(&[]);
    w.tick(5_000);
    let mut all = 0;
    for i in 0..150u64 {
        let cwd = if i % 2 == 0 { "/w/p/sub" } else { "/w/pq" };
        // Slowly enough for the limit on marks.
        w.tick(5_000);
        let s = w.h.now;
        w.typed(7, "claude", Some(cwd));
        w.ended(7, "claude", Some(cwd), s);
        all += 1;
    }
    w.tick(5_000);
    assert_eq!(w.kept().len(), all);
    w.open(RUNS, "runs", rr::ClientRole::ReadWrite);
    let whole = |w: &mut World, under: Option<&str>, limit: u16| {
        let (mut got, mut after, mut pages) = (Vec::new(), None, 0);
        loop {
            let (runs, next) = w.page(under, None, after.take(), limit);
            assert!(runs.len() <= rs::MAX_RUNS);
            got.extend(runs);
            pages += 1;
            assert!(pages < 20);
            match next {
                Some(n) => after = Some(n),
                None => return got,
            }
        }
    };
    let got = whole(&mut w, None, 5000);
    assert_eq!(got.len(), all);
    assert!(got.windows(2).all(|p| p[0].changed_ms >= p[1].changed_ms));
    let ids: std::collections::BTreeSet<&str> = got.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids.len(), all);
    assert_eq!(whole(&mut w, Some("/w/p/"), 5000).len(), all / 2);
    assert_eq!(whole(&mut w, Some("/w/*"), 5000).len(), 0);
    // The limit is for all pages together; one over the most is the most.
    assert_eq!(whole(&mut w, None, 100).len(), 100);
    assert_eq!(whole(&mut w, None, 64).len(), 64);
    assert_eq!(whole(&mut w, None, 5001).len(), all);
    // Since: from that very time on.
    let at = got[9].changed_ms;
    let want = got.iter().filter(|r| r.changed_ms >= at).count();
    assert_eq!(w.page(None, Some(at), None, 64).0.len(), want);
    // What cannot be answered says so.
    for bad in [
        RunsRequest::Runs {
            under: Some("w/p".into()),
            since_ms: None,
            after: None,
            limit: 5,
        },
        RunsRequest::Runs {
            under: None,
            since_ms: None,
            after: Some("nonsense".into()),
            limit: 5,
        },
        RunsRequest::Runs {
            under: None,
            since_ms: None,
            after: None,
            limit: 0,
        },
    ] {
        let r = w.ask(&bad);
        assert!(
            matches!(&r, RunsReply::Result { ok: false, op, .. } if op == "runs"),
            "{r:?}"
        );
    }
}

/// Broken, asking every half minute what changed would read files each
/// time, miss an agent that began to wait, or miss one that ended.
#[test]
fn what_changed_since_is_answered_from_memory() {
    let mut w = World::new(&[]);
    w.h.procs = Some(vec![proc(700, "claude", 5, "/w/p", &[70, 1])]);
    w.tick(5_000);
    w.runs();
    let since = w.h.now + 1;
    w.h.now += 1_000;
    assert!(
        w.page(None, Some(since), None, 9).0.is_empty(),
        "nothing yet"
    );
    let payload = serde_json::json!({
        "session_id": A, "cwd": "/w/p", "hook_event_name": "Stop",
    });
    w.svc.on_hook(
        &mut w.h,
        rr::HookCall {
            call_id: 1,
            hook: "claude".into(),
            args: vec![],
            payload: payload.to_string().into_bytes(),
            pane: Some(7),
            verified: true,
        },
    );
    let (reads, lists, procs) = (w.h.reads, w.h.listed_paths.len(), w.h.proc_calls);
    let (r, _) = w.page(None, Some(since), None, 9);
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].state, RunState::Waiting);
    assert_eq!(
        (w.h.reads, w.h.listed_paths.len(), w.h.proc_calls),
        (reads, lists, procs),
        "from memory"
    );
    // It ended a moment ago, as its mark says; it is found now.
    let since = w.h.now + 1;
    w.h.procs = Some(Vec::new());
    w.tick(5_000);
    let (r, _) = w.page(None, Some(since), None, 9);
    assert_eq!((r.len(), r[0].state), (1, RunState::Ended));
}

/// Broken, a read-only client would read the record, a client would get
/// something it did not ask for, or opening the channel would look through
/// every session folder.
#[test]
fn the_channel_opens_for_full_clients_and_starts_no_file_scan() {
    let mut w = World::new(&[]);
    w.open(RUNS, "runs", rr::ClientRole::ReadOnly);
    assert_eq!(w.h.closed, [RUNS]);
    w.svc.on_channel(
        &mut w.h,
        rr::ChannelEvent::Data(RUNS, RunsRequest::Agents.encode()),
    );
    assert!(
        w.h.take_runs(RUNS).is_empty(),
        "a refused channel is silent"
    );
    w.open(RUNS, "runs", rr::ClientRole::ReadWrite);
    assert!(w.h.take_runs(RUNS).is_empty());
    let hello = w.ask(&RunsRequest::Hello { schema: 1 });
    assert_eq!(
        hello,
        RunsReply::Hello {
            schema: 1,
            keep_days: 90
        }
    );
    let RunsReply::Agents { agents } = w.ask(&RunsRequest::Agents) else {
        panic!("the agents")
    };
    let names: Vec<&str> = agents.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["claude", "codex", "copilot", "opencode", "agy"]);
    assert!(agents.iter().all(|a| a.start == [a.name.clone()]));
    assert!(w.page(None, None, None, 9).0.is_empty());
    assert!(w.h.listed_paths.is_empty(), "{:?}", w.h.listed_paths);
    w.svc
        .on_channel(&mut w.h, rr::ChannelEvent::Data(RUNS, b"{}".to_vec()));
    assert!(matches!(
        w.h.take_runs(RUNS)[..],
        [RunsReply::Result { ok: false, .. }]
    ));
}

/// Broken, a changed setting would do nothing until the session daemon is
/// restarted.
#[test]
fn settings_apply_at_once() {
    let mut w = World::new(&[("also_count", r#"["aider"]"#)]);
    assert_eq!(w.h.subscribed, [events::COMMANDS | events::SETTINGS]);
    assert!(w.h.command_starts);
    w.typed(7, "aider", Some("/w/a"));
    w.tick(5_000);
    assert_eq!(w.kept().len(), 1);
    let files = |w: &World| {
        std::fs::read_dir(w.dir.0.join("data/runs"))
            .unwrap()
            .count()
    };
    assert!(files(&w) > 0);
    // Not counted any more; another is.
    w.set(&[("also_count", r#"["goose"]"#)]);
    let k = w.kept();
    assert!(!k[0].open() && !k[0].end_known, "{k:?}");
    assert!(w.listed(Some(2)).is_empty());
    w.typed(7, "goose", Some("/w/a"));
    w.tick(5_000);
    assert_eq!(w.listed(Some(2)).len(), 1);
    // No record: what was there goes, what runs is still shown.
    w.set(&[("also_count", r#"["goose"]"#), ("keep_runs_days", "0")]);
    assert_eq!(files(&w), 0);
    assert_eq!(w.runs().len(), 1);
    assert_eq!(w.svc.settings().keep_runs_days, 0);
    // The recent group and demo mode.
    w.claude("/w/r", A, "2027-01-15T07:30:00Z", w.h.now);
    assert_eq!(w.listed(Some(2)).len(), 2);
    w.set(&[("also_count", r#"["goose"]"#), ("recent_hours", "0")]);
    assert_eq!(w.listed(Some(2)).len(), 1);
    w.set(&[("demo", "true")]);
    assert!(w.listed(Some(2)).iter().any(|s| s.demo));
    w.set(&[]);
    assert!(!w.listed(Some(2)).iter().any(|s| s.demo));
}

/// Broken, events that were lost would leave a program running for ever,
/// or a changed setting unread.
#[test]
fn lost_events_leave_nothing_open() {
    let mut w = World::new(&[("also_count", r#"["aider"]"#)]);
    w.typed(7, "aider", Some("/w/a"));
    w.tick(5_000);
    w.h.settings = vec![("recent_max".into(), "3".into())];
    w.event(Event::Lost(events::SETTINGS));
    assert_eq!(w.svc.settings().recent_max, 3);
    w.set(&[("also_count", r#"["aider"]"#)]);
    w.typed(7, "aider", Some("/w/a"));
    w.event(Event::Lost(events::COMMANDS));
    assert!(w.kept().iter().all(|k| !k.open() && !k.end_known));
}

/// Broken, hooks would be offered for a program whose settings the plugin
/// does not know, or an agent without a name would be started.
#[test]
fn the_new_agents_have_no_hooks_and_start_by_name() {
    let mut w = World::new(&[("workspaces", r#"["/w/*"]"#)]);
    w.open(1, "agents", rr::ClientRole::ReadWrite);
    for agent in [
        Agent::Copilot,
        Agent::Opencode,
        Agent::Antigravity,
        Agent::Other,
    ] {
        w.h.take(1);
        w.say(
            1,
            &ClientMsg::InstallPreview {
                agent,
                remove: false,
            },
        );
        w.say(
            1,
            &ClientMsg::Spawn {
                agent,
                session: 3,
                cwd: "/w/p".into(),
            },
        );
        let bad = |op: &str| {
            w.h.sent[&1]
                .iter()
                .any(|m| matches!(m, ServerMsg::Result { op: o, ok: false, .. } if o == op))
        };
        assert!(bad("install_preview"), "{agent:?}");
        assert_eq!(bad("spawn"), agent == Agent::Other);
    }
    let argv: Vec<&str> = w.h.opened.iter().map(|o| o.1[0].as_str()).collect();
    assert_eq!(argv, ["copilot", "opencode", "agy"]);
    assert!(w.h.written.is_empty());
}

/// The scope entries of every capability `name`.
fn scope_of<'a>(caps: &[&'a str], name: &str) -> Vec<&'a str> {
    caps.iter()
        .filter_map(|c| c.strip_prefix(name)?.strip_prefix(':'))
        .flat_map(|s| s.split(','))
        .collect()
}

/// Broken, the manifest would not grant what the code asks for, so that an
/// agent is never found on a real host, or would open the record to paired
/// devices.
#[test]
fn the_manifest_names_every_agent() {
    let m: toml::Table = toml::from_str(include_str!("../plugin.toml")).unwrap();
    let caps: Vec<&str> = m["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(toml::Value::as_str)
        .collect();
    for a in Agent::KNOWN {
        assert!(
            scope_of(&caps, "processes.list").contains(&a.name()),
            "{a:?}"
        );
        assert!(scope_of(&caps, "pane.open").contains(&a.name()), "{a:?}");
    }
    use crabitty_plugin_agents::{antigravity, copilot};
    let read = scope_of(&caps, "fs.read");
    assert!(read.contains(&antigravity::LAST_CONVERSATIONS));
    assert!(read.contains(&format!("{}/*", copilot::SESSIONS).as_str()));
    assert!(read.contains(&format!("{}/*/{}", copilot::SESSIONS, copilot::EVENTS).as_str()));
    let runs = m["channel"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"].as_str() == Some(rs::CHANNEL))
        .expect("the channel");
    assert_eq!(runs["readonly"].as_str(), Some("deny"));
    let peers: Vec<&str> = runs["peers"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(toml::Value::as_str)
        .collect();
    assert_eq!(peers, ["local", "ssh"]);
    assert!(
        m["activation"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a.as_str() == Some("onChannel:runs"))
    );
}
