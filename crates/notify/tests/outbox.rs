//! The outbox (docs/specs/remote-sessions.md 14.3): deduplication per
//! (event, channel), retries with backoff under a failing channel, crash
//! recovery, torn segments, floods against rate limits and caps, clock
//! jumps, compaction and file modes. Every test uses its own temporary
//! directory and drives the clock.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hermitty_notify::{
    ChannelSink, Delivery, DeliveryError, DropReason, Enqueued, Event, EventKind, HostRef, Origin,
    Outbox, OutboxLimits, RateLimit, Settlement, Template,
};

const T: u64 = 1_794_837_787_412;
const H: u64 = 3_600_000;

fn at(ms: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(ms)
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = std::env::temp_dir().join(format!(
            "notify-outbox-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn outbox(&self) -> PathBuf {
        self.0.join("outbox")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn segments(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "seg"))
        .collect();
    v.sort();
    v
}

fn delivery(channel: &str) -> Delivery {
    let mut e = Event::new(
        EventKind::CommandFinished,
        Origin::Daemon,
        HostRef {
            id: "3f9c0a1e5b7d2c48".into(),
            label: "prod1".into(),
            tags: vec![],
        },
        T,
    );
    e.data.insert("exit_code".into(), 1.into());
    Delivery {
        event: e,
        channel: channel.into(),
        kind: "test".into(),
        rule: "r".into(),
        template: Template::Short,
        include_command: false,
        attempt: 0,
    }
}

fn open(dir: &Path, now: u64) -> Outbox {
    Outbox::open_with(dir, OutboxLimits::default(), at(now)).unwrap()
}

fn queued(r: Enqueued) -> u64 {
    match r {
        Enqueued::Queued(s) => s,
        other => panic!("not queued: {other:?}"),
    }
}

fn fail(retryable: bool) -> Result<(), DeliveryError> {
    Err(DeliveryError {
        retryable,
        message: "HTTP 503".into(),
    })
}

#[test]
fn delivers_once_per_event_and_channel() {
    let tmp = TempDir::new("once");
    let mut o = open(&tmp.outbox(), T);
    let d = delivery("slack");
    let seq = queued(o.enqueue(d.clone(), at(T)).unwrap());
    assert_eq!(o.enqueue(d.clone(), at(T)).unwrap(), Enqueued::Duplicate);
    // The same event to another channel is separate.
    let mut other = d.clone();
    other.channel = "ntfy".into();
    queued(o.enqueue(other, at(T)).unwrap());
    let leases = o.take_due(at(T), 10);
    assert_eq!(leases.len(), 2);
    assert_eq!(leases[0].seq, seq);
    assert_eq!(leases[0].delivery, d);
    assert!(o.take_due(at(T), 10).is_empty(), "in flight");
    assert_eq!(
        o.complete(seq, &Ok(()), at(T)).unwrap(),
        Settlement::Delivered
    );
    assert_eq!(
        o.complete(seq, &Ok(()), at(T)).unwrap(),
        Settlement::Unknown
    );
    assert!(o.is_settled(&d.event.id, "slack"));
    assert_eq!(
        o.enqueue(d.clone(), at(T + 1)).unwrap(),
        Enqueued::Duplicate
    );
    let s = o.stats();
    assert_eq!(
        (s.pending, s.in_flight, s.settled, s.duplicates),
        (1, 1, 1, 2)
    );
    drop(o);
    // Settled pairs survive a restart for 7 days.
    let mut o = open(&tmp.outbox(), T + H);
    assert!(o.is_settled(&d.event.id, "slack"));
    assert_eq!(
        o.enqueue(d.clone(), at(T + H)).unwrap(),
        Enqueued::Duplicate
    );
    assert_eq!(o.stats().recovered, 1); // the ntfy one
    drop(o);
    let mut o = open(&tmp.outbox(), T + 8 * 24 * H);
    assert!(!o.is_settled(&d.event.id, "slack"));
    assert!(matches!(
        o.enqueue(d, at(T + 8 * 24 * H)).unwrap(),
        Enqueued::Queued(_)
    ));
}

#[test]
fn failing_channel_backs_off_then_gives_up() {
    let tmp = TempDir::new("failing");
    let mut o = open(&tmp.outbox(), T);
    let seq = queued(o.enqueue(delivery("hook"), at(T)).unwrap());
    let mut now = T;
    let mut delays = Vec::new();
    loop {
        let l = o.take_due(at(now), 10);
        assert_eq!(l.len(), 1, "due at {now}");
        assert_eq!(l[0].delivery.attempt as usize, delays.len());
        match o.complete(seq, &fail(true), at(now)).unwrap() {
            Settlement::Retry { at: next } => {
                let next = next.duration_since(UNIX_EPOCH).unwrap().as_millis() as u64;
                // Not due before its time.
                assert!(o.take_due(at(next - 1), 10).is_empty());
                assert_eq!(o.next_due(), Some(at(next)));
                delays.push((next - now) / 1000);
                now = next;
            }
            Settlement::Failed { gave_up } => {
                assert!(gave_up);
                break;
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(
        &delays[..10],
        [5, 10, 20, 40, 80, 160, 320, 640, 1280, 2560]
    );
    assert!(delays[10..].iter().all(|d| *d == 3600));
    assert!(now - T >= 24 * H && now - T < 25 * H, "{}", now - T);
    assert_eq!(o.stats().pending, 0);
    // A non-retryable error settles at once.
    let d2 = delivery("hook2");
    let seq = queued(o.enqueue(d2.clone(), at(now)).unwrap());
    o.take_due(at(now), 1);
    assert_eq!(
        o.complete(seq, &fail(false), at(now)).unwrap(),
        Settlement::Failed { gave_up: false }
    );
    assert_eq!(o.enqueue(d2, at(now)).unwrap(), Enqueued::Duplicate);
}

#[test]
fn crash_between_enqueue_and_delivery_resumes() {
    let tmp = TempDir::new("crash1");
    let mut o = open(&tmp.outbox(), T);
    let a = delivery("a");
    let b = delivery("b");
    queued(o.enqueue(a.clone(), at(T)).unwrap());
    queued(o.enqueue(b.clone(), at(T)).unwrap());
    // `b` was handed to a worker when the daemon died.
    let leased = o.take_due(at(T), 2);
    assert_eq!(leased.len(), 2);
    drop(o);
    let mut o = open(&tmp.outbox(), T + 1000);
    assert_eq!(o.stats().recovered, 2);
    let l = o.take_due(at(T + 1000), 10);
    assert_eq!(
        l.iter().map(|l| l.delivery.clone()).collect::<Vec<_>>(),
        [a, b]
    );
    for l in l {
        assert_eq!(
            o.complete(l.seq, &Ok(()), at(T + 1000)).unwrap(),
            Settlement::Delivered
        );
    }
    drop(o);
    let o = open(&tmp.outbox(), T + 2000);
    assert_eq!(o.stats().pending, 0);
}

struct Recorder(Mutex<Vec<String>>);

impl ChannelSink for Recorder {
    fn deliver(&self, d: &Delivery) -> Result<(), DeliveryError> {
        self.0.lock().unwrap().push(d.event.id.clone());
        Ok(())
    }
}

#[test]
fn crash_after_send_before_record_repeats_once_with_the_same_id() {
    let tmp = TempDir::new("crash2");
    let sink = Recorder(Mutex::new(Vec::new()));
    let mut o = open(&tmp.outbox(), T);
    let d = delivery("hook");
    queued(o.enqueue(d.clone(), at(T)).unwrap());
    let l = o.take_due(at(T), 1);
    sink.deliver(&l[0].delivery).unwrap();
    drop(o); // died before `complete`
    let mut o = open(&tmp.outbox(), T + 10);
    let r = o.run_due(&sink, at(T + 10)).unwrap();
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].1, Settlement::Delivered);
    drop(o);
    let mut o = open(&tmp.outbox(), T + 20);
    assert!(o.run_due(&sink, at(T + 20)).unwrap().is_empty());
    // The receiver saw the same event id twice and can deduplicate.
    let seen = sink.0.lock().unwrap().clone();
    assert_eq!(seen, [d.event.id.clone(), d.event.id]);
}

#[test]
fn retry_state_survives_a_restart() {
    let tmp = TempDir::new("retry");
    let mut o = open(&tmp.outbox(), T);
    let seq = queued(o.enqueue(delivery("hook"), at(T)).unwrap());
    o.take_due(at(T), 1);
    o.complete(seq, &fail(true), at(T)).unwrap();
    o.take_due(at(T + 5000), 1);
    assert!(matches!(
        o.complete(seq, &fail(true), at(T + 5000)).unwrap(),
        Settlement::Retry { .. }
    ));
    drop(o);
    let mut o = open(&tmp.outbox(), T + 5001);
    assert!(o.take_due(at(T + 14_999), 1).is_empty());
    let l = o.take_due(at(T + 15_000), 1);
    assert_eq!(l[0].delivery.attempt, 2);
}

#[test]
fn torn_and_damaged_segments_recover_what_is_intact() {
    let tmp = TempDir::new("torn");
    let mut o = open(&tmp.outbox(), T);
    for ch in ["a", "b", "c"] {
        queued(o.enqueue(delivery(ch), at(T)).unwrap());
    }
    drop(o);
    let seg = segments(&tmp.outbox()).pop().unwrap();
    let len = std::fs::metadata(&seg).unwrap().len();
    // Tear the last record.
    std::fs::OpenOptions::new()
        .write(true)
        .open(&seg)
        .unwrap()
        .set_len(len - 7)
        .unwrap();
    let o = open(&tmp.outbox(), T + 1);
    let s = o.stats();
    assert_eq!((s.recovered, s.damaged), (2, 1));
    drop(o);
    // Reopening compacted the journal: no damage left.
    let o = open(&tmp.outbox(), T + 2);
    assert_eq!((o.stats().recovered, o.stats().damaged), (2, 0));
    drop(o);
    // A flipped byte inside a record ends that segment there.
    let seg = segments(&tmp.outbox()).pop().unwrap();
    let mut b = std::fs::read(&seg).unwrap();
    let mid = b.len() - 20;
    b[mid] ^= 0x55;
    std::fs::write(&seg, &b).unwrap();
    let o = open(&tmp.outbox(), T + 3);
    assert_eq!((o.stats().recovered, o.stats().damaged), (1, 1));
    drop(o);
    // Garbage, a planted symbolic link and a stray temporary file.
    std::fs::write(tmp.outbox().join("00000000000000ff.seg.tmp"), b"junk").unwrap();
    std::fs::write(tmp.outbox().join("0000000000000001.seg"), b"not a segment").unwrap();
    std::fs::write(tmp.outbox().join("notes.txt"), b"ignored").unwrap();
    std::fs::write(tmp.outbox().join("ffffffffffffffff.seg"), b"HOB1").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("/etc/passwd", tmp.outbox().join("0000000000000002.seg")).unwrap();
    let o = open(&tmp.outbox(), T + 4);
    assert_eq!(o.stats().recovered, 1);
    assert!(!tmp.outbox().join("00000000000000ff.seg.tmp").exists());
    assert!(tmp.outbox().join("notes.txt").exists());
}

#[test]
fn flood_is_rate_limited_and_capped() {
    let tmp = TempDir::new("flood");
    let mut o = open(&tmp.outbox(), T);
    // Default bucket: burst 10, then 30 per hour (one per 2 minutes).
    let mut results = Vec::new();
    for _ in 0..1000 {
        results.push(o.enqueue(delivery("slack"), at(T)).unwrap());
    }
    let queued_n = results
        .iter()
        .filter(|r| matches!(r, Enqueued::Queued(_)))
        .count();
    assert_eq!(queued_n, 10);
    let firsts: Vec<_> = results
        .iter()
        .filter(|r| matches!(r, Enqueued::Dropped { first: true, .. }))
        .collect();
    assert_eq!(firsts.len(), 1);
    assert!(matches!(
        firsts[0],
        Enqueued::Dropped {
            reason: DropReason::RateLimited,
            ..
        }
    ));
    assert_eq!(o.stats().dropped_rate_limited, 990);
    assert!(matches!(
        o.enqueue(delivery("slack"), at(T + 119_999)).unwrap(),
        Enqueued::Dropped { .. }
    ));
    assert!(matches!(
        o.enqueue(delivery("slack"), at(T + 120_000)).unwrap(),
        Enqueued::Queued(_)
    ));
    // Other channels have their own buckets; a configured one applies.
    o.set_rate_limit(
        "fast",
        RateLimit {
            count: 10_000,
            per: Duration::from_secs(1),
            burst: 1000,
        },
    );
    for _ in 0..500 {
        queued(o.enqueue(delivery("fast"), at(T + 120_000)).unwrap());
    }
    // Global caps: entries.
    drop(o);
    let small = OutboxLimits {
        max_entries: 50,
        ..OutboxLimits::default()
    };
    let tmp2 = TempDir::new("cap");
    let mut o = Outbox::open_with(&tmp2.outbox(), small, at(T)).unwrap();
    o.set_rate_limit(
        "fast",
        RateLimit {
            count: 10_000,
            per: Duration::from_secs(1),
            burst: 1000,
        },
    );
    let r: Vec<_> = (0..60)
        .map(|_| o.enqueue(delivery("fast"), at(T)).unwrap())
        .collect();
    assert_eq!(
        r.iter()
            .filter(|r| matches!(r, Enqueued::Queued(_)))
            .count(),
        50
    );
    assert_eq!(
        r[50],
        Enqueued::Dropped {
            reason: DropReason::Full,
            first: true
        }
    );
    assert_eq!(o.stats().dropped_full, 10);
    // Bytes cap.
    let tiny = OutboxLimits {
        max_bytes: 4096,
        ..OutboxLimits::default()
    };
    let tmp3 = TempDir::new("bytes");
    let mut o = Outbox::open_with(&tmp3.outbox(), tiny, at(T)).unwrap();
    let n = (0..100)
        .map(|i| o.enqueue(delivery(&format!("c{i}")), at(T)).unwrap())
        .filter(|r| matches!(r, Enqueued::Queued(_)))
        .count();
    assert!(n > 1 && n < 20, "{n}");
    assert!(o.stats().bytes >= 4096);
}

#[test]
fn clock_jumps() {
    let tmp = TempDir::new("clock");
    let mut o = open(&tmp.outbox(), T);
    let seq = queued(o.enqueue(delivery("hook"), at(T)).unwrap());
    o.take_due(at(T), 1);
    o.complete(seq, &fail(true), at(T)).unwrap(); // due at T + 5 s
    // The clock goes back a day: the retry is not stranded for a day.
    let back = T - 24 * H;
    let l = o.take_due(at(back), 1);
    assert_eq!(l.len(), 1);
    // Failing again after the jump still backs off and does not give up
    // (age is never negative).
    assert!(matches!(
        o.complete(seq, &fail(true), at(back)).unwrap(),
        Settlement::Retry { .. }
    ));
    // Buckets after a backward jump neither refill nor panic.
    for _ in 0..20 {
        let _ = o.enqueue(delivery("x"), at(back - H)).unwrap();
    }
    // Forward by two days: the next failure gives up.
    let fwd = T + 48 * H;
    let l = o.take_due(at(fwd), 1);
    assert_eq!(l.len(), 1);
    assert_eq!(
        o.complete(seq, &fail(true), at(fwd)).unwrap(),
        Settlement::Failed { gave_up: true }
    );
    // Times before the epoch are treated as the epoch.
    let _ = o
        .enqueue(delivery("y"), UNIX_EPOCH - Duration::from_secs(10))
        .unwrap();
    let _ = o.take_due(UNIX_EPOCH - Duration::from_secs(10), 10);
}

#[test]
fn journal_is_compacted() {
    let tmp = TempDir::new("compact");
    let limits = OutboxLimits {
        segment_bytes: 4096,
        ..OutboxLimits::default()
    };
    let mut o = Outbox::open_with(&tmp.outbox(), limits, at(T)).unwrap();
    o.set_rate_limit(
        "c",
        RateLimit {
            count: 10_000,
            per: Duration::from_secs(1),
            burst: 1000,
        },
    );
    // One delivery stays pending throughout.
    let keep = delivery("c");
    let keep_seq = queued(o.enqueue(keep.clone(), at(T)).unwrap());
    o.take_due(at(T), 1);
    let mut settled = Vec::new();
    for i in 0..300 {
        let d = delivery("c");
        settled.push(d.event.id.clone());
        let seq = queued(o.enqueue(d, at(T + i)).unwrap());
        let l = o.take_due(at(T + i), 10);
        assert!(l.iter().any(|l| l.seq == seq));
        o.complete(seq, &Ok(()), at(T + i)).unwrap();
        assert!(segments(&tmp.outbox()).len() <= 3, "at {i}");
    }
    assert!(o.stats().compactions > 5);
    drop(o);
    let o = Outbox::open_with(&tmp.outbox(), limits, at(T + 1000)).unwrap();
    assert_eq!(o.stats().pending, 1);
    assert!(settled.iter().all(|id| o.is_settled(id, "c")));
    assert!(!o.is_settled(&keep.event.id, "c"));
    let _ = keep_seq;
    assert_eq!(segments(&tmp.outbox()).len(), 1);
}

#[test]
fn settled_pairs_are_bounded() {
    let tmp = TempDir::new("settled");
    let limits = OutboxLimits {
        settled_max: 64,
        ..OutboxLimits::default()
    };
    let mut o = Outbox::open_with(&tmp.outbox(), limits, at(T)).unwrap();
    o.set_rate_limit(
        "c",
        RateLimit {
            count: 10_000,
            per: Duration::from_secs(1),
            burst: 1000,
        },
    );
    for i in 0..500 {
        let seq = queued(o.enqueue(delivery("c"), at(T + i)).unwrap());
        o.take_due(at(T + i), 1);
        o.complete(seq, &Ok(()), at(T + i)).unwrap();
    }
    assert!(o.stats().settled <= 64);
}

#[cfg(unix)]
#[test]
fn files_are_private_and_links_refused() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new("modes");
    let mut o = open(&tmp.outbox(), T);
    queued(o.enqueue(delivery("a"), at(T)).unwrap());
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&tmp.outbox()), 0o700);
    for s in segments(&tmp.outbox()) {
        assert_eq!(mode(&s), 0o600, "{}", s.display());
    }
    let link = tmp.0.join("link");
    std::os::unix::fs::symlink(tmp.outbox(), &link).unwrap();
    assert!(Outbox::open_with(&link, OutboxLimits::default(), at(T)).is_err());
    let file = tmp.0.join("file");
    std::fs::write(&file, b"x").unwrap();
    assert!(Outbox::open_with(&file, OutboxLimits::default(), at(T)).is_err());
}

/// The committed fuzz seed `journal.seg` is written by hand from the
/// format documented in `src/outbox.rs`; the journal reads it.
#[test]
fn documented_format_is_read() {
    let tmp = TempDir::new("format");
    std::fs::create_dir_all(tmp.outbox()).unwrap();
    let seed = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/seeds/outbox_segment/journal.seg");
    std::fs::copy(seed, tmp.outbox().join("0000000000000001.seg")).unwrap();
    let mut o = open(&tmp.outbox(), T);
    let s = o.stats();
    assert_eq!((s.recovered, s.damaged, s.settled), (1, 0, 2));
    assert!(o.is_settled("01JD3K7Q8W2N5X0V6B9C4M1R10", "log"));
    assert!(o.is_settled("01JD3K7Q8W2N5X0V6B9C4M1R7T", "ntfy"));
    // The pending one keeps its retry state (attempt 1, due 5 s later).
    assert!(o.take_due(at(T + 4999), 1).is_empty());
    let l = o.take_due(at(T + 5000), 1);
    assert_eq!(
        (l[0].delivery.channel.as_str(), l[0].delivery.attempt),
        ("slack", 1)
    );
}
