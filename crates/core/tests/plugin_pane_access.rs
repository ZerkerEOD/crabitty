//! The core's `PaneAccess` and output taps (`docs/specs/plugins.md` 6.4,
//! 6.5, 9.2): pane snapshots, bounded row reads, completed-line delivery
//! with drop-and-count, recordings, and the command line in
//! `CommandRecord`.

mod support;

use std::sync::{Arc, Mutex};

use hermitty_core::events::CommandEvent;
use hermitty_core::layout::PaneId;
use hermitty_core::pane_access::{MAX_READ_ROWS, PaneRegistry};
use hermitty_core::plugins::{
    BoundedOutput, OUTPUT_QUEUE_LINES, PaneAccess, PaneAccessError, RecordSink,
};
use support::{Harness, config};

/// A window whose panes are published (one wake does it).
fn harness(cols: u16, rows: u16) -> (Harness, Arc<PaneRegistry>) {
    let mut c = config();
    c.scrollback.lines = 5000;
    let mut h = Harness::with_config(cols, rows, c);
    h.wake();
    let reg = h.window.process_state().plugin_panes();
    (h, reg)
}

#[test]
fn snapshots_describe_the_panes() {
    let (mut h, reg) = harness(40, 6);
    h.output(b"\x1b]2;my title\x07");
    let panes = reg.panes();
    assert_eq!(panes.len(), 1);
    let p = &panes[0];
    assert_eq!(p.pane, h.window.focused_pane());
    assert_eq!(p.window, h.window.id());
    assert_eq!(p.title, "my title");
    assert_eq!((p.cols, p.rows), (40, 6));
}

#[test]
fn reads_are_bounded_and_join_wrapped_rows() {
    let (mut h, reg) = harness(10, 4);
    let pane = h.window.focused_pane();
    // 0..19 lines, one of them wrapped over three rows.
    let mut text = String::new();
    for i in 0..20 {
        text.push_str(&format!("line {i}\r\n"));
    }
    text.push_str("abcdefghijKLMNOPQRSTuvw\r\n");
    h.output(text.as_bytes());
    // The last 4 rows of the screen: the wrapped line's last row and the
    // empty cursor row... read from 1 above the bottom, 4 rows.
    let rows = reg.read_rows(pane, 1, 3, 1 << 20).unwrap();
    assert_eq!(rows, ["abcdefghijKLMNOPQRSTuvw"], "three rows, one line");
    let rows = reg.read_rows(pane, 1, 5, 1 << 20).unwrap();
    assert_eq!(rows, ["line 18", "line 19", "abcdefghijKLMNOPQRSTuvw"]);
    // Byte limit: clipped, at a character boundary.
    let rows = reg.read_rows(pane, 1, 5, 10).unwrap();
    assert_eq!(rows, ["line 18", "lin"]);
    // Row limit.
    assert_eq!(
        reg.read_rows(pane, 0, MAX_READ_ROWS + 1, 1 << 20),
        Err(PaneAccessError::TooLarge)
    );
    // Beyond the oldest row: what exists.
    let all = reg.read_rows(pane, 0, MAX_READ_ROWS, 1 << 20).unwrap();
    assert_eq!(all.first().map(String::as_str), Some("line 0"));
    // Unknown pane.
    assert_eq!(
        reg.read_rows(PaneId(u64::MAX), 0, 1, 10),
        Err(PaneAccessError::Gone)
    );
}

