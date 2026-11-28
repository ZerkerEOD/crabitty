//! Capture: the scanner against the engine, head and tail, joining,
//! bounds (`docs/specs/plugins.md` section 26).

use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_vt_core::grid::{PromptKind, RowId};
use crabitty_vt_core::{Config, Engine, Size, Terminal};

use super::scan::{Found, ScanConfig, Scanner};
use super::*;
use crate::plugins::{CaptureEvent, CaptureSink};

struct NoSink;
impl CaptureSink for NoSink {}

fn terminal() -> Terminal {
    Terminal::new(Config {
        size: Size::new(80, 24),
        ..Config::default()
    })
}

/// A pane as the reader thread drives it: the engine parses each chunk,
/// then the capture gets the chunk and the engine's marks.
struct Feeder {
    t: Terminal,
    pc: Arc<PaneCapture>,
    hub: Arc<CaptureHub>,
    /// Rows of the C marks the engine reported, in order.
    c_rows: Vec<RowId>,
}

impl Feeder {
    fn new(o: CaptureOptions) -> Self {
        Self::with_cap(o, MEMORY_CAP)
    }

    fn with_cap(o: CaptureOptions, cap: usize) -> Self {
        let hub = CaptureHub::with_cap(o, Arc::new(NoSink), cap);
        let t = terminal();
        let pc = PaneCapture::new(PaneId(7), hub.clone(), &EngineView::of(&t));
        Self {
            t,
            pc,
            hub,
            c_rows: Vec::new(),
        }
    }

    fn feed(&mut self, b: &[u8]) {
        self.feed_with(b, true);
    }

    /// `engine_marks: false` hides the engine's marks from the capture
    /// (forcing a disagreement).
    fn feed_with(&mut self, b: &[u8], engine_marks: bool) {
        self.t.advance(b);
        let mut marks = Vec::new();
        for e in self.t.drain_events() {
            if let crabitty_vt_core::Event::PromptMark { kind, row, .. } = e {
                if kind == PromptKind::OutputStart {
                    self.c_rows.push(row);
                }
                marks.push((kind, row));
            }
        }
        if !engine_marks {
            marks.clear();
        }
        let s = self.t.size();
        self.pc.feed(b, (s.cols, s.rows), &marks);
    }

    fn feed_chunks(&mut self, b: &[u8], n: usize) {
        for c in b.chunks(n) {
            self.feed(c);
        }
    }

    /// Binds every C mark seen to ids 1, 2, 3, ….
    fn bind_all(&self) -> Vec<bool> {
        self.c_rows
            .iter()
            .enumerate()
            .map(|(i, r)| self.pc.bind(*r, i as u64 + 1))
            .collect()
    }

    /// Everything ready, every command counted as begun.
    fn take_all(&self) -> Taken {
        let mut out = Taken::default();
        let mut id = 1000;
        loop {
            let mut b = Budget {
                bytes: usize::MAX,
                events: 10_000,
            };
            let t = self.pc.take(&mut b, &|_| true, &mut || {
                id += 1;
                id
            });
            if t.events.is_empty() && t.finished.is_empty() {
                return out;
            }
            out.events.extend(t.events);
            out.finished.extend(t.finished);
        }
    }
}

fn small(head: u32, tail: u32) -> CaptureOptions {
    CaptureOptions {
        head_bytes: head,
        tail_bytes: tail,
        keep_fullscreen: false,
        unmarked: false,
    }
}

/// The data of `capture`, joined, with the cut (if any) between.
type Parts = (Vec<u8>, Option<(u64, Vec<u8>)>, Vec<u8>);

