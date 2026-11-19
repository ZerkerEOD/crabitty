//! XTWINOPS (xterm ctlseqs "Window manipulation"): size reports, title
//! reports and the title stack; window operations are never performed
//! (WP-osc, spec section 4 "Titles", "Reports").

mod term_support;

use crabitty_vt_core::config::{C1Policy, EngineRole};
use crabitty_vt_core::event::Event;
use crabitty_vt_core::{Config, Size, Terminal};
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

fn titles(t: &Terminal) -> (String, String) {
    (t.title().to_owned(), t.icon_title().to_owned())
}

#[test]
fn title_stack_push_pop_both() {
    // xterm ctlseqs XTWINOPS 22/23: Ps 0 both, 1 icon, 2 title.
    let mut t = with(10, 2, "\x1b]0;one\x07\x1b[22;0t\x1b]0;two\x07");
    let _ = t.drain_events().count();
    t.advance(b"\x1b[23;0t");
    assert_eq!(titles(&t), ("one".into(), "one".into()));
    let ev: Vec<_> = t.drain_events().collect();
    assert!(ev.contains(&Event::TitleChanged) && ev.contains(&Event::IconTitleChanged));
    // Default Ps is 0.
    t.advance(b"\x1b[22t\x1b]0;three\x07\x1b[23t");
    assert_eq!(titles(&t), ("one".into(), "one".into()));
}

#[test]
fn title_stack_selective_pop() {
    let mut t = with(
        10,
        2,
        "\x1b]2;T1\x07\x1b]1;I1\x07\x1b[22;2t\x1b]2;T2\x07\x1b]1;I2\x07",
    );
    t.advance(b"\x1b[23;1t");
    assert_eq!(titles(&t), ("T2".into(), "I1".into()), "icon restored only");
    t.advance(b"\x1b[22;1t\x1b]1;I3\x07\x1b]2;T3\x07\x1b[23;2t");
    assert_eq!(
        titles(&t),
        ("T2".into(), "I3".into()),
        "title restored only"
    );
}

#[test]
fn title_stack_pop_empty_and_bad_ps() {
    let mut t = with(10, 2, "\x1b]2;keep\x07");
    let _ = t.drain_events().count();
    t.advance(b"\x1b[23t\x1b[22;3t\x1b]2;x\x07\x1b[23t");
    assert_eq!(
        t.title(),
        "x",
        "22;3 pushed nothing; pops of an empty stack"
    );
}

#[test]
fn title_stack_depth_drops_oldest() {
    // Spec "Titles": depth 10, a push onto a full stack drops the oldest.
    let mut t = with(10, 2, "");
    for i in 0..12 {
        t.advance(format!("\x1b]2;t{i}\x07\x1b[22;2t").as_bytes());
    }
    let mut seen = Vec::new();
    for _ in 0..12 {
        t.advance(b"\x1b]2;none\x07\x1b[23;2t");
        seen.push(t.title().to_owned());
    }
    let want: Vec<String> = (2..12)
        .rev()
        .map(|i| format!("t{i}"))
        .chain(["none".into(), "none".into()])
        .collect();
    assert_eq!(seen, want);
}

#[test]
fn title_stack_depth_zero_disables() {
    let mut c = cfg(10, 2);
    c.limits.title_stack_depth = 0;
    let mut t = Terminal::new(c);
    t.advance(b"\x1b]2;a\x07\x1b[22t\x1b]2;b\x07\x1b[23t");
    assert_eq!(t.title(), "b");
}

#[test]
fn ris_clears_title_stack() {
    let t = with(10, 2, "\x1b]2;a\x07\x1b[22t\x1bc\x1b]2;b\x07\x1b[23t");
    assert_eq!(t.title(), "b");
}

#[test]
fn title_reports_off_by_default() {
    // Spec "Reports": title reports are off by default.
    let mut t = with(10, 2, "\x1b]0;secret\x07\x1b[20t\x1b[21t");
    assert_eq!(replies(&mut t), "");
}

#[test]
fn title_reports_when_enabled() {
    // xterm ctlseqs: 20 -> OSC L label ST, 21 -> OSC l title ST.
    let mut c = cfg(10, 2);
    c.reports.title_report = true;
    let mut t = Terminal::new(c);
    t.advance(b"\x1b]1;ico\x07\x1b]2;win\x07\x1b[20t\x1b[21t");
    assert_eq!(replies(&mut t), "\x1b]Lico\x1b\\\x1b]lwin\x1b\\");
    let mut c = cfg(10, 2);
    c.reports.title_report = true;
    c.role = EngineRole::Mirror;
    let mut t = Terminal::new(c);
    t.advance(b"\x1b[21t");
    assert_eq!(replies(&mut t), "");
}
