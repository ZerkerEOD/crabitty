//! Rotation by size and day, retention that removes whole segments while
//! the log stays verifiable from the first retained segment, and clock
//! jumps (FORMAT.md sections 1, 4 and 6).

mod common;

use common::*;
use hermitty_plugin_audit_log::clock::{DAY_MS, ManualClock};
use hermitty_plugin_audit_log::log::{LogConfig, SegmentName, segments};
use hermitty_plugin_audit_log::record::{self, body};
use hermitty_plugin_audit_log::store::{MemStore, Store};
use hermitty_plugin_audit_log::verify::{BreakKind, Options};

#[test]
fn rotates_by_size_and_every_segment_starts_with_its_header() {
    let (store, _) = build(500, small());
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
    let store = MemStore::new();
    let clock = ManualClock::new(T0 + 1000);
    let cfg = LogConfig {
        retention_days: 3,
        ..LogConfig::default()
    };
    let mut log = open(&store, &clock, cfg.clone(), Some(signer()));
    for day in 0..10u64 {
        for i in 0..5 {
            log.append(&body::command(&command(day * 10 + i))).unwrap();
            clock.advance(60_000);
        }
        // Into the next day, slowly (the monotonic clock follows).
        clock.advance(DAY_MS - 5 * 60_000);
    }
    log.append(&body::command(&command(999))).unwrap();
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
    let store = MemStore::new();
    let clock = ManualClock::new(T0);
    let cfg = LogConfig {
        retention_days: 1,
        ..LogConfig::default()
    };
    let mut log = open(&store, &clock, cfg, Some(signer()));
    for i in 0..4 {
        log.append(&body::command(&command(i))).unwrap();
        clock.advance(DAY_MS);
    }
    let before = segs(&store);
    log.append(&body::command(&command(9))).unwrap();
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
    let store = MemStore::new();
    let clock = ManualClock::new(T0 + 3_600_000);
    let mut log = open(&store, &clock, LogConfig::default(), Some(signer()));
    log.append(&body::command(&command(1))).unwrap();
    clock.advance(1000);
    // The wall clock goes back an hour.
    clock.jump_wall(T0 + 1000);
    log.append(&body::command(&command(2))).unwrap();
    // And forward by a day, without monotonic time passing.
    clock.jump_wall(T0 + DAY_MS + 5000);
    log.append(&body::command(&command(3))).unwrap();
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
    let mut log = open(&store2, &clock, LogConfig::default(), None);
    clock.advance(10);
    log.append(&body::command(&command(4))).unwrap();
    assert!(store2.read(&segments(&store2).unwrap()[0].file()).is_ok());
    let r = check(&segs(&store2), &Options::default());
    assert!(r.gaps.is_empty(), "{r}");
}
