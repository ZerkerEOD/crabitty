//! One test (or more) per mutation in `ops.rs`.

use super::*;
use crate::grid::{HyperlinkId, LineAttr, MAX_MARKS_PER_ROW, PromptKind, PromptMark};

const CJK: char = '\u{4E2D}';

// ----- write_ascii -----

#[test]
fn write_ascii_writes_and_clamps() {
    let mut g = grid(6, 2);
    g.clear_damage();
    assert_eq!(g.write_ascii(0, 1, 5, b"hello world", StyleId::DEFAULT), 5);
    assert_eq!(text(&g, 0), " hello");
    assert_eq!(g.write_ascii(1, 0, 2, b"abcdef", StyleId::DEFAULT), 3);
    assert_eq!(text(&g, 1), "abc   ");
    // Out of range row or column: nothing written.
    assert_eq!(g.write_ascii(2, 0, 5, b"x", StyleId::DEFAULT), 0);
    assert_eq!(g.write_ascii(0, 6, 9, b"x", StyleId::DEFAULT), 0);
    assert_eq!(g.write_ascii(0, 3, 2, b"x", StyleId::DEFAULT), 0);
    // A non-printable byte is stored as U+FFFD.
    g.write_ascii(1, 0, 5, b"\x1b", StyleId::DEFAULT);
    assert_eq!(cell(&g, 1, 0).ch(), Some('\u{FFFD}'));
    // Damage is per row.
    let d = g.damage();
    assert!(!d.is_full());
    assert!(d.is_row_damaged(0) && d.is_row_damaged(1));
    ok(&g);
}

#[test]
fn write_ascii_carries_style() {
    let mut g = grid(4, 1);
    let s = red_bg(&mut g);
    g.write_ascii(0, 0, 3, b"ab", s);
    assert_eq!(cell(&g, 0, 1).style_id(), s);
    assert_eq!(cell(&g, 0, 2).style_id(), StyleId::DEFAULT);
}

#[test]
fn write_ascii_over_wide_half_blanks_other_half() {
    let mut g = grid(6, 1);
    wide(&mut g, 0, 0, CJK);
    wide(&mut g, 0, 2, CJK);
    // Overwrite the spacer of the first and the lead of the second.
    put(&mut g, 0, 1, "xy");
    assert!(cell(&g, 0, 0).is_empty());
    assert!(!cell(&g, 0, 0).flags().contains(CellFlags::WIDE));
    assert_eq!(text(&g, 0), " xy   ");
    assert!(!cell(&g, 0, 3).flags().contains(CellFlags::SPACER));
    ok(&g);
}

// ----- write_char -----

#[test]
fn write_char_wide_pairs_and_integrity() {
    let mut g = grid(5, 1);
    wide(&mut g, 0, 1, CJK);
    let (a, b) = (cell(&g, 0, 1), cell(&g, 0, 2));
    assert!(a.flags().contains(CellFlags::WIDE));
    assert_eq!(a.ch(), Some(CJK));
    assert!(b.flags().contains(CellFlags::SPACER));
    assert!(b.is_empty());
    assert_eq!(text(&g, 0), " \u{4E2D}  ");
    // Narrow over the spacer: lead becomes blank.
    g.write_char(0, 2, 'z', 1, StyleId::DEFAULT, CellFlags::NONE);
    assert!(cell(&g, 0, 1).is_empty());
    assert_eq!(cell(&g, 0, 1).flags(), CellFlags::NONE);
    ok(&g);
    // Wide over the second half of another wide.
    wide(&mut g, 0, 0, CJK);
    wide(&mut g, 0, 1, '\u{3042}');
    assert!(cell(&g, 0, 0).is_empty());
    assert_eq!(cell(&g, 0, 1).ch(), Some('\u{3042}'));
    ok(&g);
    // Does not fit: nothing written.
    wide(&mut g, 0, 4, CJK);
    assert!(cell(&g, 0, 4).is_empty());
    ok(&g);
}

