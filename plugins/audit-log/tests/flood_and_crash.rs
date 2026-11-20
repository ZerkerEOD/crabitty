//! An event flood with loss accounting and bounded memory, and torn-write
//! recovery with failpoints at random points (FORMAT.md sections 4 and 8).

mod common;

use common::*;
use crabitty_plugin_audit_log::clock::ManualClock;
use crabitty_plugin_audit_log::keys::KeyState;
use crabitty_plugin_audit_log::log::{AuditLog, LogConfig};
use crabitty_plugin_audit_log::record;
use crabitty_plugin_audit_log::recorder::{MAX_PANES, MAX_RECORDINGS, Recorder};
use crabitty_plugin_audit_log::settings::Settings;
use crabitty_plugin_audit_log::store::{Failpoint, MemStore, Store};
use crabitty_plugin_audit_log::verify::Options;
use crabitty_plugin_audit_log::wit::{self, Event, PaneInfo};

fn recorder(store: &MemStore, recs: &MemStore, clock: &ManualClock, cfg: LogConfig) -> Recorder {
    let (log, recovery) = AuditLog::open(
        Box::new(store.clone()),
        Box::new(clock.clone()),
        cfg,
        Some(signer()),
    )
    .unwrap();
    let mut r = Recorder::new(
        log,
        Box::new(recs.clone()),
        Box::new(clock.clone()),
        Settings::default(),
    );
    r.start("1.0.0-draft.1", &recovery, &KeyState::Loaded(signer()));
    r
}

fn cmd(i: u64, secret: bool) -> Event {
    Event::CommandFinished(wit::Command {
        pane: 1 + i % 7,
        tab: 1,
        window: 1,
        command_line: Some(if secret {
            format!("export GITHUB_TOKEN=ghp_{i:036}")
        } else {
            format!("cargo test --package p{i}")
        }),
        cwd: Some("file://web1/home/u".into()),
        exit_code: Some((i % 2) as i32),
        started: Some(T0 + i),
        finished: T0 + i + 5,
        duration_ms: Some(5),
    })
}

#[test]
fn flood_with_loss_accounting_and_bounded_state() {
    let store = MemStore::new();
    let recs = MemStore::new();
    let clock = ManualClock::new(T0 + 1000);
    let mut r = recorder(&store, &recs, &clock, LogConfig::default());
    let mut rng = Rng(42);
    let mut lost_sent = 0u64;
    let mut events = 0u64;
    for b in 0..300u64 {
        let mut batch = Vec::with_capacity(256);
        if b % 3 == 0 {
            let n = 1 + rng.next() % 5000;
            lost_sent += n;
            batch.push(Event::Lost(wit::kinds::COMMANDS, n));
        }
        while batch.len() < 256 {
            let i = events;
            events += 1;
            match i % 10 {
                // Far more panes than the table keeps.
                0 => batch.push(Event::PaneOpened(PaneInfo {
                    id: 10_000 + i,
                    profile: Some("bash".into()),
                    rows: 24,
                    cols: 80,
                    ..Default::default()
                })),
                1 => batch.push(Event::Output(1, vec!["ignored".into()])),
                // Raw output for a pane never switched on: ignored.
                2 => batch.push(Event::Recorded(3, i, vec![b'x'; 1024])),
                _ => batch.push(cmd(i, i.is_multiple_of(4))),
            }
        }
        r.on_events(&batch);
        clock.advance(16);
        assert!(r.pane_count() <= MAX_PANES);
        assert!(r.held_bytes() <= MAX_RECORDINGS * 4096);
    }
    r.end("1.0.0-draft.1", true).unwrap();
    assert_eq!(r.stats.lost, lost_sent);
    assert_eq!(r.stats.failed, 0);
    assert!(
        recs.list().unwrap().is_empty(),
        "nothing recorded without opt-in"
    );
    let s = segs(&store);
    let rep = check(&s, &Options::default());
    assert!(rep.ok() && rep.sealed, "{rep}");
    // Every reported loss is in a gap record, with its count.
    let mut gap_total = 0;
    let mut commands = 0;
    for (_, d) in &s {
        for l in lines(d) {
            let rec = record::parse_line(&l).unwrap();
            if rec.kind == "gap" && rec.str("reason") == Some("events-lost") {
                gap_total += rec.u64("count").unwrap();
                assert_eq!(rec.list("kinds"), ["commands"]);
            }
            if rec.kind == "command" {
                commands += 1;
                let c = rec.str("command").unwrap();
                assert!(!c.contains("ghp_0"), "secret written: {c}");
            }
        }
    }
    assert_eq!(gap_total, lost_sent);
    assert_eq!(commands, r.stats.commands);
    println!(
        "{events} events in 300 batches, {} commands, {lost_sent} lost in {} gap records, {} segments, {} bytes",
        r.stats.commands,
        rep.gaps["events-lost"],
        s.len(),
        s.iter().map(|(_, d)| d.len()).sum::<usize>()
    );
}

