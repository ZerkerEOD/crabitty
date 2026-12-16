//! The terminal's echo of typed keys left out of what a pane hands to its
//! recording and capture taps (`crate::echo`), and nothing else changed.
//!
//! Three kinds of tests:
//! - pure ones (every system): leaving ranges out of a chunk, moving the
//!   capture's mark offsets, following the prompt marks, the recording's
//!   offsets;
//! - a pane over a test source with holes put in its way (every system):
//!   the recording and the capture lose exactly those bytes while the
//!   screen and the record ring keep them;
//! - real programs on a real terminal (Linux and macOS), and on Windows a
//!   real console whose writer marks nothing.
//!
//! The real-terminal tests on Linux and macOS need the echo model (the
//! ledger that turns writes into expected echo): before it exists they
//! fail where echo must be left out, and pass where nothing may change.

use std::ops::Range;
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};

use crabitty_session_proto::records::TAG_DATA;
use crabitty_vt_core::Terminal;
use crabitty_vt_core::config::EngineRole;
use crabitty_vt_core::grid::{PromptKind, RowId};

use super::echo_cut::{clean, keep, phase_after, prompt_mark, shift, shift_marks};
use super::{Pane, PaneEvent, PaneSource, lock};
use crate::Waker;
use crate::capture::{Budget, CaptureHub, CaptureMark, CaptureOptions, PaneCapture};
use crate::echo::{Phase, PromptMark};
use crate::layout::PaneId;
use crate::plugins::{CaptureEvent, CaptureSink, RecordSink};
use crate::stream::RingConfig;
use crate::stream::tests::split;
use crate::tap::Tap;

/// The setting is one switch for the whole process: tests that depend on
/// it hold this shared, the test that turns it off holds it alone.
static HIDE_SWITCH: RwLock<()> = RwLock::new(());

struct Quietly;
impl Waker for Quietly {
    fn wake(&self) {}
}

/// Every byte a recording got, and whether each piece started where the
/// one before ended.
#[derive(Default)]
struct Tape {
    bytes: Mutex<Vec<u8>>,
    /// (offset, length) of each piece.
    pieces: Mutex<Vec<(u64, usize)>>,
    gaps: Mutex<u32>,
}

impl RecordSink for Tape {
    fn bytes(&self, _: PaneId, offset: u64, data: &[u8]) {
        let mut b = lock(&self.bytes);
        if offset != b.len() as u64 {
            *lock(&self.gaps) += 1;
        }
        lock(&self.pieces).push((offset, data.len()));
        b.extend_from_slice(data);
    }
}

impl Tape {
    fn on(pane: &Pane) -> Arc<Self> {
        let tape = Arc::new(Self::default());
        pane.set_record_output(PaneId(1), Some(tape.clone()));
        tape
    }

    fn get(&self) -> Vec<u8> {
        lock(&self.bytes).clone()
    }
}

struct NoReady;
impl CaptureSink for NoReady {}

/// A pane's capture as a host's pump takes it: every command is bound as
/// its output-start mark arrives, and every data byte is kept here.
struct Captured {
    cap: Arc<PaneCapture>,
    /// Every data byte: of commands and of output outside any command.
    data: Vec<u8>,
    /// The data bytes of commands alone (bound at their output-start mark).
    commands: Vec<u8>,
    next: u64,
    slices: u64,
}

impl Captured {
    /// Output outside any command gets ids above this; commands count up
    /// from 1.
    const FIRST_SLICE: u64 = 1_000_000;

    fn on(pane: &Pane) -> Self {
        let hub = CaptureHub::new(CaptureOptions::default(), Arc::new(NoReady));
        let cap = pane
            .set_capture_output(PaneId(1), Some(&hub))
            .expect("capture on");
        Self {
            cap,
            data: Vec::new(),
            commands: Vec::new(),
            next: 0,
            slices: Self::FIRST_SLICE,
        }
    }

