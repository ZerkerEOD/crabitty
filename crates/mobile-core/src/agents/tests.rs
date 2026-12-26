//! The agents channel against a scripted plugin: wire fixtures in the
//! schema's JSON mapped to the records of 11.2, ordering of sessions and
//! transcripts (paging, resends, bursts held back), permission requests,
//! the local refusal of `decide`, closing and the background grace.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::channel::{NOT_ADMIN, PAGE};
use super::*;
use crate::api::{AgentGroup, AgentState, CoreError, PermissionOutcome, TranscriptKind};
use crate::schema::{self, Agent, ClientMsg, Entry, Kind, Role, ServerMsg, SessionView, State};
use crate::testing::{AgentsEvent, RecordingAgentsEvents};

#[derive(Default)]
struct FakePipe {
    sent: Mutex<Vec<Vec<u8>>>,
    closed: AtomicBool,
}

impl ChannelPipe for FakePipe {
    fn send(&self, message: Vec<u8>) -> Result<(), CoreError> {
        self.sent.lock().unwrap().push(message);
        Ok(())
    }
    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

impl FakePipe {
    fn take(&self) -> Vec<ClientMsg> {
        std::mem::take(&mut *self.sent.lock().unwrap())
            .iter()
            .map(|b| ClientMsg::decode(b).expect("a schema message"))
            .collect()
    }
}

struct Fixture {
    pipe: Arc<FakePipe>,
    events: Arc<RecordingAgentsEvents>,
    chan: Arc<AgentsChannel>,
    feed: ChannelFeed,
}

fn open(admin: bool) -> Fixture {
    let pipe = Arc::new(FakePipe::default());
    let events = Arc::new(RecordingAgentsEvents::default());
    let (chan, feed) = open_over(
        Arc::clone(&pipe) as Arc<dyn ChannelPipe>,
        admin,
        Arc::clone(&events) as Arc<dyn AgentsEvents>,
    )
    .unwrap();
    Fixture {
        pipe,
        events,
        chan,
        feed,
    }
}

impl Fixture {
    fn send(&self, json: &str) {
        self.feed.message(json.as_bytes());
    }
    fn msg(&self, m: &ServerMsg) {
        self.feed.message(&m.encode());
    }
    fn c(&self) -> &Channel {
        &self.chan.inner
    }
}

/// `hello` as an admin-aware plugin sends it (18.3: `can_decide`).
const HELLO_ADMIN: &str =
    r#"{"type":"hello","schema":1,"read_only":false,"demo":false,"can_decide":true}"#;
/// `hello` of a plugin from before 18.3 (no `can_decide`).
const HELLO_OLD: &str = r#"{"type":"hello","schema":1,"read_only":false,"demo":false}"#;

/// Two sessions on the wire, most recent first; the codex title is hostile.
const SESSIONS: &str = concat!(
    r#"{"type":"sessions","sessions":["#,
    r#"{"key":"claude:0b8c","agent":"claude","session_id":"0b8c","state":"working","title":"fix the parser","cwd":"/home/u/parser","pane":3,"session":1,"in_pane":true,"read_only":false,"updated_ms":2000,"permissions":0,"entries":12},"#,
    r#"{"key":"codex:77aa","agent":"codex","session_id":"77aa","state":"permission","title":"\u001b]0;x\u0007deploy\u202e","in_pane":false,"read_only":true,"updated_ms":1000,"permissions":1,"entries":3}"#,
    r#"]}"#
);

fn view(key: &str, updated_ms: u64) -> SessionView {
    SessionView {
        key: key.into(),
        agent: Agent::Claude,
        session_id: "s".into(),
        state: State::Working,
        title: key.into(),
        cwd: None,
        pane: None,
        session: None,
        in_pane: true,
        read_only: false,
        demo: false,
        updated_ms,
        permissions: 0,
        entries: 0,
        ..SessionView::default()
    }
}

fn e(seq: u64) -> Entry {
    Entry {
        seq,
        role: Role::Assistant,
        kind: Kind::Text,
        text: format!("entry {seq}"),
        tool: None,
        time_ms: Some(seq * 10),
    }
}

fn transcript(key: &str, entries: Vec<Entry>, more: bool) -> ServerMsg {
    ServerMsg::Transcript {
        agent_session: key.into(),
        from: entries.first().map_or(0, |e| e.seq),
        entries,
        more,
    }
}

fn texts(c: &Channel, key: &str) -> Vec<String> {
    transcript_of(c, key).into_iter().map(|e| e.text).collect()
}

fn transcript_of(c: &Channel, key: &str) -> Vec<crate::api::TranscriptEntry> {
    super::transcript(c, key.into())
}

#[test]
fn hello_and_list_go_first() {
    // Broken, the phone would say a schema it was not built for (the
    // window's, say) and be sent agents it shows without a name.
    let f = open(true);
    assert_eq!(
        f.pipe.take(),
        vec![
            // The number itself, so that a change of the constant shows.
            ClientMsg::Hello { schema: 1 },
            ClientMsg::List
        ]
    );
}

#[test]
fn wire_fixtures_map_to_the_records() {
    let f = open(true);
    f.send(HELLO_ADMIN);
    f.send(SESSIONS);
    let s = sessions(f.c());
    assert_eq!(s.len(), 2);
    assert_eq!(s[0].id, "claude:0b8c");
    assert_eq!(s[0].agent, "claude");
    assert_eq!(s[0].title, "fix the parser");
    assert_eq!(s[0].cwd, "/home/u/parser");
    assert_eq!(s[0].state, AgentState::Working);
    assert!(!s[0].read_only);
    assert_eq!(s[0].updated_ms, 2000);
    assert_eq!(s[1].agent, "codex");
    assert_eq!(s[1].state, AgentState::Attention, "a held permission");
    assert_eq!(s[1].title, "]0;xdeploy", "controls and bidi removed");
    assert_eq!(s[1].cwd, "");
    assert!(s[1].read_only);
    // The shell heard about it, last event = the full list.
    let last = f
        .events
        .0
        .snapshot()
        .into_iter()
        .rev()
        .find_map(|e| match e {
            AgentsEvent::Sessions(s) => Some(s),
            _ => None,
        })
        .unwrap();
    assert_eq!(last, s);
    // Every schema state maps.
    for (st, want) in [
        ("unknown", AgentState::Unknown),
        ("started", AgentState::Waiting),
        ("waiting", AgentState::Waiting),
        ("attention", AgentState::Attention),
        ("ended", AgentState::Ended),
    ] {
        f.send(&format!(
            r#"{{"type":"status","session":{{"key":"claude:0b8c","agent":"claude","session_id":"0b8c","state":"{st}","title":"t","in_pane":true,"read_only":false,"updated_ms":3000,"permissions":0,"entries":0}}}}"#
        ));
        assert_eq!(sessions(f.c())[0].state, want, "{st}");
    }
    // Junk, an unknown type and an oversized message change nothing.
    let before = sessions(f.c());
    f.send(r#"{"type":"nope"}"#);
    f.send("not json");
    let mut big = String::from(r#"{"type":"sessions","sessions":[],"x":""#);
    big.push_str(&"a".repeat(schema::MAX_MESSAGE));
    big.push_str("\"}");
    f.send(&big);
    assert_eq!(sessions(f.c()), before);
}

#[test]
fn a_transcript_entry_maps_role_kind_and_tool() {
    let f = open(true);
    f.send(SESSIONS);
    subscribe(f.c(), "claude:0b8c".into());
    f.send(
        r#"{"type":"transcript","agent_session":"claude:0b8c","from":0,"entries":[{"seq":0,"role":"user","kind":"text","text":"hi\r\nthere","time_ms":5},{"seq":1,"role":"assistant","kind":"tool_call","text":"command: ls","tool":"Bash"},{"seq":2,"role":"tool","kind":"tool_result","text":"\u001b[31mred"},{"seq":3,"role":"assistant","kind":"thinking","text":"hmm"}],"more":false}"#,
    );
    let t = transcript_of(f.c(), "claude:0b8c");
    assert_eq!(t.len(), 4);
    assert_eq!(
        (
            t[0].role.as_str(),
            t[0].kind,
            t[0].text.as_str(),
            t[0].time_ms
        ),
        ("user", TranscriptKind::Text, "hi\nthere", 5)
    );
    assert_eq!(t[1].kind, TranscriptKind::ToolCall);
    assert_eq!(t[1].text, "Bash: command: ls");
    assert_eq!(t[1].time_ms, 0);
    assert_eq!(
        (t[2].role.as_str(), t[2].kind),
        ("tool", TranscriptKind::ToolResult)
    );
    assert_eq!(t[2].text, "[31mred");
    assert_eq!(t[3].kind, TranscriptKind::Thinking);
    // A transcript for a session not followed is dropped.
    f.msg(&transcript("codex:77aa", vec![e(0)], false));
    assert!(transcript_of(f.c(), "codex:77aa").is_empty());
}

#[test]
fn sessions_order_by_last_change() {
    let f = open(true);
    f.msg(&ServerMsg::Sessions {
        sessions: vec![view("claude:b", 20), view("claude:a", 10)],
    });
    f.msg(&ServerMsg::Status {
        session: view("claude:a", 30),
    });
    f.msg(&ServerMsg::Status {
        session: view("claude:c", 25),
    });
    let ids: Vec<String> = sessions(f.c()).into_iter().map(|s| s.id).collect();
    assert_eq!(ids, ["claude:a", "claude:c", "claude:b"]);
}

/// Broken, the phone would list running and stopped agents mixed by
/// time, or show a stopped agent as running in a session or with a pid,
/// unlike the window's list.
#[test]
fn running_agents_come_first_with_where_they_run_then_recent_ones_newest_first() {
    let f = open(true);
    let old = view("claude:old", 10);
    let mut new = view("codex:new", 40);
    // A stopped agent's stale place is never shown.
    new.pid = Some(1);
    new.session_name = Some("gone".into());
    new.tab = Some(1);
    let mut pane = view("claude:pane", 20);
    pane.running = true;
    pane.transcript = true;
    pane.session = Some(1);
    pane.pane = Some(3);
    pane.session_name = Some("work\u{1b}[2J".into());
    pane.tab = Some(2);
    let mut outside = view("claude:out", 30);
    outside.running = true;
    outside.outside = true;
    outside.pid = Some(4242);
    f.msg(&ServerMsg::Sessions {
        sessions: vec![new, outside, pane, old],
    });
    let s = sessions(f.c());
    let ids: Vec<&str> = s.iter().map(|x| x.id.as_str()).collect();
    assert_eq!(
        ids,
        ["claude:out", "claude:pane", "codex:new", "claude:old"]
    );
    let groups: Vec<AgentGroup> = s.iter().map(|x| x.group).collect();
    assert_eq!(
        groups,
        [
            AgentGroup::Running,
            AgentGroup::Running,
            AgentGroup::Recent,
            AgentGroup::Recent
        ]
    );
    assert!(s[0].outside);
    assert_eq!(s[0].pid, Some(4242));
    assert_eq!((s[0].session_name.as_deref(), s[0].tab), (None, None));
    assert!(!s[1].outside);
    assert_eq!(s[1].pid, None);
    assert_eq!(s[1].session_name.as_deref(), Some("work[2J"), "cleaned");
    assert_eq!(s[1].tab, Some(2));
    for r in &s[2..] {
        assert!(!r.outside);
        assert_eq!(
            (r.pid, r.session_name.as_deref(), r.tab),
            (None, None, None)
        );
    }
    // The agent in the pane stops: it joins the recent ones, newest first.
    f.msg(&ServerMsg::Status {
        session: view("claude:pane", 50),
    });
    let ids: Vec<String> = sessions(f.c()).into_iter().map(|x| x.id).collect();
    assert_eq!(
        ids,
        ["claude:out", "claude:pane", "codex:new", "claude:old"]
    );
    assert_eq!(sessions(f.c())[1].group, AgentGroup::Recent);
    assert_eq!(sessions(f.c())[1].session_name, None);
}

/// Broken, a host whose agents plugin is older (no `running` field) would
/// have every agent listed as stopped, or its list reordered.
#[test]
fn an_older_plugins_list_stays_one_list_in_its_order() {
    let f = open(true);
    f.send(concat!(
        r#"{"type":"sessions","sessions":["#,
        r#"{"key":"claude:a","agent":"claude","session_id":"a","state":"working","title":"a","in_pane":true,"read_only":false,"updated_ms":1000,"permissions":0,"entries":0},"#,
        r#"{"key":"claude:b","agent":"claude","session_id":"b","state":"ended","title":"b","in_pane":false,"read_only":false,"updated_ms":2000,"permissions":0,"entries":0}"#,
        r#"]}"#
    ));
    let s = sessions(f.c());
    let ids: Vec<&str> = s.iter().map(|x| x.id.as_str()).collect();
    assert_eq!(ids, ["claude:a", "claude:b"], "the plugin's order");
    assert!(s.iter().all(|x| x.group == AgentGroup::All));
    assert!(
        s.iter()
            .all(|x| !x.outside && x.pid.is_none() && x.tab.is_none())
    );
    // An empty list says nothing either way; a newer plugin's list groups.
    f.send(r#"{"type":"sessions","sessions":[]}"#);
    f.msg(&ServerMsg::Sessions {
        sessions: vec![view("claude:c", 5)],
    });
    assert_eq!(sessions(f.c())[0].group, AgentGroup::Recent);
}

#[test]
fn transcripts_stay_in_order_through_resends_paging_and_bursts() {
    let f = open(true);
    f.msg(&ServerMsg::Sessions {
        sessions: vec![view("claude:a", 1)],
    });
    subscribe(f.c(), "claude:a".into());
    assert_eq!(
        f.pipe.take().last(),
        Some(&ClientMsg::Subscribe {
            agent_session: "claude:a".into(),
            from: None
        })
    );
    // The tail: 300..=302; then a resend and a new entry.
    f.events.0.take();
    f.msg(&transcript("claude:a", (300..303).map(e).collect(), false));
    f.msg(&transcript("claude:a", (301..304).map(e).collect(), false));
    // A resend that adds nothing makes no callback.
    f.msg(&transcript("claude:a", (301..304).map(e).collect(), false));
    assert_eq!(
        texts(f.c(), "claude:a"),
        ["entry 300", "entry 301", "entry 302", "entry 303"]
    );
    // Older entries exist: `more` says so.
    // Each callback carries only what is new since the last one.
    let deltas: Vec<(Vec<String>, bool)> = f
        .events
        .0
        .take()
        .into_iter()
        .filter_map(|e| match e {
            AgentsEvent::Transcript(k, t, more) if k == "claude:a" => {
                Some((t.into_iter().map(|x| x.text).collect(), more))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        deltas,
        [
            (
                vec![
                    "entry 300".to_owned(),
                    "entry 301".into(),
                    "entry 302".into()
                ],
                true
            ),
            (vec!["entry 303".to_owned()], true),
        ]
    );
    // load_more asks from a page before the oldest held.
    load_more(f.c(), "claude:a".into());
    assert_eq!(
        f.pipe.take(),
        vec![ClientMsg::Subscribe {
            agent_session: "claude:a".into(),
            from: Some(300 - PAGE)
        }]
    );
    // The plugin answers from there to the end (in two messages, the
    // first held back for size): older ones go in front, the rest dedupe.
    f.msg(&transcript("claude:a", (100..302).map(e).collect(), true));
    assert_eq!(
        f.pipe.take(),
        vec![ClientMsg::Subscribe {
            agent_session: "claude:a".into(),
            from: Some(302)
        }],
        "the held-back rest is asked for at once"
    );
    f.msg(&transcript("claude:a", (302..306).map(e).collect(), false));
    // The page answer: the older entries first (to put in front), then
    // the newer ones (to append); nothing already delivered again.
    let deltas: Vec<Vec<u64>> = f
        .events
        .0
        .take()
        .into_iter()
        .filter_map(|e| match e {
            AgentsEvent::Transcript(_, t, _) => Some(
                t.iter()
                    .map(|x| x.text["entry ".len()..].parse().unwrap())
                    .collect(),
            ),
            _ => None,
        })
        .collect();
    assert_eq!(
        deltas,
        [(100..300).collect::<Vec<u64>>(), (304..306).collect()]
    );
    let t = texts(f.c(), "claude:a");
    let want: Vec<String> = (100..306).map(|s| format!("entry {s}")).collect();
    assert_eq!(t, want);
    load_more(f.c(), "claude:a".into());
    assert_eq!(
        f.pipe.take(),
        vec![ClientMsg::Subscribe {
            agent_session: "claude:a".into(),
            from: Some(0)
        }]
    );
    f.msg(&transcript("claude:a", (0..306).map(e).collect(), false));
    assert_eq!(texts(f.c(), "claude:a").len(), 306);
    let ev = f.events.0.snapshot();
    let Some(AgentsEvent::Transcript(_, _, more)) = ev.last() else {
        panic!()
    };
    assert!(!more, "nothing older than entry 0");
    // Nothing older to ask for now.
    load_more(f.c(), "claude:a".into());
    assert!(f.pipe.take().is_empty());
    // Unsubscribing drops the transcript and tells the plugin.
    unsubscribe(f.c(), "claude:a".into());
    assert_eq!(
        f.pipe.take(),
        vec![ClientMsg::Unsubscribe {
            agent_session: "claude:a".into()
        }]
    );
    assert!(texts(f.c(), "claude:a").is_empty());
}

#[test]
fn permissions_are_shown_answered_and_closed() {
    let f = open(true);
    f.send(HELLO_ADMIN);
    f.send(SESSIONS);
    assert!(can_decide(f.c()));
    f.send(
        r#"{"type":"permission","id":7,"agent_session":"claude:0b8c","tool":"Bash","input_summary":"command: rm -rf build\u001b[2J","expires_ms":99000}"#,
    );
    let p = pending(f.c());
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].id, "7");
    assert_eq!(p[0].agent_session, "claude:0b8c");
    assert_eq!(p[0].tool, "Bash");
    assert_eq!(p[0].input_summary, "command: rm -rf build[2J");
    assert_eq!(p[0].expires_ms, 99_000);
    assert!(p[0].can_answer);
    assert!(
        f.events
            .0
            .snapshot()
            .contains(&AgentsEvent::Permission(p[0].clone()))
    );
    // Asked once only.
    f.send(
        r#"{"type":"permission","id":7,"agent_session":"claude:0b8c","tool":"Bash","input_summary":"x","expires_ms":99000}"#,
    );
    let asked = f
        .events
        .0
        .snapshot()
        .iter()
        .filter(|e| matches!(e, AgentsEvent::Permission(_)))
        .count();
    assert_eq!(asked, 1);
    f.pipe.take();
    decide(f.c(), "7".into(), true).unwrap();
    assert_eq!(
        f.pipe.take(),
        vec![ClientMsg::Decide { id: 7, allow: true }]
    );
    assert!(matches!(
        decide(f.c(), "8".into(), true),
        Err(CoreError::Invalid { .. })
    ));
    assert!(matches!(
        decide(f.c(), "x".into(), true),
        Err(CoreError::Invalid { .. })
    ));
    f.send(r#"{"type":"result","op":"decide","ok":true,"message":""}"#);
    f.send(r#"{"type":"permission_closed","id":7,"outcome":"allow"}"#);
    assert!(pending(f.c()).is_empty());
    let ev = f.events.0.snapshot();
    assert!(ev.contains(&AgentsEvent::Result("decide".into(), true, String::new())));
    // The plugin's admin refusal reaches the shell as op "decide"; results
    // of ops this interface never sends are dropped.
    f.send(
        r#"{"type":"result","op":"decide","ok":false,"message":"answering needs an admin device"}"#,
    );
    f.send(r#"{"type":"result","op":"prompt","ok":true,"message":"sent"}"#);
    f.send(r#"{"type":"result","op":"spawn","ok":false,"message":"x"}"#);
    let results: Vec<AgentsEvent> = f
        .events
        .0
        .snapshot()
        .into_iter()
        .filter(|e| matches!(e, AgentsEvent::Result(..)))
        .collect();
    assert_eq!(
        results,
        [
            AgentsEvent::Result("decide".into(), true, String::new()),
            AgentsEvent::Result("decide".into(), false, NOT_ADMIN.into()),
            AgentsEvent::Result("prompt".into(), true, "sent".into()),
        ]
    );
    assert!(ev.contains(&AgentsEvent::PermissionClosed(
        "7".into(),
        PermissionOutcome::Allow
    )));
    for (wire, want) in [
        ("deny", PermissionOutcome::Deny),
        ("timeout", PermissionOutcome::Timeout),
        ("no-watcher", PermissionOutcome::NoWatcher),
        ("unverified", PermissionOutcome::Other),
    ] {
        f.send(r#"{"type":"permission","id":9,"agent_session":"claude:0b8c","tool":"T","input_summary":"","expires_ms":1}"#);
        f.send(&format!(
            r#"{{"type":"permission_closed","id":9,"outcome":"{wire}"}}"#
        ));
        assert_eq!(
            f.events.0.snapshot().last(),
            Some(&AgentsEvent::PermissionClosed("9".into(), want))
        );
    }
}

#[test]
fn decide_is_refused_locally_unless_the_host_said_this_device_may_decide() {
    // A plugin that does not say `can_decide` (an old one, or a non-admin
    // peer): refused here, and nothing is sent.
    for (admin, hello) in [(true, HELLO_OLD), (false, HELLO_ADMIN)] {
        let f = open(admin);
        f.send(hello);
        f.send(SESSIONS);
        f.send(
            r#"{"type":"permission","id":3,"agent_session":"claude:0b8c","tool":"Bash","input_summary":"x","expires_ms":5}"#,
        );
        assert!(!can_decide(f.c()));
        let p = pending(f.c());
        assert_eq!(p.len(), 1, "still shown");
        assert!(!p[0].can_answer);
        f.pipe.take();
        assert_eq!(
            decide(f.c(), "3".into(), true),
            Err(CoreError::Refused {
                detail: NOT_ADMIN.into()
            })
        );
        assert!(f.pipe.take().is_empty(), "nothing reached the plugin");
    }
    // Before any hello: refused too.
    let f = open(true);
    assert!(!can_decide(f.c()));
    // A read-only peer: no decide, no prompt.
    let f = open(true);
    f.send(r#"{"type":"hello","schema":1,"read_only":true,"demo":false,"can_decide":true}"#);
    f.send(SESSIONS);
    assert!(!can_decide(f.c()));
    assert_eq!(
        prompt(f.c(), "claude:0b8c".into(), "go".into()),
        Err(CoreError::ReadOnly)
    );
    assert!(sessions(f.c()).iter().all(|s| s.read_only));
}

#[test]
fn prompts_go_to_writable_sessions_only() {
    let f = open(true);
    f.send(HELLO_ADMIN);
    f.send(SESSIONS);
    f.pipe.take();
    prompt(f.c(), "claude:0b8c".into(), "run the tests\u{1b}".into()).unwrap();
    assert_eq!(
        f.pipe.take(),
        vec![ClientMsg::Prompt {
            agent_session: "claude:0b8c".into(),
            text: "run the tests".into()
        }]
    );
    assert_eq!(
        prompt(f.c(), "codex:77aa".into(), "x".into()),
        Err(CoreError::ReadOnly),
        "a session shown only"
    );
    assert!(matches!(
        prompt(f.c(), "claude:0b8c".into(), "  ".into()),
        Err(CoreError::Invalid { .. })
    ));
    assert!(matches!(
        prompt(f.c(), "nope".into(), "x".into()),
        Err(CoreError::Invalid { .. })
    ));
}

#[test]
fn closing_ends_held_requests_and_refuses_later_calls() {
    let f = open(true);
    f.send(HELLO_ADMIN);
    f.send(SESSIONS);
    f.send(r#"{"type":"permission","id":4,"agent_session":"claude:0b8c","tool":"Bash","input_summary":"x","expires_ms":5}"#);
    close(f.c());
    assert!(f.pipe.closed.load(Ordering::SeqCst));
    let ev = f.events.0.snapshot();
    assert!(ev.contains(&AgentsEvent::PermissionClosed(
        "4".into(),
        PermissionOutcome::NoWatcher
    )));
    assert!(matches!(ev.last(), Some(AgentsEvent::Closed(_))));
    assert!(pending(f.c()).is_empty());
    assert!(decide(f.c(), "4".into(), true).is_err());
    f.pipe.take();
    subscribe(f.c(), "claude:0b8c".into());
    assert!(f.pipe.take().is_empty());
    // Idempotent; the peer closing later says nothing more.
    close(f.c());
    f.feed.closed("gone");
    let closed = f
        .events
        .0
        .snapshot()
        .iter()
        .filter(|e| matches!(e, AgentsEvent::Closed(_)))
        .count();
    assert_eq!(closed, 1);
}

#[test]
fn events_may_call_back_into_the_channel() {
    // A shell that reads the channel from inside a callback must not
    // deadlock (events are delivered outside the lock).
    struct Reentrant(Mutex<Option<Arc<AgentsChannel>>>, Mutex<usize>);
    impl AgentsEvents for Reentrant {
        fn on_sessions(&self, _: Vec<crate::api::AgentSession>) {
            if let Some(c) = self.0.lock().unwrap().as_ref() {
                *self.1.lock().unwrap() += c.sessions().len() + c.pending().len();
            }
        }
        fn on_transcript(&self, _: String, _: Vec<crate::api::TranscriptEntry>, _: bool) {}
        fn on_permission(&self, _: crate::api::PermissionRequest) {}
        fn on_permission_closed(&self, _: String, _: PermissionOutcome) {}
        fn on_result(&self, _: String, _: bool, _: String) {}
        fn on_closed(&self, _: String) {}
    }
    let ev = Arc::new(Reentrant(Mutex::new(None), Mutex::new(0)));
    let (chan, feed) = open_over(
        Arc::new(FakePipe::default()),
        true,
        Arc::clone(&ev) as Arc<dyn AgentsEvents>,
    )
    .unwrap();
    *ev.0.lock().unwrap() = Some(Arc::clone(&chan));
    feed.message(SESSIONS.as_bytes());
    assert_eq!(*ev.1.lock().unwrap(), 2);
}

fn core() -> (
    Arc<crate::api::MobileCore>,
    Arc<crate::testing::ManualClock>,
    std::path::PathBuf,
) {
    use crate::testing::{MemoryKeyStore, RecordingCoreEvents, SoftwareSigner, TestTrust};
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "magents-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let clock = Arc::new(crate::testing::ManualClock::new(1_800_000_000_000));
    let core = crate::api::MobileCore::with_clock(
        crate::testing::config(&dir),
        Arc::new(SoftwareSigner::default()),
        Arc::new(MemoryKeyStore::default()),
        Arc::new(TestTrust::new(&[])),
        Arc::new(RecordingCoreEvents::default()),
        Arc::clone(&clock) as Arc<dyn crate::api::rt::Clock>,
    )
    .unwrap();
    (core, clock, dir)
}

fn wait_until(mut f: impl FnMut() -> bool) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

#[test]
fn channels_close_after_the_background_grace_unless_the_app_returns() {
    let (core, clock, dir) = core();
    let ctx = Arc::clone(core.ctx());
    let mk = || {
        let f = open(true);
        ctx.agents
            .track(Some("aa".repeat(16)), &f.chan.inner.shared);
        f
    };
    let a = mk();
    core.on_background();
    clock.advance(Duration::from_secs(10));
    core.on_foreground();
    clock.advance(Duration::from_secs(60));
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(ctx.agents.open_count(), 1, "back within the grace");
    core.on_background();
    clock.advance(Duration::from_secs(31));
    assert!(wait_until(|| ctx.agents.open_count() == 0));
    assert!(a.pipe.closed.load(Ordering::SeqCst));
    assert!(matches!(
        a.events.0.snapshot().last(),
        Some(AgentsEvent::Closed(_))
    ));
    // Forgetting a host closes its channels only.
    let b = mk();
    let other = open(true);
    ctx.agents
        .track(Some("bb".repeat(16)), &other.chan.inner.shared);
    ctx.broadcast(&crate::api::ctx::Signal::HostForgotten {
        host: "aa".repeat(16),
    });
    assert!(b.pipe.closed.load(Ordering::SeqCst));
    assert!(!other.pipe.closed.load(Ordering::SeqCst));
    core.shutdown();
    assert!(other.pipe.closed.load(Ordering::SeqCst));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn an_unattached_channel_needs_a_paired_host() {
    let (core, _clock, dir) = core();
    let ev: Arc<dyn AgentsEvents> = Arc::new(RecordingAgentsEvents::default());
    let r = super::agents(core.ctx(), "not a host".into(), Arc::clone(&ev))
        .wait(Duration::from_secs(10));
    assert!(matches!(r, Err(CoreError::Invalid { .. })), "{r:?}");
    let r = super::agents(core.ctx(), "ab".repeat(16), ev).wait(Duration::from_secs(10));
    assert!(
        r.is_err(),
        "no such host (or the device agent is not built)"
    );
    core.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}
