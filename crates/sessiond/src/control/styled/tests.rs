use crabitty_session_proto::automation::MouseMode;
use crabitty_session_proto::command::Refusal;
use crabitty_vt_core::grid::RowId;
use crabitty_vt_core::{Config, Size, Terminal};

use super::{Caps, Fit, capture2, modes, screen_part};
use crate::control::Selection;

fn terminal(cols: u16, rows: u16, out: &[u8]) -> Terminal {
    let mut t = Terminal::new(Config {
        size: Size::new(cols, rows),
        ..Config::default()
    });
    t.advance(out);
    t
}

/// Each screen row of `t` as `styled_row` writes it.
fn styled_screen(t: &Terminal) -> Vec<String> {
    let g = t.grid();
    (0..t.size().rows)
        .map(|r| {
            let id = g.active_row_id(r);
            crabitty_core::restore::styled_row(&g.row_by_id(id).unwrap())
        })
        .collect()
}

#[test]
fn colours_written_back_into_an_engine_give_the_same_cells() {
    let out = b"plain \x1b[31mred\x1b[0m \x1b[1;4;38;5;208mbold\x1b[m\r\n\
        \x1b[44m blue ground \x1b[m end\r\n\x1b[7minverse\x1b[m\r\n\
        \x1b[38;2;1;2;3mdirect\x1b[0m";
    let t = terminal(30, 4, out);
    let c = capture2(&t, Selection::Screen, 0, 0, 0, true).unwrap();
    assert_eq!(c.part.rows.len(), 4);
    assert!(c.part.rows.iter().all(|r| r.ansi.is_some()));
    assert_eq!(c.part.rows[0].text, "plain red bold");
    assert!(
        c.part.rows[0].ansi.as_deref().unwrap().ends_with("\x1b[m"),
        "{:?}",
        c.part.rows[0]
    );
    // The rows' SGR text, written into a fresh engine row by row.
    let mut again = Vec::new();
    for (i, r) in c.part.rows.iter().enumerate() {
        if i > 0 {
            again.extend_from_slice(b"\r\n");
        }
        again.extend_from_slice(r.ansi.as_deref().unwrap().as_bytes());
    }
    let back = terminal(30, 4, &again);
    assert_eq!(styled_screen(&back), styled_screen(&t));
    // Without colours no row has them.
    let c = capture2(&t, Selection::Screen, 0, 0, 0, false).unwrap();
    assert!(c.part.rows.iter().all(|r| r.ansi.is_none()));
}

#[test]
fn modes_are_the_programs() {
    let t = terminal(20, 3, b"");
    let m = modes(&t);
    assert!(!m.app_cursor && !m.bracketed_paste && m.cursor_visible);
    assert_eq!(m.mouse, MouseMode::Off);
    let t = terminal(
        20,
        3,
        b"\x1b[?1h\x1b[?2004h\x1b[?25l\x1b=\x1b[?1002h\x1b[?1004h\x1b[>4;2m",
    );
    let m = modes(&t);
    assert!(m.app_cursor, "{m:?}");
    assert!(m.bracketed_paste, "{m:?}");
    assert!(!m.cursor_visible, "{m:?}");
    assert!(m.app_keypad, "{m:?}");
    assert!(m.focus_reporting, "{m:?}");
    assert_eq!(m.mouse, MouseMode::Button);
    assert_eq!(m.modify_other_keys, 2);
    assert_eq!(m.kitty_flags, 0);
    let t = terminal(20, 3, b"\x1b[>1u");
    assert_eq!(modes(&t).kitty_flags, 1);
    // A capture always carries them, and the cursor from the screen's top.
    let t = terminal(20, 3, b"\x1b[?2004hab\r\ncd");
    let c = capture2(&t, Selection::Screen, 0, 0, 0, false).unwrap();
    assert!(c.part.modes.bracketed_paste);
    assert_eq!(c.part.cursor, (1, 2));
    assert_eq!(c.part.size, (20, 3));
}

/// Ten numbered lines on a screen of three rows: seven are history.
fn ten_lines() -> Terminal {
    let mut out = String::new();
    for i in 1..=10 {
        if i > 1 {
            out.push_str("\r\n");
        }
        out.push_str(&format!("line {i}"));
    }
    terminal(20, 3, out.as_bytes())
}

