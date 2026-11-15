//! Grid unit tests. The mutation contract (`ops.rs`) is crate-internal, so
//! these live inside the crate.

mod links;
mod ops;
mod prop;
mod reflow;
mod scrollback;
mod styles;

use super::ops::Region;
use super::{Cell, CellFlags, Grid, Screen, Size, Style, StyleId};

pub(super) fn grid(cols: u16, rows: u16) -> Grid {
    Grid::new(Screen::Primary, Size::new(cols, rows))
}

pub(super) fn alt(cols: u16, rows: u16) -> Grid {
    Grid::new(Screen::Alternate, Size::new(cols, rows))
}

/// Active row text; an empty cell reads as a space, spacers read as nothing.
pub(super) fn text(g: &Grid, row: u16) -> String {
    g.active_row(row).map(|r| r.text()).unwrap_or_default()
}

/// Scrollback row text.
pub(super) fn htext(g: &Grid, i: usize) -> String {
    g.history_row(i).map(|r| r.text()).unwrap_or_default()
}

/// Writes `s` (ASCII) at a position with the default style.
pub(super) fn put(g: &mut Grid, row: u16, col: u16, s: &str) {
    let right = g.size().cols - 1;
    g.write_ascii(row, col, right, s.as_bytes(), StyleId::DEFAULT);
}

/// Fills each row with its text.
pub(super) fn fill(g: &mut Grid, rows: &[&str]) {
    for (i, s) in rows.iter().enumerate() {
        put(g, i as u16, 0, s);
    }
}

pub(super) fn ok(g: &Grid) {
    if let Err(e) = g.check() {
        panic!("invariant violated: {e}");
    }
}

pub(super) fn cell(g: &Grid, row: u16, col: u16) -> Cell {
    g.cell_at(row, col).unwrap()
}

pub(super) fn wide(g: &mut Grid, row: u16, col: u16, c: char) {
    g.write_char(row, col, c, 2, StyleId::DEFAULT, CellFlags::NONE);
}

pub(super) fn red_bg(g: &mut Grid) -> StyleId {
    g.intern_style(&Style {
        bg: super::Color::Palette(1),
        ..Style::DEFAULT
    })
}

pub(super) fn full(g: &Grid) -> Region {
    Region::full(g.size())
}

#[test]
fn blank_grid_reads_back() {
    let g = grid(3, 2);
    assert_eq!(g.active_row(1).unwrap().cols(), 3);
    assert!(g.active_row(2).is_none());
    let c = g.active_row(0).unwrap().cell(2).unwrap();
    assert_eq!(c.text(), "");
    assert_eq!(*c.style(), Style::DEFAULT);
    assert!(g.damage().is_full());
    assert_eq!(g.damage().rows().count(), 2);
    assert_eq!(g.row_by_id(g.active_row_id(1)).unwrap().cols(), 3);
    assert!(g.memory_bytes() >= 48);
    assert_eq!(std::mem::size_of::<Cell>(), 8);
    ok(&g);
}

#[test]
fn hostile_sizes_are_clamped() {
    let g = Grid::new(Screen::Primary, Size::new(0, 0));
    assert_eq!(g.size(), Size::new(1, 1));
    let g = Grid::new(Screen::Primary, Size::new(u16::MAX, 2));
    assert_eq!(g.size().cols, crate::config::MAX_COLS);
}
