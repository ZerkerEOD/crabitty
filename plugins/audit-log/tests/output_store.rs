//! Stored command output: frames written and synced before the records
//! that name them, read back through the bounded reader, sealed per frame
//! when an output key is held, the spool of a running command, budget and
//! age retention, a secondary instance's own folder, the export with
//! output, and the sealed version 1 log going away on the chain.

mod common;

use std::path::Path;
use std::time::Duration;

use common::*;
use crabitty_plugin_audit_log::clock::{DAY_MS, LocalTime, ManualClock};
use crabitty_plugin_audit_log::frames::{self, FrameRef, OutEvent, ReadError};
use crabitty_plugin_audit_log::keys::KeyState;
use crabitty_plugin_audit_log::log::{AuditLog, LogConfig};
use crabitty_plugin_audit_log::okey::{self, OutputKey};
use crabitty_plugin_audit_log::outstore::{self, OutStore};
use crabitty_plugin_audit_log::record::{self, Record};
use crabitty_plugin_audit_log::recorder::{self, Recorder};
use crabitty_plugin_audit_log::service::{Host, Service, folder_summary_at, status_of};
use crabitty_plugin_audit_log::settings::Settings;
use crabitty_plugin_audit_log::store::{DirStore, Failpoint, MemStore, Store};
use crabitty_plugin_audit_log::verify::{self, LinkState, Options};
use crabitty_plugin_rpc::api::WitError;
use crabitty_plugin_rpc::capture::{
    CaptureEvent, CommandBegin, CommandEnd, EndState, FullscreenSpan, HostKind, LostOutput,
    OutputCut, OutputData, PaneResize, RunDetails, SliceBegin, SliceFinish, names,
};
use crabitty_plugin_rpc::value::Value;

const RUN: &str = "00000000000000aa";

/// The stores of one data folder, in memory.
#[derive(Clone)]
struct Rig {
    log: MemStore,
    files: MemStore,
    spool: MemStore,
    clock: ManualClock,
}

impl Rig {
    fn new() -> Self {
        Self {
            log: MemStore::new(),
            files: MemStore::new(),
            spool: MemStore::new(),
            clock: ManualClock::new(T0 + 1000),
        }
    }

    /// A recorder over the rig (format 2), output attached and switched on.
    fn recorder(&self, s: Settings, key: Option<OutputKey>) -> Recorder {
        let (log, recovery) = AuditLog::open(
            Box::new(self.log.clone()),
            Box::new(self.clock.clone()),
            LogConfig::default(),
            Some(signer()),
        )
        .unwrap();
        let mut r = Recorder::new(
            log,
            Box::new(MemStore::new()),
            Box::new(self.clock.clone()),
            s,
        );
        r.start("1.3.0", &recovery, &KeyState::Loaded(signer()));
        let id = r.log.chain_id().unwrap().to_owned();
        let out = OutStore::open(
            Box::new(self.files.clone()),
            Box::new(self.spool.clone()),
            &id,
        )
        .unwrap();
        r.attach_output(out, key, None);
        r.set_capture_active(true);
        r
    }

    fn records(&self) -> Vec<Record> {
        let mut out = Vec::new();
        for (_, data) in segs(&self.log) {
            for l in data.split(|&b| b == b'\n') {
                if let Ok(r) = record::parse_line(l) {
                    out.push(r);
                }
            }
        }
        out
    }

    fn kind(&self, kind: &str) -> Vec<Record> {
        self.records()
            .into_iter()
            .filter(|r| r.kind == kind)
            .collect()
    }

    fn verifies(&self) {
        let r = check(&segs(&self.log), &Options::default());
        assert!(r.ok(), "{r}");
    }

    fn out_files(&self) -> Vec<String> {
        self.files
            .list()
            .unwrap()
            .into_iter()
            .filter(|n| outstore::OutName::parse(n).is_some())
            .collect()
    }
}

fn key() -> OutputKey {
    OutputKey::from_bytes([0x42; 32])
}

fn begin(capture: u64, pane: u64, command: &str) -> CaptureEvent {
    CaptureEvent::Begin(Box::new(CommandBegin {
        capture,
        run: RUN.into(),
        pane,
        tab: 1,
        window: 1,
        cmd: capture,
        command: Some(command.into()),
        cwd: Some("/srv".into()),
        started: T0 + 1000,
        cols: 80,
        rows: 24,
        ..CommandBegin::default()
    }))
}

fn data(capture: u64, ms: u32, bytes: &[u8]) -> CaptureEvent {
    CaptureEvent::Data(OutputData {
        capture,
        pane: 1,
        ms,
        bytes: bytes.to_vec(),
    })
}

fn end(capture: u64, total: u64) -> CaptureEvent {
    CaptureEvent::End(CommandEnd {
        capture,
        pane: 1,
        state: EndState::Finished,
        exit: Some(0),
        finished: T0 + 2000,
        total_bytes: total,
        typed_by: vec![],
    })
}

/// A batch of capture events, then the records their ends hold are
/// written (as two seconds later, or at the pane's next command).
fn cap(r: &mut Recorder, batch: &[CaptureEvent]) {
    r.on_capture(batch);
    r.write_held();
}

/// One command that wrote `out`.
fn command(r: &mut Recorder, capture: u64, out: &[u8]) {
    cap(r, &[begin(capture, 1, "make"), data(capture, 5, out)]);
    cap(r, &[end(capture, out.len() as u64)]);
}

fn last_command(rig: &Rig) -> Record {
    rig.kind("command").pop().expect("a command record")
}

