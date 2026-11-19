//! The agent and the watcher against the in-process fake relay
//! (`support`), and against scripted hostile answers.

mod support;

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crabitty_crypto::Identity;
use crabitty_relay_client::encoding::{b64_encode, hex_encode};
use crabitty_relay_client::{
    BeatResult, Clock, DaemonState, EnrollToken, ErrorCode, Exchange, ExchangeError, HeldWatch,
    HttpRequest, HttpResponse, Intervals, ManualClock, Notice, NoticeHost, NoticeKind, NotifyKey,
    RelayAgent, RelayError, RelayUrl, Role, Sequencer, Watcher, WatcherEvent, seal_notice,
};
use support::{FakeRelay, FakeState, ORIGIN, Shared, kid};

const T0: u64 = 1_800_000_000_000;
const HANDLE: [u8; 16] = [0x5a; 16];
const HOST_ID: &str = "3f9c0a1e5b7d2c48";
const TOKEN: &str = "enrol-token 2026";

fn url() -> RelayUrl {
    RelayUrl::parse(ORIGIN).unwrap()
}

fn notice(kind: NoticeKind) -> Notice {
    Notice {
        kind,
        host: NoticeHost {
            id: HOST_ID.into(),
            label: "prod1".into(),
            tags: vec!["prod".into()],
        },
        prepared_at: T0,
    }
}

struct World {
    relay: Arc<FakeRelay>,
    ex: Shared,
    clock: Arc<ManualClock>,
    seqs: Arc<Sequencer>,
    host: Arc<Identity>,
    desk: Arc<Identity>,
    key: NotifyKey,
}

impl World {
    fn new() -> Self {
        let relay = FakeRelay::new(T0);
        relay.add_token(TOKEN);
        Self {
            ex: Shared(relay.clone()),
            relay,
            clock: Arc::new(ManualClock::new(T0)),
            seqs: Arc::new(Sequencer::in_memory()),
            host: Arc::new(Identity::generate().unwrap()),
            desk: Arc::new(Identity::generate().unwrap()),
            key: NotifyKey::from_bytes([0x33; 32]),
        }
    }

    /// Moves the relay's clock and the client's together.
    fn advance(&self, ms: u64) {
        self.clock.advance(ms);
        self.relay.clock.advance(ms);
    }

    fn agent(&self, iv: Intervals) -> RelayAgent {
        RelayAgent::new(
            url(),
            self.host.clone(),
            self.seqs.clone(),
            self.clock.clone(),
            iv,
            false,
        )
        .unwrap()
    }

    fn enrolled_agent(&self, iv: Intervals) -> RelayAgent {
        let mut a = self.agent(iv);
        let ans = a
            .enroll(&self.ex, &EnrollToken::parse(TOKEN).unwrap())
            .unwrap();
        assert_eq!(ans.daemon, self.host.key_id().0);
        assert_eq!(a.clock_skew_ms(&ans), 0);
        a
    }

    fn watch(&self, a: &mut RelayAgent) {
        let u = seal_notice(&self.key, &HANDLE, &notice(NoticeKind::Unreachable)).unwrap();
        let r = seal_notice(&self.key, &HANDLE, &notice(NoticeKind::Recovered)).unwrap();
        a.put_watch(&self.ex, &HANDLE, &self.desk.public(), &u, &r)
            .unwrap();
    }

    fn watcher(&self) -> Watcher {
        let mut w = Watcher::new(
            url(),
            self.desk.clone(),
            self.seqs.clone(),
            self.clock.clone(),
        );
        w.set_wait(0);
        w.hold(HeldWatch {
            handle: HANDLE,
            key: self.key.clone(),
            host_id: HOST_ID.into(),
            host_label: "prod1".into(),
            deadline_s: 180,
        });
        w
    }
}

