//! Exit test 4 of spec 23.5, `exit_events_route`: the real daemon with its
//! own services (event bus, rules, outbox, `test` channels writing JSON
//! lines under the private state directory) and real clients. A rule set
//! covering the event types and the conditions of 13.1; a scenario raises
//! each daemon-side type once; the `test` channels receive exactly the
//! expected deliveries; a cooldown suppresses a repeat; the client raises
//! `transport.lost`/`restored`; a restart mid-delivery resumes from the
//! outbox without a duplicate (failure before delivery) and with at most
//! one (failure after delivery, before settlement).
//!
//! `plugin:<id>/x` from a test plugin is covered by the hook end-to-end
//! test with the test plugin fixture (see the integration report); host
//! events (`host.*`) need the relay (wave 3).

mod support;

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crabitty_session_proto::ids::PaneId;
use crabitty_session_proto::intent::{Axis, Intent, IntentOutcome, Launch};
use crabitty_session_proto::msg::{ClientKind, ControlMsg, SessionTarget};
use crabitty_sessiond::testing::{TestDaemon, TestOptions, private_root};
use support::Client;

const RULES: &str = r#"
[notify]
default_rules = false
long_command = "1s"
[[notify.channel]]
name = "all"
kind = "test"
rate_limit = "10000/s"
burst = 1000
[[notify.channel]]
name = "cool"
kind = "test"
[[notify.channel]]
name = "cond"
kind = "test"
[[notify.rule]]
name = "all"
events = ["*"]
channels = ["all"]
[[notify.rule]]
name = "cool"
events = ["osc.notify"]
cooldown = "1h"
channels = ["cool"]
[[notify.rule]]
name = "cond"
events = ["pane.*", "command.*"]
when.all = [{ exit_code_ne = 0 }, { client_attached = true }, { session_name = "ev*" }]
when.any = [{ app_running = true }, { idle_minutes_gte = 1000 }]
when.none = [{ session_name = "other*" }, { host_label = "nomatch-*" }]
channels = ["cond"]
[[notify.trigger]]
name = "deploy-done"
regex = 'Deployment (succeeded|failed)'
"#;

fn lines(state: &Path, channel: &str) -> Vec<String> {
    std::fs::read_to_string(
        state
            .join("sessiond")
            .join("test-channels")
            .join(format!("{channel}.jsonl")),
    )
    .unwrap_or_default()
    .lines()
    .map(str::to_owned)
    .collect()
}

fn of_type(l: &[String], ty: &str) -> usize {
    let needle = format!("\"type\":\"{ty}\"");
    l.iter().filter(|x| x.contains(&needle)).count()
}

/// When the test dropped its second client (ms since the Unix epoch, 0
/// before), for the failure message of [`wait_for`].
static DROPPED_SECOND_MS: AtomicU64 = AtomicU64::new(0);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// What the daemon says about its sessions now, for a failure message:
/// whether its actor still answers, and for each session the connected
/// clients and the time of the last attach or detach. A client whose
/// detach the daemon handled is no longer counted, and the time is at or
/// after its drop; one whose connection the daemon took for lost (its slot
/// waits for a resume) is not counted either, but the time stays at its
/// attach; one the daemon has not seen go is still counted.
fn daemon_probe(td: &TestDaemon) -> String {
    let c = td.connect();
    c.send(ControlMsg::ListSessions { dormant: false });
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        let left = until.saturating_duration_since(Instant::now());
        match c.recv_control(left) {
            Some(ControlMsg::SessionList { sessions }) => {
                let list: Vec<String> = sessions
                    .iter()
                    .map(|s| {
                        format!(
                            "{:?} (id {}): {} connected, last attach or detach {:?} ms",
                            s.name, s.id.0, s.clients, s.last_attached_ms
                        )
                    })
                    .collect();
                return format!(
                    "the daemon answered at {} ms: [{}]; the second client was dropped at {} ms",
                    now_ms(),
                    list.join("; "),
                    DROPPED_SECOND_MS.load(Ordering::Relaxed)
                );
            }
            Some(_) if !left.is_zero() => {}
            _ => {
                return "the daemon's actor did not answer a session list within 5 s".into();
            }
        }
    }
}

