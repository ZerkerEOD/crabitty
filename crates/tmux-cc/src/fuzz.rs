//! Fuzz target bodies (docs/specs/remote-sessions.md 23.4), shared by
//! the cargo-fuzz binaries in `fuzz/` and the crate's stable replay
//! test over `fuzz/seeds/` and `fuzz/regressions/`. Each body must never
//! panic on any input. Owner: WP-TMUX.

use crate::parser::{Expect, Limits};

/// Control-mode output, including layouts (ADR 0107): the stream is fed in
/// chunks whose size comes from the first byte, with small limits so the
/// bounds are reached; every reply's lines and every notification go
/// through the server model; any input that is UTF-8 goes through the
/// layout conversion.
pub fn control(data: &[u8]) {
    let (head, rest) = data.split_first().map_or((0, data), |(h, r)| (*h, r));
    let chunk = usize::from(head % 64) + 1;
    let mut p = crate::ControlParser::with_limits(Limits {
        line: 4096,
        block_lines: 256,
        block_bytes: 64 << 10,
    });
    // Odd heads queue a fixed-length expectation, as for a capture; with
    // bit 1 also set, a fenced one (fence of zero bytes) and its fence.
    if head & 3 == 3 {
        let _ = p.expect(Expect::Fenced {
            lines: usize::from(head >> 4),
            fence: [0; 16],
        });
        let _ = p.expect(Expect::Lines(1));
    } else if head & 1 == 1 {
        let _ = p.expect(Expect::Lines(usize::from(head >> 4)));
    }
    let mut model = crate::ServerModel::new();
    for c in rest.chunks(chunk) {
        match p.feed(c) {
            Ok(ns) => {
                for n in &ns {
                    if let crate::Notification::Reply { lines, .. } = n {
                        let _ = model.load_sessions(lines);
                        let _ = model.load_windows(0, lines);
                        let _ = model.load_panes(lines);
                    }
                    let _ = model.apply(n);
                }
            }
            Err(_) => {
                assert!(p.feed(b"%exit\n").is_err(), "a failed parser stays failed");
                break;
            }
        }
    }
    let _ = crate::parser::unescape_output(data);
    if let Ok(s) = std::str::from_utf8(data) {
        if let Ok(l) = crate::Layout::parse(s) {
            let _ = l.unrepresentable((2, 1));
        }
        let _ = crate::layout_to_tree(s);
    }
}
