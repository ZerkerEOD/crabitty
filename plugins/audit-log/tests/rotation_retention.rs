//! Rotation by size and day, retention that removes whole segments while
//! the log stays verifiable from the first retained segment, and clock
//! jumps (FORMAT.md sections 1, 4 and 6), on chains of both versions; and
//! retention across a sealed version 1 chain and the version 2 chain after
//! it.

mod common;

use common::*;
use crabitty_plugin_audit_log::chain;
use crabitty_plugin_audit_log::clock::{DAY_MS, ManualClock};
use crabitty_plugin_audit_log::log::{AuditLog, LogConfig, SegmentName, segments};
use crabitty_plugin_audit_log::record::{self, body2};
use crabitty_plugin_audit_log::store::{MemStore, Store};
use crabitty_plugin_audit_log::verify::{BreakKind, Options};

#[test]
fn rotates_by_size_and_every_segment_starts_with_its_header() {
    for v in VERSIONS {
        rotates_by_size(v);
    }
}

fn rotates_by_size(v: u64) {
    let (store, _) = build(500, small_v(v));
    let s = segs(&store);
    assert!(s.len() > 5, "{}", s.len());
    for (i, (name, data)) in s.iter().enumerate() {
        let sn = SegmentName::parse(name).unwrap();
        assert_eq!(sn.index, i as u64);
        assert!(
            data.len() as u64 <= small().segment_max,
            "{name}: {}",
            data.len()
        );
        let ls = lines(data);
        let first = record::parse_line(&ls[0]).unwrap();
        assert_eq!(first.kind, "segment");
        assert_eq!(first.u64("index"), Some(i as u64));
        if i + 1 < s.len() {
            let last = record::parse_line(ls.last().unwrap()).unwrap();
            assert_eq!(
                (last.kind.as_str(), last.str("reason")),
                ("checkpoint", Some("seal"))
            );
        }
    }
    let r = check(&s, &Options::default());
    assert!(r.ok() && r.sealed, "{r}");
    // Checkpoints at least every 16 records (the test config).
    let mut since = 0;
    for (_, d) in &s {
        for l in lines(d) {
            let r = record::parse_line(&l).unwrap();
            if record::is_signed(&r.kind) {
                since = 0;
            } else {
                since += 1;
                assert!(since <= 16 + 9, "{since} records without a checkpoint");
            }
        }
    }
}

#[test]
fn rotates_at_the_day_change_and_retention_keeps_the_log_verifiable() {
    for v in VERSIONS {
        day_change(v);
    }
}

fn day_change(v: u64) {
    let store = MemStore::new();
    let clock = ManualClock::new(T0 + 1000);
    let cfg = LogConfig {
        retention_days: 3,
        ..cfg_v(v)
    };
    let mut log = open(&store, &clock, cfg.clone(), Some(signer()));
    for day in 0..10u64 {
        for i in 0..5 {
            log.append(&cmd_body(day * 10 + i, v)).unwrap();
            clock.advance(60_000);
        }
        // Into the next day, slowly (the monotonic clock follows).
        clock.advance(DAY_MS - 5 * 60_000);
    }
    log.append(&cmd_body(999, v)).unwrap();
    log.close().unwrap();
    let names = segments(&store).unwrap();
    // Day rotation: one segment per day; retention keeps today and the 3
    // days before it, plus the segment of the oldest kept day boundary.
    let days: Vec<u64> = names.iter().map(|n| n.day).collect();
    assert!(days.windows(2).all(|w| w[1] == w[0] + 1), "{days:?}");
    assert!(names.len() <= 5, "{names:?}");
    assert!(names[0].index > 0, "nothing removed: {names:?}");
    let s = segs(&store);
    let r = check(&s, &Options::default());
    assert!(r.ok(), "{r}");
    assert_eq!(
        r.starts_after,
        Some(record::parse_line(&lines(&s[0].1)[0]).unwrap().seq)
    );
    // Retention records name what they removed.
    let all: Vec<u8> = s.iter().flat_map(|(_, d)| d.clone()).collect();
    assert!(String::from_utf8_lossy(&all).contains("\"kind\":\"retention\""));
    // Removing one more leading segment by hand is detected.
    let b = check(&s[1..], &Options::default()).broken.unwrap();
    assert_eq!(b.kind, BreakKind::RemovedSegment, "{b:?}");
}

