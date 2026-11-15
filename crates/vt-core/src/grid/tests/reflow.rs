//! Spec section 6, rule by rule, plus the round-trip property.

use super::prop::Rng;
use super::*;
use crate::grid::ops::Anchor;
use crate::grid::{HyperlinkId, LineAttr, PromptKind, PromptMark};

const W: char = '\u{4E2D}';

/// A minimal printer with auto-wrap, as the executor does it: pending wrap
/// at the last column, wide characters that do not fit leave a wrap spacer.
/// Characters in U+4E00..U+9FFF are wide; everything else is narrow.
struct Pen {
    row: u16,
    col: u16,
    pending: bool,
}

impl Pen {
    fn new() -> Self {
        Self {
            row: 0,
            col: 0,
            pending: false,
        }
    }

    fn anchor(&self) -> Anchor {
        Anchor {
            row: self.row,
            col: self.col,
        }
    }

    fn newline(&mut self, g: &mut Grid) {
        self.pending = false;
        self.col = 0;
        if self.row + 1 >= g.size().rows {
            g.scroll_up(full(g), 1, StyleId::DEFAULT);
        } else {
            self.row += 1;
        }
    }

    fn wrap(&mut self, g: &mut Grid) {
        g.set_wrapped(self.row, true);
        self.newline(g);
    }

    fn print(&mut self, g: &mut Grid, s: &str) {
        let cols = g.size().cols;
        for c in s.chars() {
            if c == '\n' {
                self.newline(g);
                continue;
            }
            let w: u16 = if ('\u{4E00}'..='\u{9FFF}').contains(&c) {
                2
            } else {
                1
            };
            if w > cols {
                continue;
            }
            if self.pending {
                self.wrap(g);
            }
            if self.col + w > cols {
                g.set_wrap_spacer(self.row, self.col, StyleId::DEFAULT);
                self.wrap(g);
            }
            g.write_char(
                self.row,
                self.col,
                c,
                w as u8,
                StyleId::DEFAULT,
                CellFlags::NONE,
            );
            if self.col + w >= cols {
                self.col = cols - 1;
                self.pending = true;
            } else {
                self.col += w;
            }
        }
    }
}

/// Logical lines of the whole grid (scrollback included): wrap spacers
/// dropped, trailing spaces trimmed, trailing empty lines dropped.
fn lines(g: &Grid) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut add = |r: crate::grid::RowRef<'_>, out: &mut Vec<String>| {
        for c in r.cells() {
            let f = c.flags();
            if f.contains(CellFlags::SPACER) || f.contains(CellFlags::WRAP_SPACER) {
                continue;
            }
            if c.cell().is_empty() {
                cur.push(' ');
            } else {
                c.write_text(&mut cur);
            }
        }
        if !r.wrapped() {
            out.push(cur.trim_end().to_string());
            cur.clear();
        }
    };
    for i in 0..g.history_len() {
        add(g.history_row(i).unwrap(), &mut out);
    }
    for r in 0..g.size().rows {
        add(g.active_row(r).unwrap(), &mut out);
    }
    if !cur.is_empty() {
        out.push(cur.trim_end().to_string());
    }
    while out.last().is_some_and(String::is_empty) {
        out.pop();
    }
    out
}

/// Offset of the cursor within its logical line, counting content cells
/// (wrap spacers excluded), and the index of that line.
fn cursor_offset(g: &Grid, a: Anchor) -> (usize, usize) {
    let mut line = 0;
    let mut off = 0;
    let total = g.history_len() + usize::from(g.size().rows);
    let abs = g.history_len() + usize::from(a.row);
    for i in 0..total {
        let r = if i < g.history_len() {
            g.history_row(i).unwrap()
        } else {
            g.active_row((i - g.history_len()) as u16).unwrap()
        };
        let take = if i == abs {
            usize::from(a.col)
        } else {
            r.cols().into()
        };
        off += r.row().cells()[..take]
            .iter()
            .filter(|c| !c.flags().contains(CellFlags::WRAP_SPACER))
            .count();
        if i == abs {
            return (line, off);
        }
        if !r.wrapped() {
            line += 1;
            off = 0;
        }
    }
    (line, off)
}