fn parts(events: &[CaptureEvent], capture: u64) -> Parts {
    let (mut head, mut cut, mut tail) = (Vec::new(), None, Vec::new());
    for e in events {
        match e {
            CaptureEvent::Data {
                capture: c, bytes, ..
            } if *c == capture => {
                if cut.is_some() {
                    tail.extend_from_slice(bytes);
                } else {
                    head.extend_from_slice(bytes);
                }
            }
            CaptureEvent::Cut {
                capture: c,
                skipped,
                sgr,
                ..
            } if *c == capture => cut = Some((*skipped, sgr.clone())),
            _ => {}
        }
    }
    (head, cut, tail)
}

fn osc(k: &str) -> Vec<u8> {
    format!("\x1b]133;{k}\x07").into_bytes()
}

fn command(out: &[u8], exit: i32) -> Vec<u8> {
    let mut v = osc("A");
    v.extend_from_slice(b"$ ");
    v.extend_from_slice(&osc("B"));
    v.extend_from_slice(b"make\r\n");
    v.extend_from_slice(&osc("C"));
    v.extend_from_slice(out);
    v.extend_from_slice(&osc(&format!("D;{exit}")));
    v
}

// ------------------------------------------------------------- scanner

/// The scanner's marks of `bytes` fed in pieces split at `cuts`.
fn marks_of(bytes: &[u8], cuts: &[usize]) -> Vec<(PromptKind, Option<i32>, u64, u64)> {
    let mut s = Scanner::new(ScanConfig::default(), 0);
    let mut out = Vec::new();
    let mut at = 0;
    for &c in cuts.iter().chain(std::iter::once(&bytes.len())) {
        let c = c.clamp(at, bytes.len());
        s.scan(&bytes[at..c], &mut out);
        at = c;
    }
    out.iter()
        .filter_map(|f| match f {
            Found::Mark(m) => Some((m.kind, m.exit, m.before, m.after)),
            Found::Alt { .. } => None,
        })
        .collect()
}

/// The engine's marks of `bytes` (kind and exit).
fn engine_marks(bytes: &[u8]) -> Vec<(PromptKind, Option<i32>)> {
    let mut t = terminal();
    t.advance(bytes);
    t.drain_events()
        .filter_map(|e| match e {
            crabitty_vt_core::Event::PromptMark {
                kind, exit_code, ..
            } => Some((kind, exit_code)),
            _ => None,
        })
        .collect()
}

#[test]
fn marks_are_found_in_any_split() {
    let mut stream = Vec::new();
    stream.extend_from_slice(&command(b"hello \xe2\x94\x80\r\n\x1b[31mred\x1b[m\r\n", 0));
    // ST terminators, a long exit, leading zeros, a sign, extra fields.
    stream.extend_from_slice(b"\x1b]133;A;cl=m\x1b\\$ \x1b]0133;B\x1b\\x\r\n");
    stream.extend_from_slice(b"\x1b]133;C\x1b\\out\r\n\x1b]133;D;-12;aid=3\x07");
    // Not marks: a wrong kind, 6 digits, no `;`, an aborted OSC, CAN.
    stream.extend_from_slice(b"\x1b]133;E\x07\x1b]000133;A\x07\x1b]133\x07");
    stream.extend_from_slice(b"\x1b]133;C\x1b[m\x1b]133;D\x18\x07");
    // C1 code points (UTF-8 encoded) are dropped inside the OSC.
    stream.extend_from_slice(b"\x1b]133;\xc2\x85C\x07tail\r\n");
    // On the alternate screen marks are no marks.
    stream.extend_from_slice(b"\x1b[?1049h\x1b]133;D;1\x07\x1b[?1049l");
    stream.extend_from_slice(b"\x1b]133;D;+7\x07");
    let whole = marks_of(&stream, &[]);
    let kinds: Vec<_> = whole.iter().map(|m| (m.0, m.1)).collect();
    assert_eq!(
        kinds,
        engine_marks(&stream),
        "the scanner agrees with the engine"
    );
    assert_eq!(whole.len(), 10, "{kinds:?}");
    // Every split in two, and one byte at a time.
    for cut in 0..=stream.len() {
        assert_eq!(marks_of(&stream, &[cut]), whole, "split at {cut}");
    }
    let every: Vec<usize> = (0..stream.len()).collect();
    assert_eq!(marks_of(&stream, &every), whole);
    // An OSC longer than the engine accepts is no mark.
    let mut long = b"\x1b]133;D;0;".to_vec();
    long.extend(std::iter::repeat_n(b'x', 300));
    long.push(0x07);
    let cfg = ScanConfig {
        osc_max: 256,
        c1_execute: false,
    };
    let mut s = Scanner::new(cfg, 0);
    let mut out = Vec::new();
    s.scan(&long, &mut out);
    assert!(out.is_empty());
}