#[test]
fn a_crash_between_the_retention_record_and_the_deletions_still_verifies() {
    for v in VERSIONS {
        crash_between(v);
    }
}

fn crash_between(v: u64) {
    let store = MemStore::new();
    let clock = ManualClock::new(T0);
    let cfg = LogConfig {
        retention_days: 1,
        ..cfg_v(v)
    };
    let mut log = open(&store, &clock, cfg, Some(signer()));
    for i in 0..4 {
        log.append(&cmd_body(i, v)).unwrap();
        clock.advance(DAY_MS);
    }
    let before = segs(&store);
    log.append(&cmd_body(9, v)).unwrap();
    log.close().unwrap();
    let after = segs(&store);
    assert!(after.len() < before.len() + 1, "retention removed nothing");
    // Put the removed segments back: as if the deletions never ran.
    let restored = MemStore::new();
    for (n, d) in before.iter().chain(after.iter()) {
        restored.put(n, d.clone());
    }
    // `after` wins for the segments in both (the open one grew).
    for (n, d) in &after {
        restored.put(n, d.clone());
    }
    let r = check(&segs(&restored), &Options::default());
    assert!(r.ok(), "{r}");
    let first = record::parse_line(&lines(&before[0].1)[0]).unwrap().seq;
    assert_eq!(r.first_seq, Some(first));
    assert!(segs(&restored).len() > after.len());
}

#[test]
fn clock_jumps_are_gap_records() {
    for v in VERSIONS {
        clock_jumps(v);
    }
}

fn clock_jumps(v: u64) {
    let store = MemStore::new();
    let clock = ManualClock::new(T0 + 3_600_000);
    let mut log = open(&store, &clock, cfg_v(v), Some(signer()));
    log.append(&cmd_body(1, v)).unwrap();
    clock.advance(1000);
    // The wall clock goes back an hour.
    clock.jump_wall(T0 + 1000);
    log.append(&cmd_body(2, v)).unwrap();
    // And forward by a day, without monotonic time passing.
    clock.jump_wall(T0 + DAY_MS + 5000);
    log.append(&cmd_body(3, v)).unwrap();
    log.close().unwrap();
    let s = segs(&store);
    let r = check(&s, &Options::default());
    assert!(r.ok(), "{r}");
    assert_eq!(r.gaps.get("clock-jump"), Some(&2), "{r}");
    // The forward jump crossed a day: a new segment.
    assert_eq!(s.len(), 2);
    let text: String = s
        .iter()
        .map(|(_, d)| String::from_utf8_lossy(d).into_owned())
        .collect();
    assert!(text.contains("wall clock moved -3600000 ms"), "{text}");
    // Small drift is not a jump.
    let store2 = MemStore::new();
    let mut log = open(&store2, &clock, cfg_v(v), None);
    clock.advance(10);
    log.append(&cmd_body(4, v)).unwrap();
    assert!(store2.read(&segments(&store2).unwrap()[0].file()).is_ok());
    let r = check(&segs(&store2), &Options::default());
    assert!(r.gaps.is_empty(), "{r}");
}

/// A version 1 chain written over five days, one segment a day.
fn sealed_v1(clock: &ManualClock) -> MemStore {
    let v1 = MemStore::new();
    let mut log = open(&v1, clock, cfg_v(record::V1), Some(signer()));
    for day in 0..5u64 {
        if day > 0 {
            clock.advance(DAY_MS - 3 * 60_000);
        }
        for i in 0..3 {
            log.append(&cmd_body(day * 10 + i, record::V1)).unwrap();
            clock.advance(60_000);
        }
    }
    log.close().unwrap();
    v1
}