fn texts(rows: &[crabitty_session_proto::automation::StyledRow]) -> Vec<&str> {
    rows.iter().map(|r| r.text.as_str()).collect()
}

#[test]
fn history_is_the_rows_above_the_screen_newest_last() {
    let t = ten_lines();
    let c = capture2(&t, Selection::Screen, 4, 0, 0, false).unwrap();
    assert_eq!(texts(&c.part.rows), ["line 8", "line 9", "line 10"]);
    assert_eq!(
        texts(&c.part.history),
        ["line 4", "line 5", "line 6", "line 7"]
    );
    assert!(!c.truncated);
    // More than there is: what there is, not cut.
    let c = capture2(&t, Selection::Screen, 100, 0, 0, true).unwrap();
    assert_eq!(c.part.history.len(), 7);
    assert_eq!(c.part.history[0].text, "line 1");
    assert!(c.part.history.iter().all(|r| r.ansi.is_some()));
    assert!(!c.truncated);
    // A row limit leaves room for the screen first.
    let c = capture2(&t, Selection::Screen, 100, 5, 0, false).unwrap();
    assert_eq!(texts(&c.part.history), ["line 6", "line 7"]);
    assert!(c.truncated);
    // None unless asked for.
    let c = capture2(&t, Selection::Screen, 0, 0, 0, false).unwrap();
    assert!(c.part.history.is_empty());
}

#[test]
fn history_is_empty_while_the_alternate_screen_shows() {
    let mut t = ten_lines();
    t.advance(b"\x1b[?1049h\x1b[Hfull screen");
    let c = capture2(&t, Selection::Screen, 5, 0, 0, false).unwrap();
    assert!(c.part.alt_screen);
    assert!(c.part.history.is_empty());
    assert_eq!(c.part.rows[0].text, "full screen");
    // Back on the primary screen it is there again.
    t.advance(b"\x1b[?1049l");
    let c = capture2(&t, Selection::Screen, 5, 0, 0, false).unwrap();
    assert!(!c.part.alt_screen);
    assert_eq!(c.part.history.len(), 5);
}

#[test]
fn an_emoji_with_a_joiner_and_a_selector_is_kept_whole() {
    let s = "a \u{1f469}\u{200d}\u{1f4bb} \u{2764}\u{fe0f} b";
    let t = terminal(30, 2, s.as_bytes());
    let c = capture2(&t, Selection::Screen, 0, 0, 0, true).unwrap();
    assert_eq!(c.part.rows[0].text, s);
    assert!(c.part.rows[0].ansi.as_deref().unwrap().contains(s));
}

#[test]
fn colours_over_the_byte_limit_drop_the_oldest_screen_rows() {
    let row = "\x1b[31mr\x1b[32mg\x1b[34mb\x1b[m";
    let mut out = String::new();
    for i in 0..4 {
        if i > 0 {
            out.push_str("\r\n");
        }
        out.push_str(row);
        out.push_str(&i.to_string());
    }
    let t = terminal(20, 4, out.as_bytes());
    let all = capture2(&t, Selection::Screen, 0, 0, 0, true).unwrap();
    let each = all.part.rows[3].text.len() + all.part.rows[3].ansi.as_ref().unwrap().len();
    let limit = u32::try_from(each * 2).unwrap();
    let c = capture2(&t, Selection::Screen, 0, 0, limit, true).unwrap();
    assert!(c.truncated);
    assert_eq!(texts(&c.part.rows), ["rgb2", "rgb3"]);
    assert_eq!(c.first, all.first + 2);
    assert!(c.bytes <= each * 2);
    // One row over the limit by itself stays, without its colours.
    let c = capture2(&t, Selection::Screen, 0, 0, 5, true).unwrap();
    assert_eq!(texts(&c.part.rows), ["rgb3"]);
    assert_eq!(c.part.rows[0].ansi, None);
}