#[test]
fn write_char_protected_and_flag_filtering() {
    let mut g = grid(4, 1);
    g.write_char(
        0,
        0,
        CJK,
        2,
        StyleId::DEFAULT,
        CellFlags::PROTECTED | CellFlags::GRAPHEME | CellFlags::SPACER,
    );
    assert!(cell(&g, 0, 0).flags().contains(CellFlags::PROTECTED));
    assert!(cell(&g, 0, 1).flags().contains(CellFlags::PROTECTED));
    assert!(!cell(&g, 0, 0).flags().contains(CellFlags::GRAPHEME));
    // Width 0 is treated as 1.
    g.write_char(0, 3, 'q', 0, StyleId::DEFAULT, CellFlags::NONE);
    assert_eq!(cell(&g, 0, 3).ch(), Some('q'));
    ok(&g);
}

// ----- append_to_cluster / widen / wrap spacer -----

#[test]
fn append_to_cluster_builds_graphemes() {
    let mut g = grid(4, 1);
    put(&mut g, 0, 0, "e");
    assert!(g.append_to_cluster(0, 0, '\u{301}', 3));
    assert!(g.append_to_cluster(0, 0, '\u{302}', 3));
    assert!(!g.append_to_cluster(0, 0, '\u{303}', 3), "cap of 3");
    assert!(!g.append_to_cluster(0, 1, '\u{301}', 3), "empty cell");
    assert!(!g.append_to_cluster(5, 0, '\u{301}', 3), "row out of range");
    let r = g.active_row(0).unwrap();
    assert_eq!(r.cell(0).unwrap().text(), "e\u{301}\u{302}");
    assert!(r.cell(0).unwrap().flags().contains(CellFlags::GRAPHEME));
    ok(&g);
    // Overwriting the cell drops the tail.
    put(&mut g, 0, 0, "x");
    assert_eq!(g.active_row(0).unwrap().row().graphemes().count(), 0);
    ok(&g);
}

#[test]
fn widen_cluster_makes_a_pair() {
    let mut g = grid(4, 1);
    put(&mut g, 0, 0, "ab");
    assert!(g.widen_cluster(0, 0, 3));
    assert!(cell(&g, 0, 0).flags().contains(CellFlags::WIDE));
    assert!(cell(&g, 0, 1).flags().contains(CellFlags::SPACER));
    assert!(!g.widen_cluster(0, 0, 3), "already wide");
    put(&mut g, 0, 3, "c");
    assert!(!g.widen_cluster(0, 3, 3), "no room before right margin");
    assert!(!g.widen_cluster(0, 2, 3), "empty cell");
    ok(&g);
}

#[test]
fn widen_cluster_over_wide_lead_blanks_its_spacer() {
    let mut g = grid(5, 1);
    put(&mut g, 0, 0, "a");
    wide(&mut g, 0, 1, CJK);
    assert!(g.widen_cluster(0, 0, 4));
    assert!(!cell(&g, 0, 2).flags().contains(CellFlags::SPACER));
    ok(&g);
}

#[test]
fn wrap_spacer_and_wrapped_flag() {
    let mut g = grid(3, 2);
    wide(&mut g, 0, 1, CJK);
    g.set_wrap_spacer(0, 2, StyleId::DEFAULT);
    assert!(cell(&g, 0, 2).flags().contains(CellFlags::WRAP_SPACER));
    assert!(cell(&g, 0, 1).is_empty(), "lead of the cut pair blanked");
    g.set_wrapped(0, true);
    assert!(g.active_row(0).unwrap().wrapped());
    g.set_wrapped(0, false);
    assert!(!g.active_row(0).unwrap().wrapped());
    g.set_wrap_spacer(9, 9, StyleId::DEFAULT);
    ok(&g);
}

// ----- erase -----

#[test]
fn erase_uses_background_colour_and_clears_wrap() {
    let mut g = grid(5, 1);
    put(&mut g, 0, 0, "abcde");
    g.set_wrapped(0, true);
    let red = red_bg(&mut g);
    g.erase(0, 1..3, red, false);
    assert_eq!(text(&g, 0), "a  de");
    assert_eq!(cell(&g, 0, 1).style_id(), red);
    assert!(g.active_row(0).unwrap().wrapped(), "last column not erased");
    g.erase(0, 3..99, red, false);
    assert!(!g.active_row(0).unwrap().wrapped());
    assert_eq!(text(&g, 0), "a    ");
    // Empty and reversed ranges do nothing.
    g.erase(0, 4..4, StyleId::DEFAULT, false);
    #[allow(clippy::reversed_empty_ranges)]
    g.erase(0, 4..1, StyleId::DEFAULT, false);
    ok(&g);
}