#[test]
fn retention_trims_the_sealed_v1_chain_then_the_v2_chain() {
    let clock = ManualClock::new(T0 + 1000);
    let v1 = sealed_v1(&clock);
    let before = segs(&v1);
    assert_eq!(before.len(), 5, "one segment a day");
    let (last, last_hash) = {
        let l = lines(&before[4].1).pop().unwrap();
        (
            record::parse_line(&l).unwrap().seq,
            chain::hex(&chain::hash(&l)),
        )
    };
    let link = body2::Link {
        previous: Some("log".into()),
        previous_seq: Some(last),
        previous_hash: Some(last_hash.clone()),
        previous_state: "ok".into(),
    };
    let v2 = MemStore::new();
    let cfg = LogConfig {
        retention_days: 3,
        ..cfg_v(record::V2)
    };
    let (mut log, rec) = AuditLog::open_with(
        Box::new(v2.clone()),
        Box::new(clock.clone()),
        cfg,
        Some(signer()),
        &link,
    )
    .unwrap();
    assert!(rec.fresh && rec.chained);
    log.set_sealed(Box::new(v1.clone()));
    // Two days later, three of the five days are past the three days
    // kept.
    clock.advance(2 * DAY_MS);
    log.append(&cmd_body(1, record::V2)).unwrap();
    log.apply_retention().unwrap();
    let after = segs(&v1);
    assert_eq!(
        after.len(),
        2,
        "{:?}",
        after.iter().map(|s| &s.0).collect::<Vec<_>>()
    );
    // Kept segments are untouched but for the retention record appended
    // to the newest one.
    assert_eq!(after[0], before[3]);
    assert!(after[1].1.starts_with(&before[4].1));
    let added = lines(&after[1].1[before[4].1.len()..]);
    assert_eq!(added.len(), 1);
    let r = record::parse_line(&added[0]).unwrap();
    assert_eq!(
        (r.v, r.kind.as_str(), r.seq),
        (record::V1, "retention", last + 1)
    );
    let rep = check(&after, &Options::default());
    assert!(rep.ok() && rep.starts_after.is_some(), "{rep}");
    assert_eq!(rep.version, Some(record::V1));
    // The v2 chain's link names the record that was last before the
    // retention record; the v2 chain is its own and verifies.
    let rep2 = check(&segs(&v2), &Options::default());
    assert!(rep2.ok(), "{rep2}");
    assert_eq!(
        rep2.chain.as_ref().and_then(|c| c.previous_hash.clone()),
        Some(last_hash)
    );
    // Much later: every v1 segment is past the period and the whole old
    // chain goes; the v2 chain is trimmed by its own days and verifies
    // from its first retained segment.
    for _ in 0..10 {
        clock.advance(DAY_MS);
        log.append(&cmd_body(2, record::V2)).unwrap();
    }
    log.close().unwrap();
    assert!(segs(&v1).is_empty(), "the old chain is gone");
    let names = segments(&v2).unwrap();
    assert!(names[0].index > 0, "{names:?}");
    let rep2 = check(&segs(&v2), &Options::default());
    assert!(rep2.ok() && rep2.starts_after.is_some(), "{rep2}");
}

#[test]
fn a_sealed_chain_with_an_unreadable_end_is_not_written_to() {
    let clock = ManualClock::new(T0 + 1000);
    let v1 = sealed_v1(&clock);
    let mut before = segs(&v1);
    // A torn last line in the newest segment.
    let (name, data) = before.last_mut().unwrap();
    data.extend_from_slice(b"{\"v\":1,\"seq\":");
    v1.put(name, data.clone());
    let mut st = v1.clone();
    clock.advance(DAY_MS);
    let removed =
        crabitty_plugin_audit_log::log::sealed_retention(&mut st, 3, clock_now(&clock)).unwrap();
    assert_eq!(removed, 0);
    assert_eq!(segs(&v1), before, "nothing changed");
}

fn clock_now(c: &ManualClock) -> u64 {
    use crabitty_plugin_audit_log::clock::Clock;
    c.now_ms()
}
