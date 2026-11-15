//! XTWINOPS (xterm ctlseqs "Window manipulation"): size reports, title
//! reports and the title stack; window operations are never performed
//! (WP-osc, spec section 4 "Titles", "Reports").

mod term_support;

use hermitty_vt_core::config::{C1Policy, EngineRole};
use hermitty_vt_core::event::Event;
use hermitty_vt_core::{Config, Size, Terminal};
use term_support::*;

fn cfg(cols: u16, rows: u16) -> Config {
    Config {
        size: Size::new(cols, rows),
        ..Config::default()
    }
}

#[test]
fn size_reports_table() {
    // xterm ctlseqs, XTWINOPS: 14 -> CSI 4;h;w t (text area, pixels),
    // 16 -> CSI 6;h;w t (cell, pixels), 18 -> CSI 8;rows;cols t,
    // 19 -> CSI 9;rows;cols t (screen, characters).
    let cases: [(&str, &str); 6] = [
        ("\x1b[18t", "\x1b[8;24;80t"),
        ("\x1b[19t", "\x1b[9;24;80t"),
        ("\x1b[14t", "\x1b[4;384;640t"),
        ("\x1b[14;2t", "\x1b[4;384;640t"),
        ("\x1b[16t", "\x1b[6;16;8t"),
        ("\x1b[18;5;5t", "\x1b[8;24;80t"),
    ];
    for (req, want) in cases {
        let mut c = cfg(80, 24);
        c.cell_pixels = (8, 16);
        let mut t = Terminal::new(c);
        t.advance(req.as_bytes());
        assert_eq!(replies(&mut t), want, "{req:?}");
    }
}

#[test]
fn size_report_follows_resize() {
    let mut t = with(80, 24, "");
    t.resize(Size::new(100, 30));
    t.advance(b"\x1b[18t");
    assert_eq!(replies(&mut t), "\x1b[8;30;100t");
}

#[test]
fn pixel_reports_answer_zero_when_unknown() {
    // Config::cell_pixels: (0, 0) means unknown; size reports answer zeros.
    let mut t = with(80, 24, "\x1b[14t\x1b[16t");
    assert_eq!(replies(&mut t), "\x1b[4;0;0t\x1b[6;0;0t");
    t.set_cell_pixels(10, 20);
    t.advance(b"\x1b[14t");
    assert_eq!(replies(&mut t), "\x1b[4;480;800t");
}

#[test]
fn size_reports_off_by_policy() {
    let mut c = cfg(80, 24);
    c.reports.size_report = false;
    let mut t = Terminal::new(c);
    t.advance(b"\x1b[18t\x1b[19t\x1b[14t\x1b[16t");
    assert_eq!(replies(&mut t), "");
}

#[test]
fn size_report_mirror_is_silent() {
    // ADR 0112: only the PTY owner answers.
    let mut c = cfg(80, 24);
    c.role = EngineRole::Mirror;
    let mut t = Terminal::new(c);
    t.advance(b"\x1b[18t");
    assert_eq!(replies(&mut t), "");
}

#[test]
fn size_report_8bit_after_s8c1t() {
    let mut c = cfg(80, 24);
    c.c1 = C1Policy::Execute;
    let mut t = Terminal::new(c);
    t.advance(b"\x1b G\x1b[18t");
    assert_eq!(replies(&mut t), "\u{9b}8;24;80t");
}

#[test]
fn size_report_respects_reply_cap() {
    let mut c = cfg(80, 24);
    c.limits.replies_max_bytes = 256;
    let mut t = Terminal::new(c);
    for _ in 0..100 {
        t.advance(b"\x1b[18t");
    }
    let r = replies(&mut t);
    assert!(r.len() <= 256);
    assert_eq!(r.len() % "\x1b[8;24;80t".len(), 0, "replies are never cut");
    assert!(t.stats().replies_dropped > 0);
}

#[test]
fn window_operations_are_never_performed() {
    // Spec "Titles": window move, resize and iconify requests are ignored.
    let mut t = with(80, 24, "");
    for req in [
        "\x1b[1t",
        "\x1b[2t",
        "\x1b[3;10;10t",
        "\x1b[4;100;100t",
        "\x1b[5t",
        "\x1b[6t",
        "\x1b[7t",
        "\x1b[8;10;10t",
        "\x1b[9;1t",
        "\x1b[10;1t",
        "\x1b[11t",
        "\x1b[13t",
        "\x1b[15t",
        "\x1b[40t",
        "\x1b[t",
    ] {
        t.advance(req.as_bytes());
    }
    assert_eq!(t.size(), Size::new(80, 24));
    assert_eq!(replies(&mut t), "");
    assert!(
        !t.drain_events()
            .any(|e| matches!(e, Event::SizeChanged { .. }))
    );
}
