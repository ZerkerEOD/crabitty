//! Capture: the scanner against the engine, head and tail, joining,
//! bounds (`docs/specs/plugins.md` section 26).

use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_vt_core::grid::{PromptKind, RowId};
use crabitty_vt_core::{Config, Engine, Size, Terminal};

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
/// then the capture gets the chunk and what the engine recorded.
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
        let mut t = terminal();
        let pc = PaneCapture::new(PaneId(7), hub.clone(), &EngineView::of(&t));
        t.set_capture(true);
        Self {
            t,
            pc,
            hub,
            c_rows: Vec::new(),
        }
    }

    fn feed(&mut self, b: &[u8]) {
        let s = self.t.size();
        self.t.advance(b);
        let _ = self.t.drain_events().count();
        for m in self.t.capture_marks().0 {
            if let CaptureMark::Prompt {
                kind: PromptKind::OutputStart,
                row,
                ..
            } = m
            {
                self.c_rows.push(*row);
            }
        }
        self.pc.feed(b, &Chunk::of(&self.t, (s.cols, s.rows)));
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

// ------------------------------------------------------------- the engine's record

/// The engine's record of `bytes` fed in pieces split at `cuts`: marks
/// with the offset after them, from the start of `bytes`.
fn marks_of(bytes: &[u8], cuts: &[usize]) -> Vec<(PromptKind, Option<i32>, usize)> {
    let mut t = terminal();
    t.set_capture(true);
    let mut out = Vec::new();
    let mut at = 0;
    for &c in cuts.iter().chain(std::iter::once(&bytes.len())) {
        let c = c.clamp(at, bytes.len());
        t.advance(&bytes[at..c]);
        let (list, overflow) = t.capture_marks();
        assert!(!overflow);
        for m in list {
            if let CaptureMark::Prompt {
                kind,
                exit_code,
                after,
                ..
            } = *m
            {
                out.push((kind, exit_code, at + after));
            }
        }
        at = c;
    }
    out
}

/// The engine's marks of `bytes` (kind and exit), from its events.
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
    stream.extend_from_slice(b"\x1b]133;A;cl=m\x1b\\$ \x1b]0133;B\x1b\\x\r\n");
    stream.extend_from_slice(b"\x1b]133;C\x1b\\out\r\n\x1b]133;D;-12;aid=3\x07");
    stream.extend_from_slice(b"\x1b]133;E\x07\x1b]000133;A\x07\x1b]133\x07");
    stream.extend_from_slice(b"\x1b]133;C\x1b[m\x1b]133;D\x18\x07");
    stream.extend_from_slice(b"\x1b]133;\xc2\x85C\x07tail\r\n");
    stream.extend_from_slice(b"\x1b[?1049h\x1b]133;D;1\x07\x1b[?1049l");
    stream.extend_from_slice(b"\x1b]133;D;+7\x07");
    let whole = marks_of(&stream, &[]);
    let kinds: Vec<_> = whole.iter().map(|m| (m.0, m.1)).collect();
    assert_eq!(
        kinds,
        engine_marks(&stream),
        "the record is the engine's own"
    );
    assert_eq!(whole.len(), 10, "{kinds:?}");
    // The offset after each mark is just after its terminator.
    for m in &whole {
        assert!(matches!(stream[m.2 - 1], 0x07 | b'\\'), "{m:?}");
    }
    for cut in 0..=stream.len() {
        assert_eq!(marks_of(&stream, &[cut]), whole, "split at {cut}");
    }
    let every: Vec<usize> = (0..stream.len()).collect();
    assert_eq!(marks_of(&stream, &every), whole);
}

