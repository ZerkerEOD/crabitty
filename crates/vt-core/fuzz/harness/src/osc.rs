//! `osc` target: OSC payloads into the OSC handlers (spec 7, `osc`).
//!
//! The handlers are crate-internal, so payloads reach them through
//! [`Terminal::advance`] wrapped as `ESC ] Ps ; Pt TERM`. The command number
//! is chosen from the Phase 1 set (spec 4) so that almost every input reaches
//! a handler instead of the parser's unknown-command path.
//!
//! Input: a header byte (policies), then records separated by `FF FE`. Each
//! record is `[selector] [payload...]`: the selector picks the command, the
//! terminator, whether the payload is sanitised so it reaches the handler
//! whole, and whether text is printed afterwards (so OSC 8 links attach).

use crabitty_vt_core::config::ClipboardAccess;
use crabitty_vt_core::event::Event;
use crabitty_vt_core::{Config, Size, Terminal};

use crate::check::{self, Origin};
use crate::reader::{Reader, segments};
use crate::terminal::snapshot_round_trip;

/// Phase 1 OSC commands (spec 4).
pub const COMMANDS: [&str; 18] = [
    "0", "1", "2", "4", "7", "8", "9", "10", "11", "12", "52", "104", "110", "111", "112", "133",
    "777", "",
];

fn access(v: u8) -> ClipboardAccess {
    match v % 3 {
        0 => ClipboardAccess::Deny,
        1 => ClipboardAccess::Ask,
        _ => ClipboardAccess::Allow,
    }
}

/// Configuration from the header byte.
pub fn config(h: u8) -> Config {
    let mut c = Config {
        size: Size::new(20, 4),
        ..Config::default()
    };
    c.clipboard.write = access(h);
    c.clipboard.read = access(h >> 2);
    c.reports.title_report = h & 0x10 != 0;
    c.reports.color_query = h & 0x20 == 0;
    if h & 0x40 != 0 {
        c.limits.osc_max_bytes = 256;
        c.limits.title_max_bytes = 16;
        c.limits.notification_max_bytes = 16;
        c.limits.cwd_max_bytes = 16;
        c.limits.hyperlink_uri_max_bytes = 16;
        c.limits.hyperlink_id_max_bytes = 4;
        c.limits.clipboard_requests_max = 1;
    }
    if h & 0x80 != 0 {
        c.role = crabitty_vt_core::config::EngineRole::Mirror;
    }
    c
}

/// Builds the bytes for one record.
pub fn record_bytes(sel: u8, payload: &[u8]) -> Vec<u8> {
    let cmd = COMMANDS[usize::from(sel) % COMMANDS.len()];
    let mut out = b"\x1b]".to_vec();
    if !cmd.is_empty() {
        out.extend_from_slice(cmd.as_bytes());
        out.push(b';');
    }
    if sel & 0x20 != 0 {
        // Keep the payload whole: drop bytes that end or abort the string.
        out.extend(
            payload
                .iter()
                .filter(|&&b| !matches!(b, 0x07 | 0x18 | 0x1A | 0x1B)),
        );
    } else {
        out.extend_from_slice(payload);
    }
    if sel & 0x40 != 0 {
        out.push(0x07);
    } else {
        out.extend_from_slice(b"\x1b\\");
    }
    if sel & 0x80 != 0 {
        out.extend_from_slice("link \u{4e00}text\r\n".as_bytes());
    }
    out
}

/// Target body.
pub fn run(data: &[u8]) {
    let mut r = Reader::new(data);
    let config = config(r.u8());
    let policy = config.clipboard;
    let max_reads = config.limits.clipboard_requests_max;
    let mut t = Terminal::new(config);
    let mut outstanding = Vec::new();
    for (i, rec) in segments(r.rest()).into_iter().enumerate() {
        let mut rr = Reader::new(rec);
        let sel = rr.u8();
        let payload = rr.rest();
        t.advance(&record_bytes(sel, payload));
        for e in check::drain(&mut t) {
            match e {
                Event::ClipboardWrite { .. } => assert!(
                    policy.write != ClipboardAccess::Deny,
                    "clipboard write under Deny"
                ),
                Event::ClipboardReadRequest { id, .. } => {
                    assert!(
                        policy.read != ClipboardAccess::Deny,
                        "clipboard read under Deny"
                    );
                    outstanding.push(id);
                }
                _ => {}
            }
        }
        // Spec 4: at most clipboard_requests_max reads are outstanding.
        assert!(
            outstanding.len() <= max_reads,
            "{} clipboard reads outstanding",
            outstanding.len()
        );
        // Answer every other record's reads, alternating data and refusal.
        if i % 2 == 1 {
            for (k, id) in outstanding.drain(..).enumerate() {
                let _ = t.answer_clipboard_read(id, (k % 2 == 0).then_some(payload));
            }
            let _ = check::drain(&mut t);
        }
        check::terminal(&t, Origin::Stream);
    }
    snapshot_round_trip(&t);
}