/// Waits until channel `ch` has `n` lines of type `ty`.
fn wait_for(td: &TestDaemon, ch: &str, ty: &str, n: usize) {
    let state = td.state_dir();
    let until = Instant::now() + support::T;
    loop {
        let l = lines(&state, ch);
        if of_type(&l, ty) >= n {
            return;
        }
        if Instant::now() >= until {
            // What the daemon raised and how each delivery went: tells a
            // missing event from a delivery that did not happen. What the
            // daemon holds now: tells an event never raised (a client still
            // counted, or its slot kept for a resume) from one the event
            // bus lost (the detach handled), and a stuck daemon from both.
            let log = std::fs::read_to_string(state.join("sessiond").join("events.log"))
                .unwrap_or_default();
            let probe = daemon_probe(td);
            panic!(
                "{ch}: no {n} × {ty} within {:?}; got {l:#?}\nevents.log:\n{log}\ndaemon: {probe}",
                support::T
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn every_event_type_reaches_its_channels_once() {
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        config_toml: RULES.into(),
        ..TestOptions::default()
    })
    .expect("daemon");
    let state = td.state_dir();

    // session.created
    let mut a = Client::attach(&td, ClientKind::Gui, "events", true, 100, 30, |_| {});
    wait_for(&td, "all", "session.created", 1);
    let p1 = *td.scripts().started().last().expect("a pane");
    let c1 = a.core_of(p1);
    let o = a.intent(Intent::Split {
        pane: PaneId(c1.0),
        axis: Axis::Horizontal,
        launch: Launch::default(),
    });
    assert!(matches!(o, IntentOutcome::Applied { .. }), "{o:?}");
    let p2 = *td.scripts().started().last().expect("a pane");

    // client.reattached, client.detached
    let b = Client::attach(&td, ClientKind::Tui, "events", false, 100, 30, |_| {});
    wait_for(&td, "all", "client.reattached", 1);
    DROPPED_SECOND_MS.store(now_ms(), Ordering::Relaxed);
    drop(b);
    wait_for(&td, "all", "client.detached", 1);

    // bell, osc.notify twice (the cooldown keeps the second off `cool`)
    let s = td.scripts();
    s.output(p1, b"\x07");
    wait_for(&td, "all", "bell", 1);
    s.output(p1, b"\x1b]9;first\x07");
    wait_for(&td, "all", "osc.notify", 1);
    s.output(p1, b"\x1b]9;second\x07");
    wait_for(&td, "all", "osc.notify", 2);

    // output.matched from a trigger (a completed line)
    s.output(p1, b"\x1b[32mDeployment succeeded\x1b[m\r\n");
    wait_for(&td, "all", "output.matched", 1);

    // command.finished (OSC 133 C then D after long_command)
    s.output(p2, b"\x1b]133;A\x07$ \x1b]133;B\x07");
    s.output(p2, b"\x1b]133;C\x07");
    std::thread::sleep(Duration::from_millis(1300));
    s.output(p2, b"\x1b]133;D;2\x07");
    wait_for(&td, "all", "command.finished", 1);

    // activity and silence from monitors set by the client
    let c2 = a.core_of(p2);
    let o = a.intent(Intent::SetMonitor {
        pane: PaneId(c2.0),
        activity: false,
        silence_s: 1,
    });
    assert!(matches!(o, IntentOutcome::Applied { .. }), "{o:?}");
    s.output(p2, b"tick\r\n");
    wait_for(&td, "all", "silence", 1);
    let o = a.intent(Intent::SetMonitor {
        pane: PaneId(c1.0),
        activity: true,
        silence_s: 0,
    });
    assert!(matches!(o, IntentOutcome::Applied { .. }), "{o:?}");
    // `activity` needs the pane quiet for monitor.quiet_for (10 s) first.
    std::thread::sleep(Duration::from_millis(10_500));
    s.output(p1, b"after a quiet stretch\r\n");
    wait_for(&td, "all", "activity", 1);

    // pane.exited with a non-zero code (the `cond` rule's conditions hold)
    s.exit(p2, 3);
    wait_for(&td, "all", "pane.exited", 1);

    // transport.lost / transport.restored, raised by the client
    let lost = a.transport.lost.load(Ordering::Relaxed);
    a.dialer.drop_now();
    a.wait("restored", |c| {
        c.transport.restored.load(Ordering::Relaxed) >= 1 && c.connected()
    });
    assert_eq!(a.transport.lost.load(Ordering::Relaxed), lost + 1);

    // session.exited (killed)
    {
        let (mut c, _d) = support::connect(&td, ClientKind::Ctl);
        let r = c.control(ControlMsg::KillSession {
            target: SessionTarget::Name("events".into()),
        });
        assert!(matches!(r, Ok(ControlMsg::Done)), "{r:?}");
    }
    wait_for(&td, "all", "session.exited", 1);
    std::thread::sleep(Duration::from_millis(500));

    // Exactly the expected deliveries.
    let all = lines(&state, "all");
    for (ty, n) in [
        ("session.created", 1),
        ("client.reattached", 1),
        ("bell", 1),
        ("osc.notify", 2),
        ("output.matched", 1),
        ("command.finished", 1),
        ("silence", 1),
        ("activity", 1),
        ("pane.exited", 1),
        ("session.exited", 1),
    ] {
        assert_eq!(of_type(&all, ty), n, "{ty} on `all`: {all:#?}");
    }
    let cool = lines(&state, "cool");
    assert_eq!(
        cool.len(),
        1,
        "the cooldown let a repeat through: {cool:#?}"
    );
    let cond = lines(&state, "cond");
    assert_eq!(of_type(&cond, "pane.exited"), 1, "{cond:#?}");
    assert_eq!(of_type(&cond, "command.finished"), 1, "{cond:#?}");
    assert_eq!(cond.len(), 2, "{cond:#?}");
}

const FLAKY: &str = r#"
[notify]
default_rules = false
[[notify.channel]]
name = "out"
kind = "test"
OPTIONS
[[notify.rule]]
name = "bells"
events = ["bell"]
channels = ["out"]
"#;

/// Raises one bell in a fresh session of a daemon on `root` whose `out`
/// channel has `options`, waits until the first attempt happened, and
/// stops the daemon before the outbox's first retry (5 s).
fn one_attempt_then_stop(root: &Path, options: &str, wrote: usize) {
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        root: Some(root.to_path_buf()),
        config_toml: FLAKY.replace("OPTIONS", options),
        ..TestOptions::default()
    })
    .expect("daemon");
    let a = Client::attach(&td, ClientKind::Gui, "flaky", true, 80, 24, |_| {});
    let p = *td.scripts().started().last().expect("a pane");
    td.scripts().output(p, b"\x07");
    // The attempt is in the access log as a retry; wait for it (and for
    // the line when the failure comes after writing).
    let state = td.state_dir();
    let until = Instant::now() + Duration::from_secs(4);
    while lines(&state, "out").len() < wrote && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(lines(&state, "out").len(), wrote, "before the restart");
    let dialer = std::sync::Arc::clone(&a.dialer);
    drop(a);
    let _ = td.stop();
    // The client's end of the connection goes too before the restart: its
    // link thread ends on its own (it holds the dialer until then), and the
    // dialer keeps the last transport's shutdown handle. On Windows any
    // open handle of the pipe keeps its name taken from the next daemon.
    let until = Instant::now() + Duration::from_secs(10);
    while std::sync::Arc::strong_count(&dialer) > 1 {
        assert!(Instant::now() < until, "the client's link did not end");
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(dialer);
}

/// The same root, the channel healthy again: what the outbox recovered is
/// delivered.
fn restart_and_count(root: &Path, expect: usize) {
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        root: Some(root.to_path_buf()),
        config_toml: FLAKY.replace("OPTIONS", ""),
        ..TestOptions::default()
    })
    .expect("daemon after the restart");
    let state = td.state_dir();
    let until = Instant::now() + Duration::from_secs(20);
    while lines(&state, "out").len() < expect && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    // And nothing more arrives.
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(lines(&state, "out").len(), expect, "after the restart");
    let _ = td.stop();
}

#[test]
fn a_restart_mid_delivery_resumes_from_the_outbox() {
    // Failure before delivery: nothing written, the outbox keeps it; after
    // the restart exactly one delivery.
    let root = private_root().expect("root");
    one_attempt_then_stop(&root, "options = { fail_first = 1 }", 0);
    restart_and_count(&root, 1);
    let _ = std::fs::remove_dir_all(&root);

    // Failure after delivery, before settlement: at most one duplicate.
    let root = private_root().expect("root");
    one_attempt_then_stop(&root, "options = { fail_after_write = 1 }", 1);
    restart_and_count(&root, 2);
    let _ = std::fs::remove_dir_all(&root);
}