#[test]
fn enrol_heartbeats_unreachable_and_recovered_end_to_end() {
    let w = World::new();
    let mut agent = w.enrolled_agent(Intervals::default());
    w.watch(&mut agent);
    let mut watcher = w.watcher();

    // Heartbeats on time keep the host alive.
    assert_eq!(agent.tick(&w.ex), None, "not due right after enrolment");
    for _ in 0..5 {
        w.advance(60_000);
        assert_eq!(agent.tick(&w.ex), Some(Ok(())));
        w.relay.tick();
    }
    assert!(matches!(agent.last(), BeatResult::Ok { .. }));
    assert_eq!(w.relay.daemon_state(&kid(&w.host)), Some(FakeState::Alive));
    assert!(watcher.step(&w.ex).is_empty());

    // The host goes silent past its deadline.
    w.advance(181_000);
    w.relay.tick();
    w.advance(5_000);
    let ev = watcher.step(&w.ex);
    let [
        WatcherEvent::Unreachable {
            handle,
            host,
            fired_at,
            deadline_s,
        },
    ] = ev.as_slice()
    else {
        panic!("{ev:?}");
    };
    assert_eq!(
        (*handle, host.label.as_str(), *deadline_s),
        (HANDLE, "prod1", 180)
    );
    let down_at = *fired_at;
    assert!(watcher.watches()[0].unreachable);

    // The next step acknowledges it: the relay's inbox empties.
    w.advance(1_000);
    assert!(watcher.step(&w.ex).is_empty());
    assert_eq!(w.relay.inbox_len(&kid(&w.desk)), 0);

    // Heartbeats resume: the relay fires `recovered`.
    w.advance(30_000);
    assert_eq!(agent.tick(&w.ex), Some(Ok(())));
    w.advance(5_000);
    let ev = watcher.step(&w.ex);
    let [WatcherEvent::Recovered { down_ms, .. }] = ev.as_slice() else {
        panic!("{ev:?}");
    };
    assert_eq!(*down_ms, Some(w.relay.clock.wall_ms() - 5_000 - down_at));
    assert!(!watcher.watches()[0].unreachable);

    // Status, then unwatch.
    let st = agent.status(&w.ex).unwrap();
    assert_eq!((st.state, st.watches), (DaemonState::Alive, 1));
    agent.delete_watch(&w.ex, &HANDLE).unwrap();
    agent.delete_watch(&w.ex, &HANDLE).unwrap();
    assert_eq!(agent.status(&w.ex).unwrap().watches, 0);
}

#[test]
fn bye_pauses_without_notices_and_a_heartbeat_resumes() {
    let w = World::new();
    let mut agent = w.enrolled_agent(Intervals::default());
    w.watch(&mut agent);
    let mut watcher = w.watcher();
    agent.bye(&w.ex).unwrap();
    assert_eq!(agent.next_due_ms(), None);
    w.advance(3_600_000);
    assert_eq!(agent.tick(&w.ex), None);
    w.relay.tick();
    assert_eq!(w.relay.daemon_state(&kid(&w.host)), Some(FakeState::Paused));
    assert!(watcher.step(&w.ex).is_empty());
    agent.heartbeat(&w.ex).unwrap();
    assert_eq!(w.relay.daemon_state(&kid(&w.host)), Some(FakeState::Alive));
    assert!(agent.next_due_ms().is_some());
    w.advance(5_000);
    assert!(watcher.step(&w.ex).is_empty());
}

#[test]
fn a_failed_heartbeat_is_retried_at_the_next_interval_only() {
    let w = World::new();
    let mut agent = w.enrolled_agent(Intervals::default());
    w.advance(60_000);
    w.relay.down.store(true, Ordering::SeqCst);
    let r = agent.tick(&w.ex).unwrap();
    assert!(matches!(
        r,
        Err(RelayError::Exchange(ExchangeError::Transport(_)))
    ));
    assert!(matches!(agent.last(), BeatResult::Failed { .. }));
    assert_eq!(agent.next_due_ms(), Some(120_000));
    w.advance(30_000);
    assert_eq!(agent.tick(&w.ex), None, "nothing queued, no early retry");
    w.relay.down.store(false, Ordering::SeqCst);
    w.advance(30_000);
    assert_eq!(agent.tick(&w.ex), Some(Ok(())));
    assert_eq!(agent.next_due_ms(), Some(180_000));
}

