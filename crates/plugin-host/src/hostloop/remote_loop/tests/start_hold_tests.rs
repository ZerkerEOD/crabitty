//! The command log held for a plugin that is starting
//! (`HostLoop::begin_hold`): the commands a pane runs between the moment the host decides to start a
//! plugin that holds `terminal.commands` and the moment it runs reach it
//! whole and in order; past the hold's bounds, or when it fails to start,
//! it is told of them as one loss of the reason `plugin-inactive`, never as
//! a full queue.
//!
//! The plugin's start is held back by the test: its slot stays starting
//! until the test reports it activated or failed.

use crabitty_core::events::{CommandFacts, CommandOutcome, CommandRecord, MAX_HELD_EVENTS};
use crabitty_core::plugins::CaptureEvent;

use super::*;
use crate::activation::Failure;
use crate::hostloop::HOLD_MAX;
use crate::worker::WorkerEvent;

const ID: &str = "dev.example.audit";
const OTHER: &str = "dev.example.other";

/// A daemon's host with plugin [`ID`] (and [`OTHER`]), both holding
/// `terminal.commands`; nothing runs yet.
fn daemon() -> (HostLoop, Receiver<HostMsg>) {
    let (mut h, rx) = host(HostMode::Headless, Arc::default());
    for id in [ID, OTHER] {
        h.add_entry(entry(manifest(
            id,
            "\"daemon\"",
            &["terminal.commands"],
            "",
        )));
    }
    h.check_availability();
    (h, rx)
}

/// The host starts plugin `id`: its instance exists, its `activate` has
/// not returned.
fn start(h: &mut HostLoop, id: &str) -> Arc<PluginShared> {
    let sh = instance(h, id);
    let i = h.slot_idx(id).unwrap();
    h.slots[i].state = SlotState::Activating;
    h.begin_hold(i);
    sh
}

/// Its `activate` subscribed to commands with the loss reasons, then
/// returned.
fn ready(h: &mut HostLoop, id: &str, sh: &PluginShared) {
    subscribe_commands(sh);
    lock(&sh.ext.t2).kinds |= rr::Kinds2::DETAILED_LOSS;
    h.update_subscriptions();
    h.worker_event(id, sh.generation, WorkerEvent::Activated { us: 0 });
}

fn facts(capture: u64) -> CommandFacts {
    CommandFacts {
        capture,
        cmd: capture,
        ..CommandFacts::default()
    }
}

fn begin(capture: u64, line: &str) -> CaptureEvent {
    CaptureEvent::Begin(Box::new(CommandStart {
        window: WindowId(1),
        tab: TabId(2),
        pane: PaneId(7),
        command_line: Some(line.into()),
        cwd: None,
        started_at: std::time::SystemTime::UNIX_EPOCH,
        facts: facts(capture),
    }))
}

fn record(capture: u64, line: &str) -> CommandRecord {
    let now = Instant::now();
    CommandRecord {
        window: WindowId(1),
        tab: TabId(2),
        pane: PaneId(7),
        input_started: None,
        output_started: Some(now),
        finished: now,
        duration: Some(Duration::ZERO),
        finished_at: std::time::SystemTime::UNIX_EPOCH,
        exit_code: Some(0),
        cwd: None,
        command: Some(line.into()),
        facts: facts(capture),
        outcome: CommandOutcome::default(),
    }
}

/// The end of a command as a daemon pane reports it: its 1.0 record and
/// its capture `end`.
fn end(h: &HostLoop, capture: u64, line: &str) {
    h.commands.push(record(capture, line));
    h.commands
        .push_capture(CaptureEvent::End(Box::new(record(capture, line))));
}

/// A whole command, as the daemon's pane runs it.
fn run(h: &HostLoop, capture: u64, line: &str) {
    h.commands.push_capture(begin(capture, line));
    end(h, capture, line);
}

/// Every capture event queued for the instance, oldest first.
fn given(sh: &PluginShared) -> Vec<rc::CaptureEvent> {
    let mut out = Vec::new();
    while let Some(b) = lock(&sh.ext.capture).take_batch() {
        assert_eq!(b.lost, 0, "the instance's queue dropped nothing");
        if b.events.is_empty() {
            break;
        }
        out.extend(b.events);
    }
    out
}

fn labels(events: &[rc::CaptureEvent]) -> Vec<String> {
    events
        .iter()
        .map(|e| match e {
            rc::CaptureEvent::Begin(b) => format!("begin {}", b.capture),
            rc::CaptureEvent::End(z) => format!("end {}", z.capture),
            other => format!("{other:?}"),
        })
        .collect()
}