/// Every stored row, oldest first, without the blank rows at the bottom.
fn all_rows(g: &Grid) -> Vec<crate::grid::Row> {
    let mut v: Vec<_> = (0..g.history_len())
        .map(|i| g.history_row(i).unwrap().row().clone())
        .chain((0..g.size().rows).map(|r| g.active_row(r).unwrap().row().clone()))
        .collect();
    while v.last().is_some_and(crate::grid::Row::is_blank) {
        v.pop();
    }
    v
}

fn resize(g: &mut Grid, cols: u16, rows: u16, anchors: &mut [Anchor]) {
    g.resize(Size::new(cols, rows), anchors);
    ok(g);
}

// ----- always -----

#[test]
fn resize_sets_full_damage_and_new_epoch() {
    for mut g in [grid(4, 3), alt(4, 3)] {
        g.clear_damage();
        let e = g.geometry_epoch();
        resize(&mut g, 4, 3, &mut []);
        assert!(g.damage().is_full());
        assert_eq!(g.geometry_epoch(), e + 1);
        resize(&mut g, 0, 0, &mut []);
        assert_eq!(g.size(), Size::new(1, 1));
        resize(&mut g, u16::MAX, 3, &mut []);
        assert_eq!(g.size().cols, crate::config::MAX_COLS);
    }
}

// ----- alternate screen -----

#[test]
fn alternate_width_cuts_pads_and_clears_wrap() {
    let mut g = alt(5, 2);
    put(&mut g, 0, 0, "abc");
    wide(&mut g, 0, 3, W);
    g.set_wrapped(0, true);
    g.append_to_cluster(0, 2, '\u{301}', 8);
    g.set_hyperlink(0, 2..5, HyperlinkId::new(1));
    resize(&mut g, 4, 2, &mut []);
    // The wide character's spacer would fall outside: blank.
    assert_eq!(text(&g, 0), "abc\u{301} ");
    assert!(!g.active_row(0).unwrap().wrapped());
    assert_eq!(
        g.active_row(0).unwrap().row().hyperlink_spans()[0].end,
        3,
        "span cut where the wide character was blanked"
    );
    resize(&mut g, 7, 2, &mut []);
    assert_eq!(text(&g, 0), "abc\u{301}    ");
    assert_eq!(g.history_len(), 0);
}

#[test]
fn alternate_height_removes_bottom_or_top_for_cursor() {
    let mut g = alt(2, 4);
    fill(&mut g, &["aa", "bb", "cc", "dd"]);
    let mut a = [Anchor { row: 1, col: 1 }, Anchor { row: 3, col: 1 }];
    resize(&mut g, 2, 2, &mut a);
    assert_eq!((text(&g, 0), text(&g, 1)), ("aa".into(), "bb".into()));
    assert_eq!(a[0], Anchor { row: 1, col: 1 });
    assert_eq!(a[1], Anchor { row: 1, col: 1 }, "saved cursor clamped");
    // Cursor on the last row: rows leave from the top, not to history.
    let mut g = alt(2, 4);
    fill(&mut g, &["aa", "bb", "cc", "dd"]);
    let mut a = [Anchor { row: 3, col: 0 }, Anchor { row: 0, col: 0 }];
    resize(&mut g, 2, 2, &mut a);
    assert_eq!((text(&g, 0), text(&g, 1)), ("cc".into(), "dd".into()));
    assert_eq!(a[0].row, 1);
    assert_eq!(a[1].row, 0);
    assert_eq!(g.history_len(), 0);
    // Growing adds blank rows at the bottom.
    resize(&mut g, 2, 3, &mut a);
    assert_eq!(text(&g, 2), "  ");
    assert_eq!(text(&g, 0), "cc");
}

// ----- primary: rules 1 and 3 -----

