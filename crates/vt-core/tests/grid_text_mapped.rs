//! `RowRef::text_mapped`: the Phase 3 addition search uses to map matched
//! bytes back to columns (`docs/specs/daily-driver.md` section 5.2).

use hermitty_vt_core::{Config, Size, Terminal};

fn term(cols: u16) -> Terminal {
    Terminal::new(Config {
        size: Size::new(cols, 2),
        ..Config::default()
    })
}

#[test]
fn bytes_map_to_columns_with_wide_characters_and_graphemes() {
    let mut t = term(8);
    // `a`, a wide CJK character (columns 1-2), `e` + combining acute
    // (column 3), then blanks.
    t.advance("a\u{754c}e\u{301}".as_bytes());
    let row = t.grid().active_row(0).expect("row 0");
    let (mut text, mut cols) = (String::new(), Vec::new());
    row.text_mapped(&mut text, &mut cols);
    assert_eq!(text, row.text(), "same text as RowRef::text");
    assert_eq!(cols.len(), text.len(), "one column per byte");
    // `a` at 0; the three bytes of U+754C at 1; `e` and the two bytes of
    // U+0301 at 3; the spacer at 2 adds nothing; blanks at 4..8.
    assert_eq!(cols, [0, 1, 1, 1, 3, 3, 3, 4, 5, 6, 7]);
}

#[test]
fn appends_to_existing_buffers() {
    let mut t = term(4);
    t.advance(b"ab");
    let row = t.grid().active_row(0).expect("row 0");
    let (mut text, mut cols) = (String::from("x"), vec![9]);
    row.text_mapped(&mut text, &mut cols);
    assert_eq!(text, "xab  ");
    assert_eq!(cols, [9, 0, 1, 2, 3]);
}