#[test]
fn seqs_grow_across_agents_and_requests_and_survive_a_restart() {
    let w = World::new();
    let mut a = w.enrolled_agent(Intervals::default());
    for _ in 0..3 {
        a.heartbeat(&w.ex).unwrap();
    }
    drop(a);
    // A new agent over the same counter store (a daemon restart).
    let mut b = RelayAgent::new(
        url(),
        w.host.clone(),
        w.seqs.clone(),
        w.clock.clone(),
        Intervals::default(),
        true,
    )
    .unwrap();
    assert_eq!(b.next_due_ms(), Some(0), "an enrolled agent beats at once");
    assert_eq!(b.tick(&w.ex), Some(Ok(())));
    let seen = w.relay.state.lock().unwrap().seen.clone();
    let seqs: Vec<u64> = seen.iter().filter_map(|s| s.2).collect();
    assert_eq!(seqs, vec![1, 2, 3, 4]);
}

#[test]
fn a_lost_counter_is_refused_as_replay_and_never_jumped() {
    let w = World::new();
    let mut a = w.enrolled_agent(Intervals::default());
    for _ in 0..3 {
        a.heartbeat(&w.ex).unwrap();
    }
    // Fresh counters (state lost): the relay refuses seqs 1 to 3.
    let mut b = RelayAgent::new(
        url(),
        w.host.clone(),
        Arc::new(Sequencer::in_memory()),
        w.clock.clone(),
        Intervals::default(),
        true,
    )
    .unwrap();
    for _ in 0..3 {
        let e = b.heartbeat(&w.ex).unwrap_err();
        assert_eq!(e.code(), Some(ErrorCode::Replay));
    }
    b.heartbeat(&w.ex).unwrap();
}

#[test]
fn the_time_header_follows_the_wall_clock_and_the_window_is_300_s() {
    let w = World::new();
    let mut a = w.enrolled_agent(Intervals::default());
    w.clock.set_wall(T0 + 299_000);
    a.heartbeat(&w.ex).unwrap();
    w.clock.set_wall(T0 - 299_000);
    a.heartbeat(&w.ex).unwrap();
    w.clock.set_wall(T0 + 301_000);
    let e = a.heartbeat(&w.ex).unwrap_err();
    assert_eq!(e.code(), Some(ErrorCode::Stale));
    assert!(e.to_string().contains("300 s"));
    // A wall-clock jump does not move the schedule (monotonic).
    assert_eq!(a.next_due_ms(), Some(60_000));
}

#[test]
fn interval_changes_ride_the_next_heartbeat_and_the_schedule_stays_safe() {
    let w = World::new();
    let mut a = w.enrolled_agent(Intervals::default());
    // Longer: until the relay accepts, the old (shorter) interval schedules.
    a.set_intervals(Intervals {
        interval_s: 600,
        deadline_s: 1800,
    })
    .unwrap();
    w.advance(60_000);
    w.relay.down.store(true, Ordering::SeqCst);
    assert!(a.tick(&w.ex).unwrap().is_err());
    assert_eq!(a.next_due_ms(), Some(120_000));
    w.relay.down.store(false, Ordering::SeqCst);
    w.advance(60_000);
    assert_eq!(a.tick(&w.ex), Some(Ok(())));
    assert_eq!(
        a.intervals(),
        Intervals {
            interval_s: 600,
            deadline_s: 1800
        }
    );
    assert_eq!(a.next_due_ms(), Some(720_000));
    let st = w.relay.state.lock().unwrap();
    assert_eq!(st.daemons[&kid(&w.host)].deadline_s, 1800);
    drop(st);
    assert!(
        a.set_intervals(Intervals {
            interval_s: 10,
            deadline_s: 19
        })
        .is_err()
    );
    assert!(
        a.set_intervals(Intervals {
            interval_s: 0,
            deadline_s: 19
        })
        .is_err()
    );
    assert!(
        a.set_intervals(Intervals {
            interval_s: 86_401,
            deadline_s: 604_800
        })
        .is_err()
    );
}

