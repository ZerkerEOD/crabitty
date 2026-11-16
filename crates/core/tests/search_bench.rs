//! Search benchmark (`docs/specs/daily-driver.md` sections 5.2, 5.3 and
//! 19.1). Ignored by default; run in a release build, from `crates/core`:
//!
//! ```text
//! cargo test --release --test search_bench -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Targets (spec 5.3, reference laptop): plain search over 100,000 rows ×
//! 80 columns in ≤ 100 ms, regex `\berror\b` in ≤ 300 ms; the pane lock is
//! held for one batch at a time (spec 5.2 estimate: about 0.3 ms for
//! 1024 × 80). The numbers are printed, not asserted: they depend on the
//! machine and its load.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hermitty_config::model::SearchCase;
use hermitty_core::Waker;
use hermitty_core::search::{LockStats, Query, Searcher, find_all};
use hermitty_vt_core::{Config, Limits, Size, Terminal};

struct NoWake;
impl Waker for NoWake {
    fn wake(&self) {}
}

const ROWS: usize = 100_000;

/// 100,000 full 80-column rows of build-log-like text, one `error` word in
/// about every 50 rows.
fn filled() -> Arc<Mutex<Terminal>> {
    let mut t = Terminal::new(Config {
        size: Size::new(80, 24),
        limits: Limits {
            scrollback_rows: ROWS as u32 + 1000,
            ..Limits::default()
        },
        ..Config::default()
    });
    let words = [
        "compiling",
        "warning:",
        "src/main.rs",
        "unused",
        "variable",
        "note:",
        "Finished",
        "release",
        "target",
        "linking",
        "crate",
        "hermit",
        "0.4.18",
        "--->",
        "|",
        "=",
        "help:",
        "consider",
        "removing",
        "this",
        "semicolon",
    ];
    let mut seed = 0x1234_5678_u64;
    let mut buf = String::new();
    for i in 0..ROWS {
        let mut line = String::with_capacity(80);
        while line.len() < 72 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            line.push_str(words[(seed % words.len() as u64) as usize]);
            line.push(' ');
        }
        if i % 50 == 7 {
            line.push_str("error ");
        }
        line.truncate(80);
        while line.len() < 80 {
            line.push('.');
        }
        // Exactly 80 columns, then a hard line break.
        buf.push_str(&line);
        buf.push_str("\r\n");
        if buf.len() > 1 << 20 {
            t.advance(buf.as_bytes());
            buf.clear();
        }
    }
    t.advance(buf.as_bytes());
    assert!(t.grid().history_len() >= ROWS - 30);
    Arc::new(Mutex::new(t))
}

fn query(text: &str, regex: bool) -> Query {
    Query {
        text: text.into(),
        case: SearchCase::Smart,
        regex,
    }
}

fn run(t: &Arc<Mutex<Terminal>>, q: Query) -> (Duration, usize, LockStats) {
    let t0 = Instant::now();
    let mut s = Searcher::start(Arc::clone(t), q, 1_000_000, Arc::new(NoWake)).unwrap();
    loop {
        s.poll();
        if s.is_settled() {
            s.poll();
            break;
        }
        std::thread::yield_now();
    }
    (t0.elapsed(), s.matches().len(), s.lock_stats())
}

fn mean_hold(h: &LockStats) -> f64 {
    h.total.as_secs_f64() * 1e3 / h.batches.max(1) as f64
}

fn median(mut v: Vec<Duration>) -> Duration {
    v.sort();
    v[v.len() / 2]
}

#[test]
#[ignore = "benchmark; run in release with --ignored"]
fn search_100k_rows() {
    let t = filled();
    println!(
        "build: {}",
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        }
    );
    for (name, q) in [
        ("plain `error`", query("error", false)),
        ("plain `Error` (case-sensitive)", query("Error", false)),
        ("plain `semicolon` (frequent)", query("semicolon", false)),
        ("regex `\\berror\\b`", query(r"\berror\b", true)),
        ("regex `e[a-z]+r`", query("e[a-z]+r", true)),
    ] {
        let mut times = Vec::new();
        let mut holds = Vec::new();
        let mut found = 0;
        for _ in 0..7 {
            let (d, n, h) = run(&t, q.clone());
            times.push(d);
            holds.push(h);
            found = n;
        }
        let reference_t = Instant::now();
        let reference = find_all(&t.lock().unwrap(), &q, 1_000_000).unwrap();
        let reference_t = reference_t.elapsed();
        assert_eq!(reference.len(), found);
        println!(
            "{name}: median {:.1} ms (min {:.1}, max {:.1}) over 7 runs, {found} matches; \
             lock holds: longest {:.3} ms, mean {:.3} ms over {} batches; \
             single-pass reference {:.1} ms",
            median(times.clone()).as_secs_f64() * 1e3,
            times.iter().min().unwrap().as_secs_f64() * 1e3,
            times.iter().max().unwrap().as_secs_f64() * 1e3,
            holds.iter().map(|h| h.max).max().unwrap().as_secs_f64() * 1e3,
            mean_hold(holds.last().unwrap()),
            holds.last().unwrap().batches,
            reference_t.as_secs_f64() * 1e3,
        );
    }
}