#[test]
fn erase_half_of_wide_blanks_both() {
    let mut g = grid(4, 1);
    wide(&mut g, 0, 0, CJK);
    wide(&mut g, 0, 2, CJK);
    g.erase(0, 1..3, StyleId::DEFAULT, false);
    assert_eq!(text(&g, 0), "    ");
    ok(&g);
}

#[test]
fn selective_erase_keeps_protected() {
    let mut g = grid(4, 1);
    put(&mut g, 0, 0, "ab");
    g.write_char(0, 2, 'P', 1, StyleId::DEFAULT, CellFlags::PROTECTED);
    g.write_char(0, 3, 'z', 1, StyleId::DEFAULT, CellFlags::NONE);
    g.erase(0, 0..4, StyleId::DEFAULT, true);
    assert_eq!(text(&g, 0), "  P ");
    g.erase(0, 0..4, StyleId::DEFAULT, false);
    assert_eq!(text(&g, 0), "    ");
    ok(&g);
}

#[test]
fn erase_drops_side_tables() {
    let mut g = grid(4, 1);
    put(&mut g, 0, 0, "ab");
    g.append_to_cluster(0, 0, '\u{301}', 8);
    let l = HyperlinkId::new(1);
    g.set_hyperlink(0, 0..2, l);
    g.erase(0, 0..4, StyleId::DEFAULT, false);
    let r = g.active_row(0).unwrap().row();
    assert_eq!(r.graphemes().count(), 0);
    assert!(r.hyperlink_spans().is_empty());
    assert!(r.is_blank());
    ok(&g);
}

#[test]
fn erase_rows_blanks_whole_lines() {
    let mut g = grid(3, 3);
    fill(&mut g, &["aaa", "bbb", "ccc"]);
    g.erase_rows(1..9, StyleId::DEFAULT, false);
    assert_eq!(text(&g, 0), "aaa");
    assert_eq!(text(&g, 1), "   ");
    assert_eq!(text(&g, 2), "   ");
}

// ----- insert / delete characters -----

#[test]
fn insert_blanks_shifts_within_margin() {
    let mut g = grid(6, 1);
    put(&mut g, 0, 0, "abcdef");
    let red = red_bg(&mut g);
    g.insert_blanks(0, 1, 4, 2, red);
    assert_eq!(text(&g, 0), "a  bcf");
    assert_eq!(cell(&g, 0, 1).style_id(), red);
    g.insert_blanks(0, 0, 5, 99, StyleId::DEFAULT);
    assert_eq!(text(&g, 0), "      ");
    g.insert_blanks(0, 7, 5, 1, StyleId::DEFAULT);
    g.insert_blanks(3, 0, 5, 1, StyleId::DEFAULT);
    ok(&g);
}

#[test]
fn insert_blanks_wide_at_edges() {
    let mut g = grid(6, 1);
    put(&mut g, 0, 0, "a");
    wide(&mut g, 0, 1, CJK);
    wide(&mut g, 0, 3, CJK);
    put(&mut g, 0, 5, "z");
    // Insert at the spacer of the first wide: it is split (blanked whole).
    g.insert_blanks(0, 2, 5, 1, StyleId::DEFAULT);
    ok(&g);
    assert!(cell(&g, 0, 1).is_empty());
    // The second wide shifted to 4..=5 intact; z pushed out.
    assert_eq!(cell(&g, 0, 4).ch(), Some(CJK));
    assert!(cell(&g, 0, 5).flags().contains(CellFlags::SPACER));
    // One more: the wide's spacer is pushed out, so its lead is blanked.
    g.insert_blanks(0, 0, 5, 1, StyleId::DEFAULT);
    ok(&g);
    assert!(cell(&g, 0, 5).is_empty());
    assert!(!cell(&g, 0, 5).flags().contains(CellFlags::WIDE));
}

#[test]
fn insert_blanks_moves_graphemes_and_links() {
    let mut g = grid(6, 1);
    put(&mut g, 0, 0, "abc");
    g.append_to_cluster(0, 1, '\u{301}', 8);
    let l = HyperlinkId::new(7);
    g.set_hyperlink(0, 2..3, l);
    g.insert_blanks(0, 0, 5, 2, StyleId::DEFAULT);
    let r = g.active_row(0).unwrap();
    assert_eq!(r.cell(3).unwrap().text(), "b\u{301}");
    assert_eq!(r.cell(4).unwrap().hyperlink(), l);
    assert_eq!(r.cell(2).unwrap().hyperlink(), None);
    ok(&g);
}

