//! Style interning and collection.

use super::*;
use crate::grid::style::STYLE_GC_MIN;
use crate::grid::{Color, StyleTable};

fn fg(i: u32) -> Style {
    Style {
        fg: Color::Rgb((i >> 16) as u8, (i >> 8) as u8, i as u8),
        ..Style::DEFAULT
    }
}

#[test]
fn interning_is_stable_and_default_is_zero() {
    let mut g = grid(4, 2);
    assert_eq!(g.intern_style(&Style::DEFAULT), StyleId::DEFAULT);
    let a = g.intern_style(&fg(1));
    let b = g.intern_style(&fg(2));
    assert_ne!(a, b);
    assert_ne!(a, StyleId::DEFAULT);
    assert_eq!(g.intern_style(&fg(1)), a);
    assert_eq!(*g.styles().get(a), fg(1));
    assert_eq!(g.styles().len(), 3);
    // Deterministic: a second grid fed the same styles gives the same ids.
    let mut h = grid(4, 2);
    assert_eq!(h.intern_style(&fg(1)), a);
    assert_eq!(h.intern_style(&fg(2)), b);
}

#[test]
fn unknown_id_reads_default() {
    let t = StyleTable::default();
    assert_eq!(*t.get(StyleId(12345)), Style::DEFAULT);
    assert!(!t.contains(StyleId(1)));
    assert!(t.contains(StyleId::DEFAULT));
}

#[test]
fn collection_frees_unused_and_keeps_used() {
    let mut g = grid(8, 2);
    let used = g.intern_style(&fg(0xABCDEF));
    put(&mut g, 0, 0, "x");
    g.write_ascii(0, 1, 7, b"y", used);
    for i in 0..(STYLE_GC_MIN as u32 * 3) {
        let _ = g.intern_style(&fg(i));
        ok(&g);
    }
    // Collections ran: the table stays below 2 * threshold.
    assert!(
        g.styles().len() <= 2 * STYLE_GC_MIN + 8,
        "{}",
        g.styles().len()
    );
    // The used style survived with the same id and value.
    assert_eq!(*g.styles().get(used), fg(0xABCDEF));
    assert_eq!(cell(&g, 0, 1).style_id(), used);
    // Interning it again finds the same id.
    assert_eq!(g.intern_style(&fg(0xABCDEF)), used);
}

#[test]
fn recent_id_survives_collection() {
    let mut g = grid(4, 1);
    for i in 0..(STYLE_GC_MIN as u32 - 2) {
        let _ = g.intern_style(&fg(i));
    }
    // The pen interns its style but has printed nothing yet.
    let pen = g.intern_style(&fg(0x77_0000));
    // The next new style triggers a collection.
    let _ = g.intern_style(&fg(0x88_0000));
    let _ = g.intern_style(&fg(0x99_0000));
    assert_eq!(*g.styles().get(pen), fg(0x77_0000));
    g.write_ascii(0, 0, 3, b"ab", pen);
    assert_eq!(
        *g.active_row(0).unwrap().cell(0).unwrap().style(),
        fg(0x77_0000)
    );
    ok(&g);
}

#[test]
fn explicit_collection_drops_everything_unreferenced() {
    let mut g = grid(4, 1);
    let ids: Vec<_> = (0..10).map(|i| g.intern_style(&fg(i + 1))).collect();
    g.write_ascii(0, 0, 3, b"a", ids[3]);
    // Push the recent roots out with styles that are then used.
    for k in 0..4 {
        let id = g.intern_style(&fg(100 + k));
        g.write_ascii(0, 0, 3, b"a", id);
    }
    g.write_ascii(0, 1, 3, b"b", ids[3]);
    g.collect_styles();
    assert!(g.styles().contains(ids[3]));
    assert!(!g.styles().contains(ids[0]));
    // Freed ids are recycled lowest first.
    let again = g.intern_style(&fg(500));
    assert_eq!(again, ids[0]);
    ok(&g);
}