/// The 1.0 `command-finished` lines queued for the instance (no 1.0 loss).
fn finished(sh: &PluginShared) -> Vec<String> {
    let mut out = Vec::new();
    while let Some(b) = lock(&sh.events).take_batch() {
        assert_eq!(b.lost, 0, "no 1.0 loss");
        if b.events.is_empty() {
            break;
        }
        for e in b.events {
            if let ev::Event::CommandFinished(c) = e {
                out.push(c.command_line.unwrap_or_default());
            }
        }
    }
    out
}

/// The losses told to the instance: (kinds, count, reason).
fn losses(sh: &PluginShared) -> Vec<(u8, u64, rr::LossReason)> {
    let mut out = Vec::new();
    while let Some(b) = lock(&sh.ext.t2_events).take_batch() {
        assert_eq!(b.lost, 0);
        if b.events.is_empty() {
            break;
        }
        for e in b.events {
            if let rr::TerminalEvent::Lost(l) = e {
                out.push((l.kinds.0, l.count, l.reason));
            }
        }
    }
    out
}

#[test]
fn commands_run_while_the_plugin_starts_reach_it_whole_and_in_order() {
    // Broken, this shows what the owner saw in the daemon's audit log: the
    // `begin` and `end` of "echo second" missing and a gap of one command
    // that says the plugin did not keep up, or a command that began before
    // the plugin ran and ended after it given as an end without a begin.
    let (mut h, _rx) = daemon();
    let sh = start(&mut h, ID);
    assert!(h.commands.is_attached(), "kept from the decision to start");
    assert!(h.commands.is_held());
    // `run "echo first"` was refused before the prompt: nothing.
    // "echo second" runs and ends while the plugin starts; "sleep 1"
    // begins.
    run(&h, 2, "echo second");
    h.commands.push_capture(begin(3, "sleep 1"));
    h.poll_commands();
    assert!(given(&sh).is_empty(), "held, not handed to nobody");
    assert!(finished(&sh).is_empty());
    ready(&mut h, ID, &sh);
    assert!(!h.commands.is_held(), "the hold ends when it runs");
    end(&h, 3, "sleep 1");
    h.poll_commands();
    // A few seconds later.
    run(&h, 4, "echo third");
    h.poll_commands();
    assert_eq!(
        labels(&given(&sh)),
        ["begin 2", "end 2", "begin 3", "end 3", "begin 4", "end 4"]
    );
    assert_eq!(finished(&sh), ["echo second", "sleep 1", "echo third"]);
    assert!(losses(&sh).is_empty(), "no gap");
}

#[test]
fn past_the_bound_one_loss_says_the_plugin_was_not_running_and_later_events_arrive() {
    // Broken, this shows the commands over the held bound dropped without
    // a word, told as a full queue, counted per event instead of per
    // command, or the events after them lost too.
    let (mut h, _rx) = daemon();
    let sh = start(&mut h, ID);
    // A `begin` and an `end` each: these fill the held capture events.
    let fill = MAX_HELD_EVENTS as u64 / 2;
    for c in 1..=fill + 3 {
        run(&h, c, "true");
    }
    ready(&mut h, ID, &sh);
    h.poll_commands();
    let got = given(&sh);
    assert_eq!(got.len(), MAX_HELD_EVENTS);
    assert_eq!(labels(&got[..2]), ["begin 1", "end 1"]);
    assert_eq!(
        labels(&got[got.len() - 2..]),
        [format!("begin {fill}"), format!("end {fill}")]
    );
    assert_eq!(
        losses(&sh),
        [(bit(Kinds::COMMANDS), 3, rr::LossReason::PluginInactive)],
        "one loss of three commands"
    );
    // The 1.0 records are within their own bound: all of them.
    assert_eq!(finished(&sh).len(), fill as usize + 3);
    run(&h, 9000, "echo later");
    h.poll_commands();
    assert_eq!(labels(&given(&sh)), ["begin 9000", "end 9000"]);
    assert!(losses(&sh).is_empty());
}

#[test]
fn a_plugin_that_fails_to_start_is_told_at_its_next_start() {
    // Broken, this shows the commands held for a plugin that failed to
    // start gone without a gap, or told as a full queue.
    let (mut h, _rx) = daemon();
    let first = start(&mut h, ID);
    run(&h, 1, "echo held");
    h.worker_event(
        ID,
        first.generation,
        WorkerEvent::Failed(Failure::ActivateFailed("could not open".into())),
    );
    assert!(!h.commands.is_attached(), "nobody listens: the log counts");
    let i = h.slot_idx(ID).unwrap();
    h.slots[i].generation += 1;
    let sh = start(&mut h, ID);
    run(&h, 2, "echo next");
    ready(&mut h, ID, &sh);
    h.poll_commands();
    h.poll_commands();
    assert_eq!(labels(&given(&sh)), ["begin 2", "end 2"]);
    assert_eq!(
        losses(&sh),
        [(bit(Kinds::COMMANDS), 1, rr::LossReason::PluginInactive)]
    );
    assert_eq!(finished(&sh), ["echo next"]);
}