#[test]
fn delete_cells_shifts_left_and_fills() {
    let mut g = grid(6, 1);
    put(&mut g, 0, 0, "abcdef");
    let red = red_bg(&mut g);
    g.delete_cells(0, 1, 4, 2, red);
    assert_eq!(text(&g, 0), "ade  f");
    assert_eq!(cell(&g, 0, 3).style_id(), red);
    assert_eq!(cell(&g, 0, 5).style_id(), StyleId::DEFAULT);
    g.delete_cells(0, 0, 5, 999, StyleId::DEFAULT);
    assert_eq!(text(&g, 0), "      ");
    ok(&g);
}

#[test]
fn delete_cells_wide_integrity() {
    let mut g = grid(6, 1);
    wide(&mut g, 0, 0, CJK);
    wide(&mut g, 0, 2, CJK);
    // Delete one cell at the lead of the second: its spacer moves to col 2
    // without a lead and is blanked.
    g.delete_cells(0, 2, 5, 1, StyleId::DEFAULT);
    ok(&g);
    assert_eq!(cell(&g, 0, 0).ch(), Some(CJK));
    assert!(!cell(&g, 0, 2).flags().contains(CellFlags::SPACER));
    // Delete at a spacer: the cut wide is blanked whole.
    g.delete_cells(0, 1, 5, 1, StyleId::DEFAULT);
    ok(&g);
    assert!(cell(&g, 0, 0).is_empty());
}

// ----- scrolling -----

#[test]
fn scroll_up_full_screen_feeds_history() {
    let mut g = grid(3, 3);
    fill(&mut g, &["aaa", "bbb", "ccc"]);
    g.clear_damage();
    let red = red_bg(&mut g);
    g.scroll_up(full(&g), 2, red);
    assert_eq!(g.history_len(), 2);
    assert_eq!(htext(&g, 0), "aaa");
    assert_eq!(htext(&g, 1), "bbb");
    assert_eq!(text(&g, 0), "ccc");
    assert_eq!(text(&g, 1), "   ");
    assert_eq!(cell(&g, 2, 0).style_id(), red, "background colour erase");
    assert!(g.damage().is_full());
    assert_eq!(g.row_by_id(g.oldest_row_id()).unwrap().text(), "aaa");
    assert_eq!(g.active_row_id(0).0, 2);
    ok(&g);
}

#[test]
fn scroll_up_more_than_height_clamps() {
    let mut g = grid(2, 2);
    fill(&mut g, &["ab", "cd"]);
    g.scroll_up(full(&g), 60_000, StyleId::DEFAULT);
    assert_eq!(g.history_len(), 2);
    assert_eq!(text(&g, 0), "  ");
    ok(&g);
}

#[test]
fn scroll_up_alternate_has_no_history() {
    let mut g = alt(3, 3);
    fill(&mut g, &["aaa", "bbb", "ccc"]);
    g.scroll_up(full(&g), 1, StyleId::DEFAULT);
    assert_eq!(g.history_len(), 0);
    assert_eq!(text(&g, 0), "bbb");
    assert_eq!(text(&g, 2), "   ");
    ok(&g);
}

#[test]
fn scroll_up_region_at_top_feeds_history_only_there() {
    let mut g = grid(3, 4);
    fill(&mut g, &["aaa", "bbb", "ccc", "ddd"]);
    // Region rows 0..=1 (starts at the top, full width): history.
    let r = Region {
        bottom: 1,
        ..full(&g)
    };
    g.scroll_up(r, 1, StyleId::DEFAULT);
    assert_eq!(g.history_len(), 1);
    assert_eq!(htext(&g, 0), "aaa");
    assert_eq!(text(&g, 0), "bbb");
    assert_eq!(text(&g, 1), "   ");
    assert_eq!(text(&g, 2), "ccc");
    // Region 1..=3 (not at the top): discarded.
    let r = Region { top: 1, ..full(&g) };
    g.scroll_up(r, 1, StyleId::DEFAULT);
    assert_eq!(g.history_len(), 1);
    assert_eq!(text(&g, 1), "ccc");
    assert_eq!(text(&g, 2), "ddd");
    assert_eq!(text(&g, 3), "   ");
    ok(&g);
}