#[test]
fn rule1_3_logical_lines_rewrap() {
    let mut g = grid(4, 4);
    let mut p = Pen::new();
    p.print(&mut g, "abcdefghij\nxy");
    assert_eq!(lines(&g), ["abcdefghij", "xy"]);
    assert!(g.active_row(0).unwrap().wrapped());
    let mut a = [p.anchor()];
    resize(&mut g, 6, 4, &mut a);
    assert_eq!(text(&g, 0), "abcdef");
    assert_eq!(text(&g, 1), "ghij  ");
    assert!(g.active_row(0).unwrap().wrapped());
    assert!(!g.active_row(1).unwrap().wrapped(), "last row of a line");
    assert_eq!(lines(&g), ["abcdefghij", "xy"]);
    resize(&mut g, 3, 6, &mut a);
    assert_eq!(text(&g, 0), "abc");
    assert_eq!(text(&g, 3), "j  ");
    assert_eq!(lines(&g), ["abcdefghij", "xy"]);
}

#[test]
fn rule3_empty_logical_line_is_one_blank_row() {
    let mut g = grid(4, 4);
    let mut p = Pen::new();
    p.print(&mut g, "abcdef\n\nxy");
    let mut a = [p.anchor()];
    resize(&mut g, 2, 8, &mut a);
    assert_eq!(text(&g, 3), "  ");
    assert!(!g.active_row(3).unwrap().wrapped());
    assert_eq!(text(&g, 4), "xy");
    assert_eq!(lines(&g), ["abcdef", "", "xy"]);
}

#[test]
fn rule3_wide_character_never_splits() {
    let mut g = grid(6, 3);
    let mut p = Pen::new();
    p.print(&mut g, "ab\u{4E2D}\u{4E2D}");
    let mut a = [p.anchor()];
    // Width 5: "ab中" then 中 would start in col 4 (last): wrap spacer.
    resize(&mut g, 5, 3, &mut a);
    let r0 = g.active_row(0).unwrap();
    assert!(r0.cell(4).unwrap().flags().contains(CellFlags::WRAP_SPACER));
    assert!(r0.wrapped());
    assert_eq!(cell(&g, 1, 0).ch(), Some(W));
    assert_eq!(lines(&g), ["ab\u{4E2D}\u{4E2D}"]);
    // Widen again: the wrap spacer is removed.
    resize(&mut g, 6, 3, &mut a);
    assert_eq!(text(&g, 0), "ab\u{4E2D}\u{4E2D}");
    assert!(!g.active_row(0).unwrap().wrapped());
}

#[test]
fn rule3_wide_in_one_column_is_kept_narrow() {
    let mut g = grid(4, 2);
    let mut p = Pen::new();
    p.print(&mut g, "a\u{4E2D}");
    let mut a = [p.anchor()];
    resize(&mut g, 1, 4, &mut a);
    assert_eq!(lines(&g), ["a\u{4E2D}"]);
    let no_wide = |g: &Grid| {
        all_rows(g).iter().all(|r| {
            r.cells().iter().all(|c| {
                !c.flags().contains(CellFlags::WIDE) && !c.flags().contains(CellFlags::SPACER)
            })
        })
    };
    assert!(no_wide(&g), "kept as a one-column cell");
    // It stays narrow when the width grows again.
    resize(&mut g, 4, 4, &mut a);
    assert_eq!(lines(&g), ["a\u{4E2D}"]);
    assert!(no_wide(&g));
}

