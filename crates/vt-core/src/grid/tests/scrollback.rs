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

/// No row limit: the memory limit alone evicts, and the ring grows with
/// the rows kept (nothing is allocated for the unlimited row count).
#[test]
fn unlimited_rows_evict_by_memory() {
    let mut g = grid(10, 2);
    let per_row = 80 + std::mem::size_of::<crate::grid::Row>() as u64;
    g.set_history_limits(crate::config::UNLIMITED_SCROLLBACK_ROWS, per_row * 7);
    assert!(g.memory_bytes() < 64 << 10);
    scroll_lines(&mut g, 50);
    assert_eq!(g.history_len(), 7);
    ok(&g);
}

/// No memory limit: the row limit alone evicts.
#[test]
fn unlimited_memory_evicts_by_rows() {
    let mut g = grid(10, 2);
    g.set_history_limits(6, crate::config::UNLIMITED_SCROLLBACK_BYTES);
    scroll_lines(&mut g, 50);
    assert_eq!(g.history_len(), 6);
    ok(&g);
}

/// Limits above the former hard maxima (1 000 000 rows, 4 GiB) are kept
/// as given, and both unlimited together keep every row.
#[test]
fn limits_above_the_old_maxima_are_honoured() {
    let mut g = grid(4, 2);
    g.set_history_limits(2_500_000, 6 << 30);
    assert_eq!(g.history_limits(), (2_500_000, 6 << 30));
    g.set_history_limits(
        crate::config::UNLIMITED_SCROLLBACK_ROWS,
        crate::config::UNLIMITED_SCROLLBACK_BYTES,
    );
    scroll_lines(&mut g, 3000);
    assert_eq!(g.history_len(), 3000);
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

/// The steady-state scroll path (`retire_to_history` swapping the evicted
/// row into the ring) must leave exactly the state of the generic path
/// (take the row, `push_history`, reuse the spare, reset), whatever the
/// row and byte caps and whatever the row costs (grapheme tails and links
/// make rows heavier).
#[test]
fn retire_to_history_equals_generic_push() {
    use crate::grid::{HyperlinkId, Row};
    use std::collections::VecDeque;

    /// The pre-optimisation full-screen scroll by one row.
    fn generic_scroll(g: &mut Grid, style: StyleId) {
        let rows = g.active.len();
        let cols = g.size.cols;
        let p = g.top;
        let old = std::mem::take(&mut g.active[p]);
        let mut fresh = g.push_history(old).unwrap_or_default();
        fresh.reset(cols, style);
        g.active[p] = fresh;
        g.top = (g.top + 1) % rows;
        g.full_damage = true;
    }

    type State = (Vec<Row>, VecDeque<Row>, u64, u64, usize);
    fn snapshot(g: &Grid) -> State {
        let rows: Vec<_> = (0..g.size.rows)
            .map(|r| g.arow(r).cloned().unwrap_or_default())
            .collect();
        (rows, g.history.clone(), g.history_bytes, g.first_id, g.top)
    }

    let mut x: u64 = 0x2545_F491_4F6C_DD1D;
    let mut next = move |n: u64| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x % n.max(1)
    };
    for round in 0..60 {
        let cols = 3 + next(10) as u16;
        let rows = 1 + next(5) as u16;
        let mut a = grid(cols, rows);
        let max_rows = next(8) as u32;
        let row_cost = u64::from(cols) * 8 + std::mem::size_of::<Row>() as u64;
        let max_bytes = if next(2) == 0 {
            4 << 30
        } else {
            row_cost * (1 + next(6)) + next(200)
        };
        a.set_history_limits(max_rows, max_bytes);
        let mut b = a.clone();
        for step in 0..120 {
            let row = rows - 1;
            let extra = next(4);
            for g in [&mut a, &mut b] {
                put(g, row, 0, "abc");
                match extra {
                    0 => {
                        let _ = g.append_to_cluster(row, 0, '\u{301}', 32);
                        let _ = g.append_to_cluster(row, 0, '\u{302}', 32);
                    }
                    1 => g.set_hyperlink(row, 1..2, HyperlinkId::new(1)),
                    _ => {}
                }
            }
            a.scroll_up(Region::full(a.size()), 1, StyleId::DEFAULT);
            generic_scroll(&mut b, StyleId::DEFAULT);
            assert_eq!(snapshot(&a), snapshot(&b), "round {round} step {step}");
            a.check().unwrap();
        }
    }
}