#[test]
fn scroll_up_with_horizontal_margins_moves_cells_only() {
    let mut g = grid(4, 3);
    fill(&mut g, &["abcd", "efgh", "ijkl"]);
    let r = Region {
        left: 1,
        right: 2,
        ..full(&g)
    };
    g.scroll_up(r, 1, StyleId::DEFAULT);
    assert_eq!(g.history_len(), 0, "not full width: no history");
    assert_eq!(text(&g, 0), "afgd");
    assert_eq!(text(&g, 1), "ejkh");
    assert_eq!(text(&g, 2), "i  l");
    ok(&g);
}

#[test]
fn horizontal_margin_scroll_keeps_wide_and_side_tables() {
    let mut g = grid(5, 2);
    put(&mut g, 0, 0, "abcde");
    wide(&mut g, 1, 0, CJK);
    wide(&mut g, 1, 2, CJK);
    put(&mut g, 1, 4, "z");
    g.append_to_cluster(1, 4, '\u{301}', 8);
    g.set_hyperlink(1, 4..5, HyperlinkId::new(2));
    // Margin 1..=4 cuts the first wide character (spacer at 1).
    let r = Region {
        left: 1,
        right: 4,
        ..full(&g)
    };
    g.scroll_up(r, 1, StyleId::DEFAULT);
    ok(&g);
    let row = g.active_row(0).unwrap();
    assert_eq!(row.text(), "a \u{4E2D}z\u{301}");
    assert_eq!(row.cell(4).unwrap().hyperlink(), HyperlinkId::new(2));
    assert!(cell(&g, 1, 0).is_empty(), "cut lead blanked");
}

#[test]
fn scroll_down_and_insert_lines() {
    let mut g = grid(3, 4);
    fill(&mut g, &["aaa", "bbb", "ccc", "ddd"]);
    let red = red_bg(&mut g);
    let r = Region {
        top: 1,
        bottom: 2,
        ..full(&g)
    };
    g.scroll_down(r, 1, red);
    assert_eq!(text(&g, 0), "aaa");
    assert_eq!(text(&g, 1), "   ");
    assert_eq!(cell(&g, 1, 0).style_id(), red);
    assert_eq!(text(&g, 2), "bbb");
    assert_eq!(text(&g, 3), "ddd");
    g.insert_lines(full(&g), 9, StyleId::DEFAULT);
    for row in 0..4 {
        assert_eq!(text(&g, row), "   ");
    }
    assert_eq!(g.history_len(), 0);
    ok(&g);
}

#[test]
fn scroll_down_with_horizontal_margins() {
    let mut g = grid(4, 3);
    fill(&mut g, &["abcd", "efgh", "ijkl"]);
    let r = Region {
        left: 0,
        right: 1,
        ..full(&g)
    };
    g.scroll_down(r, 1, StyleId::DEFAULT);
    assert_eq!(text(&g, 0), "  cd");
    assert_eq!(text(&g, 1), "abgh");
    assert_eq!(text(&g, 2), "efkl");
    ok(&g);
}

#[test]
fn delete_lines_at_top_never_feeds_history() {
    let mut g = grid(3, 3);
    fill(&mut g, &["aaa", "bbb", "ccc"]);
    g.delete_lines(full(&g), 1, StyleId::DEFAULT);
    assert_eq!(g.history_len(), 0);
    assert_eq!(text(&g, 0), "bbb");
    assert_eq!(text(&g, 2), "   ");
    ok(&g);
}

#[test]
fn bad_regions_are_ignored() {
    let mut g = grid(3, 3);
    fill(&mut g, &["aaa", "bbb", "ccc"]);
    let r = Region {
        top: 2,
        bottom: 1,
        left: 0,
        right: 2,
    };
    g.scroll_up(r, 1, StyleId::DEFAULT);
    let r = Region {
        top: 0,
        bottom: 60_000,
        left: 5,
        right: 9,
    };
    g.scroll_down(r, 1, StyleId::DEFAULT);
    assert_eq!(text(&g, 0), "aaa");
    // A region past the bottom is clamped.
    let r = Region {
        top: 1,
        bottom: 60_000,
        left: 0,
        right: 60_000,
    };
    g.scroll_up(r, 1, StyleId::DEFAULT);
    assert_eq!(text(&g, 1), "ccc");
    ok(&g);
}

