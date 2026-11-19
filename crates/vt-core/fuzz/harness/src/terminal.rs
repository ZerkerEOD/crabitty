//! `terminal` target: arbitrary bytes into the full [`Terminal`], interleaved
//! with resizes and resets taken from the input (spec 7, `terminal`).
//!
//! Input: a 4-byte header, then segments separated by `FF FE`. Every segment
//! after the first starts with two bytes that pick the resize (or reset)
//! applied before its bytes are fed. After every segment the grid invariants
//! are checked and events and replies are drained; at the end the state must
//! survive a save and restore.

use crabitty_vt_core::config::{ClipboardAccess, EngineRole};
use crabitty_vt_core::event::Event;
use crabitty_vt_core::snapshot::SaveOptions;
use crabitty_vt_core::{Config, Size, Terminal};

use crate::check::{self, Origin};
use crate::reader::{Reader, segments};

/// Most invariant checks per input (each one walks the grid).
const MAX_CHECKS: usize = 32;

/// Configuration from the 4-byte header: initial columns and rows, flags
/// (C1 execute, mirror role, ambiguous wide, disclosure reports, clipboard
/// read allowed) and the scrollback cap.
pub fn config(h: [u8; 4]) -> Config {
    let mut c = Config {
        size: Size::new(1 + u16::from(h[0]), 1 + u16::from(h[1] % 128)),
        ..Config::default()
    };
    if h[2] & 1 != 0 {
        c.c1 = crabitty_vt_core::config::C1Policy::Execute;
    }
    if h[2] & 2 != 0 {
        c.role = EngineRole::Mirror;
    }
    c.ambiguous_wide = h[2] & 4 != 0;
    c.reports.rectangle_checksum = h[2] & 8 != 0;
    c.reports.title_report = h[2] & 16 != 0;
    if h[2] & 32 != 0 {
        c.clipboard.read = ClipboardAccess::Allow;
    }
    c.limits.scrollback_rows = [0, 16, 200, 1000][usize::from(h[3] & 3)];
    // No row limit and a small memory limit: the memory limit alone
    // evicts.
    if h[3] & 8 != 0 {
        c.limits.scrollback_rows = crabitty_vt_core::config::UNLIMITED_SCROLLBACK_ROWS;
        c.limits.scrollback_max_bytes = 24 << 10;
    }
    // Small caps make overflow paths reachable with short inputs.
    if h[3] & 4 != 0 {
        c.limits.osc_max_bytes = 256;
        c.limits.replies_max_bytes = 256;
        c.limits.events_max = 16;
        c.limits.title_max_bytes = 16;
    }
    c
}

/// Applies the two-byte resize selector at the start of a segment.
pub fn apply_selector(t: &mut Terminal, a: u8, b: u8) {
    match (a, b) {
        (0, 0) => t.reset(),
        // Hard-limit clamping: 65535 x 0 must become 4096 x 1.
        (0xFF, 0xFF) => t.resize(Size::new(u16::MAX, 0)),
        (0xFF, 0x00) => t.resize(Size::new(0, 0)),
        _ => t.resize(Size::new(1 + u16::from(a), 1 + u16::from(b % 128))),
    }
}

/// Answers pending clipboard reads alternately with data and a refusal.
pub fn answer_reads(t: &mut Terminal, events: &[Event], data: &[u8]) {
    for (i, e) in events.iter().enumerate() {
        if let Event::ClipboardReadRequest { id, .. } = e {
            let answer = (i % 2 == 0).then_some(data);
            let queued = t.answer_clipboard_read(*id, answer);
            assert!(!(answer.is_none() && queued), "refusal queued a reply");
            // A second answer to the same id must be ignored.
            assert!(
                !t.answer_clipboard_read(*id, Some(b"x")),
                "id answered twice"
            );
        }
    }
}

/// Target body.
pub fn run(data: &[u8]) {
    let mut r = Reader::new(data);
    let header = [r.u8(), r.u8(), r.u8(), r.u8()];
    let config = config(header);
    let mut t = Terminal::new(config);
    let mut checks = 0;
    for (i, seg) in segments(r.rest()).into_iter().enumerate() {
        let bytes = if i == 0 {
            seg
        } else {
            let mut s = Reader::new(seg);
            apply_selector(&mut t, s.u8(), s.u8());
            if checks < MAX_CHECKS {
                check::terminal(&t, Origin::Stream);
                checks += 1;
            }
            s.rest()
        };
        t.advance(bytes);
        let events = check::drain(&mut t);
        answer_reads(&mut t, &events, bytes);
        let _ = check::drain(&mut t);
        if checks < MAX_CHECKS {
            check::terminal(&t, Origin::Stream);
            checks += 1;
        }
        if i % 3 == 2 {
            t.clear_damage();
            assert!(!t.damage().is_full(), "clear_damage left full damage");
            assert_eq!(t.damage().rows().count(), 0, "clear_damage left rows");
        }
    }
    check::terminal(&t, Origin::Stream);
    snapshot_round_trip(&t);
}

/// Spec 8: `restore(save(t))` is `t`. A save with partial history restores
/// to the same visible state (the digest covers the active grid only).
pub fn snapshot_round_trip(t: &Terminal) {
    let config = t.config().clone();
    let full = t.save_state(&SaveOptions::default());
    let back = Terminal::restore_state(&full, config.clone())
        .unwrap_or_else(|e| panic!("restore of a fresh save failed: {e}"));
    assert_eq!(back.digest(), t.digest(), "digest changed by save/restore");
    assert_eq!(
        back.save_state(&SaveOptions::default()),
        full,
        "restore(save(t)) != t"
    );
    let paged = t.save_state(&SaveOptions {
        history_rows: Some(3),
    });
    let back = Terminal::restore_state(&paged, config)
        .unwrap_or_else(|e| panic!("restore of a paged save failed: {e}"));
    assert_eq!(back.digest(), t.digest(), "digest changed by paged save");
}