#[test]
fn completed_lines_only_and_losses_are_counted() {
    let (mut h, reg) = harness(20, 4);
    let pane = h.window.focused_pane();
    let sink = Arc::new(BoundedOutput::new());
    assert!(reg.subscribe_output(pane, Some(sink.clone())));
    h.output(b"before\r\n"); // the first chunk only sets the start
    h.output(b"one\r\ntwo\r\npart");
    let (lines, lost) = sink.drain(100);
    let texts: Vec<&str> = lines.iter().map(|(_, l)| l.as_str()).collect();
    assert_eq!(texts, ["one", "two"], "the partial line is not delivered");
    assert_eq!(lost, 0);
    assert!(lines.iter().all(|(p, _)| *p == pane));
    h.output(b"ial\r\n");
    let (lines, _) = sink.drain(100);
    assert_eq!(lines[0].1, "partial");
    // A wrapped line is one line.
    h.output(b"0123456789012345678901234\r\n");
    assert_eq!(sink.drain(10).0[0].1, "0123456789012345678901234");
    // The alternate screen produces nothing.
    h.output(b"\x1b[?1049hfull\r\nscreen\r\n\x1b[?1049l");
    h.output(b"after\r\n");
    let texts: Vec<String> = sink.drain(100).0.into_iter().map(|(_, l)| l).collect();
    assert!(!texts.iter().any(|t| t.contains("full")), "{texts:?}");
    // Flood beyond the queue: dropped and counted, never blocking.
    let mut flood = String::new();
    for i in 0..OUTPUT_QUEUE_LINES + 200 {
        flood.push_str(&format!("{i}\r\n"));
    }
    h.output(flood.as_bytes());
    let (lines, lost) = sink.drain(usize::MAX);
    assert_eq!(lines.len(), OUTPUT_QUEUE_LINES);
    assert!(lost >= 200, "lost {lost}");
    // Unsubscribed: nothing more.
    assert!(reg.subscribe_output(pane, None));
    h.output(b"quiet\r\nmore\r\n");
    assert!(sink.is_empty());
}

#[derive(Default)]
struct Recorder(Mutex<Vec<(u64, Vec<u8>)>>, Mutex<Option<u64>>);

impl RecordSink for Recorder {
    fn bytes(&self, _pane: PaneId, offset: u64, data: &[u8]) {
        self.0.lock().unwrap().push((offset, data.to_vec()));
    }
    fn ended(&self, _pane: PaneId, total: u64) {
        *self.1.lock().unwrap() = Some(total);
    }
}

#[test]
fn recordings_carry_raw_output_with_offsets() {
    let (mut h, reg) = harness(20, 4);
    let pane = h.window.focused_pane();
    let rec = Arc::new(Recorder::default());
    assert!(reg.record_output(pane, Some(rec.clone())));
    h.output(b"\x1b[31mred\x1b[0m");
    h.output(b"!");
    assert_eq!(
        *rec.0.lock().unwrap(),
        [(0, b"\x1b[31mred\x1b[0m".to_vec()), (12, b"!".to_vec())]
    );
    assert!(reg.record_output(pane, None));
    assert_eq!(*rec.1.lock().unwrap(), Some(13));
    h.output(b"x");
    assert_eq!(rec.0.lock().unwrap().len(), 2);
}

#[test]
fn command_records_carry_the_command_line() {
    let (mut h, _) = harness(40, 6);
    let log = h.window.command_log().clone();
    log.attach();
    h.output(b"\x1b]133;A\x07$ \x1b]133;B\x07echo  hi there\r\n\x1b]133;C\x07hi there\r\n\x1b]133;D;0\x07");
    let events = log.drain();
    let Some(CommandEvent::Finished(r)) = events.last() else {
        panic!("{events:?}");
    };
    assert_eq!(r.command.as_deref(), Some("echo  hi there"));
    assert_eq!(r.exit_code, Some(0));
    // A long command line is clipped to 4 KiB.
    let long = "x".repeat(6000);
    h.output(
        format!("\x1b]133;A\x07$ \x1b]133;B\x07{long}\r\n\x1b]133;C\x07\x1b]133;D;1\x07")
            .as_bytes(),
    );
    match log.drain().last() {
        Some(CommandEvent::Finished(r)) => {
            let c = r.command.as_deref().unwrap_or_default();
            assert!(
                c.len() <= hermitty_core::instance::MAX_COMMAND_LINE,
                "{}",
                c.len()
            );
        }
        other => panic!("{other:?}"),
    }
    // Without B, no command line.
    h.output(b"\x1b]133;A\x07$ \x1b]133;C\x07\x1b]133;D;0\x07");
    match log.drain().last() {
        Some(CommandEvent::Finished(r)) => assert_eq!(r.command, None),
        other => panic!("{other:?}"),
    }
}