#[test]
fn rule3_side_tables_move_with_cells_and_marks_clamp() {
    let mut g = grid(4, 3);
    let mut p = Pen::new();
    p.print(&mut g, "abcdefg");
    // Grapheme on 'f' (row 1 col 1), link over "cde" (crosses the wrap).
    g.append_to_cluster(1, 1, '\u{301}', 8);
    let l = HyperlinkId::new(5);
    g.set_hyperlink(0, 2..4, l);
    g.set_hyperlink(1, 0..1, l);
    g.add_prompt_mark(
        1,
        PromptMark {
            kind: PromptKind::OutputStart,
            col: 3,
            exit_code: None,
        },
    );
    let mut a = [p.anchor()];
    resize(&mut g, 8, 3, &mut a);
    let r = g.active_row(0).unwrap();
    assert_eq!(r.text(), "abcdef\u{301}g ");
    assert_eq!(r.row().hyperlink_spans().len(), 1);
    assert_eq!(
        (
            r.row().hyperlink_spans()[0].start,
            r.row().hyperlink_spans()[0].end
        ),
        (2, 5)
    );
    // The mark was at old (1, 3): content offset 7, which is past the
    // trimmed content and lands at column 7 of the single row.
    assert_eq!(r.row().prompt_marks()[0].col, 7);
    // Narrow to 2: the mark's offset moves with the text; a column past the
    // row clamps to the last column.
    resize(&mut g, 2, 6, &mut a);
    let marks: Vec<_> = (0..6)
        .flat_map(|i| g.active_row(i).unwrap().row().prompt_marks().to_vec())
        .collect();
    assert_eq!(marks.len(), 1);
    assert!(marks[0].col <= 1);
    assert_eq!(lines(&g), ["abcdef\u{301}g"]);
    let linked: String = (0..6)
        .flat_map(|i| {
            let r = g.active_row(i).unwrap();
            r.cells()
                .filter(|c| c.hyperlink() == l)
                .map(|c| c.text())
                .collect::<Vec<_>>()
        })
        .collect();
    assert_eq!(linked, "cde");
}

// ----- primary: rule 2 -----

#[test]
fn rule2_trims_empty_but_keeps_styled_blanks() {
    let mut g = grid(6, 2);
    put(&mut g, 0, 0, "ab");
    let red = red_bg(&mut g);
    g.erase(0, 3..4, red, false);
    let mut a = [Anchor { row: 1, col: 0 }];
    resize(&mut g, 3, 3, &mut a);
    // "ab", empty, red blank: the red cell is content, the trailing empties
    // are not, so the line is 4 cells: two rows at width 3.
    assert!(g.active_row(0).unwrap().wrapped());
    assert_eq!(cell(&g, 1, 0).style_id(), red);
    assert!(!g.active_row(1).unwrap().wrapped());
}

#[test]
fn rule2_cursor_line_not_trimmed_left_of_cursor() {
    let mut g = grid(10, 2);
    put(&mut g, 0, 0, "ab");
    let mut a = [Anchor { row: 0, col: 8 }];
    resize(&mut g, 4, 4, &mut a);
    // The line keeps 9 cells (cursor at offset 8): 3 rows at width 4.
    assert!(g.active_row(0).unwrap().wrapped());
    assert!(g.active_row(1).unwrap().wrapped());
    assert_eq!(a[0], Anchor { row: 2, col: 0 });
    // A line without the cursor is trimmed: "ab" only, one row.
    let mut g = grid(10, 2);
    put(&mut g, 0, 0, "ab");
    let mut a = [Anchor { row: 1, col: 0 }];
    resize(&mut g, 4, 4, &mut a);
    assert!(!g.active_row(0).unwrap().wrapped());
}

// ----- primary: rule 4 -----

#[test]
fn rule4_cursor_and_saved_cursor_follow_their_offset() {
    let mut g = grid(5, 4);
    let mut p = Pen::new();
    p.print(&mut g, "0123456789ab");
    // Cursor after 'b' at (2, 2); saved cursor on '7' at (1, 2).
    let mut a = [p.anchor(), Anchor { row: 1, col: 2 }];
    assert_eq!(a[0], Anchor { row: 2, col: 2 });
    resize(&mut g, 4, 4, &mut a);
    assert_eq!(a[0], Anchor { row: 3, col: 0 }, "offset 12 at width 4");
    assert_eq!(a[1], Anchor { row: 1, col: 3 }, "offset 7 at width 4");
    assert_eq!(cell(&g, a[1].row, a[1].col).ch(), Some('7'));
    resize(&mut g, 7, 4, &mut a);
    assert_eq!(a[0], Anchor { row: 1, col: 5 });
    assert_eq!(cell(&g, a[1].row, a[1].col).ch(), Some('7'));
}