// ------------------------------------------------------------- head and tail

/// Lines of text, numbered, `n` bytes or a little more.
fn lines(n: usize) -> Vec<u8> {
    let mut v = Vec::new();
    let mut i = 0;
    while v.len() < n {
        v.extend_from_slice(format!("line {i:06} of the build output\r\n").as_bytes());
        i += 1;
    }
    v
}

#[test]
fn head_tail_cut_at_ground_state() {
    let mut f = Feeder::new(small(4096, 4096));
    let out = lines(100_000);
    let stream = command(&out, 0);
    f.feed_chunks(&stream, 1000);
    assert_eq!(f.bind_all(), vec![true]);
    let t = f.take_all();
    let (head, cut, tail) = parts(&t.events, 1);
    assert!(head.len() <= 4096 && !head.is_empty(), "{}", head.len());
    assert!(head.ends_with(b"\r\n"), "the head ends at a line end");
    assert!(out.starts_with(&head));
    let (skipped, _) = cut.expect("a cut");
    assert!(tail.len() <= 4096 && !tail.is_empty());
    assert!(out.ends_with(&tail));
    assert!(
        tail.starts_with(b"line "),
        "the tail starts at a line start"
    );
    assert_eq!(
        head.len() as u64 + skipped + tail.len() as u64,
        out.len() as u64
    );
    assert_eq!(t.finished, vec![(1, out.len() as u64)]);
    assert_eq!(f.hub.kept_bytes(), 0, "everything given back");
}

#[test]
fn a_cut_never_splits_an_escape_or_a_character() {
    // Colour, wide characters and long sequences everywhere, no newline
    // for long stretches.
    let mut out = Vec::new();
    for i in 0..4000 {
        out.extend_from_slice(format!("\x1b[38;5;{}m", i % 256).as_bytes());
        out.extend_from_slice("ü─漢字".as_bytes());
        if i % 97 == 0 {
            out.extend_from_slice(b"\x1b]8;;https://example.com/a\x1b\\link\x1b]8;;\x1b\\");
        }
        if i % 500 == 0 {
            out.extend_from_slice(b"\r\n");
        }
    }
    for chunk in [1, 7, 333, 4096] {
        let mut f = Feeder::new(small(4096, 4096));
        f.feed_chunks(&command(&out, 0), chunk);
        f.bind_all();
        let (head, cut, tail) = parts(&f.take_all().events, 1);
        assert!(cut.is_some());
        // Each part alone leaves a fresh engine at ground.
        for part in [&head, &tail] {
            let mut t = terminal();
            t.advance(part);
            assert!(Engine::at_ground(&t), "chunk {chunk}");
            assert!(std::str::from_utf8(part).is_ok(), "whole characters");
        }
        // The tail starts where the whole stream is at ground.
        let at = out.len() - tail.len();
        let mut s = Scanner::new(ScanConfig::default(), 0);
        s.scan(&out[..at], &mut Vec::new());
        assert!(s.at_ground(), "chunk {chunk}");
    }
}

/// The colours of the bottom `n` rows.
fn colours(t: &Terminal, n: u16) -> Vec<Vec<crabitty_vt_core::Color>> {
    let rows = t.size().rows;
    (rows - n..rows)
        .map(|r| {
            (0..20)
                .map(|c| {
                    Engine::cell(t, r, c)
                        .map(|x| x.style.fg)
                        .unwrap_or_default()
                })
                .collect()
        })
        .collect()
}