#[test]
fn nothing_is_recorded_for_offsets_while_capture_is_off() {
    let mut t = terminal();
    let stream = command(b"out\r\n", 0);
    t.advance(&stream);
    assert_eq!(t.capture_marks(), (&[][..], false));
    t.set_capture(true);
    t.advance(&stream);
    assert_eq!(t.capture_marks().0.len(), 4);
    t.advance(b"plain text");
    assert!(t.capture_marks().0.is_empty(), "each call starts afresh");
    t.set_capture(false);
    t.advance(&stream);
    assert_eq!(t.capture_marks(), (&[][..], false));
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
    assert!(out.starts_with(&head));
    let (skipped, _) = cut.expect("a cut");
    assert!(tail.len() <= 4096 && !tail.is_empty());
    assert!(out.ends_with(&tail));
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
        let mut t = terminal();
        t.advance(&out[..at]);
        assert!(Engine::at_ground(&t), "chunk {chunk}");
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
fn the_tail_starts_at_a_checkpoint_with_the_engines_colours() {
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
        // The engine's record, as it would make it.
        let c = osc("C").len();
        let marks = [
            CaptureMark::Prompt {
                kind: PromptKind::OutputStart,
                row: RowId(row),
                exit_code: None,
                signed: false,
                before: Some(0),
                after: c,
            },
            CaptureMark::Prompt {
                kind: PromptKind::CommandEnd,
                row: RowId(row + 1),
                exit_code: Some(0),
                signed: false,
                before: Some(c + text.len()),
                after: chunk.len(),
            },
        ];
        row += 2;
        pc.feed(
            &chunk,
            &Chunk {
                size: (80, 24),
                marks: &marks,
                overflow: false,
                last_ground: None,
                ground: Some((crabitty_vt_core::Style::default(), false)),
            },
        );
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
    // More marks in one chunk than the engine keeps: the rest of the chunk
    // is not followed, its command gets nothing.
    let mut f = Feeder::new(small(64 * 1024, 4096));
    let mut s = Vec::new();
    for _ in 0..70 {
        s.extend_from_slice(&osc("B"));
    }
    s.extend_from_slice(&command(b"secret\r\n", 0));
    f.feed(&s);
    assert_eq!(f.pc.overflows(), 1);
    assert!(f.c_rows.is_empty(), "the C mark is beyond what was kept");
    let t = f.take_all();
    assert!(
        t.events
            .iter()
            .all(|e| !matches!(e, CaptureEvent::Data { .. })),
        "{:?}",
        t.events
    );
    // A C mark parsed before capture was switched on: nothing binds, and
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

/// A switch to the alternate screen forgets its own bytes from a ring
/// that has wrapped: the memory given back is what the ring had reserved,
/// so many switches do not leave the head's bytes unaccounted (the fuzz
/// target found the pump releasing more than was held).
#[test]
fn switches_in_a_wrapped_tail_give_back_only_what_was_held() {
    let mut out = Vec::new();
    for i in 0..400 {
        out.extend_from_slice(format!("line {i:05} of output\r\n").as_bytes());
    }
    for _ in 0..1500 {
        out.extend_from_slice(b"x\r\n\x1b[?1049h\x1b[?1049l");
    }
    out.extend_from_slice(b"end\r\n");
    let mut f = Feeder::new(small(4096, 4096));
    f.feed_chunks(&command(&out, 0), 100);
    f.bind_all();
    let t = f.take_all();
    let (head, cut, tail) = parts(&t.events, 1);
    assert!(head.starts_with(b"line 00000"));
    assert!(cut.is_some());
    assert!(tail.ends_with(b"end\r\n"));
    assert_eq!(f.hub.kept_bytes(), 0, "everything given back");
}

// ------------------------------------------- panes the terminal connected

fn data_of(events: &[CaptureEvent]) -> Vec<(u64, Vec<u8>)> {
    let mut out: Vec<(u64, Vec<u8>)> = Vec::new();
    for e in events {
        if let CaptureEvent::Data { capture, bytes, .. } = e {
            match out.last_mut() {
                Some((c, b)) if c == capture => b.extend_from_slice(bytes),
                _ => out.push((*capture, bytes.clone())),
            }
        }
    }
    out
}

fn slices(events: &[CaptureEvent]) -> Vec<u64> {
    events
        .iter()
        .filter_map(|e| match e {
            CaptureEvent::Slice { capture, .. } => Some(*capture),
            _ => None,
        })
        .collect()
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// Broken, this shows the prompt and the echo between two commands of a
/// pane the terminal connected with ssh lost (a host could then hide
/// output there behind marks of its own), a command's output kept twice,
/// or an ordinary pane starting to keep its prompts.
#[test]
fn a_connected_pane_keeps_what_lies_between_commands() {
    for via in [true, false] {
        let mut f = Feeder::new(small(64 * 1024, 4096));
        f.pc.set_via(via);
        f.feed(&command(b"out one\r\n", 0));
        f.feed(b"\x1b]133;A\x07host$ \x1b]133;B\x07ls\r\n");
        let mut second = osc("C");
        second.extend_from_slice(b"out two\r\n");
        second.extend_from_slice(&osc("D;0"));
        f.feed(&second);
        assert_eq!(f.bind_all(), vec![true, true]);
        f.pc.close();
        let t = f.take_all();
        let data = data_of(&t.events);
        assert_eq!(parts(&t.events, 1).0, b"out one\r\n", "via={via}");
        assert_eq!(parts(&t.events, 2).0, b"out two\r\n", "via={via}");
        let between: Vec<&(u64, Vec<u8>)> = data.iter().filter(|(c, _)| *c > 2).collect();
        if via {
            assert_eq!(slices(&t.events).len(), 1, "{:?}", t.events);
            assert_eq!(between.len(), 1);
            let b = &between[0].1;
            assert!(contains(b, b"host$ ") && contains(b, b"ls\r\n"), "{b:?}");
            assert!(!contains(b, b"out "), "a command's output kept twice");
        } else {
            assert!(slices(&t.events).is_empty(), "{:?}", t.events);
            assert!(between.is_empty());
        }
    }
}

/// Broken, this shows output after a forged end mark in a connected pane
/// stored nowhere: a hostile host could print `OSC 133 ; D` and then
/// anything, and the log would hold none of it.
#[test]
fn a_forged_end_does_not_hide_what_follows() {
    let mut f = Feeder::new(small(64 * 1024, 4096));
    f.pc.set_via(true);
    let mut s = osc("C");
    s.extend_from_slice(b"real\r\n");
    s.extend_from_slice(&osc("D;0"));
    s.extend_from_slice(b"hidden after a forged end\r\n");
    f.feed_chunks(&s, 5);
    assert_eq!(f.bind_all(), vec![true]);
    f.pc.close();
    let t = f.take_all();
    assert_eq!(parts(&t.events, 1).0, b"real\r\n");
    let rest: Vec<u8> = data_of(&t.events)
        .into_iter()
        .filter(|(c, _)| *c != 1)
        .flat_map(|(_, b)| b)
        .collect();
    assert_eq!(rest, b"hidden after a forged end\r\n");
}

/// Broken, this shows a connected pane without marks kept as one long
/// slice although the person pressed Enter (each command line should start
/// its own entry), a cut while a full-screen program shows, or an ordinary
/// pane cut at Enter.
#[test]
fn enter_cuts_a_connected_pane_without_marks() {
    let opts = CaptureOptions {
        unmarked: true,
        ..small(4096, 4096)
    };
    let mut f = Feeder::new(opts);
    f.pc.set_via(true);
    f.feed(b"host$ ");
    f.pc.enter_typed();
    f.feed(b"ls\r\nfile\r\nhost$ ");
    f.pc.enter_typed();
    f.feed(b"pwd\r\n/home\r\n");
    // A full-screen program: an Enter there is no command line.
    f.feed(b"\x1b[?1049hvi screen");
    f.pc.enter_typed();
    f.feed(b"more of vi\x1b[?1049l");
    f.pc.close();
    let t = f.take_all();
    let got: Vec<Vec<u8>> = data_of(&t.events).into_iter().map(|(_, b)| b).collect();
    assert_eq!(slices(&t.events).len(), 3, "{:?}", t.events);
    assert_eq!(got[0], b"host$ ");
    assert_eq!(got[1], b"ls\r\nfile\r\nhost$ ");
    assert!(got[2].starts_with(b"pwd\r\n/home\r\n"), "{:?}", got[2]);

    // An ordinary pane: Enter cuts nothing.
    let mut f = Feeder::new(opts);
    f.feed(b"local$ ");
    f.pc.enter_typed();
    f.feed(b"ls\r\n");
    f.pc.close();
    assert_eq!(slices(&f.take_all().events).len(), 1);
}

/// Broken, this shows a host's flood of command starts followed one by one
/// (each a record, the log flooded), or the output of the commands not
/// followed kept nowhere.
#[test]
fn a_flood_of_marks_goes_to_slices() {
    let mut f = Feeder::new(small(64 * 1024, 4096));
    f.pc.set_via(true);
    let n = MAX_MARKS_PER_SECOND as usize + 5;
    let mut s = Vec::new();
    for i in 0..n {
        s.extend_from_slice(&osc("C"));
        s.extend_from_slice(format!("out {i}\r\n").as_bytes());
        s.extend_from_slice(&osc("D;0"));
    }
    f.feed(&s);
    let bound = f.bind_all();
    assert_eq!(bound.len(), n);
    let followed = MAX_MARKS_PER_SECOND as usize;
    assert!(bound[..followed].iter().all(|b| *b), "{bound:?}");
    assert!(bound[followed..].iter().all(|b| !*b), "{bound:?}");
    f.pc.close();
    let t = f.take_all();
    for i in 0..followed {
        assert_eq!(
            parts(&t.events, i as u64 + 1).0,
            format!("out {i}\r\n").as_bytes()
        );
    }
    let rest: Vec<u8> = data_of(&t.events)
        .into_iter()
        .filter(|(c, _)| *c > n as u64)
        .flat_map(|(_, b)| b)
        .collect();
    for i in followed..n {
        assert!(contains(&rest, format!("out {i}\r\n").as_bytes()), "{i}");
    }

    // An ordinary pane follows every mark (the rule is for connected
    // panes only).
    let mut f = Feeder::new(small(64 * 1024, 4096));
    f.feed(&s);
    assert!(f.bind_all().iter().all(|b| *b));
}

/// Broken, this shows the flood rule counting more or less than a second,
/// stopping at 20 starts instead of after them, never giving the count of
/// starts not followed, or giving it twice.
#[test]
fn the_flood_rule_counts_one_second() {
    let ms = |n: u64| Duration::from_millis(n);
    let t0 = Instant::now();
    let mut f = MarkFlood::default();
    for i in 0..u64::from(MAX_MARKS_PER_SECOND) {
        assert!(f.start(t0 + ms(i * 10)), "{i}");
    }
    assert!(!f.flooding(t0 + ms(300)));
    assert!(!f.start(t0 + ms(400)), "the 21st start in the second");
    assert!(f.flooding(t0 + ms(999)));
    assert!(!f.start(t0 + ms(900)));
    assert_eq!(f.take_ended(t0 + ms(950)), None, "not while it lasts");
    assert_eq!(f.take_ended(t0 + ms(1000)), Some(2));
    assert_eq!(f.take_ended(t0 + ms(1100)), None, "told once");
    assert!(f.start(t0 + ms(1000)), "the next second is followed");
    // Twenty a second, every second, is never a flood.
    let mut f = MarkFlood::default();
    for i in 0..100u64 {
        assert!(f.start(t0 + ms(i * 50)), "{i}");
    }
}

// ------------------------------------------------------------- entries under a command

/// The secret a pane's shell signs its marks with in these tests.
const KEY: &str = "0123456789abcdef0123456789abcdef";

/// A mark signed with [`KEY`].
fn signed(k: &str) -> Vec<u8> {
    format!("\x1b]133;{k};k={KEY}\x07").into_bytes()
}

/// A typed `ssh host` in a shell that signs, a host that marks by itself:
/// banner, one remote command, `exit`, then the local end.
fn ssh_session() -> Vec<u8> {
    let mut s = signed("A");
    s.extend_from_slice(b"$ ");
    s.extend_from_slice(&signed("B"));
    s.extend_from_slice(b"ssh host\r\n");
    s.extend_from_slice(&signed("C"));
    s.extend_from_slice(b"banner\r\n");
    s.extend_from_slice(&osc("A"));
    s.extend_from_slice(b"host$ ");
    s.extend_from_slice(&osc("B"));
    s.extend_from_slice(b"ls\r\n");
    s.extend_from_slice(&osc("C"));
    s.extend_from_slice(b"remote out\r\n");
    s.extend_from_slice(&osc("D;0"));
    s.extend_from_slice(&osc("A"));
    s.extend_from_slice(b"host$ exit\r\nclosed\r\n");
    s.extend_from_slice(&signed("D;0"));
    s
}

/// Broken, this shows the output of an entry under a running command kept
/// twice (in the entry and in the command), the bytes between entries
/// lost (a program could hide output behind marks of its own), or a pane
/// whose shell does not sign changed by the rule.
#[test]
fn an_entry_keeps_its_own_output_and_the_command_leaves_it_out() {
    let mut f = Feeder::new(small(64 * 1024, 4096));
    f.t.set_mark_key(Some(KEY.as_bytes()));
    f.feed_chunks(&ssh_session(), 7);
    assert_eq!(f.bind_all(), vec![true, true], "the command and its entry");
    f.pc.close();
    let t = f.take_all();
    assert_eq!(parts(&t.events, 1).0, b"banner\r\n", "the command's own");
    assert_eq!(parts(&t.events, 2).0, b"remote out\r\n", "the entry's own");
    assert!(!slices(&t.events).is_empty(), "{:?}", t.events);
    let rest: Vec<u8> = data_of(&t.events)
        .into_iter()
        .filter(|(c, _)| *c > 2)
        .flat_map(|(_, b)| b)
        .collect();
    for want in [&b"host$ "[..], b"ls\r\n", b"exit\r\n", b"closed\r\n"] {
        assert!(contains(&rest, want), "{want:?} in {rest:?}");
    }
    assert!(
        !contains(&rest, b"remote out"),
        "an entry's output kept twice"
    );
    assert!(
        !contains(&rest, b"banner"),
        "the command's output kept twice"
    );

    // The same stream in a pane without the secret: every mark is
    // followed as before (the host's prompt start ends the command), and
    // nothing is kept between commands.
    let mut f = Feeder::new(small(64 * 1024, 4096));
    f.feed_chunks(&ssh_session(), 7);
    assert_eq!(f.bind_all(), vec![true, true]);
    f.pc.close();
    let t = f.take_all();
    assert_eq!(parts(&t.events, 1).0, b"banner\r\n");
    assert_eq!(parts(&t.events, 2).0, b"remote out\r\n");
    assert!(slices(&t.events).is_empty(), "{:?}", t.events);
}

/// Broken, this shows more than twenty entries a second under a running
/// command each kept as an entry, or the output of those not followed
/// lost instead of kept between entries.
#[test]
fn a_flood_of_entries_goes_to_slices() {
    let mut f = Feeder::new(small(64 * 1024, 4096));
    f.t.set_mark_key(Some(KEY.as_bytes()));
    let n = MAX_MARKS_PER_SECOND as usize + 5;
    // One chunk per entry, as a reader gets them: the whole flood in one
    // chunk holds more marks than the engine records for one chunk
    // (`MAX_CAPTURE_MARKS`), and an overflowed chunk is not followed at
    // all, which is another rule than the one tested here.
    f.feed(&signed("C"));
    for i in 0..n {
        let mut s = osc("A");
        s.extend_from_slice(&osc("C"));
        s.extend_from_slice(format!("out {i}\r\n").as_bytes());
        s.extend_from_slice(&osc("D;0"));
        f.feed(&s);
    }
    f.feed(&signed("D;0"));
    assert_eq!(f.pc.overflows(), 0, "no chunk overflowed");
    let bound = f.bind_all();
    assert_eq!(bound.len(), n + 1);
    let followed = MAX_MARKS_PER_SECOND as usize;
    assert!(bound[..=followed].iter().all(|b| *b), "{bound:?}");
    assert!(bound[followed + 1..].iter().all(|b| !*b), "{bound:?}");
    f.pc.close();
    let t = f.take_all();
    for i in 0..followed {
        assert_eq!(
            parts(&t.events, i as u64 + 2).0,
            format!("out {i}\r\n").as_bytes()
        );
    }
    let rest: Vec<u8> = data_of(&t.events)
        .into_iter()
        .filter(|(c, _)| *c > n as u64 + 1)
        .flat_map(|(_, b)| b)
        .collect();
    for i in followed..n {
        assert!(contains(&rest, format!("out {i}\r\n").as_bytes()), "{i}");
    }
}