// ----- damage -----

#[test]
fn damage_tracks_rows_and_full() {
    let mut g = grid(3, 70);
    g.clear_damage();
    assert_eq!(g.damage().rows().count(), 0);
    put(&mut g, 65, 0, "x");
    g.erase(3, 0..1, StyleId::DEFAULT, false);
    assert_eq!(g.damage().rows().collect::<Vec<_>>(), vec![3, 65]);
    assert!(!g.damage().is_row_damaged(70));
    g.mark_damaged(200);
    g.scroll_up(full(&g), 1, StyleId::DEFAULT);
    assert!(g.damage().is_full());
    g.clear_damage();
    g.mark_full_damage();
    assert_eq!(g.damage().rows().count(), 70);
}

// ----- line attributes, links, marks -----

#[test]
fn double_width_blanks_right_half() {
    let mut g = grid(6, 1);
    put(&mut g, 0, 0, "ab");
    wide(&mut g, 0, 2, CJK);
    put(&mut g, 0, 4, "ef");
    g.set_line_attr(0, LineAttr::DoubleWidth);
    assert_eq!(text(&g, 0), "ab    ");
    assert_eq!(
        g.active_row(0).unwrap().row().line_attr(),
        LineAttr::DoubleWidth
    );
    // Switching between double attributes does not blank again.
    put(&mut g, 0, 5, "z");
    g.set_line_attr(0, LineAttr::DoubleHeightTop);
    assert_eq!(text(&g, 0), "ab   z");
    g.set_line_attr(0, LineAttr::Single);
    ok(&g);
}

#[test]
fn hyperlink_spans_merge_split_and_flag() {
    let mut g = grid(8, 1);
    put(&mut g, 0, 0, "abcdefgh");
    let (a, b) = (HyperlinkId::new(1), HyperlinkId::new(2));
    for c in 0..4 {
        g.set_hyperlink(0, c..c + 1, a);
    }
    assert_eq!(g.active_row(0).unwrap().row().hyperlink_spans().len(), 1);
    g.set_hyperlink(0, 2..3, b);
    let r = g.active_row(0).unwrap();
    assert_eq!(r.row().hyperlink_spans().len(), 3);
    assert_eq!(r.cell(2).unwrap().hyperlink(), b);
    assert_eq!(r.cell(3).unwrap().hyperlink(), a);
    assert!(r.cell(3).unwrap().flags().contains(CellFlags::HYPERLINK));
    g.set_hyperlink(0, 0..8, None);
    assert!(!g.active_row(0).unwrap().row().is_blank(), "text stays");
    assert!(g.active_row(0).unwrap().row().hyperlink_spans().is_empty());
    assert!(!cell(&g, 0, 1).flags().contains(CellFlags::HYPERLINK));
    // Out of range is clamped.
    g.set_hyperlink(0, 6..60, a);
    g.set_hyperlink(9, 0..1, a);
    ok(&g);
}

#[test]
fn write_char_with_hyperlink_keeps_coverage_either_order() {
    let mut g = grid(4, 1);
    let l = HyperlinkId::new(3);
    // Link set first, then the character.
    g.set_hyperlink(0, 0..1, l);
    g.write_char(0, 0, 'a', 1, StyleId::DEFAULT, CellFlags::HYPERLINK);
    assert_eq!(g.active_row(0).unwrap().cell(0).unwrap().hyperlink(), l);
    // Character first, then the link.
    g.write_char(0, 1, 'b', 1, StyleId::DEFAULT, CellFlags::HYPERLINK);
    ok(&g);
    g.set_hyperlink(0, 1..2, l);
    assert_eq!(g.active_row(0).unwrap().cell(1).unwrap().hyperlink(), l);
    // Without the flag the link is removed.
    g.write_char(0, 0, 'c', 1, StyleId::DEFAULT, CellFlags::NONE);
    assert_eq!(g.active_row(0).unwrap().cell(0).unwrap().hyperlink(), None);
    ok(&g);
}

