//! The canvas through an outer vt-core engine: what a program draws into
//! its cells is what the terminal shows, on the first flush, after changes,
//! at the edges, and after a resize; an unchanged frame writes nothing.

mod support;

use crabitty_tui::OuterCaps;
use crabitty_tui::canvas::Canvas;
use crabitty_tui::caps::ColorDepth;
use crabitty_tui::encode::{CellWidth, OuterCell, OuterColor, OuterStyle, attr};
use crabitty_vt_core::Terminal;
use support::{Rng, assert_outer_matches, assert_outer_untouched, outer, rect};

const RED: OuterStyle = OuterStyle {
    fg: OuterColor::Index(1),
    ..OuterStyle::DEFAULT
};
const MARKED: OuterStyle = OuterStyle {
    attrs: attr::INVERSE,
    ..OuterStyle::DEFAULT
};

fn levels() -> [OuterCaps; 2] {
    [
        OuterCaps::default(),
        OuterCaps {
            color: ColorDepth::TrueColor,
            styled_underline: true,
            sync_output: true,
            ..OuterCaps::default()
        },
    ]
}

fn flush(c: &mut Canvas, caps: &OuterCaps, o: &mut Terminal) -> Vec<u8> {
    let mut out = Vec::new();
    c.flush(caps, &mut out);
    o.advance(&out);
    assert_outer_matches(o, c.shown().expect("a shown frame"), caps);
    assert_outer_untouched(o);
    out
}

/// Broken, this shows a screen that differs from what the program drew: a
/// colour, a sign or a wide character lost between the cells and the
/// terminal, at 16 colours or at more.
#[test]
fn the_terminal_shows_what_was_drawn() {
    for caps in levels() {
        let mut c = Canvas::new(20, 4);
        let mut o = outer(20, 4);
        let end = c.text(1, 0, 20, "ab \u{6f22}\u{5b57} e\u{301}", RED);
        assert_eq!(end, 1 + 3 + 4 + 1 + 1);
        c.fill(rect(0, 2, 20, 1), MARKED);
        c.text(2, 2, 20, "\u{25be} chosen", MARKED);
        c.set(
            19,
            3,
            OuterCell {
                ch: '\u{2502}',
                ..OuterCell::blank(OuterStyle::DEFAULT)
            },
        );
        c.set_cursor(Some((3, 2)));
        let first = flush(&mut c, &caps, &mut o);
        assert!(first.windows(4).any(|w| w == b"\x1b[2J"), "clears first");
        assert_eq!(
            o.grid().active_row(2).unwrap().text().trim(),
            "\u{25be} chosen"
        );
    }
}

/// Broken, this shows half a wide character at the edge of a column, which
/// moves everything after it on the row by one cell.
#[test]
fn a_wide_character_is_never_split() {
    let caps = OuterCaps::default();
    let mut c = Canvas::new(6, 3);
    let mut o = outer(6, 3);
    // Room for one and a half.
    assert_eq!(c.text(0, 0, 3, "\u{6f22}\u{5b57}", RED), 2);
    // At the last column of the frame.
    assert_eq!(c.text(5, 1, 99, "\u{6f22}x", RED), 5);
    // One drawn over the middle of another: the half left is a blank.
    c.text(0, 2, 6, "\u{6f22}\u{5b57}", RED);
    c.text(1, 2, 2, "|", RED);
    flush(&mut c, &caps, &mut o);
    let row = |o: &Terminal, r: u16| o.grid().active_row(r).unwrap().text().trim_end().to_owned();
    assert_eq!(row(&o, 0), "\u{6f22}");
    assert_eq!(row(&o, 1), "");
    assert_eq!(row(&o, 2), " |\u{5b57}");
    // Half a pair set by hand is a blank, never sent.
    c.set(
        0,
        0,
        OuterCell {
            ch: '\u{6f22}',
            width: CellWidth::Wide,
            ..OuterCell::blank(RED)
        },
    );
    c.set(1, 0, OuterCell::blank(RED));
    flush(&mut c, &caps, &mut o);
    assert_eq!(row(&o, 0), "");
}

