//! Throughput of a pane's feed with capture off, on (with a consumer that
//! takes everything) and on with a consumer that never takes, on plain
//! text and on escape-heavy output (`docs/specs/plugins.md` section 26:
//! at most 5 % slower on plain text and 10 % on escape-heavy output with
//! capture on). Ignored by default; run in release:
//!
//!     cargo test --release -p <the core crate> --test capture_throughput -- --ignored --nocapture

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crabitty_core::capture::{Budget, CaptureHub, CaptureOptions, PaneCapture};
use crabitty_core::layout::PaneId;
use crabitty_core::plugins::CaptureSink;
use crabitty_core::{Pane, PaneInput, PaneSource, Waker, WinSize};
use crabitty_vt_core::config::EngineRole;
use crabitty_vt_core::{Config, Size, Terminal};

struct Src;
impl PaneSource for Src {
    fn write(&self, _: Vec<u8>) {}
    fn resize(&self, _: WinSize) {}
    fn terminate(&self) {}
    fn engine_role(&self) -> EngineRole {
        EngineRole::Owner
    }
}

struct NoWake;
impl Waker for NoWake {
    fn wake(&self) {}
}

struct NoSink;
impl CaptureSink for NoSink {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Off,
    On,
    Stalled,
}

/// About `n` bytes of commands, each about 1 MiB of `body` between the
/// shell's marks.
fn commands(body: &[u8], n: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(n + 4096);
    while out.len() < n {
        out.extend_from_slice(b"\x1b]133;A\x07$ \x1b]133;B\x07make\r\n\x1b]133;C\x07");
        let start = out.len();
        while out.len() - start < 1 << 20 {
            out.extend_from_slice(body);
        }
        out.extend_from_slice(b"\x1b]133;D;0\x07");
    }
    out
}

fn plain() -> Vec<u8> {
    let mut line = Vec::new();
    for i in 0..64 {
        line.extend_from_slice(
            format!("compiling module {i:03} of the project, nothing to see here\r\n").as_bytes(),
        );
    }
    commands(&line, 64 << 20)
}

fn escapes() -> Vec<u8> {
    let mut line = Vec::new();
    for i in 0..64 {
        line.extend_from_slice(
            format!(
                "\x1b[01;34mdir{i}\x1b[0m  \x1b[01;32mexe{i}\x1b[0m  \x1b[38;5;{c}mfile{i}.rs\x1b[m \
                 \x1b[1m\x1b[4mbold\x1b[24m\x1b[22m\r\n",
                c = i * 3 % 256
            )
            .as_bytes(),
        );
    }
    commands(&line, 32 << 20)
}

/// Seconds to feed `input` through a pane in `mode`.
fn run(input: &[u8], mode: Mode) -> f64 {
    let t = Terminal::new(Config {
        size: Size::new(120, 40),
        ..Config::default()
    });
    let (pane, mut feed): (Pane, PaneInput) = Pane::from_source(t, Arc::new(Src), Arc::new(NoWake));
    let options = CaptureOptions {
        head_bytes: 512 * 1024,
        tail_bytes: 512 * 1024,
        keep_fullscreen: false,
        unmarked: true,
    };
    let hub = CaptureHub::new(options, Arc::new(NoSink));
    let capture: Option<Arc<PaneCapture>> = match mode {
        Mode::Off => None,
        Mode::On | Mode::Stalled => pane.set_capture_output(PaneId(1), Some(&hub)),
    };
    // The consumer: binds each command as the engine side would, and
    // takes everything (a pump that keeps up).
    let stop = Arc::new(AtomicBool::new(false));
    let consumer = (mode == Mode::On).then(|| {
        let c = capture.clone().expect("attached");
        let stop = stop.clone();
        std::thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                let mut b = Budget {
                    bytes: 64 * 1024,
                    events: 1024,
                };
                let t = c.take(&mut b, &|_| true, &mut || 1);
                if t.events.is_empty() {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        })
    });
    let mut next_id = 0;
    let start = Instant::now();
    for chunk in input.chunks(crabitty_core::READ_CHUNK) {
        feed.feed(chunk);
        while let Some(e) = pane.try_event() {
            if mode != Mode::Off
                && let crabitty_core::PaneEvent::Engine(crabitty_vt_core::Event::PromptMark {
                    kind: crabitty_vt_core::grid::PromptKind::OutputStart,
                    row,
                    ..
                }) = e
            {
                next_id += 1;
                pane.bind_capture(row, next_id);
            }
        }
    }
    let secs = start.elapsed().as_secs_f64();
    stop.store(true, Ordering::Release);
    if let Some(c) = consumer {
        c.join().unwrap();
    }
    secs
}

/// Prints the numbers of `input` and returns how much slower capture on
/// is than off (with a consumer that takes everything).
fn measure(name: &str, input: &[u8]) -> f64 {
    let mb = input.len() as f64 / (1 << 20) as f64;
    // The parts of the cost, for the record: the scanner alone, and a
    // pane's capture alone (no engine, nobody taking).
    let mut scan = f64::MAX;
    let mut alone = f64::MAX;
    for _ in 0..5 {
        let t = Instant::now();
        std::hint::black_box(crabitty_core::capture::scan_only(input));
        scan = scan.min(t.elapsed().as_secs_f64());
        let hub = CaptureHub::new(CaptureOptions::default(), Arc::new(NoSink));
        let view = crabitty_core::capture::EngineView::default();
        let pc = PaneCapture::new(PaneId(1), hub, &view);
        let t = Instant::now();
        for c in input.chunks(crabitty_core::READ_CHUNK) {
            pc.feed(c, (0, 0), &[]);
        }
        alone = alone.min(t.elapsed().as_secs_f64());
    }
    println!("{name:12} scanner  {:8.1} MB/s", mb / scan);
    println!("{name:12} capture  {:8.1} MB/s (no engine)", mb / alone);
    let mut best = [f64::MAX; 3];
    let modes = [Mode::Off, Mode::On, Mode::Stalled];
    for _ in 0..5 {
        for (i, m) in modes.iter().enumerate() {
            best[i] = best[i].min(run(input, *m));
        }
    }
    for (i, m) in modes.iter().enumerate() {
        println!(
            "{name:12} {m:8?} {:8.1} MB/s ({:.1} MiB in {:.3} s)",
            mb / best[i],
            mb,
            best[i]
        );
    }
    for (i, m) in modes.iter().enumerate().skip(1) {
        let slower = best[i] / best[0] - 1.0;
        println!("{name:12} {m:8?} {:+.1} % against off", slower * 100.0);
    }
    best[1] / best[0] - 1.0
}

#[test]
#[ignore = "throughput: release build on the CI host"]
fn capture_throughput() {
    // Both first, then the limits: capture on (a pump that keeps up)
    // against off. The stalled consumer is printed for the record: its
    // run fills the memory cap from nothing, which a pane pays once.
    let plain = measure("plain", &plain());
    let escapes = measure("escape-heavy", &escapes());
    assert!(
        plain <= 0.05,
        "plain text: {:.1} % slower (limit 5 %)",
        plain * 100.0
    );
    assert!(
        escapes <= 0.10,
        "escape-heavy: {:.1} % slower (limit 10 %)",
        escapes * 100.0
    );
}