#[test]
fn rule4_offset_ignores_wrap_spacers() {
    let mut g = grid(3, 3);
    let mut p = Pen::new();
    p.print(&mut g, "a\u{4E2D}\u{4E2D}x");
    // Rows: "a中", "中x" — no spacer at width 3 since 中 fits at col 1.
    // At width 2: "a" + wrap spacer, "中", "中", "x".
    let mut a = [p.anchor(), Anchor { row: 1, col: 2 }];
    let before = cell(&g, a[1].row, a[1].col);
    resize(&mut g, 2, 5, &mut a);
    assert_eq!(cell(&g, a[1].row, a[1].col), before, "saved cursor on x");
    resize(&mut g, 3, 3, &mut a);
    assert_eq!(cell(&g, a[1].row, a[1].col), before);
}

// ----- primary: rule 5 -----

#[test]
fn rule5_shrink_removes_blank_rows_below_cursor_first() {
    let mut g = grid(4, 5);
    fill(&mut g, &["aaaa", "bbbb"]);
    let mut a = [Anchor { row: 1, col: 3 }];
    resize(&mut g, 4, 3, &mut a);
    assert_eq!(g.history_len(), 0);
    assert_eq!(text(&g, 0), "aaaa");
    assert_eq!(a[0].row, 1);
}

#[test]
fn rule5_shrink_then_pushes_top_rows_to_history() {
    let mut g = grid(4, 4);
    fill(&mut g, &["aaaa", "bbbb", "cccc", "dddd"]);
    let mut a = [Anchor { row: 2, col: 0 }];
    resize(&mut g, 4, 2, &mut a);
    // One blank-free row below the cursor: no blank rows to remove, so two
    // rows leave the top.
    assert_eq!(g.history_len(), 2);
    assert_eq!(htext(&g, 0), "aaaa");
    assert_eq!(text(&g, 0), "cccc");
    assert_eq!(a[0].row, 0);
}

#[test]
fn rule5_cursor_stays_visible_when_rows_below_exceed_height() {
    let mut g = grid(4, 4);
    fill(&mut g, &["aaaa", "bbbb", "cccc", "dddd"]);
    let mut a = [Anchor { row: 0, col: 0 }];
    resize(&mut g, 4, 2, &mut a);
    assert_eq!(a[0].row, 0);
    assert_eq!(text(&g, 0), "aaaa");
    assert_eq!(text(&g, 1), "bbbb");
    assert!(!g.active_row(1).unwrap().wrapped());
}

#[test]
fn rule5_grow_pulls_from_history_and_cursor_moves_down() {
    let mut g = grid(4, 2);
    let mut p = Pen::new();
    p.print(&mut g, "aa\nbb\ncc\ndd");
    assert_eq!(g.history_len(), 2);
    let mut a = [p.anchor()];
    assert_eq!(a[0].row, 1);
    resize(&mut g, 4, 5, &mut a);
    assert_eq!(g.history_len(), 0);
    assert_eq!(text(&g, 0), "aa  ");
    assert_eq!(text(&g, 3), "dd  ");
    assert_eq!(text(&g, 4), "    ", "rest filled at the bottom");
    assert_eq!(a[0].row, 3);
}

#[test]
fn rule5_rewrap_changes_row_count() {
    // Narrowing makes the line longer; the screen scrolls content into
    // history rather than losing it.
    let mut g = grid(8, 2);
    let mut p = Pen::new();
    p.print(&mut g, "abcdefgh\nxy");
    let mut a = [p.anchor()];
    resize(&mut g, 4, 2, &mut a);
    assert_eq!(lines(&g), ["abcdefgh", "xy"]);
    assert_eq!(g.history_len(), 1);
    assert_eq!(text(&g, 1), "xy  ");
    assert_eq!(a[0], Anchor { row: 1, col: 2 });
}

// ----- primary: rules 6 and 7 -----

