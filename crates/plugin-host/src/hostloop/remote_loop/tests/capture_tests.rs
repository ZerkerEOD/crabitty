//! The capture pump on the host thread (`crate::capture`; plugins spec
//! 26.5): who gets bytes, when capture stops, order under a full queue,
//! an `end` that waits for its bytes.

use std::collections::HashMap;

use crabitty_core::capture::{CaptureHub, EngineView, PaneCapture};
use crabitty_core::capture::{CaptureMark, Chunk, PromptKind, RowId};

use super::*;

/// One pane (7) whose capture a test feeds by hand.
#[derive(Default)]
struct CapPanes {
    captures: Mutex<HashMap<u64, Arc<PaneCapture>>>,
    /// Each switch: on or off.
    calls: Mutex<Vec<bool>>,
}

impl PaneAccess for CapPanes {
    fn panes(&self) -> Vec<PaneSnapshot> {
        Panes::default().panes()
    }
    fn read_rows(
        &self,
        _: PaneId,
        _: u32,
        _: u32,
        _: usize,
    ) -> Result<Vec<String>, PaneAccessError> {
        Ok(Vec::new())
    }
    fn capture_output(
        &self,
        pane: PaneId,
        hub: Option<&Arc<CaptureHub>>,
    ) -> Option<Arc<PaneCapture>> {
        lock(&self.calls).push(hub.is_some());
        match hub {
            Some(hub) => {
                let c = PaneCapture::new(pane, hub.clone(), &EngineView::default());
                lock(&self.captures).insert(pane.0, c.clone());
                Some(c)
            }
            None => {
                if let Some(c) = lock(&self.captures).remove(&pane.0) {
                    c.close();
                }
                None
            }
        }
    }
}

impl CapPanes {
    fn pane(&self) -> Arc<PaneCapture> {
        lock(&self.captures)
            .get(&7)
            .cloned()
            .expect("pane 7 is captured")
    }
}

const ASK: crabitty_core::capture::CaptureOptions = crabitty_core::capture::CaptureOptions {
    head_bytes: 4096,
    tail_bytes: 4096,
    keep_fullscreen: false,
    unmarked: false,
};

/// A host whose plugins a, b, c hold what `caps` says, with the fake panes.
fn setup(caps: &[(&str, &[&str])]) -> (HostLoop, Arc<CapPanes>, Vec<Arc<PluginShared>>) {
    let (mut h, _rx) = host(HostMode::Gui, Arc::default());
    let panes = Arc::new(CapPanes::default());
    h.env = {
        let mut env = HostEnv::new(
            Arc::new(RequestQueue::default()),
            panes.clone(),
            HostServices::default(),
            std::sync::mpsc::channel().0,
            h.env.layout.clone(),
        );
        env.mode = HostMode::Gui;
        Arc::new(env)
    };
    let mut out = Vec::new();
    for (id, c) in caps {
        h.add_entry(entry(manifest(id, "\"gui\"", c, "")));
    }
    h.check_availability();
    for (id, _) in caps {
        let sh = instance(&mut h, id);
        subscribe_commands(&sh);
        out.push(sh);
    }
    (h, panes, out)
}

/// One chunk as the engine reports it: `marks` are (kind, offset of the
/// mark's start, offset after it).
fn feed(pc: &PaneCapture, chunk: &[u8], row: u64, marks: &[(PromptKind, usize, usize)]) {
    let marks: Vec<CaptureMark> = marks
        .iter()
        .map(|&(kind, before, after)| CaptureMark::Prompt {
            kind,
            row: RowId(row),
            exit_code: None,
            signed: false,
            before: Some(before),
            after,
        })
        .collect();
    pc.feed(
        chunk,
        &Chunk {
            size: (80, 24),
            marks: &marks,
            overflow: false,
            last_ground: None,
            ground: Some((Default::default(), false)),
        },
    );
}