#[test]
fn not_enrolled_and_bad_tokens() {
    let w = World::new();
    let mut a = w.agent(Intervals::default());
    assert_eq!(a.heartbeat(&w.ex), Err(RelayError::NotEnrolled));
    assert_eq!(a.next_due_ms(), None);
    let e = a
        .enroll(&w.ex, &EnrollToken::parse("wrong").unwrap())
        .unwrap_err();
    assert_eq!(e.code(), Some(ErrorCode::Unauthorized));
    assert!(!a.is_enrolled());
    assert!(!format!("{a:?}").contains(TOKEN));
}

/// Answers every request with the next scripted response and records the
/// requests.
struct Script {
    answers: Mutex<Vec<HttpResponse>>,
    requests: Mutex<Vec<HttpRequest>>,
}

impl Script {
    fn new(mut answers: Vec<HttpResponse>) -> Self {
        answers.reverse();
        Self {
            answers: Mutex::new(answers),
            requests: Mutex::new(Vec::new()),
        }
    }
}

impl Exchange for Script {
    fn exchange(&self, r: HttpRequest) -> Result<HttpResponse, ExchangeError> {
        self.requests.lock().unwrap().push(r);
        self.answers
            .lock()
            .unwrap()
            .pop()
            .ok_or(ExchangeError::Timeout)
    }
}

fn resp(status: u16, body: &str) -> HttpResponse {
    HttpResponse {
        status,
        headers: vec![],
        body: body.as_bytes().to_vec(),
    }
}

/// (cursor, handle, clear kind, sealed, fired_at).
type Entry<'a> = (u64, [u8; 16], &'a str, &'a [u8], u64);