#[test]
fn sgr_prefix_restores_colour_after_cut() {
    let mut out = b"\x1b[1;31m".to_vec();
    out.extend_from_slice(&lines(20_000));
    out.extend_from_slice(b"\x1b[32mgreen now\r\n");
    out.extend_from_slice(&lines(3000));
    let mut f = Feeder::new(small(4096, 4096));
    f.feed_chunks(&command(&out, 0), 512);
    f.bind_all();
    let (head, cut, tail) = parts(&f.take_all().events, 1);
    let (_, sgr) = cut.expect("a cut");
    assert!(sgr.len() <= MAX_SGR_BYTES);
    let mut cut_replay = terminal();
    cut_replay.advance(&head);
    cut_replay.advance(b"\x1b[m\r\n-- cut --\r\n");
    cut_replay.advance(&sgr);
    cut_replay.advance(&tail);
    let mut full = terminal();
    full.advance(&out);
    assert_eq!(colours(&cut_replay, 10), colours(&full, 10));
    assert_ne!(
        colours(&full, 2)[0][0],
        crabitty_vt_core::Color::Default,
        "the tail rows are coloured"
    );
}

#[test]
fn alt_screen_collapsed_to_marker() {
    let mut out = b"before\r\n".to_vec();
    out.extend_from_slice(b"\x1b[?1049h\x1b[Hfull screen\x1b[2J");
    out.extend(std::iter::repeat_n(b'x', 5000));
    out.extend_from_slice(b"\x1b[?1049l");
    out.extend_from_slice(b"after\r\n");
    let mut f = Feeder::new(small(64 * 1024, 4096));
    f.feed_chunks(&command(&out, 0), 100);
    f.bind_all();
    let t = f.take_all();
    let (head, cut, _) = parts(&t.events, 1);
    assert!(cut.is_none());
    // The switches are not kept: the kept bytes stay on the primary
    // screen, and the marker says where the program ran.
    assert_eq!(head, b"before\r\nafter\r\n");
    let order: Vec<&str> = t
        .events
        .iter()
        .filter_map(|e| match e {
            CaptureEvent::Data { .. } => Some("data"),
            CaptureEvent::Fullscreen { .. } => Some("fullscreen"),
            _ => None,
        })
        .collect();
    assert_eq!(order, ["data", "fullscreen", "data"]);
    let spans: Vec<_> = t
        .events
        .iter()
        .filter_map(|e| match e {
            CaptureEvent::Fullscreen { bytes, .. } => Some(*bytes),
            _ => None,
        })
        .collect();
    assert_eq!(spans.len(), 1);
    assert!(spans[0] >= 5000);
}

#[test]
fn alt_screen_kept_when_asked() {
    let mut out = b"\x1b[?1049h".to_vec();
    out.extend(std::iter::repeat_n(b'x', 3000));
    out.extend_from_slice(b"\x1b[?1049l");
    let mut f = Feeder::new(CaptureOptions {
        keep_fullscreen: true,
        ..small(64 * 1024, 4096)
    });
    f.feed(&command(&out, 0));
    f.bind_all();
    let t = f.take_all();
    assert_eq!(parts(&t.events, 1).0, out);
    assert!(
        !t.events
            .iter()
            .any(|e| matches!(e, CaptureEvent::Fullscreen { .. }))
    );
}

#[test]
fn prompt_and_echo_are_not_kept() {
    let mut f = Feeder::new(small(64 * 1024, 4096));
    f.feed(&command(b"only this\r\n", 3));
    // The next prompt and a typed line, no command yet.
    f.feed(b"\x1b]133;A\x07secret-prompt$ \x1b]133;B\x07typed");
    f.bind_all();
    let t = f.take_all();
    let all: Vec<u8> = t
        .events
        .iter()
        .filter_map(|e| match e {
            CaptureEvent::Data { bytes, .. } => Some(bytes.clone()),
            _ => None,
        })
        .flatten()
        .collect();
    assert_eq!(all, b"only this\r\n");
}