fn data_of(ev: &[OutEvent]) -> Vec<u8> {
    ev.iter()
        .filter_map(|e| match e {
            OutEvent::Data { bytes, .. } => Some(bytes.clone()),
            _ => None,
        })
        .flatten()
        .collect()
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

#[test]
fn a_held_record_keeps_the_chain_order_and_is_written_after_two_seconds() {
    // Command 1's record is held at its end: written before command 2's
    // start record when command 2 starts at once, so each pane's records
    // stay in their order; without a next command, after two seconds.
    let rig = Rig::new();
    let mut r = rig.recorder(Settings::default(), None);
    r.on_capture(&[begin(1, 1, "one"), data(1, 1, b"a\n"), end(1, 2)]);
    assert!(r.holding());
    assert!(rig.kind("command").is_empty(), "held");
    r.on_capture(&[begin(2, 1, "two"), data(2, 1, b"b\n"), end(2, 2)]);
    let order: Vec<(String, u64)> = rig
        .records()
        .into_iter()
        .filter(|x| x.kind == "begin" || x.kind == "command")
        .map(|x| (x.kind.clone(), x.u64("cmd").unwrap_or(0)))
        .collect();
    assert_eq!(
        order,
        [
            ("begin".to_owned(), 1),
            ("command".to_owned(), 1),
            ("begin".to_owned(), 2)
        ]
    );
    // Command 2 waits for a next line that does not come.
    r.tick().unwrap();
    assert_eq!(rig.kind("command").len(), 1);
    rig.clock.advance(recorder::HOLD_MS);
    r.tick().unwrap();
    assert_eq!(rig.kind("command").len(), 2);
    assert!(!r.holding());
    rig.verifies();
}

/// A command of pane `pane` that wrote a line and ended.
fn ran_on(capture: u64, pane: u64) -> Vec<CaptureEvent> {
    vec![
        begin(capture, pane, "make"),
        CaptureEvent::Data(OutputData {
            capture,
            pane,
            ms: 1,
            bytes: b"x\n".to_vec(),
        }),
        CaptureEvent::End(CommandEnd {
            capture,
            pane,
            state: EndState::Finished,
            exit: Some(0),
            finished: T0 + 2000,
            total_bytes: 2,
            typed_by: vec![],
        }),
    ]
}

#[test]
fn every_write_of_a_held_record_names_its_pane() {
    // So an open history tab asks that pane again: at the pane's next
    // command, two seconds on, the pane's close, the limit of records held,
    // and the end.
    use std::collections::BTreeSet;
    let rig = Rig::new();
    let mut r = rig.recorder(Settings::default(), None);
    r.on_capture(&ran_on(1, 1));
    assert!(r.take_released().is_empty(), "held");
    r.on_capture(&[begin(2, 1, "next")]);
    assert_eq!(r.take_released(), BTreeSet::from([1]));
    r.on_capture(&ran_on(3, 2));
    rig.clock.advance(recorder::HOLD_MS);
    r.tick().unwrap();
    assert_eq!(r.take_released(), BTreeSet::from([2]));
    r.on_capture(&ran_on(4, 3));
    r.on_events(&[crabitty_plugin_audit_log::wit::Event::PaneClosed(3)]);
    assert_eq!(r.take_released(), BTreeSet::from([3]));
    // The limit: the oldest of more than it is written.
    for p in 10..10 + recorder::MAX_HELD as u64 + 1 {
        r.on_capture(&ran_on(p, p));
    }
    assert_eq!(r.take_released(), BTreeSet::from([10]));
    r.end("x", true).unwrap();
    assert_eq!(r.take_released().len(), recorder::MAX_HELD);
    rig.verifies();
}

#[test]
fn a_resize_does_not_cut_a_secret_in_two() {
    // The line held goes on across the resize and is stored after it.
    let rig = Rig::new();
    let mut r = rig.recorder(Settings::default(), None);
    cap(
        &mut r,
        &[
            begin(1, 1, "deploy"),
            data(1, 3, b"export GITHUB_TOKEN=Pl0kMi9j"),
            CaptureEvent::Resize(PaneResize {
                capture: 1,
                pane: 1,
                cols: 100,
                rows: 30,
            }),
            data(1, 5, b"Nu8hBy7g\n"),
            end(1, 40),
        ],
    );
    let c = last_command(&rig);
    assert_eq!(c.list("out_redacted"), ["env-assignment:1"]);
    let f = FrameRef::of(&c).unwrap();
    let ev = frames::read_frame(&rig.files, &f, None).unwrap();
    assert_eq!(
        String::from_utf8(data_of(&ev)).unwrap(),
        "export GITHUB_TOKEN=[REDACTED:env-assignment]\n"
    );
    let everything: Vec<u8> = rig
        .out_files()
        .iter()
        .flat_map(|n| rig.files.read(n).unwrap())
        .collect();
    assert!(!contains(&everything, b"Pl0k") && !contains(&everything, b"Nu8h"));
}

#[test]
fn frames_roundtrip() {
    for k in [None, Some(key())] {
        let rig = Rig::new();
        let mut r = rig.recorder(Settings::default(), k.clone());
        cap(
            &mut r,
            &[
                begin(1, 1, "deploy"),
                data(1, 3, b"hello \x1b[32mgreen\x1b[0m\n"),
                data(1, 4, b"export GITHUB_TOKEN=abc"),
                data(1, 5, b"def\n"),
            ],
        );
        cap(
            &mut r,
            &[
                CaptureEvent::Cut(OutputCut {
                    capture: 1,
                    pane: 1,
                    skipped: 100,
                    sgr: b"\x1b[1m".to_vec(),
                }),
                data(1, 9, b"tail\n"),
                CaptureEvent::Fullscreen(FullscreenSpan {
                    capture: 1,
                    pane: 1,
                    ms: 1500,
                    bytes: 4000,
                }),
                CaptureEvent::Resize(PaneResize {
                    capture: 1,
                    pane: 1,
                    cols: 100,
                    rows: 30,
                }),
                CaptureEvent::Lost(LostOutput {
                    pane: 1,
                    capture: Some(1),
                    bytes: 7,
                }),
                end(1, 5000),
            ],
        );
        let c = last_command(&rig);
        assert_eq!(c.str("out_state"), Some("stored"));
        assert_eq!(c.u64("out_bytes"), Some(5000));
        assert_eq!(c.u64("out_cut"), Some(100));
        assert_eq!(c.u64("out_lost"), Some(7));
        assert_eq!(c.u64("out_fullscreen_ms"), Some(1500));
        assert_eq!(c.list("out_redacted"), ["env-assignment:1"]);
        let f = FrameRef::of(&c).unwrap();
        let ev = frames::read_frame(&rig.files, &f, k.as_ref()).unwrap();
        let text = String::from_utf8(data_of(&ev)).unwrap();
        assert_eq!(
            text,
            "hello \x1b[32mgreen\x1b[0m\nexport GITHUB_TOKEN=[REDACTED:env-assignment]\ntail\n"
        );
        assert!(ev.contains(&OutEvent::Cut {
            skipped: 100,
            sgr: b"\x1b[1m".to_vec()
        }));
        assert!(ev.contains(&OutEvent::Fullscreen {
            ms: 1500,
            bytes: 4000
        }));
        assert!(ev.contains(&OutEvent::Resize {
            cols: 100,
            rows: 30
        }));
        assert!(ev.contains(&OutEvent::Lost { bytes: 7 }));
        assert_eq!(ev.last(), Some(&OutEvent::End { exit: Some(0) }));
        // The streaming form stops at its budget; whole, it checks the
        // hash as the plain read does.
        let (some, cut) = frames::read_frame_limited(&rig.files, &f, k.as_ref(), 4).unwrap();
        assert!(cut && data_of(&some).len() >= 4);
        let (all, cut) = frames::read_frame_limited(&rig.files, &f, k.as_ref(), 1 << 20).unwrap();
        assert!(!cut);
        assert_eq!(all, ev);
        // No secret reached a file, spool included; the spool is gone.
        let everything: Vec<u8> = rig
            .out_files()
            .iter()
            .flat_map(|n| rig.files.read(n).unwrap())
            .collect();
        assert!(!contains(&everything, b"abcdef"));
        assert!(rig.spool.list().unwrap().is_empty());
        // A byte changed in the frame: the reader says so.
        let mut d = rig.files.read(&f.file).unwrap();
        let at = (f.offset + f.stored - 3) as usize;
        d[at] ^= 1;
        rig.files.put(&f.file, d);
        assert!(matches!(
            frames::read_frame(&rig.files, &f, k.as_ref()),
            Err(ReadError::Damaged(_) | ReadError::NoKey)
        ));
        rig.verifies();
    }
}

#[test]
fn a_frame_is_synced_before_its_record() {
    let rig = Rig::new();
    let mut r = rig.recorder(Settings::default(), None);
    // Unsynced bytes are lost at a crash: the frame survives it.
    rig.files.set_failpoint(Failpoint {
        lose_unsynced: true,
        ..Failpoint::default()
    });
    command(&mut r, 1, b"one\n");
    rig.files.crash();
    let c = last_command(&rig);
    let f = FrameRef::of(&c).unwrap();
    assert_eq!(
        data_of(&frames::read_frame(&rig.files, &f, None).unwrap()),
        b"one\n"
    );
    // The record cannot be written: its frame is cut off again (nothing
    // names it), and the next command's frame takes its place.
    let len = rig.files.len(&f.file).unwrap();
    cap(&mut r, &[begin(2, 1, "two"), data(2, 1, b"two\n")]);
    rig.log.set_failpoint(Failpoint {
        after_bytes: Some(0),
        transient: true,
        ..Failpoint::default()
    });
    cap(&mut r, &[end(2, 4)]);
    assert_eq!(rig.files.len(&f.file).unwrap(), len);
}

#[test]
fn budget_eviction_writes_output_retention_and_keeps_the_chain_verifying() {
    let rig = Rig::new();
    let mut r = rig.recorder(Settings::default(), Some(key()));
    for day in 0..3 {
        command(&mut r, day + 1, format!("day {day}\n").as_bytes());
        rig.clock.advance(DAY_MS);
    }
    let before = rig.out_files();
    assert_eq!(before.len(), 3);
    let first = FrameRef::of(&rig.kind("command")[0]).unwrap();
    // A budget nothing fits in: everything but the file in use goes.
    r.apply_settings(Settings {
        output_budget_mb: 0,
        ..Settings::default()
    });
    let ret = rig.kind("output-retention");
    assert_eq!(ret.len(), 1, "{ret:?}");
    assert_eq!(ret[0].u64("files"), Some(2));
    assert_eq!(ret[0].str("reason"), Some("budget"));
    assert_eq!(ret[0].str("through_file"), Some(before[1].as_str()));
    assert_eq!(rig.out_files(), [before[2].clone()]);
    assert!(matches!(
        frames::read_frame(&rig.files, &first, Some(&key())),
        Err(ReadError::Removed { at: None })
    ));
    assert_eq!(
        outstore::removed_on(&rig.log, None, &first.file).unwrap(),
        Some(ret[0].t)
    );
    // The newest output still reads, and the chain verifies.
    let last = FrameRef::of(&last_command(&rig)).unwrap();
    assert!(frames::read_frame(&rig.files, &last, Some(&key())).is_ok());
    rig.verifies();
}

#[test]
fn age_eviction() {
    let rig = Rig::new();
    let mut r = rig.recorder(Settings::default(), None);
    command(&mut r, 1, b"old\n");
    rig.clock.advance(DAY_MS);
    command(&mut r, 2, b"newer\n");
    assert_eq!(rig.out_files().len(), 2);
    rig.clock.advance(90 * DAY_MS);
    r.tick().unwrap();
    let ret = rig.kind("output-retention");
    assert_eq!(ret.len(), 1, "{ret:?}");
    assert_eq!(ret[0].str("reason"), Some("age"));
    assert_eq!(ret[0].u64("files"), Some(1));
    assert_eq!(rig.out_files().len(), 1);
    rig.clock.advance(DAY_MS);
    r.tick().unwrap();
    assert!(
        rig.out_files().is_empty(),
        "the newest goes too when it is old"
    );
    rig.verifies();
}

#[test]
fn crash_mid_command_finishes_the_spool_as_interrupted() {
    for k in [None, Some(key())] {
        let rig = Rig::new();
        let mut r = rig.recorder(Settings::default(), k.clone());
        cap(
            &mut r,
            &[begin(7, 1, "make -j8"), data(7, 2, b"compiling\n")],
        );
        cap(&mut r, &[data(7, 3, b"PGPASSWORD=hunter2 psql\n")]);
        let spooled: Vec<u8> = rig
            .spool
            .list()
            .unwrap()
            .iter()
            .flat_map(|n| rig.spool.read(n).unwrap())
            .collect();
        assert!(!spooled.is_empty(), "the spool holds what arrived");
        assert!(!contains(&spooled, b"hunter2"), "only redacted bytes");
        if k.is_some() {
            assert!(!contains(&spooled, b"compiling"), "sealed");
        }
        // The process dies: no end, no session end.
        drop(r);
        let _r = rig.recorder(Settings::default(), k.clone());
        assert!(rig.spool.list().unwrap().is_empty());
        let c = last_command(&rig);
        assert_eq!(c.str("state"), Some("interrupted"));
        assert_eq!(c.str("command"), Some("make -j8"));
        assert_eq!(c.str("out_state"), Some("stored"));
        let ev = frames::read_frame(&rig.files, &FrameRef::of(&c).unwrap(), k.as_ref()).unwrap();
        assert_eq!(
            String::from_utf8(data_of(&ev)).unwrap(),
            "compiling\nPGPASSWORD=[REDACTED:env-assignment] psql\n"
        );
        rig.verifies();
    }
}

#[test]
fn an_unnamed_frame_is_reclaimed() {
    let rig = Rig::new();
    let mut r = rig.recorder(Settings::default(), None);
    command(&mut r, 1, b"named\n");
    let f = FrameRef::of(&last_command(&rig)).unwrap();
    let end_of_named = f.offset + f.stored;
    drop(r);
    // A frame written and synced, then the process died before its record.
    let mut other = OutStore::open(
        Box::new(rig.files.clone()),
        Box::new(rig.spool.clone()),
        "0123456789abcdef",
    )
    .unwrap();
    let mut ev = Vec::new();
    frames::encode_data(0, b"unnamed\n", &mut ev);
    other.write_frame(&ev, None, T0 + 1000).unwrap();
    assert!(rig.files.len(&f.file).unwrap() > end_of_named);
    let _r = rig.recorder(Settings::default(), None);
    assert_eq!(rig.files.len(&f.file).unwrap(), end_of_named);
    assert!(frames::read_frame(&rig.files, &f, None).is_ok());
}

#[test]
fn encrypted_frame_unreadable_without_key() {
    let rig = Rig::new();
    let mut r = rig.recorder(Settings::default(), Some(key()));
    command(&mut r, 1, b"the quiet output\n");
    let f = FrameRef::of(&last_command(&rig)).unwrap();
    let file = rig.files.read(&f.file).unwrap();
    assert!(!contains(&file, b"quiet"));
    assert_eq!(
        frames::read_frame(&rig.files, &f, None),
        Err(ReadError::NoKey)
    );
    assert_eq!(
        frames::read_frame(&rig.files, &f, Some(&OutputKey::from_bytes([1; 32]))),
        Err(ReadError::NoKey)
    );
    assert_eq!(
        ReadError::NoKey.to_string(),
        "The output is stored, but cannot be read: its key is not in the keyring."
    );
    assert!(frames::read_frame(&rig.files, &f, Some(&key())).is_ok());
}

#[test]
fn command_text_off_disables_output() {
    let rig = Rig::new();
    let mut r = rig.recorder(Settings::default(), None);
    r.apply_settings(Settings {
        command_text: false,
        ..Settings::default()
    });
    command(&mut r, 1, b"secret things\n");
    let c = last_command(&rig);
    assert_eq!(c.str("out_state"), Some("off"));
    assert!(rig.out_files().is_empty() && rig.spool.list().unwrap().is_empty());
    // Switched off while a command runs: what it gathered goes.
    let rig = Rig::new();
    let mut r = rig.recorder(Settings::default(), None);
    cap(&mut r, &[begin(1, 1, "cat"), data(1, 1, b"half\n")]);
    assert!(!rig.spool.list().unwrap().is_empty());
    r.apply_settings(Settings {
        output_capture: false,
        ..Settings::default()
    });
    assert!(rig.spool.list().unwrap().is_empty());
    cap(&mut r, &[data(1, 2, b"more\n"), end(1, 10)]);
    assert_eq!(last_command(&rig).str("out_state"), Some("off"));
    assert!(rig.out_files().is_empty());
}

#[test]
fn a_slice_of_an_unmarked_pane_is_stored_as_output() {
    let rig = Rig::new();
    let mut r = rig.recorder(Settings::default(), Some(key()));
    cap(
        &mut r,
        &[
            CaptureEvent::Slice(SliceBegin {
                capture: 40,
                pane: 9,
                run: RUN.into(),
                started: T0 + 100,
                cols: 80,
                rows: 24,
            }),
            CaptureEvent::Data(OutputData {
                capture: 40,
                pane: 9,
                ms: 1,
                bytes: b"$ ls\r\nfile\r\n".to_vec(),
            }),
            CaptureEvent::SliceEnd(SliceFinish {
                capture: 40,
                pane: 9,
                finished: T0 + 900,
                total_bytes: 12,
            }),
        ],
    );
    let o = rig.kind("output");
    assert_eq!(o.len(), 1);
    assert_eq!(
        (o[0].u64("pane"), o[0].u64("from"), o[0].u64("to")),
        (Some(9), Some(T0 + 100), Some(T0 + 900))
    );
    assert_eq!(o[0].str("out_state"), Some("stored"));
    let ev = frames::read_frame(&rig.files, &FrameRef::of(&o[0]).unwrap(), Some(&key())).unwrap();
    assert_eq!(data_of(&ev), b"$ ls\r\nfile\r\n");
    // Slices off: none is kept.
    r.apply_settings(Settings {
        output_unmarked: false,
        ..Settings::default()
    });
    cap(
        &mut r,
        &[
            CaptureEvent::Slice(SliceBegin {
                capture: 41,
                pane: 9,
                run: RUN.into(),
                ..SliceBegin::default()
            }),
            CaptureEvent::SliceEnd(SliceFinish {
                capture: 41,
                pane: 9,
                ..SliceFinish::default()
            }),
        ],
    );
    assert_eq!(rig.kind("output").len(), 1);
}

#[test]
fn lost_and_cut_are_recorded() {
    let rig = Rig::new();
    let mut r = rig.recorder(Settings::default(), None);
    // Only lost: no frame, the state says so.
    cap(
        &mut r,
        &[
            begin(1, 1, "flood"),
            CaptureEvent::Lost(LostOutput {
                pane: 1,
                capture: Some(1),
                bytes: 9000,
            }),
            end(1, 9000),
        ],
    );
    let c = last_command(&rig);
    assert_eq!(
        (c.str("out_state"), c.u64("out_lost")),
        (Some("lost"), Some(9000))
    );
    // Bytes written but none delivered: lost too. Nothing written: none.
    cap(&mut r, &[begin(2, 1, "quiet"), end(2, 50)]);
    assert_eq!(last_command(&rig).str("out_state"), Some("lost"));
    cap(&mut r, &[begin(3, 1, "true"), end(3, 0)]);
    assert_eq!(last_command(&rig).str("out_state"), Some("none"));
    // A loss no command claims is a gap.
    cap(
        &mut r,
        &[CaptureEvent::Lost(LostOutput {
            pane: 4,
            capture: None,
            bytes: 77,
        })],
    );
    let g = rig.kind("gap").pop().unwrap();
    assert_eq!(g.str("reason"), Some("host-limit"));
    assert_eq!(g.list("kinds"), ["output"]);
    // Cut and over the cap: the record counts both.
    let small = Settings {
        output_command_kb: 16,
        ..Settings::default()
    };
    r.apply_settings(small);
    let big = vec![b'x'; 200 * 1024];
    cap(
        &mut r,
        &[
            begin(5, 1, "yes"),
            CaptureEvent::Cut(OutputCut {
                capture: 5,
                pane: 1,
                skipped: 1000,
                sgr: vec![],
            }),
        ],
    );
    for chunk in big.chunks(64 * 1024) {
        cap(&mut r, &[data(5, 1, chunk)]);
    }
    cap(&mut r, &[end(5, 300_000)]);
    let c = last_command(&rig);
    let kept = 2 * 16 * 1024 + 64 * 1024;
    assert_eq!(c.u64("out_cut"), Some(1000 + 200 * 1024 - kept));
    let ev = frames::read_frame(&rig.files, &FrameRef::of(&c).unwrap(), None).unwrap();
    assert_eq!(data_of(&ev).len() as u64, kept);
    rig.verifies();
}

/// A host that says who it is (API 1.3), takes `set-capture`, and keeps
/// the keyring of [`FakeHost`].
struct Host13 {
    inner: FakeHost,
    capture: Vec<(bool, u32)>,
}

impl Host for Host13 {
    fn call(&mut self, name: &str, args: &[u8]) -> Result<Vec<u8>, String> {
        if name == names::RUN_INFO {
            return Ok(Ok::<RunDetails, WitError>(RunDetails {
                run: RUN.into(),
                host: HostKind::Gui,
                machine: "box1".into(),
                user: "me".into(),
                uid: Some(1000),
                pid: 77,
                exe: "/usr/bin/term".into(),
                dev_build: false,
            })
            .to_bytes());
        }
        if name == names::SET_CAPTURE {
            let (on, o) = <crabitty_plugin_rpc::capture::SetCaptureArgs>::from_bytes(args)
                .map_err(|e| e.to_string())?;
            self.capture.push((on, o.head_bytes));
        }
        self.inner.call(name, args)
    }
}

fn host13(keyring_down: bool) -> Host13 {
    Host13 {
        inner: FakeHost {
            keyring_down,
            ..FakeHost::default()
        },
        capture: Vec::new(),
    }
}

fn send(svc: &mut Service, h: &mut Host13, batch: Vec<CaptureEvent>) {
    svc.handle(h, names::ON_CAPTURE_EVENTS, &(batch,).to_bytes());
    // The records a command's end holds are written (as two seconds
    // later, or at the pane's next command).
    if let Some(rec) = svc.recorder_mut() {
        rec.write_held();
    }
}

fn frame_flags(dir: &Path) -> Vec<u8> {
    let mut flags = Vec::new();
    for r in chain_records(&dir.join("log2")) {
        if let Some(f) = FrameRef::of(&r) {
            let d = std::fs::read(dir.join("out").join(&f.file)).unwrap();
            flags.push(d[f.offset as usize + 4 + 16]);
        }
    }
    flags
}

fn status(h: &Host13) -> String {
    let (_, a) = h
        .inner
        .calls
        .iter()
        .rev()
        .find(|(n, a)| n == "ui.set-status" && a.len() > 16)
        .unwrap();
    String::from_utf8_lossy(a).into_owned()
}

#[test]
fn no_keyring_stores_plain_and_says_so() {
    let dir = temp_dir("out-nokey");
    let mut h = host13(true);
    let mut svc = Service::new(&dir);
    svc.handle(&mut h, "guest.activate", &activation());
    send(
        &mut svc,
        &mut h,
        vec![begin(1, 1, "ls"), data(1, 1, b"plain words\n"), end(1, 12)],
    );
    assert_eq!(frame_flags(&dir), [0]);
    let st = status(&h);
    assert!(
        st.contains("Stored output is not encrypted: the keyring could not be reached."),
        "{st}"
    );
    assert!(st.contains("Audit not signed"), "{st}");
    let rec = svc.recorder().unwrap();
    assert!(rec.output_status().plain_why.is_some());
    svc.handle(&mut h, "guest.deactivate", &[]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_key_coming_back_encrypts_again() {
    let dir = temp_dir("out-keyback");
    let mut h = host13(true);
    let mut svc = Service::new(&dir).with_key_retry(Duration::ZERO);
    svc.handle(&mut h, "guest.activate", &activation());
    send(
        &mut svc,
        &mut h,
        vec![begin(1, 1, "a"), data(1, 1, b"first\n"), end(1, 6)],
    );
    h.inner.keyring_down = false;
    svc.handle(&mut h, "guest.on-timer", &[]);
    assert!(svc.recorder().unwrap().output_key().is_some());
    send(
        &mut svc,
        &mut h,
        vec![begin(2, 1, "b"), data(2, 1, b"second\n"), end(2, 7)],
    );
    assert_eq!(frame_flags(&dir), [0, frames::ENCRYPTED]);
    assert!(
        h.inner
            .secrets
            .get(okey::KEY_NAME)
            .is_some_and(|v| v.starts_with("chacha20poly1305:"))
    );
    // Back to normal: "Audit on" with the output in the tooltip.
    let st = status_of(svc.recorder().unwrap());
    assert_eq!(st.text, "Audit on");
    assert!(
        st.tooltip.as_deref().unwrap().starts_with(
            "Commands and their output are stored (output 0 of 2 GB, 90 days). Recognised secrets are hidden."
        ),
        "{st:?}"
    );
    svc.handle(&mut h, "guest.deactivate", &[]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_secondary_instance_keeps_its_own_output() {
    let dir = temp_dir("out-second");
    let mut h1 = host13(false);
    let mut h2 = host13(false);
    let mut a = Service::new(&dir);
    let mut b = Service::new(&dir);
    a.handle(&mut h1, "guest.activate", &activation());
    b.handle(&mut h2, "guest.activate", &activation());
    assert_eq!(b.chain(), format!("log2@{RUN}"));
    send(
        &mut a,
        &mut h1,
        vec![begin(1, 1, "a"), data(1, 1, b"from a\n"), end(1, 7)],
    );
    send(
        &mut b,
        &mut h2,
        vec![begin(1, 1, "b"), data(1, 1, b"from b\n"), end(1, 7)],
    );
    let names = |d: &Path| -> Vec<String> {
        std::fs::read_dir(d)
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|n| n.ends_with(".bin"))
                    .collect()
            })
            .unwrap_or_default()
    };
    assert_eq!(names(&dir.join("out")).len(), 1);
    assert_eq!(names(&dir.join(format!("out@{RUN}"))).len(), 1);
    let theirs = chain_records(&dir.join(format!("log2@{RUN}")));
    let f = theirs.iter().find_map(FrameRef::of).unwrap();
    let st = DirStore::open_existing(&dir.join(format!("out@{RUN}"))).unwrap();
    let ev = frames::read_frame(&st, &f, b.recorder().unwrap().output_key()).unwrap();
    assert_eq!(data_of(&ev), b"from b\n");
    let primary = std::fs::read(dir.join("out").join(&f.file)).unwrap_or_default();
    assert!(
        !contains(&primary, &frames::parse_id(&f.frame).unwrap()),
        "never in the primary's files"
    );
    a.handle(&mut h1, "guest.deactivate", &[]);
    b.handle(&mut h2, "guest.deactivate", &[]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn export_with_output_verifies() {
    let dir = temp_dir("out-export");
    let mut h = host13(false);
    let mut svc = Service::new(&dir);
    svc.handle(&mut h, "guest.activate", &activation());
    send(
        &mut svc,
        &mut h,
        vec![
            begin(1, 1, "cat notes"),
            data(1, 1, b"line one\nTOKEN=zzz\n"),
            end(1, 19),
        ],
    );
    send(&mut svc, &mut h, vec![begin(2, 1, "true"), end(2, 0)]);
    let (bytes, n, left) = svc.export_with_output().unwrap();
    assert_eq!((n, left), (1, 0));
    assert!(bytes.starts_with(b"{\"audit_export\":2,"));
    assert!(!contains(&bytes, b"zzz"));
    let file = dir.join("export-with-output.jsonl");
    std::fs::write(&file, &bytes).unwrap();
    let rep = verify::verify_path(&file, &Options::default()).unwrap();
    assert!(rep.ok(), "{rep}");
    assert_eq!(rep.frames.as_ref().map(|f| f.matched), Some(1));
    // A changed byte of output in the export no longer matches.
    let text = String::from_utf8(bytes).unwrap();
    let line = text.lines().find(|l| l.starts_with("{\"frame\":")).unwrap();
    let j: serde_json::Value = serde_json::from_str(line).unwrap();
    let mut plain = frames::b64::decode(j["data_b64"].as_str().unwrap(), 1 << 20).unwrap();
    let at = plain.iter().position(|&b| b == b'o').unwrap();
    plain[at] = b'0';
    let forged = line.replace(
        j["data_b64"].as_str().unwrap(),
        &frames::b64::encode(&plain),
    );
    std::fs::write(&file, text.replace(line, &forged)).unwrap();
    let rep = verify::verify_path(&file, &Options::default()).unwrap();
    assert!(!rep.ok(), "{rep}");
    assert_eq!(rep.frames.as_ref().map(|f| f.bad_count), Some(1));
    // The right data with another blind fails too.
    let blind = j["blind_b64"].as_str().unwrap();
    let mut other = frames::b64::decode(blind, 32).unwrap();
    other[0] ^= 1;
    let reblinded = line.replace(blind, &frames::b64::encode(&other));
    std::fs::write(&file, text.replace(line, &reblinded)).unwrap();
    let rep = verify::verify_path(&file, &Options::default()).unwrap();
    assert_eq!(rep.frames.as_ref().map(|f| f.bad_count), Some(1), "{rep}");
    svc.handle(&mut h, "guest.deactivate", &[]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_sealed_log_going_is_on_the_chain() {
    let dir = temp_dir("out-sealed");
    std::fs::create_dir_all(&dir).unwrap();
    let clock = ManualClock::new(T0 + 1000);
    // A version 1 log, closed 95 days before.
    let v1 = DirStore::new(dir.join("log")).unwrap();
    let (mut old, _) = AuditLog::open(
        Box::new(v1),
        Box::new(ManualClock::new(T0 - 95 * DAY_MS)),
        cfg_v(record::V1),
        Some(signer()),
    )
    .unwrap();
    for i in 0..3 {
        old.append(&cmd_body(i, record::V1)).unwrap();
    }
    old.close().unwrap();
    drop(old);
    // The version 2 chain links it, keeps it sealed, and trims it.
    let sealed = DirStore::new(dir.join("log")).unwrap();
    let link = crabitty_plugin_audit_log::folder::bridge(Some(&sealed as &dyn Store)).unwrap();
    let (mut log, _) = AuditLog::open_with(
        Box::new(DirStore::new(dir.join("log2")).unwrap()),
        Box::new(clock.clone()),
        cfg_v(record::V2),
        Some(signer()),
        &link,
    )
    .unwrap();
    log.set_sealed(Box::new(sealed));
    clock.advance(DAY_MS);
    log.append(&cmd_body(9, record::V2)).unwrap();
    log.apply_retention().unwrap();
    log.close().unwrap();
    let recs = chain_records(&dir.join("log2"));
    let r = recs
        .iter()
        .find(|r| r.kind == "retention" && r.str("log").is_some())
        .expect("the removal is on the chain");
    assert_eq!(r.str("log"), Some("log"));
    assert_eq!(r.u64("removed_through_seq"), link.previous_seq);
    assert_eq!(r.str("removed_through_hash"), link.previous_hash.as_deref());
    let rep = verify::verify_path(&dir, &Options::default()).unwrap();
    assert!(rep.ok(), "{rep}");
    assert_eq!(rep.links[0].state, LinkState::Removed { at: r.t });
    let text = folder_summary_at(&rep, &LocalTime::fixed(0));
    assert!(
        text.contains("was removed on 17 Nov 2026 after the time set for keeping logs"),
        "{text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_hash_without_the_blind_confirms_nothing() {
    let rig = Rig::new();
    let mut r = rig.recorder(Settings::default(), None);
    command(&mut r, 1, b"1234\n");
    command(&mut r, 2, b"1234\n");
    let c = rig.kind("command");
    let (a, b) = (FrameRef::of(&c[0]).unwrap(), FrameRef::of(&c[1]).unwrap());
    assert_ne!(a.hash, b.hash, "the same output hashes differently");
    // A guess of the events with the frame id alone confirms nothing.
    let plain = frames::read_plain(&rig.files, &a, None).unwrap();
    let id = frames::parse_id(&a.frame).unwrap();
    let guess = sha2_of(&id, &plain.events);
    assert_ne!(frames::hex(&guess), a.hash);
    assert_eq!(
        frames::hex(&frames::out_hash(&id, &plain.blind, &plain.events)),
        a.hash
    );
    // The frame rebuilt with another blind does not verify.
    let mut blind = plain.blind;
    blind[0] ^= 1;
    let mut payload = blind.to_vec();
    payload.extend_from_slice(&plain.events);
    let mut file = frames::file_header("0123456789abcdef").to_vec();
    let offset = file.len() as u64;
    file.extend(frames::encode_frame(
        &id,
        0,
        &frames::compress_events(&payload),
    ));
    let other = MemStore::new();
    other.put(&a.file, file.clone());
    let forged = FrameRef {
        offset,
        stored: file.len() as u64 - offset,
        ..a.clone()
    };
    assert!(matches!(
        frames::read_frame(&other, &forged, None),
        Err(ReadError::Damaged(_))
    ));
}

fn sha2_of(id: &[u8; 16], events: &[u8]) -> [u8; 32] {
    // SHA-256(id ‖ events), the hash without a blind.
    let mut b = id.to_vec();
    b.extend_from_slice(events);
    crabitty_plugin_audit_log::chain::hash(&b)
}

#[test]
fn a_spool_nobody_can_open_ends_as_lost() {
    let rig = Rig::new();
    let mut r = rig.recorder(Settings::default(), Some(key()));
    cap(
        &mut r,
        &[begin(3, 1, "cat secrets"), data(3, 1, b"sealed lines\n")],
    );
    assert!(!rig.spool.list().unwrap().is_empty());
    drop(r);
    // Restarted without the key: nothing of the spool can be opened.
    let _r = rig.recorder(Settings::default(), None);
    assert!(rig.spool.list().unwrap().is_empty(), "the spool goes");
    let c = last_command(&rig);
    assert_eq!(c.str("state"), Some("interrupted"));
    assert_eq!(c.str("out_state"), Some("lost"));
    assert_eq!(
        crabitty_plugin_audit_log::describe::output_line(&c).as_deref(),
        Some("Not stored: the output could not be kept or saved")
    );
    // A damaged spool likewise.
    let rig = Rig::new();
    let mut r = rig.recorder(Settings::default(), None);
    cap(&mut r, &[begin(4, 1, "x"), data(4, 1, b"y\n")]);
    drop(r);
    for n in rig.spool.list().unwrap() {
        rig.spool.put(&n, vec![0xff; 9]);
    }
    let _r = rig.recorder(Settings::default(), None);
    assert!(rig.spool.list().unwrap().is_empty());
    assert_eq!(last_command(&rig).str("out_state"), Some("lost"));
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

#[test]
fn an_ended_secondarys_output_and_log_age_out() {
    let dir = temp_dir("out-ended");
    let mut h1 = host13(false);
    let mut h2 = host13(false);
    let mut a = Service::new(&dir);
    let mut b = Service::new(&dir);
    a.handle(&mut h1, "guest.activate", &activation());
    b.handle(&mut h2, "guest.activate", &activation());
    send(
        &mut b,
        &mut h2,
        vec![begin(1, 1, "b"), data(1, 1, b"from b\n"), end(1, 7)],
    );
    b.handle(&mut h2, "guest.deactivate", &[]);
    let (log_b, out_b) = (
        dir.join(format!("log2@{RUN}")),
        dir.join(format!("out@{RUN}")),
    );
    // Ended but young: kept.
    a.trim_secondaries(now_ms());
    assert!(log_b.is_dir() && out_b.is_dir());
    // Past both ages: gone, each removal named in the main chain first.
    a.trim_secondaries(now_ms() + 100 * DAY_MS);
    assert!(!log_b.exists() && !out_b.exists());
    let main = chain_records(&dir.join("log2"));
    let ret = main
        .iter()
        .find(|r| r.kind == "retention" && r.str("log").is_some())
        .expect("the chain's removal is recorded");
    assert_eq!(ret.str("log"), Some(format!("log2@{RUN}").as_str()));
    let out = main
        .iter()
        .find(|r| r.kind == "output-retention")
        .expect("the output's removal is recorded");
    assert_eq!(out.str("folder"), Some(format!("out@{RUN}").as_str()));
    assert_eq!(out.str("reason"), Some("age"));
    a.handle(&mut h1, "guest.deactivate", &[]);
    let rep = verify::verify_path(&dir, &Options::default()).unwrap();
    assert!(rep.ok(), "{rep}");
    assert!(rep.links.is_empty(), "the main chain's link is not touched");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_live_secondary_is_left_alone() {
    let dir = temp_dir("out-live");
    let mut h1 = host13(false);
    let mut h2 = host13(false);
    let mut a = Service::new(&dir);
    let mut b = Service::new(&dir);
    a.handle(&mut h1, "guest.activate", &activation());
    b.handle(&mut h2, "guest.activate", &activation());
    send(
        &mut b,
        &mut h2,
        vec![begin(1, 1, "b"), data(1, 1, b"from b\n"), end(1, 7)],
    );
    a.trim_secondaries(now_ms() + 100 * DAY_MS);
    assert!(dir.join(format!("log2@{RUN}")).is_dir());
    assert!(dir.join(format!("out@{RUN}")).is_dir());
    let main = chain_records(&dir.join("log2"));
    assert!(
        !main
            .iter()
            .any(|r| r.str("log").is_some() || r.str("folder").is_some()),
        "nothing about it in the main chain"
    );
    // It keeps writing.
    send(
        &mut b,
        &mut h2,
        vec![begin(2, 1, "b2"), data(2, 1, b"more\n"), end(2, 5)],
    );
    assert_eq!(b.recorder().unwrap().stats.commands, 2);
    a.handle(&mut h1, "guest.deactivate", &[]);
    b.handle(&mut h2, "guest.deactivate", &[]);
    let _ = std::fs::remove_dir_all(&dir);
}