#[test]
fn torn_writes_at_random_points_recover_and_verify() {
    let mut rng = Rng(0x7012);
    let mut torn_seen = 0;
    let mut runs = 0;
    for round in 0..120 {
        let store = MemStore::new();
        let recs = MemStore::new();
        let clock = ManualClock::new(T0 + 1000);
        let cfg = LogConfig {
            segment_max: 2048 + (round % 5) * 1024,
            checkpoint_records: 1 + (round % 7),
            ..LogConfig::default()
        };
        // A first session that ends cleanly, sometimes.
        if round % 3 == 0 {
            let mut r = recorder(&store, &recs, &clock, cfg.clone());
            r.on_events(&[cmd(1, false)]);
            r.end("x", true).unwrap();
        }
        let lose = round % 2 == 0;
        store.set_failpoint(Failpoint {
            after_bytes: Some(200 + rng.next() % 20_000),
            lose_unsynced: lose,
            transient: false,
        });
        let mut r = recorder(&store, &recs, &clock, cfg.clone());
        let mut i = 0;
        while !store.dead() && i < 2000 {
            r.on_events(&[cmd(i, i % 5 == 0), cmd(i + 1, false)]);
            clock.advance(400);
            i += 2;
        }
        assert!(store.dead(), "the failpoint never fired");
        drop(r);
        store.crash();
        // The next start recovers: a torn line is cut, the gaps are
        // written, and the log verifies.
        let (log, recovery) = AuditLog::open(
            Box::new(store.clone()),
            Box::new(clock.clone()),
            cfg,
            Some(signer()),
        )
        .unwrap();
        if recovery.torn_bytes > 0 {
            torn_seen += 1;
        }
        // (Neither unclean nor fresh: the crash lost everything the second
        // session wrote before its first sync, so the durable log ends
        // with the first session's clean shutdown.)
        let mut r = Recorder::new(
            log,
            Box::new(recs.clone()),
            Box::new(clock.clone()),
            Settings::default(),
        );
        r.start("x", &recovery, &KeyState::Loaded(signer()));
        r.on_events(&[cmd(99_999, false)]);
        r.end("x", true).unwrap();
        let rep = check(&segs(&store), &Options::default());
        assert!(rep.ok() && rep.sealed, "round {round}: {rep}");
        if recovery.unclean && !recovery.fresh {
            assert!(
                rep.gaps.get("unclean-shutdown").copied().unwrap_or(0) >= 1,
                "{rep}"
            );
        }
        if recovery.torn_bytes > 0 {
            assert!(rep.gaps.contains_key("torn-record"), "{rep}");
        }
        runs += 1;
    }
    println!("{runs} crashes, {torn_seen} with a torn record");
    assert!(torn_seen > 20, "{torn_seen}");
}

#[test]
fn a_failed_write_never_leaves_a_partial_line_and_is_reported() {
    // A store that fails one append in the middle (disk full) and then
    // works again: the writer cuts the partial line and the recorder
    // writes a `write-failed` gap.
    let store = MemStore::new();
    let recs = MemStore::new();
    let clock = ManualClock::new(T0);
    let mut r = recorder(&store, &recs, &clock, LogConfig::default());
    r.on_events(&[cmd(1, false)]);
    store.set_failpoint(Failpoint {
        after_bytes: Some(30),
        lose_unsynced: false,
        transient: true,
    });
    r.on_events(&[cmd(2, false)]);
    assert!(!store.dead());
    assert_eq!(r.stats.failed, 1);
    r.on_events(&[cmd(3, false), cmd(4, false)]);
    r.end("x", true).unwrap();
    let rep = check(&segs(&store), &Options::default());
    assert!(rep.ok(), "{rep}");
    assert!(rep.gaps.contains_key("write-failed"), "{rep}");
}