#[test]
fn a_superseded_command_closes_its_segment() {
    let mut f = Feeder::new(small(64 * 1024, 4096));
    let mut s = osc("C");
    s.extend_from_slice(b"first\r\n");
    s.extend_from_slice(&osc("C"));
    s.extend_from_slice(b"second\r\n");
    s.extend_from_slice(&osc("D;0"));
    f.feed_chunks(&s, 3);
    assert_eq!(f.bind_all(), vec![true, true]);
    let t = f.take_all();
    assert_eq!(parts(&t.events, 1).0, b"first\r\n");
    assert_eq!(parts(&t.events, 2).0, b"second\r\n");
    assert_eq!(t.finished, vec![(1, 7), (2, 8)]);
}

#[test]
fn unmarked_pane_is_kept_as_slices() {
    let mut f = Feeder::new(CaptureOptions {
        unmarked: true,
        ..small(4096, 4096)
    });
    f.feed(b"plain shell $ ls\r\nfile\r\n");
    // Not old enough to close yet.
    f.pc.tick(Instant::now() + Duration::from_secs(10));
    assert!(
        f.take_all()
            .events
            .iter()
            .all(|e| !matches!(e, CaptureEvent::SliceEnd { .. }))
    );
    // Over a minute old and idle for two seconds: it closes.
    f.pc.tick(Instant::now() + SLICE_MIN_AGE + SLICE_IDLE);
    let t = f.take_all();
    let end = t.events.iter().find_map(|e| match e {
        CaptureEvent::SliceEnd { capture, total, .. } => Some((*capture, *total)),
        _ => None,
    });
    assert_eq!(end, Some((1001, 24)));
    // The next output opens the next slice.
    f.feed(b"more\r\n");
    f.pc.tick(Instant::now() + SLICE_MAX_AGE);
    let t = f.take_all();
    assert!(matches!(t.events.first(), Some(CaptureEvent::Slice { .. })));
    assert_eq!(parts(&t.events, 1001).0, b"more\r\n");
}

#[test]
fn first_mark_ends_slices_for_good() {
    let mut f = Feeder::new(CaptureOptions {
        unmarked: true,
        ..small(4096, 4096)
    });
    f.feed(b"before integration\r\n");
    f.feed(&command(b"out\r\n", 0));
    f.feed(b"after the end, outside any command\r\n");
    f.bind_all();
    f.pc.tick(Instant::now() + SLICE_MAX_AGE);
    let t = f.take_all();
    let slices = t
        .events
        .iter()
        .filter(|e| matches!(e, CaptureEvent::Slice { .. }))
        .count();
    assert_eq!(slices, 1, "{:?}", t.events);
    assert_eq!(parts(&t.events, 1).0, b"out\r\n");
}

#[test]
fn memory_cap_gives_lost_marker() {
    let mut f = Feeder::with_cap(small(64 * 1024, 64 * 1024), 16 * 1024);
    let out = lines(50_000);
    f.feed_chunks(&command(&out, 0), 1000);
    assert!(f.hub.kept_bytes() <= 16 * 1024);
    f.bind_all();
    let t = f.take_all();
    let lost: u64 = t
        .events
        .iter()
        .filter_map(|e| match e {
            CaptureEvent::Lost {
                capture: Some(1),
                bytes,
                ..
            } => Some(*bytes),
            _ => None,
        })
        .sum();
    let kept = parts(&t.events, 1).0.len() as u64;
    assert!(lost > 0);
    assert_eq!(kept + lost, out.len() as u64);
    assert_eq!(t.finished, vec![(1, out.len() as u64)]);
}