#[test]
fn rule6_caps_apply_after_reflow() {
    let mut g = grid(6, 2);
    g.set_history_limits(3, 1 << 20);
    let mut p = Pen::new();
    p.print(&mut g, "aaaaaa\nbbbbbb\ncccccc\ndddddd");
    let mut a = [p.anchor()];
    resize(&mut g, 2, 2, &mut a);
    assert_eq!(g.history_len(), 3);
    assert_eq!(text(&g, 1), "dd");
    assert_eq!(
        g.oldest_row_id(),
        crate::grid::RowId(0),
        "new epoch numbering"
    );
}

#[test]
fn rule7_line_attributes_reset_on_reflowed_rows() {
    let mut g = grid(6, 2);
    put(&mut g, 0, 0, "ab");
    g.set_line_attr(0, LineAttr::DoubleWidth);
    let mut a = [Anchor { row: 1, col: 0 }];
    // Height only: rows are not rewrapped and keep their attribute.
    resize(&mut g, 6, 3, &mut a);
    assert_eq!(
        g.active_row(0).unwrap().row().line_attr(),
        LineAttr::DoubleWidth
    );
    resize(&mut g, 5, 3, &mut a);
    assert_eq!(g.active_row(0).unwrap().row().line_attr(), LineAttr::Single);
}

// ----- round trip -----

/// Spec 6: widen, then narrow back. Logical-line text and the cursor offset
/// are unchanged, and rows whose content fitted are identical.
#[test]
fn round_trip_preserves_lines_and_cursor() {
    let words = [
        "a",
        "bb",
        "ccc",
        "\u{4E2D}",
        "x\u{4E2D}y",
        " ",
        "hello",
        "\n",
    ];
    for seed in 0..200u64 {
        let mut rng = Rng::new(seed);
        let cols = 2 + rng.below(12) as u16;
        let rows = 2 + rng.below(8) as u16;
        let mut g = grid(cols, rows);
        g.set_history_limits(100_000, 1 << 30);
        let mut p = Pen::new();
        let mut s = String::new();
        for _ in 0..rng.below(60) {
            s.push_str(rng.pick(&words));
        }
        p.print(&mut g, &s);
        let mut a = [p.anchor()];
        let lines0 = lines(&g);
        let off0 = cursor_offset(&g, a[0]);
        let rows0 = all_rows(&g);
        let wider = cols + 1 + rng.below(20) as u16;
        resize(&mut g, wider, rows + rng.below(3) as u16, &mut a);
        assert_eq!(lines(&g), lines0, "seed {seed} widen");
        resize(&mut g, cols, rows, &mut a);
        assert_eq!(lines(&g), lines0, "seed {seed} narrow back: {s:?}");
        assert_eq!(cursor_offset(&g, a[0]), off0, "seed {seed} cursor");
        // Every row comes back identical (scrollback included); only blank
        // rows at the bottom may differ in number.
        assert_eq!(all_rows(&g), rows0, "seed {seed} row identity");
    }
}

/// Narrowing first and widening back also preserves the text (the spec
/// requires the widen-first order; this is the stronger check).
#[test]
fn narrow_then_widen_preserves_lines() {
    let words = ["a", "bb", "\u{4E2D}", "q\u{4E2D}", " ", "word", "\n"];
    for seed in 500..700u64 {
        let mut rng = Rng::new(seed);
        let cols = 3 + rng.below(12) as u16;
        let rows = 2 + rng.below(6) as u16;
        let mut g = grid(cols, rows);
        g.set_history_limits(100_000, 1 << 30);
        let mut p = Pen::new();
        let mut s = String::new();
        for _ in 0..rng.below(50) {
            s.push_str(rng.pick(&words));
        }
        p.print(&mut g, &s);
        let mut a = [p.anchor()];
        let lines0 = lines(&g);
        let off0 = cursor_offset(&g, a[0]);
        let narrower = 2 + rng.below(u64::from(cols - 2)) as u16;
        resize(&mut g, narrower, rows, &mut a);
        assert_eq!(lines(&g), lines0, "seed {seed} narrow");
        resize(&mut g, cols, rows, &mut a);
        assert_eq!(lines(&g), lines0, "seed {seed} widen back");
        assert_eq!(cursor_offset(&g, a[0]), off0, "seed {seed} cursor");
    }
}