/// A command `capture` with output `out` as the reader thread and the
/// engine side make it.
fn run_command(pc: &PaneCapture, capture: u64, row: u64, out: &[u8]) {
    let c = b"\x1b]133;C\x07";
    feed(pc, c, row, &[(PromptKind::OutputStart, 0, c.len())]);
    assert!(pc.bind(RowId(row), capture));
    for piece in out.chunks(1000) {
        feed(pc, piece, row, &[]);
    }
    let d = b"\x1b]133;D;0\x07";
    feed(pc, d, row, &[(PromptKind::CommandEnd, 0, d.len())]);
}

fn kinds(events: &[rc::CaptureEvent]) -> Vec<&'static str> {
    events
        .iter()
        .map(|e| match e {
            rc::CaptureEvent::Begin(_) => "begin",
            rc::CaptureEvent::Data(_) => "data",
            rc::CaptureEvent::Cut(_) => "cut",
            rc::CaptureEvent::End(_) => "end",
            rc::CaptureEvent::Elevated(_) => "elevated",
            rc::CaptureEvent::Lost(_) => "lost",
            _ => "other",
        })
        .collect()
}

fn data_of(events: &[rc::CaptureEvent]) -> Vec<u8> {
    events
        .iter()
        .filter_map(|e| match e {
            rc::CaptureEvent::Data(d) => Some(d.bytes.clone()),
            _ => None,
        })
        .flatten()
        .collect()
}

fn end_total(events: &[rc::CaptureEvent]) -> Option<u64> {
    events.iter().find_map(|e| match e {
        rc::CaptureEvent::End(x) => Some(x.total_bytes),
        _ => None,
    })
}

/// Everything queued for `sh`, and what its queue dropped.
fn drain(sh: &PluginShared) -> (Vec<rc::CaptureEvent>, u64) {
    let mut events = Vec::new();
    let mut lost = 0;
    while let Some(b) = lock(&sh.ext.capture).take_batch() {
        lost += b.lost;
        events.extend(b.events);
    }
    (events, lost)
}

#[test]
fn bytes_go_only_to_instances_that_asked() {
    let (mut h, panes, s) = setup(&[
        ("dev.example.a", &["terminal.capture", "terminal.commands"]),
        ("dev.example.b", &["terminal.capture", "terminal.commands"]),
        ("dev.example.c", &["terminal.commands"]),
    ]);
    h.set_capture("dev.example.a", s[0].generation, true, ASK);
    assert!(h.commands_attached, "the command log is kept attached");
    run_command(&panes.pane(), 41, 3, b"hello\r\n");
    h.deliver_capture(begin_end(7, 41));
    let (a, _) = drain(&s[0]);
    // `elevated` may come anywhere between `begin` and `end`.
    assert_eq!(kinds(&a), ["begin", "data", "elevated", "end"]);
    assert_eq!(data_of(&a), b"hello\r\n");
    assert_eq!(end_total(&a), Some(7));
    for other in &s[1..] {
        let (got, _) = drain(other);
        assert_eq!(kinds(&got), ["begin", "elevated", "end"], "no bytes");
    }
}

#[test]
fn capture_stops_when_the_last_asker_is_gone() {
    let (mut h, panes, s) = setup(&[
        ("dev.example.a", &["terminal.capture"]),
        ("dev.example.b", &["terminal.capture"]),
    ]);
    h.set_capture("dev.example.a", s[0].generation, true, ASK);
    h.set_capture("dev.example.b", s[1].generation, true, ASK);
    assert_eq!(*lock(&panes.calls), [true]);
    // One withdraws: capture stays on.
    h.set_capture("dev.example.a", s[0].generation, false, ASK);
    assert!(h.remote.capture.is_on());
    // The other stops: capture ends, the panes are let go, the log too.
    h.remote
        .teardown_instance(&h.env.clone(), "dev.example.b", &s[1]);
    h.pump_capture(Instant::now());
    assert!(!h.remote.capture.is_on());
    assert_eq!(*lock(&panes.calls), [true, false]);
    // A replaced instance no longer counts either.
    h.set_capture("dev.example.a", s[0].generation, true, ASK);
    assert!(h.remote.capture.is_on());
    let i = h.slot_idx("dev.example.a").unwrap();
    h.slots[i].generation += 1;
    h.pump_capture(Instant::now());
    assert!(!h.remote.capture.is_on());
}