#[test]
fn a_plugin_that_fails_while_another_listens_is_told_at_its_next_start() {
    // Broken, this shows the plugin that listens already never given the
    // commands held for the one that failed, or the failed one never told.
    let (mut h, _rx) = daemon();
    let other = instance(&mut h, OTHER);
    subscribe_commands(&other);
    h.update_subscriptions();
    let first = start(&mut h, ID);
    run(&h, 1, "echo held");
    h.poll_commands();
    assert!(given(&other).is_empty(), "held while the plugin starts");
    h.worker_event(
        ID,
        first.generation,
        WorkerEvent::Failed(Failure::ActivateFailed("could not open".into())),
    );
    h.poll_commands();
    assert_eq!(labels(&given(&other)), ["begin 1", "end 1"]);
    let i = h.slot_idx(ID).unwrap();
    h.slots[i].generation += 1;
    let sh = start(&mut h, ID);
    ready(&mut h, ID, &sh);
    assert_eq!(
        losses(&sh),
        [(bit(Kinds::COMMANDS), 1, rr::LossReason::PluginInactive)]
    );
    assert!(losses(&other).is_empty());
}

#[test]
fn a_start_past_the_hold_is_told_as_events_from_before_it_ran() {
    // Broken, this shows the log held for ever for a plugin that does not
    // start (the others never given anything), or the commands drained
    // after the hold ran out lost without a word.
    let (mut h, _rx) = daemon();
    let sh = start(&mut h, ID);
    let i = h.slot_idx(ID).unwrap();
    h.slots[i].hold_since = Some(
        Instant::now()
            .checked_sub(HOLD_MAX + Duration::from_secs(1))
            .expect("the clock runs long enough"),
    );
    run(&h, 1, "echo early");
    h.poll_commands();
    assert!(!h.commands.is_held(), "the hold ran out");
    ready(&mut h, ID, &sh);
    run(&h, 2, "echo after");
    h.poll_commands();
    assert_eq!(labels(&given(&sh)), ["begin 2", "end 2"]);
    assert_eq!(
        losses(&sh),
        [(bit(Kinds::COMMANDS), 1, rr::LossReason::PluginInactive)]
    );
}

/// The log as the daemon or the window hands it to a host that starts
/// (`CommandLog::hold_for_start`), taken over as `HostLoop::new` does.
fn held_by_the_caller(h: &mut HostLoop) {
    h.commands
        .hold_for_start(Instant::now() + Duration::from_secs(3600));
    h.commands_attached = h.commands.claim();
    assert!(h.commands_attached);
}

#[test]
fn a_command_before_the_host_thread_starts_its_plugin_reaches_it() {
    // Broken, this shows what a release daemon did: a session's first
    // command, run before the host's thread had read its plugins and
    // started the one that listens, counted as missed (a gap of one
    // command) instead of given to it whole.
    let (mut h, _rx) = daemon();
    held_by_the_caller(&mut h);
    run(&h, 2, "echo second");
    // The host's first turn starts the plugin, then ends the caller's
    // hold (`HostLoop::start`).
    let sh = start(&mut h, ID);
    h.update_subscriptions();
    assert!(h.commands.is_held(), "still held for the starting plugin");
    h.poll_commands();
    assert!(given(&sh).is_empty());
    ready(&mut h, ID, &sh);
    h.poll_commands();
    assert_eq!(labels(&given(&sh)), ["begin 2", "end 2"]);
    assert_eq!(finished(&sh), ["echo second"]);
    assert!(losses(&sh).is_empty(), "no gap");
}

#[test]
fn a_host_without_a_plugin_that_listens_lets_the_log_go_after_its_first_turn() {
    // Broken, this shows a host with no plugin that listens to commands
    // keeping the log attached and held (memory, and a false listener for
    // the looks for elevated rights).
    let (mut h, _rx) = daemon();
    held_by_the_caller(&mut h);
    run(&h, 1, "echo one");
    h.update_subscriptions();
    assert!(!h.commands_attached);
    assert!(!h.commands.is_attached() && !h.commands.is_held());
    // Counted as before: a plugin that starts later is told of it.
    let sh = start(&mut h, ID);
    ready(&mut h, ID, &sh);
    h.poll_commands();
    assert_eq!(
        losses(&sh),
        [(bit(Kinds::COMMANDS), 1, rr::LossReason::PluginInactive)]
    );
}
