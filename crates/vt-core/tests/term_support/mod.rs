//! Shared helpers for the `term_*` integration tests.
#![allow(dead_code)]

use hermitty_vt_core::grid::CellFlags;
use hermitty_vt_core::{Config, Size, Terminal};

/// A terminal of `cols` x `rows` with DECRQCRA enabled.
pub fn term(cols: u16, rows: u16) -> Terminal {
    let mut c = Config {
        size: Size::new(cols, rows),
        ..Config::default()
    };
    c.reports.rectangle_checksum = true;
    Terminal::new(c)
}

/// A terminal with `bytes` already fed.
pub fn with(cols: u16, rows: u16, bytes: &str) -> Terminal {
    let mut t = term(cols, rows);
    t.advance(bytes.as_bytes());
    t
}

/// Text of active row `row`, empty cells as spaces, trailing spaces trimmed.
pub fn line(t: &Terminal, row: u16) -> String {
    t.grid()
        .active_row(row)
        .map(|r| r.text())
        .unwrap_or_default()
        .trim_end()
        .to_owned()
}

/// Every active row joined with `|`.
pub fn screen(t: &Terminal) -> String {
    (0..t.size().rows)
        .map(|r| line(t, r))
        .collect::<Vec<_>>()
        .join("|")
}

/// (row, col, pending_wrap).
pub fn cur(t: &Terminal) -> (u16, u16, bool) {
    let c = t.cursor();
    (c.row, c.col, c.pending_wrap)
}

/// Pending replies as a string (escapes kept).
pub fn replies(t: &mut Terminal) -> String {
    let mut out = Vec::new();
    t.take_replies(&mut out);
    String::from_utf8_lossy(&out).into_owned()
}

/// Flags of a cell.
pub fn flags(t: &Terminal, row: u16, col: u16) -> CellFlags {
    t.grid()
        .active_row(row)
        .and_then(|r| r.cell(col))
        .map_or(CellFlags::NONE, |c| c.flags())
}

/// The cluster text of a cell.
pub fn cell(t: &Terminal, row: u16, col: u16) -> String {
    t.grid()
        .active_row(row)
        .and_then(|r| r.cell(col))
        .map(|c| c.text())
        .unwrap_or_default()
}

/// Wide-character pairing holds on every active row.
pub fn assert_pairs(t: &Terminal) {
    for r in 0..t.size().rows {
        let row = t.grid().active_row(r).unwrap();
        let cells = row.row().cells();
        for (i, c) in cells.iter().enumerate() {
            if c.flags().contains(CellFlags::WIDE) {
                assert!(
                    cells
                        .get(i + 1)
                        .is_some_and(|n| n.flags().contains(CellFlags::SPACER)),
                    "row {r}: wide at {i} without spacer"
                );
            }
            if c.flags().contains(CellFlags::SPACER) {
                assert!(
                    i > 0 && cells[i - 1].flags().contains(CellFlags::WIDE),
                    "row {r}: orphan spacer at {i}"
                );
            }
        }
    }
}
