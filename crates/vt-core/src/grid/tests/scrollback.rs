//! Scrollback ring, caps, row reuse and memory accounting.

use super::*;

fn scroll_lines(g: &mut Grid, n: usize) {
    let cols = usize::from(g.size().cols);
    let bottom = g.size().rows - 1;
    let line: Vec<u8> = (0..cols).map(|i| b'a' + (i % 26) as u8).collect();
    for _ in 0..n {
        g.write_ascii(bottom, 0, g.size().cols - 1, &line, StyleId::DEFAULT);
        g.scroll_up(full(g), 1, StyleId::DEFAULT);
    }
}

#[test]
fn row_cap_evicts_oldest_and_ids_advance() {
    let mut g = grid(3, 2);
    g.set_history_limits(4, u64::MAX);
    for i in 0..10u8 {
        put(&mut g, 1, 0, &format!("{i:03}"));
        g.scroll_up(full(&g), 1, StyleId::DEFAULT);
    }
    assert_eq!(g.history_len(), 4);
    assert_eq!(htext(&g, 0), "005");
    assert_eq!(htext(&g, 3), "008");
    assert_eq!(g.oldest_row_id().0, 6);
    assert_eq!(g.row_by_id(crate::grid::RowId(5)).map(|r| r.text()), None);
    assert_eq!(g.row_by_id(crate::grid::RowId(9)).unwrap().text(), "008");
    ok(&g);
}

#[test]
fn byte_cap_evicts_oldest() {
    let mut g = grid(10, 2);
    // Each row costs 80 bytes of cells plus its struct.
    let per_row = 80 + std::mem::size_of::<crate::grid::Row>() as u64;
    g.set_history_limits(1000, per_row * 5);
    scroll_lines(&mut g, 20);
    assert_eq!(g.history_len(), 5);
    ok(&g);
    // Lowering the caps evicts immediately.
    g.set_history_limits(2, u64::MAX);
    assert_eq!(g.history_len(), 2);
    g.set_history_limits(0, 0);
    assert_eq!(g.history_len(), 0);
    scroll_lines(&mut g, 3);
    assert_eq!(g.history_len(), 0);
    ok(&g);
}

#[test]
fn evicted_row_buffer_is_reused() {
    let mut g = grid(16, 2);
    g.set_history_limits(3, u64::MAX);
    scroll_lines(&mut g, 3);
    let oldest = g.history_row(0).unwrap().row().cells().as_ptr();
    // The next scroll evicts the oldest row; its buffer becomes the new
    // bottom row.
    g.scroll_up(full(&g), 1, StyleId::DEFAULT);
    let bottom = g.active_row(1).unwrap().row().cells().as_ptr();
    assert_eq!(oldest, bottom);
    assert_eq!(text(&g, 1), " ".repeat(16));
}

#[test]
fn full_screen_scroll_rotates_without_copying() {
    let mut g = grid(4, 3);
    fill(&mut g, &["aaaa", "bbbb", "cccc"]);
    let second = g.active_row(1).unwrap().row().cells().as_ptr();
    g.scroll_up(full(&g), 1, StyleId::DEFAULT);
    assert_eq!(g.active_row(0).unwrap().row().cells().as_ptr(), second);
    assert_eq!(text(&g, 0), "bbbb");
}

#[test]
fn history_is_kept_in_order_across_many_scrolls() {
    let mut g = grid(5, 3);
    g.set_history_limits(50, u64::MAX);
    for i in 0..200u32 {
        put(&mut g, 2, 0, &format!("{:05}", i));
        g.scroll_up(full(&g), 1, StyleId::DEFAULT);
    }
    for i in 0..50 {
        assert_eq!(htext(&g, i), format!("{:05}", 148 + i));
    }
    ok(&g);
}

/// Exit bar (spec 13.6): idle heap for 80x24 at most 64 KiB, and 10 000 rows
/// of 80-column scrollback at most 8 MB, measured with `memory_bytes`.
#[test]
fn memory_exit_bar() {
    let g = grid(80, 24);
    let idle = g.memory_bytes();
    eprintln!("idle 80x24 primary grid: {idle} bytes");
    assert!(idle <= 64 * 1024, "idle {idle}");

    let mut g = grid(80, 24);
    scroll_lines(&mut g, 10_024);
    assert_eq!(g.history_len(), 10_000);
    let full_mem = g.memory_bytes();
    eprintln!("80x24 + 10000x80 scrollback: {full_mem} bytes");
    assert!(full_mem <= 8_000_000, "scrollback {full_mem}");
    // Cells alone are 10 000 * 80 * 8 = 6.4 MB; the rest is row structs
    // and ring slack.
    assert!(full_mem >= 6_400_000);
    ok(&g);
}

#[test]
fn memory_accounting_counts_side_tables() {
    let mut g = grid(8, 2);
    let base = g.memory_bytes();
    put(&mut g, 0, 0, "e");
    for _ in 0..20 {
        g.append_to_cluster(0, 0, '\u{301}', 64);
    }
    assert!(g.memory_bytes() >= base + 40);
}