#[test]
fn rows_by_id_keep_their_oldest_and_go_on_after_the_last() {
    let t = ten_lines();
    let p = t.primary_grid();
    let epoch = p.geometry_epoch();
    let first = p.oldest_row_id().0;
    let all = capture2(
        &t,
        Selection::Rows {
            epoch,
            first,
            count: 4,
        },
        0,
        0,
        0,
        true,
    )
    .unwrap();
    assert_eq!(
        texts(&all.part.rows),
        ["line 1", "line 2", "line 3", "line 4"]
    );
    assert_eq!(all.next, first + 4);
    let one = all.part.rows[0].text.len() + all.part.rows[0].ansi.as_ref().unwrap().len();
    let c = capture2(
        &t,
        Selection::Rows {
            epoch,
            first,
            count: 4,
        },
        0,
        0,
        u32::try_from(one * 2).unwrap(),
        true,
    )
    .unwrap();
    assert!(c.truncated);
    assert_eq!(texts(&c.part.rows), ["line 1", "line 2"]);
    assert_eq!(c.next, first + 2);
    assert!(t.primary_grid().row_by_id(RowId(c.next)).is_some());
}

#[test]
fn a_count_of_zero_is_refused() {
    let t = ten_lines();
    assert_eq!(
        capture2(&t, Selection::Tail(0), 0, 0, 0, true),
        Err(Refusal::Invalid)
    );
}

/// Coloured lines on a screen of three rows, five of them history.
fn coloured_lines() -> Terminal {
    let mut out = String::new();
    for i in 1..=8 {
        if i > 1 {
            out.push_str("\r\n");
        }
        out.push_str(&format!("\x1b[3{}mline {i}\x1b[m   end", i % 8));
    }
    terminal(20, 3, out.as_bytes())
}

#[test]
fn a_capture_and_a_frame_read_the_same_screen() {
    let mut t = coloured_lines();
    t.advance(b"\x1b[?2004h\x1b[>4;2m");
    for styled in [false, true] {
        let c = capture2(&t, Selection::Screen, 4, 0, 0, styled).unwrap();
        for fit in [Fit::Newest, Fit::Top] {
            let s = screen_part(&t, styled, 4, Caps::hard(fit));
            assert_eq!(s.part, c.part, "{fit:?}, styled {styled}");
            assert_eq!((s.cut_top, s.kept, s.truncated), (0, None, false));
            assert_eq!(s.bytes, c.bytes);
        }
        assert_eq!(
            texts(&c.part.history),
            [
                "line 2   end",
                "line 3   end",
                "line 4   end",
                "line 5   end"
            ]
        );
        assert_eq!(
            texts(&c.part.rows),
            ["line 6   end", "line 7   end", "line 8   end"]
        );
    }
    // The alternate screen: the same for both, and no history.
    t.advance(b"\x1b[?1049h\x1b[H\x1b[1mfull\x1b[m");
    let c = capture2(&t, Selection::Screen, 4, 0, 0, true).unwrap();
    let s = screen_part(&t, true, 4, Caps::hard(Fit::Top));
    assert_eq!(s.part, c.part);
    assert!(c.part.alt_screen && c.part.history.is_empty());
}

#[test]
fn a_frame_over_its_caps_keeps_its_top_rows_without_colours() {
    let t = coloured_lines();
    let all = screen_part(&t, true, 0, Caps::hard(Fit::Top));
    let text: usize = all.part.rows.iter().map(|r| r.text.len()).sum();
    // Room for the text of two rows, not for their colours.
    let two = all.part.rows[0].text.len() + all.part.rows[1].text.len();
    assert!(two < text);
    let s = screen_part(
        &t,
        true,
        5,
        Caps {
            rows: 2000,
            bytes: two,
            fit: Fit::Top,
        },
    );
    assert_eq!(texts(&s.part.rows), ["line 6   end", "line 7   end"]);
    assert!(s.part.rows.iter().all(|r| r.ansi.is_none()));
    assert_eq!(s.kept, Some(vec![0, 1]));
    assert!(s.part.history.is_empty(), "no history after a cut screen");
    assert!(s.truncated);
    // A capture under the same caps keeps the newest rows instead.
    let s = screen_part(
        &t,
        false,
        0,
        Caps {
            rows: 2,
            bytes: 2000,
            fit: Fit::Newest,
        },
    );
    assert_eq!(texts(&s.part.rows), ["line 7   end", "line 8   end"]);
    assert_eq!((s.cut_top, s.kept), (1, None));
}