#[test]
fn a_full_queue_makes_a_cut_not_a_loss_of_order() {
    let (mut h, panes, s) = setup(&[("dev.example.a", &["terminal.capture", "terminal.commands"])]);
    h.set_capture("dev.example.a", s[0].generation, true, ASK);
    // The plugin is slow: its queue is full.
    let filler = rc::CaptureEvent::Lost(rc::LostOutput {
        pane: 99,
        capture: None,
        bytes: 0,
    });
    lock(&s[0].ext.capture).push(filler, 1 << 20);
    let mut out = Vec::new();
    for i in 0..10_000 {
        out.extend_from_slice(format!("output line {i:05}\r\n").as_bytes());
    }
    let pc = panes.pane();
    run_command(&pc, 5, 1, &out);
    h.deliver_capture(begin_end(7, 5));
    assert_eq!(
        lock(&s[0].ext.capture).len(),
        1,
        "nothing pushed past a full queue"
    );
    // It catches up.
    let _ = lock(&s[0].ext.capture).take_batch();
    h.pump_capture(Instant::now());
    let (got, lost) = drain(&s[0]);
    assert_eq!(lost, 0, "no event dropped");
    let k = kinds(&got);
    let first_data = k.iter().position(|x| *x == "data").unwrap();
    let cut = k.iter().position(|x| *x == "cut").unwrap();
    assert_eq!(k.first(), Some(&"begin"));
    assert_eq!(k.last(), Some(&"end"));
    assert!(first_data < cut && cut < k.len() - 1, "{k:?}");
    assert!(data_of(&got).len() <= 8192);
    assert_eq!(end_total(&got), Some(out.len() as u64));
}

#[test]
fn end_waits_for_its_bytes() {
    let (mut h, panes, s) = setup(&[("dev.example.a", &["terminal.capture", "terminal.commands"])]);
    h.set_capture("dev.example.a", s[0].generation, true, ASK);
    let pc = panes.pane();
    run_command(&pc, 8, 1, b"some output\r\n");
    // Room for the begin, not for the bytes: the end waits.
    let filler = rc::CaptureEvent::Lost(rc::LostOutput {
        pane: 99,
        capture: None,
        bytes: 0,
    });
    lock(&s[0].ext.capture).push(filler, (1 << 20) - 8192);
    h.deliver_capture(begin_end(7, 8));
    let (got, _) = drain(&s[0]);
    assert_eq!(kinds(&got), ["lost", "begin", "elevated"], "the end waits");
    h.pump_capture(Instant::now());
    let (got, _) = drain(&s[0]);
    assert_eq!(kinds(&got), ["data", "end"]);
    assert_eq!(end_total(&got), Some(13));
    // A command whose bytes never get room: after the wait the end goes
    // with a loss before it.
    run_command(&pc, 9, 2, b"never delivered\r\n");
    let filler = rc::CaptureEvent::Lost(rc::LostOutput {
        pane: 99,
        capture: None,
        bytes: 0,
    });
    lock(&s[0].ext.capture).push(filler, (1 << 20) - 8192);
    h.deliver_capture(begin_end(7, 9));
    h.pump_capture(Instant::now() + crabitty_core::capture::WAIT * 2);
    let (got, _) = drain(&s[0]);
    let k = kinds(&got);
    assert_eq!(&k[k.len() - 2..], ["lost", "end"], "{k:?}");
    assert_eq!(end_total(&got), Some(17));
}