/// Broken, this shows the screen being written again and again while
/// nothing changes, or a change redrawing everything.
#[test]
fn an_unchanged_frame_writes_nothing_and_a_change_writes_little() {
    for caps in levels() {
        let mut c = Canvas::new(40, 10);
        let mut o = outer(40, 10);
        let draw = |c: &mut Canvas, word: &str| {
            c.clear();
            for r in 0..10 {
                c.text(0, r, 40, "a row of text that stays the same", RED);
            }
            c.text(35, 4, 40, word, MARKED);
        };
        draw(&mut c, "one");
        flush(&mut c, &caps, &mut o);
        draw(&mut c, "one");
        assert!(flush(&mut c, &caps, &mut o).is_empty());
        draw(&mut c, "two");
        let changed = flush(&mut c, &caps, &mut o);
        assert!(!changed.is_empty() && changed.len() < 80, "{changed:?}");
        c.invalidate();
        assert!(flush(&mut c, &caps, &mut o).len() > 300, "drawn again");
    }
}

/// Broken, this shows what the old size left behind, or a program that
/// draws outside the new one.
#[test]
fn a_resize_starts_over() {
    let caps = OuterCaps::default();
    let mut c = Canvas::new(30, 6);
    let mut o = outer(30, 6);
    c.text(0, 5, 30, "the last row of the old size", RED);
    c.set_cursor(Some((29, 5)));
    flush(&mut c, &caps, &mut o);
    c.resize(12, 3);
    o.resize(crabitty_vt_core::Size::new(12, 3));
    assert_eq!(c.size(), (12, 3));
    // Outside: nothing happens.
    assert_eq!(c.text(0, 5, 30, "gone", RED), 0);
    c.fill(rect(10, 2, 500, 500), MARKED);
    c.set(12, 0, OuterCell::blank(RED));
    c.text(0, 0, 500, "cut at the edge", RED);
    flush(&mut c, &caps, &mut o);
    assert_eq!(o.grid().active_row(0).unwrap().text(), "cut at the e");
    let before = c.size();
    c.resize(12, 3);
    assert_eq!(before, c.size());
    let mut out = Vec::new();
    c.flush(&caps, &mut out);
    assert!(out.is_empty(), "the same size changes nothing");
}

/// Broken, this shows a name with an escape sequence in it reaching the
/// terminal as one.
#[test]
fn control_characters_never_reach_the_terminal() {
    let caps = OuterCaps::default();
    let mut c = Canvas::new(30, 2);
    let mut o = outer(30, 2);
    c.text(0, 0, 30, "a\x1b]2;title\x07b\x1b[31m", OuterStyle::DEFAULT);
    c.set(
        0,
        1,
        OuterCell {
            ch: '\x1b',
            tail: Some("\x07\u{9b}".into()),
            ..OuterCell::blank(OuterStyle::DEFAULT)
        },
    );
    flush(&mut c, &caps, &mut o);
    assert!(!o.grid().active_row(0).unwrap().text().contains('\x1b'));
}

/// Broken, this shows an order of changes after which the terminal and the
/// frame differ.
#[test]
fn random_changes_replay_exactly() {
    let words = [
        "x",
        "\u{6f22}",
        "ab\u{5b57}",
        "\u{2502}",
        "e\u{301}",
        "  ",
        "\u{25cf}2",
    ];
    let styles = [OuterStyle::DEFAULT, RED, MARKED];
    for seed in 1..=20u64 {
        let mut rng = Rng::new(seed);
        let caps = rng.pick(&levels()).clone();
        let mut c = Canvas::new(17, 5);
        let mut o = outer(17, 5);
        for _ in 0..40 {
            match rng.below(8) {
                0 => c.clear(),
                1 => c.fill(
                    rect(
                        rng.below(20) as u16,
                        rng.below(6) as u16,
                        rng.below(9) as u16,
                        rng.below(3) as u16,
                    ),
                    *rng.pick(&styles),
                ),
                _ => {
                    let (x, y) = (rng.below(18) as u16, rng.below(6) as u16);
                    let end = x + rng.below(9) as u16;
                    c.text(x, y, end, rng.pick(&words), *rng.pick(&styles));
                }
            }
            flush(&mut c, &caps, &mut o);
        }
    }
}