fn inbox(notices: &[Entry<'_>], next: u64) -> HttpResponse {
    let ns: Vec<serde_json::Value> = notices
        .iter()
        .map(|(c, h, k, s, f)| {
            serde_json::json!({"cursor": c, "handle": hex_encode(h), "kind": k,
                               "sealed": b64_encode(s), "fired_at": f})
        })
        .collect();
    resp(
        200,
        &serde_json::json!({"notices": ns, "next": next}).to_string(),
    )
}

#[test]
fn the_watcher_drops_what_it_cannot_trust() {
    let w = World::new();
    let u = seal_notice(&w.key, &HANDLE, &notice(NoticeKind::Unreachable)).unwrap();
    let foreign = [0x77; 16];
    let other_key = seal_notice(
        &NotifyKey::from_bytes([1; 32]),
        &HANDLE,
        &notice(NoticeKind::Unreachable),
    )
    .unwrap();
    let mut other_host = notice(NoticeKind::Unreachable);
    other_host.host.id = "0000000000000000".into();
    let other_host = seal_notice(&w.key, &HANDLE, &other_host).unwrap();
    let sealed_for_foreign =
        seal_notice(&w.key, &foreign, &notice(NoticeKind::Unreachable)).unwrap();
    let ex = Script::new(vec![inbox(
        &[
            (1, foreign, "unreachable", &sealed_for_foreign, 10), // not held
            (2, HANDLE, "unreachable", &other_key, 11),           // does not open
            (3, HANDLE, "recovered", &u, 12),                     // sealed kind differs
            (4, HANDLE, "unreachable", &sealed_for_foreign, 13),  // sealed for another handle
            (5, HANDLE, "unreachable", &other_host, 14),          // another host id
            (6, HANDLE, "unreachable", &u, 15),                   // genuine
            (7, HANDLE, "unreachable", &u, 15),                   // same fired_at: deduplicated
        ],
        7,
    )]);
    let mut watcher = w.watcher();
    let ev = watcher.poll_inbox(&ex).unwrap();
    assert_eq!(ev.len(), 1, "{ev:?}");
    assert!(matches!(
        ev[0],
        WatcherEvent::Unreachable { fired_at: 15, .. }
    ));
    assert_eq!(watcher.cursor(), 7);
    // The request was a signed long poll from cursor 0.
    let r = &ex.requests.lock().unwrap()[0];
    assert_eq!(
        (r.method.as_str(), r.target()),
        ("GET", "/v1/inbox?after=0&wait=0")
    );
}

#[test]
fn malformed_inbox_pages_are_refused_whole() {
    let w = World::new();
    let u = seal_notice(&w.key, &HANDLE, &notice(NoticeKind::Unreachable)).unwrap();
    let ok_notice = format!(
        r#"{{"cursor":1,"handle":"{}","kind":"unreachable","sealed":"{}","fired_at":5}}"#,
        hex_encode(&HANDLE),
        b64_encode(&u)
    );
    let deep = format!("{}{}", "[".repeat(10_000), "]".repeat(10_000));
    let many: Vec<String> = (1..=101)
        .map(|c| ok_notice.replacen(r#""cursor":1"#, &format!(r#""cursor":{c}"#), 1))
        .collect();
    let bad_bodies = vec![
        format!(r#"{{"notices":[{ok_notice}],"next":2}}"#), // next mismatch
        format!(r#"{{"notices":[{ok_notice}],"next":1,"extra":0}}"#), // unknown field
        format!(r#"{{"notices":[{ok_notice},{ok_notice}],"next":1}}"#), // cursor not increasing
        format!(r#"{{"notices":[{}],"next":101}}"#, many.join(",")), // over 100
        format!(
            r#"{{"notices":[{}],"next":1}}"#,
            ok_notice.replace(&hex_encode(&HANDLE), &hex_encode(&HANDLE).to_uppercase())
        ),
        format!(
            r#"{{"notices":[{}],"next":1}}"#,
            ok_notice.replace(&b64_encode(&u), &format!("{}=", b64_encode(&u)))
        ),
        format!(
            r#"{{"notices":[{}],"next":1}}"#,
            ok_notice.replace("unreachable", "gone")
        ),
        format!(
            r#"{{"notices":[{}],"next":1}}"#,
            ok_notice.replace(r#""fired_at":5"#, r#""fired_at":-5"#)
        ),
        format!(
            r#"{{"notices":[{}],"next":1}}"#,
            ok_notice.replace(r#""fired_at":5"#, r#""fired_at":5.0"#)
        ),
        format!(
            r#"{{"notices":[{}],"next":1}}"#,
            ok_notice.replace(&b64_encode(&u), "AQ")
        ),
        r#"{"notices":null,"next":0}"#.into(),
        format!(
            r#"{{"notices":[],"next":0,"pad":"{}"}}"#,
            "x".repeat(300_000)
        ),
        deep,
        "not json".into(),
    ];
    for body in &bad_bodies {
        let mut watcher = w.watcher();
        let ex = Script::new(vec![resp(200, body)]);
        let e = watcher.poll_inbox(&ex).unwrap_err();
        assert!(
            matches!(e, RelayError::Malformed(_)),
            "{e:?} for {}",
            &body[..body.len().min(80)]
        );
        assert_eq!(watcher.cursor(), 0);
        assert!(!e.to_string().contains("xxxx"));
    }
    // A cursor at or below `after` is refused too.
    let mut watcher = w.watcher();
    let ex = Script::new(vec![
        inbox(&[(3, HANDLE, "unreachable", &u, 1)], 3),
        resp(204, ""),
        inbox(&[(3, HANDLE, "unreachable", &u, 2)], 3),
    ]);
    assert_eq!(watcher.poll_inbox(&ex).unwrap().len(), 1);
    watcher.ack(&ex).unwrap();
    assert!(matches!(
        watcher.poll_inbox(&ex),
        Err(RelayError::Malformed(_))
    ));
}

#[test]
fn error_answers_and_redirects_never_echo_relay_text() {
    let w = World::new();
    for (status, body, code) in [
        (409, r#"{"error":"replay"}"#, Some(ErrorCode::Replay)),
        (500, r#"{"error":"internal"}"#, Some(ErrorCode::Internal)),
        (
            400,
            r#"{"error":"<script>evil</script>"}"#,
            Some(ErrorCode::Unknown),
        ),
        (502, "<html>evil gateway</html>", Some(ErrorCode::Unknown)),
        (302, "evil", None),
        (200, "", None),
    ] {
        let mut watcher = w.watcher();
        let ex = Script::new(vec![resp(status, body)]);
        let e = watcher.poll_inbox(&ex).unwrap_err();
        assert_eq!(e.code(), code, "{status}");
        assert!(!e.to_string().contains("evil"), "{e}");
    }
    let mut a = w.agent(Intervals::default());
    let ex = Script::new(vec![resp(
        201,
        r#"{"daemon":"00000000000000000000000000000000","min_interval_s":10,"relay_time":1}"#,
    )]);
    assert!(matches!(
        a.enroll(&ex, &EnrollToken::parse(TOKEN).unwrap()),
        Err(RelayError::Malformed(_))
    ));
    assert!(!a.is_enrolled(), "another key id is not an enrolment");
    let mut a = w.enrolled_agent(Intervals::default());
    let ex = Script::new(vec![
        resp(200, "{}"),
        resp(
            200,
            r#"{"state":"zombie","last_seen":0,"interval_s":60,"deadline_s":180,"watches":0}"#,
        ),
    ]);
    assert!(matches!(a.heartbeat(&ex), Err(RelayError::Malformed(_))));
    assert!(matches!(a.status(&ex), Err(RelayError::Malformed(_))));
}

#[test]
fn a_relay_that_answers_at_once_cannot_make_the_watcher_spin() {
    let w = World::new();
    let mut watcher = w.watcher();
    let ex = Script::new((0..3).map(|_| inbox(&[], 0)).collect());
    for _ in 0..3 {
        let due = watcher.next_due_ms();
        assert!(w.clock.mono_ms() >= due);
        assert!(watcher.step(&ex).is_empty());
        assert_eq!(watcher.next_due_ms(), w.clock.mono_ms() + 5_000);
        w.clock.advance(5_000);
    }
}

#[test]
fn the_relay_is_reported_down_after_10_minutes_once_then_restored() {
    let w = World::new();
    let mut agent = w.enrolled_agent(Intervals::default());
    w.watch(&mut agent);
    let mut watcher = w.watcher();
    assert!(watcher.step(&w.ex).is_empty());
    assert!(watcher.last_ok_ms().is_some());
    w.relay.down.store(true, Ordering::SeqCst);
    let mut reported = 0;
    let mut steps = 0;
    while w.clock.mono_ms() < 30 * 60_000 {
        w.clock.advance(
            watcher
                .next_due_ms()
                .saturating_sub(w.clock.mono_ms())
                .max(1),
        );
        for e in watcher.step(&w.ex) {
            assert!(matches!(
                e,
                WatcherEvent::RelayDown {
                    last_ok_ms: Some(_),
                    ..
                }
            ));
            reported += 1;
            assert!(w.clock.mono_ms() >= 10 * 60_000);
        }
        steps += 1;
    }
    assert_eq!(reported, 1);
    assert!(watcher.relay_down());
    assert!(steps < 60, "backoff keeps retries sparse: {steps}");
    w.relay.down.store(false, Ordering::SeqCst);
    w.clock.advance(60_000);
    w.relay.clock.set_wall(w.clock.wall_ms());
    let ev = watcher.step(&w.ex);
    assert!(
        matches!(ev.as_slice(), [WatcherEvent::RelayRestored { .. }]),
        "{ev:?}"
    );
    assert!(!watcher.relay_down());
}

/// An exchange that, while serving a request, tries to start another of
/// the same key, role and relay.
struct Reentrant {
    seqs: Arc<Sequencer>,
    key: crabitty_crypto::KeyId,
    nested: Mutex<Option<RelayError>>,
}

impl Exchange for Reentrant {
    fn exchange(&self, _: HttpRequest) -> Result<HttpResponse, ExchangeError> {
        let same = self.seqs.begin(self.key, Role::Device, ORIGIN).err();
        assert!(
            self.seqs.begin(self.key, Role::Daemon, ORIGIN).is_ok(),
            "other role allowed"
        );
        *self.nested.lock().unwrap() = same;
        Ok(resp(200, r#"{"notices":[],"next":0}"#))
    }
}

#[test]
fn a_second_request_of_one_key_and_role_is_refused_while_one_is_in_flight() {
    let w = World::new();
    let ex = Reentrant {
        seqs: w.seqs.clone(),
        key: w.desk.key_id(),
        nested: Mutex::new(None),
    };
    let mut watcher = w.watcher();
    watcher.poll_inbox(&ex).unwrap();
    assert_eq!(*ex.nested.lock().unwrap(), Some(RelayError::Busy));
    // Released after the answer.
    assert!(w.seqs.begin(w.desk.key_id(), Role::Device, ORIGIN).is_ok());
}

#[test]
fn concurrent_agent_and_watchers_never_overlap_requests_of_one_key_and_role() {
    let w = World::new();
    // One identity is both the daemon key and the device key (a desktop
    // daemon that is enrolled and watches itself).
    let mut agent = RelayAgent::new(
        url(),
        w.desk.clone(),
        w.seqs.clone(),
        w.clock.clone(),
        Intervals {
            interval_s: 1,
            deadline_s: 2,
        },
        false,
    )
    .unwrap();
    agent
        .enroll(&w.ex, &EnrollToken::parse(TOKEN).unwrap())
        .unwrap();
    let u = seal_notice(&w.key, &HANDLE, &notice(NoticeKind::Unreachable)).unwrap();
    let r = seal_notice(&w.key, &HANDLE, &notice(NoticeKind::Recovered)).unwrap();
    agent
        .put_watch(&w.ex, &HANDLE, &w.desk.public(), &u, &r)
        .unwrap();
    *w.relay.delay.lock().unwrap() = Duration::from_millis(2);
    let busy = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    std::thread::scope(|s| {
        s.spawn(|| {
            for _ in 0..40 {
                agent.heartbeat(&w.ex).unwrap();
            }
        });
        for _ in 0..2 {
            let busy = busy.clone();
            let mut watcher = w.watcher();
            let (ex, clock) = (&w.ex, w.clock.clone());
            s.spawn(move || {
                for _ in 0..40 {
                    match watcher.poll_inbox(ex) {
                        Err(RelayError::Busy) => {
                            busy.fetch_add(1, Ordering::SeqCst);
                        }
                        Err(e) => panic!("{e:?}"),
                        Ok(_) => {}
                    }
                    let _ = watcher.ack(ex);
                    clock.advance(1);
                }
            });
        }
    });
    assert_eq!(w.relay.violations.load(Ordering::SeqCst), 0);
    // No request was refused as a replay: every heartbeat succeeded (the
    // agent thread unwraps) and every poll that was sent did (the watcher
    // threads panic on any error other than `Busy`).
    let seen = w.relay.state.lock().unwrap().seen.len();
    assert!(seen >= 40, "{seen}");
    eprintln!("busy refusals: {}", busy.load(Ordering::SeqCst));
}

#[test]
fn secrets_stay_out_of_debug_output() {
    let w = World::new();
    let mut watcher = w.watcher();
    watcher.hold(HeldWatch {
        handle: [1; 16],
        key: NotifyKey::from_bytes([0xee; 32]),
        host_id: HOST_ID.into(),
        host_label: "x".into(),
        deadline_s: 1,
    });
    let held = HeldWatch {
        handle: [1; 16],
        key: NotifyKey::from_bytes([0xee; 32]),
        host_id: HOST_ID.into(),
        host_label: "x".into(),
        deadline_s: 1,
    };
    for text in [
        format!("{watcher:?}"),
        format!("{held:?}"),
        format!("{:?}", w.agent(Intervals::default())),
    ] {
        // 0xee = 238: a key printed as bytes would show "238, 238"; a
        // random device id may contain "238" on its own.
        assert!(!text.contains("238, 238"), "{text}");
        assert!(!text.to_lowercase().contains("eeee"), "{text}");
    }
}

/// 10.4: `put_watch_with(.., true)` asks the relay to push the watch's
/// notices (`"push": true`); `put_watch` sends the Phase 5 body without the
/// member, and replacing a push watch with it turns push off.
#[test]
fn a_watch_carries_its_push_flag_only_when_set() {
    let w = World::new();
    let mut a = w.enrolled_agent(Intervals::default());
    let u = seal_notice(&w.key, &HANDLE, &notice(NoticeKind::Unreachable)).unwrap();
    let r = seal_notice(&w.key, &HANDLE, &notice(NoticeKind::Recovered)).unwrap();
    let pushes = |w: &World| w.relay.state.lock().unwrap().watches[&hex_encode(&HANDLE)].push;
    a.put_watch_with(&w.ex, &HANDLE, &w.desk.public(), &u, &r, true)
        .unwrap();
    assert!(pushes(&w));
    a.put_watch(&w.ex, &HANDLE, &w.desk.public(), &u, &r)
        .unwrap();
    assert!(!pushes(&w));
}

#[test]
fn put_watch_refuses_bad_sealed_notices_before_sending() {
    let w = World::new();
    let mut a = w.enrolled_agent(Intervals::default());
    let ok = seal_notice(&w.key, &HANDLE, &notice(NoticeKind::Recovered)).unwrap();
    assert!(matches!(
        a.put_watch(&w.ex, &HANDLE, &w.desk.public(), &[2; 40], &ok),
        Err(RelayError::Invalid(_))
    ));
    assert!(matches!(
        a.put_watch(&w.ex, &HANDLE, &w.desk.public(), &ok, &vec![1; 2000]),
        Err(RelayError::Invalid(_))
    ));
}

/// The fuzz seed's inbox page carries notices sealed by an independent
/// ChaCha20-Poly1305 implementation (Python's `cryptography`): they open
/// here, so the seeds reach the deepest paths.
#[test]
fn the_fuzz_seed_page_opens_with_the_fuzz_key() {
    use crabitty_relay_client::fuzz::{FUZZ_HANDLE, FUZZ_HOST_ID, FUZZ_KEY};
    let seed = std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fuzz/seeds/relay_answers/inbox_page"),
    )
    .unwrap();
    let w = World::new();
    let mut watcher = Watcher::new(url(), w.desk.clone(), w.seqs.clone(), w.clock.clone());
    watcher.hold(HeldWatch {
        handle: FUZZ_HANDLE,
        key: NotifyKey::from_bytes(FUZZ_KEY),
        host_id: FUZZ_HOST_ID.into(),
        host_label: String::new(),
        deadline_s: 180,
    });
    let ex = Script::new(vec![HttpResponse {
        status: 200,
        headers: vec![],
        body: seed[1..].to_vec(),
    }]);
    let ev = watcher.poll_inbox(&ex).unwrap();
    assert!(
        matches!(
            ev.as_slice(),
            [
                WatcherEvent::Unreachable { fired_at: 10, .. },
                WatcherEvent::Recovered {
                    fired_at: 20,
                    down_ms: Some(10),
                    ..
                }
            ]
        ),
        "{ev:?}"
    );
}