#[test]
fn stalled_consumer_never_blocks_feed() {
    // Nobody takes. 1 GiB of output in commands and between them.
    let hub = CaptureHub::with_cap(small(1 << 20, 1 << 20), Arc::new(NoSink), 8 << 20);
    let t = terminal();
    let pc = PaneCapture::new(PaneId(1), hub.clone(), &EngineView::of(&t));
    let text = lines(60 * 1024);
    let mut chunk = osc("C");
    chunk.extend_from_slice(&text);
    chunk.extend_from_slice(&osc("D;0"));
    let start = Instant::now();
    let mut fed = 0usize;
    let mut row = 0;
    while fed < 1 << 30 {
        // The engine's marks, as it would report them.
        let marks = [
            (PromptKind::OutputStart, RowId(row)),
            (PromptKind::CommandEnd, RowId(row + 1)),
        ];
        row += 2;
        pc.feed(&chunk, (80, 24), &marks);
        fed += chunk.len();
        assert!(hub.kept_bytes() <= 8 << 20);
    }
    let st = lock(&pc.inner);
    assert!(st.queue.len() <= MAX_WAITING);
    assert!(
        st.queue.iter().filter(|(_, e)| e.unbound()).count() <= MAX_UNBOUND,
        "unbound segments are bounded"
    );
    // Not a timing test: it just finished.
    let _ = start.elapsed();
}

// ------------------------------------------------------------- joining

#[test]
fn segment_binds_to_its_command() {
    let mut f = Feeder::new(small(64 * 1024, 4096));
    f.feed(&command(b"one\r\n", 0));
    f.feed(&command(b"two\r\n", 1));
    let rows = f.c_rows.clone();
    // Bound in order by the engine side; ids are the engine's.
    assert!(f.pc.bind(rows[0], 41));
    assert!(f.pc.bind(rows[1], 42));
    // Not again.
    assert!(!f.pc.bind(rows[1], 43));
    let begun = |c: u64| c == 41;
    let mut b = Budget {
        bytes: usize::MAX,
        events: 100,
    };
    let t = f.pc.take(&mut b, &begun, &mut || 0);
    assert_eq!(parts(&t.events, 41).0, b"one\r\n");
    assert!(parts(&t.events, 42).0.is_empty(), "42 waits for its begin");
    assert!(f.pc.ahead_of(43) && !f.pc.ahead_of(42));
    let t = f.take_all();
    assert_eq!(parts(&t.events, 42).0, b"two\r\n");
}

#[test]
fn a_mark_only_one_side_saw_attaches_nothing() {
    // The scanner saw a C the engine did not report.
    let mut f = Feeder::new(small(64 * 1024, 4096));
    f.feed_with(&command(b"secret\r\n", 0), false);
    assert_eq!(f.pc.mismatches(), 1);
    assert!(!f.pc.bind(f.c_rows[0], 9), "nothing to bind");
    let t = f.take_all();
    assert!(parts(&t.events, 9).0.is_empty());
    assert!(
        t.events.iter().any(|e| matches!(
            e,
            CaptureEvent::Lost {
                capture: None,
                bytes: 8,
                ..
            }
        )),
        "{:?}",
        t.events
    );
    // The engine reported a C the scanner did not see (here: capture
    // switched on after the mark was parsed): nothing binds either, and
    // the next command still binds to its own output.
    let mut f = Feeder::new(small(64 * 1024, 4096));
    f.t.advance(&osc("C"));
    let early = match f.t.drain_events().last() {
        Some(crabitty_vt_core::Event::PromptMark { row, .. }) => row,
        other => panic!("{other:?}"),
    };
    f.feed(b"out of the early one\r\n");
    f.feed(&osc("D;0"));
    f.feed(&command(b"mine\r\n", 0));
    assert!(!f.pc.bind(early, 5));
    assert!(f.pc.bind(*f.c_rows.last().unwrap(), 6));
    assert_eq!(parts(&f.take_all().events, 6).0, b"mine\r\n");
}