#[test]
fn prompt_marks_are_capped_and_clamped() {
    let mut g = grid(4, 2);
    for i in 0..20 {
        g.add_prompt_mark(
            0,
            PromptMark {
                kind: PromptKind::CommandEnd,
                col: 100,
                exit_code: Some(i),
            },
        );
    }
    let marks = g.active_row(0).unwrap().row().prompt_marks().to_vec();
    assert_eq!(marks.len(), MAX_MARKS_PER_ROW);
    assert_eq!(marks[0].exit_code, Some(20 - MAX_MARKS_PER_ROW as i32));
    assert_eq!(marks[0].col, 3);
    // A mark survives erasing, and leaves with its row on scroll.
    g.erase(0, 0..4, StyleId::DEFAULT, false);
    assert_eq!(
        g.active_row(0).unwrap().row().prompt_marks().len(),
        MAX_MARKS_PER_ROW
    );
    g.scroll_up(full(&g), 1, StyleId::DEFAULT);
    assert_eq!(
        g.history_row(0).unwrap().row().prompt_marks().len(),
        MAX_MARKS_PER_ROW
    );
    ok(&g);
}

// ----- history management, reset -----

#[test]
fn clear_history_and_reset_keep_ids_unique() {
    let mut g = grid(2, 2);
    fill(&mut g, &["ab", "cd"]);
    g.scroll_up(full(&g), 2, StyleId::DEFAULT);
    let id_before = g.active_row_id(0);
    g.clear_history();
    assert_eq!(g.history_len(), 0);
    assert_eq!(g.active_row_id(0), id_before);
    g.set_history_limits(5, 1 << 20);
    g.reset();
    assert!(g.active_row_id(0) > id_before);
    assert_eq!(g.history_limits(), (5, 1 << 20));
    assert_eq!(text(&g, 0), "  ");
    assert_eq!(g.styles().len(), 1);
    ok(&g);
}

#[test]
fn row_mut_and_cell_at() {
    let mut g = grid(2, 2);
    assert!(g.row_mut(2).is_none());
    g.row_mut(1).unwrap().cells_mut()[1] = Cell::new(Some('q'), StyleId::DEFAULT, CellFlags::NONE);
    assert_eq!(cell(&g, 1, 1).ch(), Some('q'));
    assert!(g.cell_at(1, 2).is_none());
    assert!(g.cell_at(2, 0).is_none());
}

/// `Row::write_plain` (the executor's shortcut for unflagged writes) must
/// leave exactly the row `Row::write_char` with no flags leaves, and
/// `Row::write_ascii` exactly the row of its general path, on rows
/// holding wide pairs, spacers, grapheme tails and links, at every column
/// and width, including writes that cut a wide character.
#[test]
fn write_shortcuts_equal_general_paths() {
    let mut x: u64 = 0x1234_5678_9abc_def1;
    let mut next = move |n: u64| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x % n.max(1)
    };
    for round in 0..400 {
        let cols = 1 + next(9) as u16;
        let mut g = grid(cols, 1);
        for _ in 0..next(8) {
            let col = next(u64::from(cols)) as u16;
            match next(5) {
                0 => g.write_char(0, col, CJK, 2, StyleId(1), CellFlags::NONE),
                1 => g.write_char(0, col, 'b', 1, StyleId(2), CellFlags::NONE),
                2 => {
                    let _ = g.append_to_cluster(0, col, '\u{301}', 8);
                }
                3 => g.set_hyperlink(0, col..col + 1, HyperlinkId::new(1)),
                _ => put(&mut g, 0, col, "zz"),
            }
        }
        let base = g.arow(0).cloned().unwrap_or_default();
        for col in 0..usize::from(cols) + 1 {
            for (c, w) in [('\u{3b1}', 1), (CJK, 2)] {
                let mut a = base.clone();
                let mut b = base.clone();
                a.write_plain(col, c, w, StyleId(3));
                b.write_char(col, c, w, StyleId(3), CellFlags::NONE);
                assert_eq!(a, b, "round {round} col {col} width {w}");
            }
            // Row::write_ascii's shortcut against its general path.
            for len in 0..usize::from(cols) + 2 {
                let bytes: Vec<u8> = (0..len).map(|i| b"ab\x01~"[i % 4]).collect();
                let mut a = base.clone();
                let mut b = base.clone();
                a.write_ascii(col, &bytes, StyleId(3));
                b.write_ascii_general(col, &bytes, StyleId(3));
                assert_eq!(a, b, "round {round} col {col} ascii len {len}");
            }
        }
    }
}