#[test]
#[ignore = "benchmark; run in release with --ignored"]
fn lock_hold_while_flooding() {
    let t = filled();
    let stop = Arc::new(AtomicBool::new(false));
    // The IO side: feeds 4 KiB chunks of output as fast as it can and
    // records how long it waited for the lock.
    let flood = {
        let t = Arc::clone(&t);
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            let chunk =
                "flooding output line with an error in it, then more text to wrap\r\n".repeat(64);
            let mut worst = Duration::ZERO;
            let mut waits = Vec::new();
            let mut bytes = 0usize;
            while !stop.load(Ordering::Relaxed) {
                let w = Instant::now();
                let mut g = t.lock().unwrap();
                let waited = w.elapsed();
                g.advance(chunk.as_bytes());
                drop(g);
                worst = worst.max(waited);
                waits.push(waited);
                bytes += chunk.len();
            }
            (worst, waits, bytes)
        })
    };
    std::thread::sleep(Duration::from_millis(50));
    let mut s = Searcher::start(
        Arc::clone(&t),
        query("error", false),
        1_000_000,
        Arc::new(NoWake),
    )
    .unwrap();
    let t0 = Instant::now();
    let mut refreshes = 0;
    while t0.elapsed() < Duration::from_secs(3) {
        s.refresh();
        refreshes += 1;
        s.poll();
        std::thread::sleep(Duration::from_millis(4));
    }
    stop.store(true, Ordering::Relaxed);
    let (worst_wait, mut waits, bytes) = flood.join().unwrap();
    s.refresh();
    loop {
        s.poll();
        if s.is_settled() {
            s.poll();
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    waits.sort();
    let p99 = waits[waits.len() * 99 / 100];
    println!(
        "flood for 3 s ({:.1} MB written, {refreshes} refreshes): search thread's lock \
         holds: longest {:.3} ms, mean {:.3} ms over {} batches; IO side's longest wait for the lock {:.3} ms (p99 {:.3} ms, \
         {} acquisitions); {} matches at the end, complete = {}",
        bytes as f64 / 1e6,
        s.max_lock_hold().as_secs_f64() * 1e3,
        mean_hold(&s.lock_stats()),
        s.lock_stats().batches,
        worst_wait.as_secs_f64() * 1e3,
        p99.as_secs_f64() * 1e3,
        waits.len(),
        s.matches().len(),
        s.status().complete,
    );
    let g = t.lock().unwrap();
    let reference = find_all(&g, &query("error", false), 1_000_000).unwrap();
    let first_diff = s.matches().iter().zip(&reference).position(|(a, b)| a != b);
    assert!(
        first_diff.is_none() && s.matches().len() == reference.len(),
        "thread {} vs reference {} matches; first difference at {first_diff:?}: {:?} vs {:?}",
        s.matches().len(),
        reference.len(),
        first_diff.map(|i| s.matches()[i]),
        first_diff.map(|i| reference[i]),
    );
}

/// The UI side (spec 5.3: "the UI thread never blocks more than 2 ms per
/// frame on search work"): a pane whose IO side floods output while a
/// search runs over 100,000 rows; the UI thread takes the pane lock every
/// millisecond the way the window does (`Pane::lock`, which the IO side
/// yields to) and records how long each acquisition waited.
#[test]
#[ignore = "benchmark; run in release with --ignored"]
fn ui_lock_wait_while_searching_a_flood() {
    use hermitty_core::{Pane, PaneSource};
    use hermitty_vt_core::config::EngineRole;
    struct Null;
    impl PaneSource for Null {
        fn write(&self, _: Vec<u8>) {}
        fn resize(&self, _: hermitty_pty::WinSize) {}
        fn terminate(&self) {}
        fn engine_role(&self) -> EngineRole {
            EngineRole::Owner
        }
    }
    let term = Arc::try_unwrap(filled())
        .ok()
        .unwrap()
        .into_inner()
        .unwrap();
    let (pane, mut input) = Pane::from_source(term, Arc::new(Null), Arc::new(NoWake));
    let stop = Arc::new(AtomicBool::new(false));
    let flood = {
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            let chunk =
                "flooding output line with an error in it, then more text to wrap\r\n".repeat(64);
            let mut bytes = 0usize;
            while !stop.load(Ordering::Relaxed) {
                input.feed(chunk.as_bytes());
                bytes += chunk.len();
            }
            bytes
        })
    };
    std::thread::sleep(Duration::from_millis(50));
    let mut s = Searcher::start(
        Arc::clone(pane.terminal()),
        query("error", false),
        100_000,
        Arc::new(NoWake),
    )
    .unwrap();
    let mut waits = Vec::new();
    let t0 = Instant::now();
    let mut last_refresh = Instant::now();
    while t0.elapsed() < Duration::from_secs(3) {
        let w = Instant::now();
        let g = pane.lock();
        waits.push(w.elapsed());
        drop(g);
        if last_refresh.elapsed() >= Duration::from_millis(4) {
            s.refresh();
            s.poll();
            last_refresh = Instant::now();
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    stop.store(true, Ordering::Relaxed);
    let bytes = flood.join().unwrap();
    waits.sort();
    let worst = *waits.last().unwrap();
    let p99 = waits[waits.len() * 99 / 100];
    let over = waits
        .iter()
        .filter(|w| **w > Duration::from_millis(2))
        .count();
    println!(
        "UI lock wait with a search during a flood ({:.1} MB in 3 s; BATCH_CELLS = {}): \
         worst {:.3} ms, p99 {:.3} ms, median {:.3} ms, {over} of {} acquisitions over 2 ms; \
         search thread's longest hold {:.3} ms",
        bytes as f64 / 1e6,
        hermitty_core::search::BATCH_CELLS,
        worst.as_secs_f64() * 1e3,
        p99.as_secs_f64() * 1e3,
        waits[waits.len() / 2].as_secs_f64() * 1e3,
        waits.len(),
        s.max_lock_hold().as_secs_f64() * 1e3,
    );
}