    /// Takes the pane's events (binding commands) and what is captured.
    fn pump(&mut self, pane: &Pane) {
        while let Some(e) = pane.try_event() {
            if let PaneEvent::Engine(crabitty_vt_core::Event::PromptMark {
                kind: PromptKind::OutputStart,
                row,
                ..
            }) = e
            {
                self.next += 1;
                pane.bind_capture(row, self.next);
            }
        }
        let mut budget = Budget {
            bytes: 1 << 20,
            events: 4096,
        };
        let slices = &mut self.slices;
        let taken = self.cap.take(&mut budget, &|_| true, &mut || {
            *slices += 1;
            *slices
        });
        for e in taken.events {
            if let CaptureEvent::Data { capture, bytes, .. } = e {
                self.data.extend_from_slice(&bytes);
                if capture <= Self::FIRST_SLICE {
                    self.commands.extend_from_slice(&bytes);
                }
            }
        }
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn count(hay: &[u8], needle: &[u8]) -> usize {
    hay.windows(needle.len()).filter(|w| *w == needle).count()
}

fn shown(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).escape_debug().to_string()
}

/// The text of every row of the pane's screen, one line per row.
fn screen(pane: &Pane) -> String {
    let t = pane.lock();
    (0..t.size().rows)
        .filter_map(|r| t.grid().active_row(r).map(|row| row.text()))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Every data record of a streamed pane's ring, in order.
fn ring_data(pane: &Pane) -> Vec<u8> {
    let s = pane.stream().expect("a streamed pane");
    split(
        &s.read_from(0, usize::MAX)
            .expect("the ring still holds it all"),
    )
    .into_iter()
    .filter(|r| r.1 == TAG_DATA)
    .flat_map(|r| r.2)
    .collect()
}

/// The length of every data record of a streamed pane's ring, in order:
/// the pieces the output was read in, for a failure's message.
#[cfg(unix)]
fn ring_cuts(pane: &Pane) -> Vec<usize> {
    let s = pane.stream().expect("a streamed pane");
    split(
        &s.read_from(0, usize::MAX)
            .expect("the ring still holds it all"),
    )
    .into_iter()
    .filter(|r| r.1 == TAG_DATA)
    .map(|r| r.2.len())
    .collect()
}

#[track_caller]
fn until(what: &str, done: impl FnMut() -> bool) {
    until_or(what, done, String::new);
}

/// [`until`], and on a timeout what `seen` says is added to the message
/// (what the test had by then; never a secret that must stay out of logs).
#[track_caller]
fn until_or(what: &str, mut done: impl FnMut() -> bool, seen: impl Fn() -> String) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {what}{}",
            seen()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The last `n` bytes of `bytes`, shown.
#[cfg(unix)]
fn tail(bytes: &[u8], n: usize) -> String {
    shown(&bytes[bytes.len().saturating_sub(n)..])
}

// ------------------------------------------------------------ pure parts

/// Broken, this shows the recording and the capture leaving out different
/// bytes: a range out of order, overlapping, empty or past the end is kept
/// by one and dropped by the other.
#[test]
fn ranges_the_taps_cannot_both_honour_are_dropped() {
    let five = 5;
    let mut h = vec![
        2..4,
        3..5,
        five..five,
        6..8,
        7..9,
        9..12,
        7..10,
        8..10,
        10..11,
    ];
    clean(&mut h, 11);
    // In order, touching is not overlapping.
    assert_eq!(h, vec![2..4, 6..8, 8..10, 10..11]);
    let mut h = one(0..11);
    clean(&mut h, 11);
    assert_eq!(h, one(0..11));
    let mut h = one(0..12);
    clean(&mut h, 11);
    assert!(h.is_empty());
}

/// One range in a list.
fn one(r: Range<usize>) -> Vec<Range<usize>> {
    vec![r]
}

/// Broken, this shows the capture getting the wrong bytes (a hole kept, or
/// a byte beside it lost) or an offset that no longer points where the
/// engine said: before, between and after holes, and inside one.
#[test]
fn a_chunk_without_its_holes_and_offsets_moved_to_match() {
    let chunk = b"0123456789abcdef";
    let holes = vec![0..2, 5..7, 14..16];
    let mut out = Vec::new();
    keep(chunk, &holes, &mut out);
    assert_eq!(out, b"234789abcd");
    let mut whole = Vec::new();
    keep(chunk, &[], &mut whole);
    assert_eq!(whole, chunk);
    // Before every hole, at a hole's start, inside, at its end, between,
    // at the end of the chunk.
    for (o, want) in [
        (0, 0),
        (1, 0),
        (2, 0),
        (3, 1),
        (5, 3),
        (6, 3),
        (7, 3),
        (10, 6),
        (14, 10),
        (15, 10),
        (16, 10),
    ] {
        assert_eq!(shift(o, &holes), want, "offset {o}");
    }
    assert_eq!(shift(9, &[]), 9);
    // What an offset points at is the same byte after the cut.
    for o in [2usize, 3, 4, 7, 8, 13] {
        assert_eq!(out[shift(o, &holes)], chunk[o], "offset {o}");
    }
}

/// Broken, this shows a command's captured output starting or ending in
/// the wrong place once echo before, between or after its marks is cut.
#[test]
fn capture_marks_move_with_the_bytes_before_them() {
    let mut marks = vec![
        CaptureMark::Prompt {
            kind: PromptKind::OutputStart,
            row: RowId(3),
            exit_code: None,
            signed: false,
            before: Some(4),
            after: 10,
        },
        CaptureMark::Screen {
            alternate: true,
            before: None,
            after: 20,
        },
        CaptureMark::Prompt {
            kind: PromptKind::CommandEnd,
            row: RowId(4),
            exit_code: Some(0),
            signed: false,
            before: Some(30),
            after: 40,
        },
    ];
    shift_marks(&mut marks, &[0..2, 12..15, 41..45]);
    assert_eq!(
        marks,
        vec![
            CaptureMark::Prompt {
                kind: PromptKind::OutputStart,
                row: RowId(3),
                exit_code: None,
                signed: false,
                before: Some(2),
                after: 8,
            },
            CaptureMark::Screen {
                alternate: true,
                before: None,
                after: 15,
            },
            CaptureMark::Prompt {
                kind: PromptKind::CommandEnd,
                row: RowId(4),
                exit_code: Some(0),
                signed: false,
                before: Some(25),
                after: 35,
            },
        ]
    );
}

/// Broken, this shows the ledger told the wrong place in the shell's
/// cycle: a command line judged as output (its typed line lost) or output
/// judged as a command line (a password kept).
#[test]
fn the_prompt_marks_move_the_phase() {
    assert_eq!(
        prompt_mark(PromptKind::PromptStart),
        PromptMark::PromptStart
    );
    assert_eq!(
        prompt_mark(PromptKind::CommandStart),
        PromptMark::CommandStart
    );
    assert_eq!(
        prompt_mark(PromptKind::OutputStart),
        PromptMark::OutputStart
    );
    assert_eq!(prompt_mark(PromptKind::CommandEnd), PromptMark::CommandEnd);
    assert_eq!(phase_after(Phase::Unknown, &[]), Phase::Unknown);
    assert_eq!(phase_after(Phase::Output, &[]), Phase::Output);
    assert_eq!(
        phase_after(Phase::Unknown, &[PromptMark::PromptStart]),
        Phase::Prompt
    );
    assert_eq!(
        phase_after(
            Phase::Ended,
            &[PromptMark::PromptStart, PromptMark::CommandStart]
        ),
        Phase::CommandLine
    );
    assert_eq!(
        phase_after(Phase::CommandLine, &[PromptMark::OutputStart]),
        Phase::Output
    );
    assert_eq!(
        phase_after(
            Phase::CommandLine,
            &[PromptMark::OutputStart, PromptMark::CommandEnd]
        ),
        Phase::Ended
    );
}

/// Broken, this shows a recording whose offsets count the bytes left out
/// (a reader sees a gap where nothing is missing) or that records a chunk
/// that was all echo.
#[test]
fn a_recording_without_holes_counts_the_bytes_it_kept() {
    let tap = Tap::default();
    let tape = Arc::new(Tape::default());
    tap.set_record(PaneId(1), Some(tape.clone()));
    tap.record_parts(b"abc", &[]);
    tap.record_parts(b"0123456789", &[2..4, 6..7]);
    tap.record_parts(b"echo", &one(0..4));
    tap.record(b"xy");
    // Ranges out of order or past the end are ignored.
    tap.record_parts(b"QRS", &[2..3, 0..1, 1..9]);
    assert_eq!(tape.get(), b"abc0145789xyQR");
    assert_eq!(*lock(&tape.pieces), vec![(0, 3), (3, 7), (10, 2), (12, 2)]);
    assert_eq!(*lock(&tape.gaps), 0);
}

// ------------------------------------- a pane with holes put in its way

/// A source that takes input and does nothing.
struct Nowhere;
impl PaneSource for Nowhere {
    fn write(&self, _: Vec<u8>) {}
    fn resize(&self, _: crabitty_pty::WinSize) {}
    fn terminate(&self) {}
    fn engine_role(&self) -> EngineRole {
        EngineRole::Owner
    }
}

/// Broken, this shows the cut reaching what must stay whole (the screen,
/// the record ring that session clients replay) or missing a tap: the
/// recording and the stored command output must lose exactly the bytes
/// named, and the command's output must still be cut at its marks.
#[test]
fn holes_leave_the_recording_and_the_capture_and_nothing_else() {
    let (pane, mut input) = Pane::from_source_streamed(
        Terminal::new(Default::default()),
        Arc::new(Nowhere),
        Arc::new(Quietly),
        RingConfig::default(),
    );
    let tape = Tape::on(&pane);
    let mut cap = Captured::on(&pane);
    let prompt = b"\x1b]133;A\x07$ \x1b]133;B\x07ls\r\n\x1b]133;C\x07";
    let chunk = [&prompt[..], b"SECRET\r\nout\r\n\x1b]133;D;0\x07"].concat();
    let secret = find(&chunk, b"SECRET\r\n").expect("in the chunk");
    input.inject_echo_holes(one(secret..secret + 8));
    input.feed(&chunk);
    // The next chunk, without holes, whole.
    input.feed(b"\x1b]133;A\x07$ ");
    cap.pump(&pane);
    until("the command's output to be captured", || {
        cap.pump(&pane);
        find(&cap.data, b"out\r\n").is_some()
    });

    let mut want = chunk.clone();
    want.drain(secret..secret + 8);
    want.extend_from_slice(b"\x1b]133;A\x07$ ");
    assert_eq!(shown(&tape.get()), shown(&want));
    assert_eq!(*lock(&tape.gaps), 0);
    // The command's stored output is cut at its marks and has lost the
    // same bytes; what came before the command (the prompt and the command
    // line, stored as output outside any command) is whole.
    assert_eq!(shown(&cap.commands), shown(b"out\r\n"));
    assert_eq!(
        shown(&cap.data),
        shown(b"\x1b]133;A\x07$ \x1b]133;B\x07ls\r\nout\r\n")
    );
    // The screen and the ring keep the echo.
    assert!(screen(&pane).contains("SECRET"), "{}", screen(&pane));
    let ring = ring_data(&pane);
    assert!(find(&ring, &chunk).is_some(), "{}", shown(&ring));
}

/// Broken, this shows a restored pane's saved text treated as program
/// output: it moved the output position (every later echo would be looked
/// for in the wrong place) or was cut.
#[test]
fn the_prelude_is_not_output_and_is_never_cut() {
    let (pane, mut input) = Pane::from_source(
        Terminal::new(Default::default()),
        Arc::new(Nowhere),
        Arc::new(Quietly),
    );
    let tape = Tape::on(&pane);
    input.inject_echo_holes(one(0..3));
    input.feed_prelude(b"saved\r\n");
    assert_eq!(input.echo.pos, 0);
    assert_eq!(tape.get(), b"saved\r\n");
    // The holes wait for the program's first chunk.
    input.feed(b"abcdef");
    assert_eq!(input.echo.pos, 6);
    assert_eq!(tape.get(), b"saved\r\ndef");
}

// ---------------------------------- real programs, Linux and macOS

#[cfg(unix)]
mod real {
    use super::*;
    use std::ffi::OsString;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    use crate::PaneOptions;

    /// The secret of the typed-ahead cases.
    const SECRET: &[u8] = b"Zq7mWx3kPv9Lt";

    /// A private home and private XDG folders for a test's program: a test
    /// must never read or write the real ones.
    struct Home(PathBuf);

    /// Every script waits for its gate file before it does anything: the
    /// test puts the recording and the capture on the pane first, then
    /// makes the file, so that they get the program's output from its
    /// first byte (a run showed a program's first line written before the
    /// recording was on).
    const GATE: &str = "while [ ! -e \"$GO\" ]; do sleep 0.02; done; ";

    impl Home {
        fn new() -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let n = NEXT.fetch_add(1, Ordering::SeqCst);
            let dir = std::env::temp_dir().join(format!("echo-{}-{n}", std::process::id()));
            for sub in ["config", "data", "state", "cache", "run"] {
                std::fs::create_dir_all(dir.join(sub)).expect("private home");
            }
            Self(dir)
        }

        /// `program args` with nothing of our environment and no history
        /// file: a line a test types must never reach anyone's history.
        fn options(&self, program: &str, args: &[&str], extra: &[(&str, &str)]) -> PaneOptions {
            let var = |k: &str, v: PathBuf| (OsString::from(k), Some(v.into_os_string()));
            let mut env = vec![
                var("PATH", "/usr/local/bin:/usr/bin:/bin".into()),
                var("HOME", self.0.clone()),
                var("HISTFILE", "/dev/null".into()),
                var("TERM", "xterm-256color".into()),
                var("XDG_CONFIG_HOME", self.0.join("config")),
                var("XDG_DATA_HOME", self.0.join("data")),
                var("XDG_STATE_HOME", self.0.join("state")),
                var("XDG_CACHE_HOME", self.0.join("cache")),
                var("XDG_RUNTIME_DIR", self.0.join("run")),
            ];
            for (k, v) in extra {
                env.push((OsString::from(k), Some(OsString::from(v))));
            }
            PaneOptions {
                command: crabitty_pty::Command {
                    program: program.into(),
                    args: args.iter().map(Into::into).collect(),
                    cwd: Some(self.0.clone()),
                    inherit_env: false,
                    env,
                    ..Default::default()
                },
                size: crabitty_pty::WinSize {
                    cols: 80,
                    rows: 24,
                    pixel_width: 0,
                    pixel_height: 0,
                },
                engine: Default::default(),
            }
        }

        /// `/bin/sh -c script` on a streamed pane (its record ring is the
        /// whole stream) with a recording on it from the script's first
        /// byte.
        fn sh(&self, script: &str) -> (Pane, Arc<Tape>) {
            self.sh_with(script, &[])
        }

        /// [`Home::sh`] with more variables.
        fn sh_with(&self, script: &str, extra: &[(&str, &str)]) -> (Pane, Arc<Tape>) {
            let (pane, gate) = self.held(script, extra);
            let tape = Tape::on(&pane);
            std::fs::write(gate, b"").expect("the gate file");
            (pane, tape)
        }

        /// [`Home::sh`] with a capture on the pane too.
        fn sh_captured(&self, script: &str) -> (Pane, Arc<Tape>, Captured) {
            let (pane, gate) = self.held(script, &[]);
            let tape = Tape::on(&pane);
            let cap = Captured::on(&pane);
            std::fs::write(gate, b"").expect("the gate file");
            (pane, tape, cap)
        }

        /// The pane of `script`, which waits until the file named is made.
        fn held(&self, script: &str, extra: &[(&str, &str)]) -> (Pane, PathBuf) {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let gate = self
                .0
                .join(format!("go-{}", NEXT.fetch_add(1, Ordering::SeqCst)));
            let go = gate.to_string_lossy().into_owned();
            let mut vars = vec![("GO", go.as_str())];
            vars.extend_from_slice(extra);
            let pane = Pane::spawn_streamed(
                self.options("/bin/sh", &["-c", &format!("{GATE}{script}")], &vars),
                Arc::new(Quietly),
                RingConfig::default(),
            )
            .expect("spawn");
            (pane, gate)
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn hide_on() -> std::sync::RwLockReadGuard<'static, ()> {
        HIDE_SWITCH.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn saw_exit(pane: &Pane) -> bool {
        while let Some(e) = pane.try_event() {
            if matches!(e, PaneEvent::Exited(_)) {
                return true;
            }
        }
        false
    }

    /// Whether `program` is on the test's path.
    fn installed(program: &str) -> bool {
        std::process::Command::new("/bin/sh")
            .args(["-c", &format!("command -v {program} >/dev/null")])
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .status()
            .is_ok_and(|s| s.success())
    }

    /// Waits until the recording is the end of the stream the pane read
    /// (a chunk is in the ring before it is recorded) and holds `holding`.
    #[track_caller]
    fn recording_is_the_stream(pane: &Pane, tape: &Tape, holding: &[u8]) {
        until_or(
            "the recording to equal the stream",
            || {
                let t = tape.get();
                find(&t, holding).is_some() && ring_data(pane).ends_with(&t)
            },
            || {
                let t = tape.get();
                format!(
                    ": holds {:?}: {}; the recording ends {}; the stream ends {}",
                    shown(holding),
                    find(&t, holding).is_some(),
                    tail(&t, 160),
                    tail(&ring_data(pane), 160)
                )
            },
        );
        assert_eq!(*lock(&tape.gaps), 0);
    }

    /// One run of a password typed ahead of its prompt.
    struct Ahead {
        pane: Pane,
        tape: Arc<Tape>,
        cap: Captured,
    }

    /// Case 1. A password typed while a command still runs, before it
    /// turns echo off and reads it: the terminal echoes it at once. Broken,
    /// this shows the password in the recording or in the stored output of
    /// some of the 50 runs (ten at a time, so the echo races the program's
    /// output under load); the screen must show it in every run (if it does
    /// not, the keys came too late and the run tested nothing).
    #[test]
    fn a_password_typed_ahead_stays_out_of_recordings_and_stored_output() {
        let _hide = hide_on();
        let home = Home::new();
        let script = "printf '\\033]133;C\\007'; sleep 1; stty -echo; read pw; stty echo; \
                      printf 'len=%s\\n' \"${#pw}\"; printf '\\033]133;D;0\\007'; sleep 10";
        let mut leaks = Vec::new();
        for wave in 0..5 {
            let mut runs: Vec<Ahead> = (0..10)
                .map(|_| {
                    let (pane, tape, cap) = home.sh_captured(script);
                    Ahead { pane, tape, cap }
                })
                .collect();
            for r in &mut runs {
                until("the command to start", || {
                    r.cap.pump(&r.pane);
                    find(&r.tape.get(), b"\x1b]133;C\x07").is_some()
                });
            }
            std::thread::sleep(Duration::from_millis(200));
            for r in &runs {
                let mut line = SECRET.to_vec();
                line.push(b'\n');
                r.pane.write(line);
            }
            for (i, r) in runs.iter_mut().enumerate() {
                until("the command to end", || {
                    r.cap.pump(&r.pane);
                    find(&r.cap.data, b"len=13").is_some()
                        && find(&r.tape.get(), b"\x1b]133;D;0\x07").is_some()
                });
                let s = screen(&r.pane);
                assert!(
                    s.contains(std::str::from_utf8(SECRET).unwrap()),
                    "run {wave}.{i}: the keys arrived after echo was off: {s}"
                );
                let tape = r.tape.get();
                if find(&tape, SECRET).is_some() || find(&r.cap.data, SECRET).is_some() {
                    leaks.push(format!(
                        "run {wave}.{i}: recording {} stored {}",
                        shown(&tape),
                        shown(&r.cap.data)
                    ));
                }
                assert!(find(&tape, b"len=13").is_some(), "{}", shown(&tape));
                let (matched, abandoned) = r.pane.echo_counters();
                if matched != 1 || abandoned != 0 {
                    println!("echo: wave {wave}: matched {matched} abandoned {abandoned}");
                }
                r.pane.terminate();
            }
        }
        assert!(
            leaks.is_empty(),
            "{} of 50 leaked:\n{}",
            leaks.len(),
            leaks.join("\n")
        );
    }

    /// Case 2. `cat` in cooked mode: the terminal echoes each line, then
    /// cat prints it. Broken, this shows the echo recorded (a line twice,
    /// the erased `b` or the erase's `\b \b`, the `^C`), or cat's own output
    /// taken for echo (a line missing).
    #[test]
    fn the_echo_of_lines_typed_into_cat_is_left_out_and_cats_output_kept() {
        let _hide = hide_on();
        let home = Home::new();
        let (pane, tape) = home.sh("printf ready; exec cat");
        until("cat", || tape.get().ends_with(b"ready"));
        pane.write(b"hello\n".to_vec());
        until("the echo and cat's line on the screen", || {
            screen(&pane).matches("hello").count() == 2
        });

        pane.write(b"ab\x7fc\n".to_vec());
        until("cat's second line", || {
            find(&tape.get(), b"ac\r\n").is_some()
        });
        // Everything before cat's second line is recorded by now (the
        // echo of a line comes before cat prints it), kept or not.
        let t = tape.get();
        assert_eq!(count(&t, b"hello"), 1, "{}", shown(&t));
        assert!(!t.contains(&b'b'), "{}", shown(&t));
        assert!(find(&t, b"\x08 \x08").is_none(), "{}", shown(&t));
        assert!(!t.contains(&0x7f), "{}", shown(&t));

        pane.write(b"\x03".to_vec());
        until("cat to end", || saw_exit(&pane));
        let t = tape.get();
        assert!(find(&t, b"^C").is_none(), "{}", shown(&t));
        assert_eq!(shown(&t), shown(b"readyhello\r\nac\r\n"));
    }

    /// Case 3. A program that draws what is typed itself (raw mode, echo
    /// off; an editor). Broken, this shows its output cut although the
    /// terminal echoed nothing: the recording is no longer the stream.
    #[test]
    fn a_program_that_shows_keys_itself_is_recorded_as_it_wrote() {
        let _hide = hide_on();
        let home = Home::new();
        let (pane, tape) = home.sh("stty raw -echo; printf ready; exec cat");
        until("cat", || tape.get().ends_with(b"ready"));
        pane.write(b"abc\r".to_vec());
        pane.write(b"defg".to_vec());
        recording_is_the_stream(&pane, &tape, b"readyabc\rdefg");
        pane.terminate();

        if !installed("vim") {
            println!("skipped: vim is not installed, the editor half did not run");
            return;
        }
        let (pane, tape) = home.sh("exec vim -u NONE -N -n");
        until("vim to draw", || tape.get().len() > 100);
        std::thread::sleep(Duration::from_millis(300));
        pane.write(b"ihello there\x1b".to_vec());
        until("the text on the screen", || {
            screen(&pane).contains("hello there")
        });
        // Compared while the editor still runs with echo off. The keys
        // that end it are another case: the editor turns echo back on as
        // it leaves, and a write that falls in that instant is read with
        // echo off before it and on after it, so what the editor drew of
        // those keys may be taken for their echo (`echo.rs`, "One that
        // may never come"); a loaded machine showed that here.
        recording_is_the_stream(&pane, &tape, b"hello there");
        pane.write(b":q!\r".to_vec());
        until("vim to end", || saw_exit(&pane));
    }

    /// Case 4. A shell with a line editor shows the command line itself
    /// (echo off); a shell without one reads it with echo on between its
    /// prompt marks B and C. Broken, this shows the command line cut from
    /// the recording in either.
    #[test]
    fn a_command_line_is_kept_with_and_without_a_line_editor() {
        let _hide = hide_on();
        let home = Home::new();
        if installed("bash") {
            // The prompt travels under another name: where `sh` is bash,
            // a script's shell drops `PS1` from what it passes on (two
            // runs showed bash's own prompt here).
            let (pane, tape) = home.sh_with(
                "exec env \"PS1=$PROMPT\" bash --norc --noprofile -i",
                &[("PROMPT", "\x1b]133;A\x07$ \x1b]133;B\x07")],
            );
            until_or(
                "the prompt",
                || find(&tape.get(), b"\x1b]133;B\x07").is_some(),
                || format!("; the recording: {}", tail(&tape.get(), 400)),
            );
            pane.write(b"echo hi-$((40+2))\r".to_vec());
            // The next prompt: the line editor has the terminal again (echo
            // off) before it draws it.
            until("the command's output and the next prompt", || {
                let t = tape.get();
                find(&t, b"hi-42").is_some() && count(&t, b"\x1b]133;B\x07") >= 2
            });
            pane.write(b"exit\r".to_vec());
            until_or(
                "bash to end",
                || saw_exit(&pane),
                || {
                    format!(
                        "; the recording: {}; the screen: {:?}",
                        tail(&tape.get(), 400),
                        screen(&pane)
                    )
                },
            );
            recording_is_the_stream(&pane, &tape, b"echo hi-$((40+2))");
        } else {
            println!("skipped: bash is not installed, the line-editor half did not run");
        }

        let (pane, tape) = home.sh(
            "printf '\\033]133;A\\007$ \\033]133;B\\007'; read line; sleep 0.3; \
             printf '\\033]133;C\\007'; printf 'got=%s\\n' \"$line\"; \
             printf '\\033]133;D;0\\007'; sleep 10",
        );
        until("the prompt", || {
            find(&tape.get(), b"\x1b]133;B\x07").is_some()
        });
        pane.write(b"typed-line-xyz\n".to_vec());
        until("the command's output", || {
            find(&tape.get(), b"got=typed-line-xyz").is_some()
        });
        let t = tape.get();
        assert!(
            find(&t, b"\x1b]133;B\x07typed-line-xyz\r\n\x1b]133;C\x07").is_some(),
            "{}",
            shown(&t)
        );
        pane.terminate();
    }

    /// Case 5. A program in raw mode with echo on: the terminal echoes each
    /// key at once, and the program prints what it read. Broken, this shows
    /// the echo recorded (the keys twice) or the program's output cut.
    #[test]
    fn the_echo_of_keys_read_in_raw_mode_with_echo_on_is_left_out() {
        let _hide = hide_on();
        let home = Home::new();
        let (pane, tape) = home.sh(
            "stty -icanon echo; printf ready; dd bs=1 count=3 2>/dev/null; printf done; sleep 10",
        );
        until("dd", || tape.get().ends_with(b"ready"));
        pane.write(b"xyz".to_vec());
        until("dd to end", || tape.get().ends_with(b"done"));
        assert_eq!(screen(&pane).matches("xyz").count(), 2, "{}", screen(&pane));
        assert_eq!(shown(&tape.get()), shown(b"readyxyzdone"));
        pane.terminate();
    }

    /// Case 6. With `hide_typed_echo` off nothing is left out. Broken, this
    /// shows the echo dropped although the setting says to keep it.
    #[test]
    fn with_the_setting_off_the_echo_is_recorded() {
        let _alone = HIDE_SWITCH.write().unwrap_or_else(PoisonError::into_inner);
        struct Back;
        impl Drop for Back {
            fn drop(&mut self) {
                crate::echo::set_hidden(true);
            }
        }
        let _back = Back;
        crate::echo::set_hidden(false);
        let home = Home::new();
        let (pane, tape) = home.sh("printf ready; exec cat");
        until("cat", || tape.get().ends_with(b"ready"));
        pane.write(b"hello\n".to_vec());
        until("cat's line", || count(&tape.get(), b"hello\r\n") == 2);
        assert_eq!(shown(&tape.get()), shown(b"readyhello\r\nhello\r\n"));
        pane.terminate();
    }

    /// 103 lines of 99 bytes: a paste of 10 KiB and a little more. Lower
    /// case letters in no pattern after each line's number, so that no
    /// stretch of one line reads like a stretch of another.
    fn paste_lines() -> Vec<Vec<u8>> {
        let mut x: u32 = 0x2545_f491;
        (0..103)
            .map(|i| {
                let mut l = format!("paste-{i:04}-").into_bytes();
                while l.len() < 99 {
                    x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                    l.push(b'a' + ((x >> 16) % 26) as u8);
                }
                l
            })
            .collect()
    }

    fn pasted(lines: &[Vec<u8>]) -> Vec<u8> {
        let mut paste = Vec::new();
        for l in lines {
            paste.extend_from_slice(l);
            paste.push(b'\n');
        }
        assert!(paste.len() >= 10 * 1024);
        paste
    }

    /// The upper-case bytes of `t`: the program's answers, whole even where
    /// echo kept inside an answer the terminal broke off stands between
    /// their letters.
    fn upper(t: &[u8]) -> Vec<u8> {
        t.iter().copied().filter(u8::is_ascii_uppercase).collect()
    }

    /// Whether `b` can be a byte of the paste (the answers hold none).
    fn paste_byte(b: u8) -> bool {
        b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'
    }

    /// How many runs of the paste's text are missing from the stream: its
    /// bytes of the paste, in order, are the paste with those runs taken
    /// out. `None` when they are not (the stream holds paste text in
    /// another order, which no loss explains).
    fn lost_runs(paste: &[u8], ring: &[u8]) -> Option<usize> {
        let p: Vec<u8> = paste.iter().copied().filter(|&b| paste_byte(b)).collect();
        let s: Vec<u8> = ring.iter().copied().filter(|&b| paste_byte(b)).collect();
        let (mut i, mut runs) = (0, 0);
        let mut j = 0;
        while j < s.len() {
            if p.get(i) == Some(&s[j]) {
                i += 1;
                j += 1;
                continue;
            }
            // Lost here: the stream goes on where its next bytes (twelve,
            // or what is left) stand in the paste. Where another loss
            // follows within those, fewer bytes place it: the first place
            // they stand at is never past the real one, so a wrong guess
            // only counts one run more.
            let skip = [12, 6, 3, 1].into_iter().find_map(|n| {
                let next = &s[j..(j + n).min(s.len())];
                (i..p.len()).position(|x| p[x..].starts_with(next))
            })?;
            runs += 1;
            i += skip;
        }
        if i < p.len() {
            runs += 1;
        }
        Some(runs)
    }

    /// Case 7. A paste of 10 KiB into a program that answers every line
    /// with a line of its own: the terminal takes the paste in pieces as
    /// the program reads lines, so the echo is broken off in the middle of
    /// lines and the program's answers fall in between. Broken, this shows
    /// part of the paste's echo recorded (a run on Linux showed whole lines
    /// of it once an answer fell inside a line), or an answer cut. A line's
    /// end may be taken from an answer instead of from the echo beside it;
    /// the bytes are the same, so the check counts them and compares the
    /// rest.
    ///
    /// The stream itself need not hold all of the echo: a run on macOS
    /// showed the system dropping part of a large paste's echo when output
    /// is not read as fast as it comes. On macOS the writer therefore waits
    /// for the echo of each piece of the paste to be read before it writes
    /// the next; where every one of those waits ended with the echo read
    /// (the pacing held), the stream must hold all of the echo and the
    /// recording is checked exactly, so a loss the pacing did not prevent
    /// fails the test. Where the stream holds all of the echo, the
    /// recording holds the answers and nothing of the paste. Where it lost
    /// some (Linux never has; macOS where a wait ran out), the echo after
    /// each loss is found again once four of its bytes have come together,
    /// so a few bytes of it can be kept there (usually at most three; more
    /// where many parts were lost and lines that begin alike let it pick
    /// the wrong line for a while): the recording must still hold every
    /// answer in order, and at most 32 bytes of the paste and one newline
    /// more or less per run lost. A matcher that lost its place for good
    /// would keep whole lines of 99 bytes. The test prints whether the
    /// pacing held.
    #[test]
    fn the_echo_of_a_long_paste_is_left_out() {
        long_paste(false);
    }

    /// Case 7 with the writer pacing the paste as it does on macOS, on
    /// every system, so that the pacing runs where the terminal loses no
    /// echo too. Broken, this shows the writer never told that the echo of
    /// a piece was read (its first wait runs out and no piece is counted
    /// as waited for: the parser's wake-up is missing), or the pacing
    /// changing what is left out.
    #[test]
    fn the_echo_of_a_long_paste_the_writer_paces_is_left_out() {
        crate::pane::gated::with_paced_echo(|| long_paste(true));
    }

    /// The writer paces a paste here without being asked (macOS).
    const PACED_HERE: bool = cfg!(target_os = "macos");

    /// The terminal here loses no echo and the reader keeps up with it (a
    /// run showed a long paste's echo whole twenty times in a row).
    const LOSES_NO_ECHO: bool = cfg!(target_os = "linux");

    /// Case 7's body; `paced`: the writer was asked to pace on any system.
    fn long_paste(paced: bool) {
        let _hide = hide_on();
        let home = Home::new();
        // The answers share no character with the paste.
        let (pane, tape) = home.sh("printf READY; while read line; do echo ANSWERED; done");
        until("the program", || tape.get().ends_with(b"READY"));
        let lines = paste_lines();
        let paste = pasted(&lines);
        pane.write(paste.clone());
        let seen = || {
            let (matched, abandoned) = pane.echo_counters();
            format!(
                "; echo: matched {matched} abandoned {abandoned}; the recording ends: {}; \
                 the stream ends: {}",
                tail(&tape.get(), 300),
                tail(&ring_data(&pane), 300)
            )
        };
        // An answer comes after its line's echo: with the last answer
        // recorded, all of the echo went by.
        // The terminal writes an answer's text and its line end as two
        // pieces, so the last answer's letters can be read before its line
        // end (a run showed the recording taken there, one line end
        // short): the wait is for that line end too.
        until_or(
            "every answer",
            || {
                let t = tape.get();
                count(&upper(&t), b"ANSWERED") == lines.len() && t.ends_with(b"\n")
            },
            seen,
        );
        let t = tape.get();
        let ring = ring_data(&pane);
        let Some(lost) = lost_runs(&paste, &ring) else {
            panic!("the stream's paste text is out of order: {}", shown(&ring));
        };
        let (matched, abandoned) = pane.echo_counters();
        let (waited, ran_out) = pane.echo_pacing();
        let on = paced || PACED_HERE;
        let held = on && waited > 0 && ran_out == 0;
        let pacing = match (on, held) {
            (false, _) => "off",
            (true, true) => "held",
            (true, false) => "given up",
        };
        println!(
            "echo: a long paste: matched {matched} abandoned {abandoned}; runs of echo the \
             stream lacks: {lost}; pacing {pacing}: {waited} pieces waited for, {ran_out} \
             waits ran out"
        );
        if paced && LOSES_NO_ECHO {
            // A writer that paces sees the echo of its pieces read.
            assert!(
                waited > 0,
                "no piece was waited for: {ran_out} waits ran out"
            );
        }
        if held {
            assert_eq!(
                lost,
                0,
                "the pacing held, and runs of echo are missing: {}",
                shown(&ring)
            );
        }
        let mut want = b"READY".to_vec();
        for _ in &lines {
            want.extend_from_slice(b"ANSWERED");
        }
        if lost == 0 {
            let text: Vec<u8> = t
                .iter()
                .copied()
                .filter(|b| !matches!(b, b'\r' | b'\n'))
                .collect();
            assert_eq!(
                shown(&text),
                shown(&want),
                "the whole recording: {}\nthe stream: {}\nread in pieces of: {:?}",
                shown(&t),
                shown(&ring),
                ring_cuts(&pane)
            );
            assert_eq!(
                count(&t, b"\n"),
                lines.len(),
                "the recording: {}\nthe stream: {}\nread in pieces of: {:?}",
                shown(&t),
                shown(&ring),
                ring_cuts(&pane)
            );
        } else {
            assert_eq!(
                shown(&upper(&t)),
                shown(&want),
                "the whole recording: {}",
                shown(&t)
            );
            let kept = t.iter().filter(|&&b| paste_byte(b)).count();
            assert!(
                kept <= 32 * lost,
                "{kept} bytes of the paste kept, {lost} runs lost: {}",
                shown(&t)
            );
            assert!(
                count(&t, b"\n").abs_diff(lines.len()) <= lost,
                "{lost} runs lost: {}",
                shown(&t)
            );
        }
        pane.terminate();
    }

    /// Case 8, an observation and no verdict. The same paste into `cat`,
    /// which prints every line back: the echo and the program's output are
    /// the same bytes, and where the terminal breaks the echo off inside a
    /// line and `cat`'s line follows, nothing in the stream tells which is
    /// which. Two runs (Linux and macOS) showed the recording losing or
    /// keeping a few bytes at such places. The test prints how many lines
    /// came through whole and fails only if the paste did not arrive.
    #[test]
    fn a_paste_a_program_prints_back_is_observed() {
        let _hide = hide_on();
        let home = Home::new();
        let (pane, tape) = home.sh("printf ready; exec cat");
        until("cat", || tape.get().ends_with(b"ready"));
        let lines = paste_lines();
        pane.write(pasted(&lines));
        // cat prints the last line after all of the echo went by, so the
        // stream ends with it.
        let last = [&lines[102][..], b"\r\n"].concat();
        until_or(
            "cat's last line at the end of the stream",
            || ring_data(&pane).ends_with(&last),
            || format!("; the stream ends: {}", tail(&ring_data(&pane), 300)),
        );
        // What was read last is recorded a moment after it is in the ring.
        std::thread::sleep(Duration::from_millis(500));
        let (t, ring) = (tape.get(), ring_data(&pane));
        let whole = lines.iter().filter(|l| count(&t, l) == 1).count();
        let twice = lines.iter().filter(|l| count(&t, l) > 1).count();
        let (matched, abandoned) = pane.echo_counters();
        println!(
            "OBSERVED: a paste printed back: {whole} of {} lines once and whole in the recording, \
             {twice} more than once; the recording holds {} bytes of the stream's {} (cat wrote {}, \
             the echo is as much again); echo: matched {matched} abandoned {abandoned}",
            lines.len(),
            t.len(),
            ring.len(),
            5 + lines.len() * 101
        );
        assert!(t.len() <= ring.len());
        pane.terminate();
    }
}

// --------------------------------------------- a real console, Windows

/// W-3. The Windows console echoes typed keys only inside a line-mode read
/// by a program that asked for it, so the writer marks nothing there.
/// Broken, this shows the writer telling the ledger of writes on Windows,
/// or a recording that differs from the stream the pane read.
#[cfg(windows)]
#[test]
fn on_windows_nothing_is_marked_and_the_recording_is_the_stream() {
    // The pane is kept by a pane host, as the product's panes are: a pane
    // started in this process instead (the host program missing beside
    // the test) fails here with a sentence, never passes unseen.
    let host = windows_host_beside_this_test();
    println!(
        "OBSERVED: the pane host program beside the test: {}",
        host.display()
    );
    let _hide = HIDE_SWITCH.read().unwrap_or_else(PoisonError::into_inner);
    let pane = Pane::spawn_streamed(
        crate::PaneOptions {
            command: crabitty_pty::Command {
                program: "cmd.exe".into(),
                args: vec!["/d".into()],
                inherit_env: true,
                ..Default::default()
            },
            size: crabitty_pty::WinSize {
                cols: 80,
                rows: 24,
                pixel_width: 0,
                pixel_height: 0,
            },
            engine: Default::default(),
        },
        Arc::new(Quietly),
        RingConfig::default(),
    )
    .expect("spawn");
    let hosted = pane.handover_handle().is_ok_and(|h| h.movable());
    if !hosted {
        pane.terminate();
        panic!(
            "the pane was started in this process, not by the pane host {}: \
             the test would not see what the product's panes do",
            host.display()
        );
    }
    let tape = Tape::on(&pane);
    until("the prompt", || tape.get().contains(&b'>'));
    pane.write(b"echo w3-mark\r".to_vec());
    until("the command and its output", || {
        count(&tape.get(), b"w3-mark") >= 2
    });
    until("the recording to equal the stream", || {
        ring_data(&pane).ends_with(&tape.get())
    });
    assert_eq!(*lock(&tape.gaps), 0);
    assert!(
        !pane
            .shared
            .echo_used
            .load(std::sync::atomic::Ordering::Acquire),
        "the writer marked input on Windows"
    );
    pane.terminate();
}

/// The pane host program where a pane of this test process looks for it
/// (`crabitty_pty::hosted::host_program`: beside the running program): the
/// build puts it one folder up, beside the product's programs (the
/// workflow builds it before the tests), so it is copied down once,
/// through a file of its own renamed into place so that a test process
/// never starts a half-copied program.
#[cfg(windows)]
fn windows_host_beside_this_test() -> std::path::PathBuf {
    let exe = std::env::current_exe().expect("this test's program");
    let deps = exe.parent().expect("the test's folder");
    let name = format!(
        "{}{}",
        crabitty_brand::PANE_HOST_BINARY_NAME,
        std::env::consts::EXE_SUFFIX
    );
    let here = deps.join(&name);
    if !here.is_file()
        && let Some(built) = deps.parent().map(|t| t.join(&name)).filter(|p| p.is_file())
    {
        let part = deps.join(format!("{name}.{}.part", std::process::id()));
        let copied = std::fs::copy(&built, &part).is_ok();
        if !copied || std::fs::rename(&part, &here).is_err() {
            let _ = std::fs::remove_file(&part);
        }
    }
    assert!(
        here.is_file(),
        "the pane host program is not beside the test: {} is missing \
         (build the package {} first)",
        here.display(),
        crabitty_brand::PANE_HOST_BINARY_NAME
    );
    assert_eq!(
        crabitty_pty::hosted::host_program().as_deref(),
        Some(here.as_path()),
        "a pane of this test would not find the pane host program"
    );
    here
}
