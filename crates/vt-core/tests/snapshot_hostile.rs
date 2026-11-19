//! Restore treats a snapshot as untrusted (spec 7): every corruption gives a
//! clean `RestoreError` or a documented clamp, never a panic, and anything
//! accepted saves again to a state that restores to itself.

use crabitty_vt_core::config::{C1Policy, MAX_COLS};
use crabitty_vt_core::grid::{
    Cell, CellFlags, Hyperlink, LineAttr, LinkSpan, Row, RowError, Style, StyleId,
};
use crabitty_vt_core::input::{KittyKeyboardFlags, MouseEncoding, MouseTracking};
use crabitty_vt_core::parser::ParserMode;
use crabitty_vt_core::snapshot::{
    RestoreError, SaveOptions, SavedCursor, SavedGrid, SavedLastPrint, SavedState,
};
use crabitty_vt_core::term::WorkingDirectory;
use crabitty_vt_core::{Color, Config, Mode, Screen, Size, Terminal};

fn config() -> Config {
    Config {
        size: Size::new(8, 3),
        ..Config::default()
    }
}

/// A rich, valid snapshot: alternate screen active, links, styles, history.
fn base() -> SavedState {
    let mut t = Terminal::new(config());
    t.advance(
        "\x1b[31mone\r\ntwo\r\nthree\r\nfour\r\n\x1b]8;;https://e.com/\x1b\\link\x1b]8;;\x1b\\\x1b7\
         \x1b[?1049h\x1b[44malt\u{4e2d}e\u{301}\x1b]8;id=k;https://e.com/k\x1b\\k\x1b7"
            .as_bytes(),
    );
    t.save_state(&SaveOptions::default())
}

fn restore(s: &SavedState) -> Result<Terminal, RestoreError> {
    let r = Terminal::restore_state(s, config());
    if let Ok(t) = &r {
        // An accepted state must round-trip and stay consistent.
        let again = t.save_state(&SaveOptions::default());
        let t2 = Terminal::restore_state(&again, config()).expect("re-restore");
        assert_eq!(t2.save_state(&SaveOptions::default()), again);
        assert_eq!(t2.digest(), t.digest());
        let size = t.size();
        assert!(t.cursor().row < size.rows && t.cursor().col < size.cols);
    }
    r
}

fn err(f: impl FnOnce(&mut SavedState)) -> RestoreError {
    let mut s = base();
    f(&mut s);
    match restore(&s) {
        Ok(_) => panic!("corruption accepted"),
        Err(e) => e,
    }
}

fn ok(f: impl FnOnce(&mut SavedState)) -> Terminal {
    let mut s = base();
    f(&mut s);
    restore(&s).unwrap_or_else(|e| panic!("rejected: {e}"))
}

fn alt(s: &mut SavedState) -> &mut SavedGrid {
    s.alternate.as_mut().expect("alternate")
}

#[test]
fn base_restores() {
    let t = ok(|_| {});
    assert_eq!(t.active_screen(), Screen::Alternate);
}

#[test]
fn header() {
    assert_eq!(err(|s| s.version = 99), RestoreError::Version(99));
    assert_eq!(
        err(|s| s.conformance_rev = 0),
        RestoreError::ConformanceRev(0)
    );
}

#[test]
fn geometry() {
    use RestoreError::Geometry;
    assert_eq!(err(|s| s.size = Size::new(0, 3)), Geometry);
    assert_eq!(err(|s| s.size = Size::new(MAX_COLS + 1, 3)), Geometry);
    assert_eq!(err(|s| s.size = Size::new(8, u16::MAX)), Geometry);
    assert_eq!(
        err(|s| s.size = Size::new(9, 3)),
        RestoreError::Row(RowError::BadWidth)
    );
    assert_eq!(
        err(|s| {
            s.primary.active.pop();
        }),
        Geometry
    );
    assert_eq!(err(|s| s.primary.active.push(Row::new(8))), Geometry);
    assert_eq!(err(|s| alt(s).active.clear()), Geometry);
    assert_eq!(err(|s| alt(s).history.push(Row::new(8))), Geometry);
    assert_eq!(err(|s| alt(s).history_omitted = 1), Geometry);
    assert_eq!(err(|s| s.primary.oldest_row_id = u64::MAX), Geometry);
    assert_eq!(
        err(|s| {
            s.primary.oldest_row_id = u64::MAX - 1;
            s.primary.history_omitted = 5;
        }),
        Geometry
    );
    assert_eq!(err(|s| s.alternate = None), Geometry);
}

#[test]
fn rows() {
    use RestoreError::Row as R;
    assert_eq!(
        err(|s| s.primary.history[0] = Row::new(3)),
        R(RowError::BadWidth)
    );
    assert_eq!(
        err(|s| s.primary.active[0] = Row::new(0)),
        R(RowError::BadWidth)
    );
    assert_eq!(
        err(|s| s.primary.active[0] = Row::default()),
        R(RowError::BadWidth)
    );
    let ws = Cell::new(Some('x'), StyleId(0), CellFlags::WRAP_SPACER);
    let mut cells = vec![Cell::EMPTY; 8];
    cells[7] = ws;
    let bad = Row::from_parts(cells, false, LineAttr::Single, vec![], vec![], vec![])
        .expect("from_parts does not check wrap spacers");
    assert_eq!(err(|s| s.primary.active[1] = bad), R(RowError::BrokenWide));
}

#[test]
fn oversized_style_table() {
    let many: Vec<Style> = std::iter::once(Style::DEFAULT)
        .chain((0..=255).map(|i| Style {
            fg: Color::Palette(i),
            ..Style::DEFAULT
        }))
        .collect();
    assert_eq!(err(|s| alt(s).styles = many), RestoreError::Limits);
}

#[test]
fn indices() {
    use RestoreError::Index;
    let styled = |id: u32| {
        Row::from_parts(
            vec![Cell::new(Some('a'), StyleId(id), CellFlags::NONE); 8],
            false,
            LineAttr::Single,
            vec![],
            vec![],
            vec![],
        )
        .expect("row")
    };
    assert_eq!(err(|s| s.primary.active[0] = styled(99)), Index);
    assert_eq!(err(|s| s.primary.active[0] = styled(u32::MAX)), Index);
    assert_eq!(err(|s| s.primary.styles[0].bg = Color::Palette(1)), Index);
    assert_eq!(err(|s| s.primary.styles.clear()), Index);
    assert_eq!(
        err(|s| {
            let st = s.primary.styles[1];
            s.primary.styles.push(st);
        }),
        Index
    );
    let link = |id: u32| {
        Row::from_parts(
            vec![Cell::new(Some('a'), StyleId(0), CellFlags::HYPERLINK); 8],
            false,
            LineAttr::Single,
            vec![],
            vec![LinkSpan {
                start: 0,
                end: 8,
                link: crabitty_vt_core::grid::HyperlinkId::new(id).expect("id"),
            }],
            vec![],
        )
        .expect("row")
    };
    assert_eq!(err(|s| s.primary.active[0] = link(50)), Index);
    assert_eq!(err(|s| s.cursor.hyperlink = Some(0)), Index);
    assert_eq!(err(|s| s.cursor.hyperlink = Some(77)), Index);
    assert_eq!(
        err(|s| s.saved_cursors[1].as_mut().expect("slot").hyperlink = Some(u32::MAX)),
        Index
    );
}

#[test]
fn positions() {
    use RestoreError::Position;
    assert_eq!(err(|s| s.cursor.row = 3), Position);
    assert_eq!(err(|s| s.cursor.col = u16::MAX), Position);
    assert_eq!(
        err(|s| s.saved_cursors[0].as_mut().expect("slot").col = 8),
        Position
    );
    assert_eq!(err(|s| s.margins = [2, 1, 0, 7]), Position);
    assert_eq!(err(|s| s.margins = [0, 3, 0, 7]), Position);
    assert_eq!(err(|s| s.margins = [0, 2, 5, 4]), Position);
    assert_eq!(err(|s| s.margins = [0, 2, 0, 8]), Position);
    assert_eq!(err(|s| s.tab_stops.push(8)), Position);
    assert_eq!(
        err(|s| s.last_print = Some(SavedLastPrint {
            row: 9,
            col: 0,
            grapheme_state: 0
        })),
        Position
    );
}

#[test]
fn values_and_consistency() {
    use RestoreError::Value;
    assert_eq!(err(|s| s.modes.push((Mode::Dec(9999), true))), Value);
    assert_eq!(err(|s| s.modes.push((Mode::Dec(2027), false))), Value);
    assert_eq!(
        err(|s| {
            let m = s.modes[0];
            s.modes.push(m);
        }),
        Value
    );
    assert_eq!(err(|s| s.saved_modes.push((Mode::Ansi(4), true))), Value);
    assert_eq!(err(|s| s.saved_modes.push((Mode::Dec(1234), true))), Value);
    // Alternate screen active but no alternate mode bit, or two of them.
    assert_eq!(
        err(|s| s.modes.retain(|(m, _)| *m != Mode::Dec(1049))),
        Value
    );
    assert_eq!(err(|s| s.modes.push((Mode::Dec(47), true))), Value);
    assert_eq!(err(|s| s.active_screen = Screen::Primary), Value);
    // VT52 grammar without DECANM reset, and the reverse.
    assert_eq!(err(|s| s.parser_mode = ParserMode::Vt52), Value);
    assert_eq!(err(|s| s.modes.push((Mode::Dec(2), false))), Value);
    // Mouse winners must name a set mode.
    assert_eq!(err(|s| s.mouse_tracking = MouseTracking::AnyEvent), Value);
    assert_eq!(err(|s| s.mouse_encoding = MouseEncoding::Sgr), Value);
    assert_eq!(
        err(|s| {
            s.modes.push((Mode::Dec(1000), true));
        }),
        Value
    );
    assert_eq!(err(|s| s.conformance_level = 60), Value);
    assert_eq!(err(|s| s.conformance_level = 66), Value);
    assert_eq!(err(|s| s.protection = 3), Value);
    assert_eq!(err(|s| s.modify_other_keys = 3), Value);
    assert_eq!(err(|s| s.charsets.gl = 4), Value);
    assert_eq!(err(|s| s.charsets.single_shift = Some(1)), Value);
    assert_eq!(
        err(|s| s.saved_cursors[0].as_mut().expect("slot").charsets.gr = 9),
        Value
    );
    assert_eq!(
        err(|s| s.last_print = Some(SavedLastPrint {
            row: 0,
            col: 0,
            grapheme_state: 99
        })),
        Value
    );
    // A non-block shape the program did not choose: no engine produces it.
    assert_eq!(
        err(|s| {
            s.cursor_shape = crabitty_vt_core::term::CursorShape::Bar;
            s.cursor_shape_chosen = false;
        }),
        Value
    );
    // The block without a choice is power-on (steady) or DECSCUSR 0 or
    // mode 12 (blinking); a chosen shape may be anything.
    for blink in [false, true] {
        let t = ok(|s| {
            s.cursor_shape_chosen = false;
            s.cursor_blink = blink;
        });
        assert!(!t.cursor().shape_chosen);
        assert_eq!(t.cursor().blinking, blink);
    }
    let t = ok(|s| {
        s.cursor_shape = crabitty_vt_core::term::CursorShape::Underline;
        s.cursor_shape_chosen = true;
    });
    assert!(t.cursor().shape_chosen);
}

#[test]
fn parser_tail_cap() {
    assert_eq!(
        err(|s| s.parser_tail = vec![b'x'; 17 << 20]),
        RestoreError::ParserTail
    );
    // Within the cap, any bytes are accepted; a tail that prints is applied
    // and nothing it queued survives.
    let mut t = ok(|s| s.parser_tail = b"\x1b[6nxyz\x1b]2;t".to_vec());
    let mut out = Vec::new();
    t.take_replies(&mut out);
    assert!(out.is_empty());
    assert!(t.pop_event().is_none());
    let _ = ok(|s| {
        s.parser_tail = b"\x1b]2;abc".to_vec();
        s.parser_discarding = true;
    });
}

#[test]
fn clamps() {
    // History beyond the local cap: oldest rows dropped, ids kept.
    let mut s = base();
    let want = s.primary.oldest_row_id + s.primary.history.len() as u64;
    let mut c = config();
    c.limits.scrollback_rows = 1;
    let t = Terminal::restore_state(&s, c).expect("clamped");
    assert_eq!(t.primary_grid().history_len(), 1);
    assert_eq!(t.primary_grid().active_row_id(0).0, want);

    // Over-deep stacks keep the newest entries; kitty flags are masked.
    s.kitty_keyboard[0] = vec![KittyKeyboardFlags(0xff); 40];
    s.title_stack = vec![("a".into(), "b".into()); 100];
    let t = restore(&s).expect("clamped");
    let again = t.save_state(&SaveOptions::default());
    assert_eq!(again.kitty_keyboard[0].len(), 16);
    assert!(again.kitty_keyboard[0].iter().all(|f| f.0 == 31));
    assert_eq!(again.title_stack.len(), 10);

    // Strings re-capped and cleaned like OSC 0/2.
    let t = ok(|s| {
        s.title = format!("a\x07b\u{9b}{}", "x".repeat(10_000));
        s.icon_title = "\x1b[31m".into();
        s.title_stack = vec![("\n".into(), "ok".into())];
    });
    assert!(t.title().starts_with("abx"));
    assert_eq!(t.title().len(), 4096);
    assert_eq!(t.icon_title(), "[31m");

    // Bad working directories are dropped, as OSC 7 would ignore them.
    let t = ok(|s| {
        s.working_directory = Some(WorkingDirectory {
            host: None,
            path: "/a\nb".into(),
        });
    });
    assert!(t.working_directory().is_none());
    let t = ok(|s| {
        s.working_directory = Some(WorkingDirectory {
            host: Some("h@x".into()),
            path: "/a".into(),
        });
    });
    assert!(t.working_directory().is_none());

    // Repeated palette entries collapse, the last value winning.
    let t = ok(|s| {
        s.palette_overrides = vec![
            (3, crabitty_vt_core::grid::Rgb::new(1, 1, 1)),
            (3, crabitty_vt_core::grid::Rgb::new(2, 2, 2)),
        ];
    });
    assert_eq!(
        t.palette_color(3),
        crabitty_vt_core::grid::Rgb::new(2, 2, 2)
    );

    // 8-bit replies need C1 execution locally.
    let t = ok(|s| s.eight_bit_replies = true);
    assert!(!t.save_state(&SaveOptions::default()).eight_bit_replies);
    let mut c = config();
    c.c1 = C1Policy::Execute;
    let mut s = base();
    s.eight_bit_replies = true;
    let t = Terminal::restore_state(&s, c).expect("restore");
    assert!(t.save_state(&SaveOptions::default()).eight_bit_replies);
}

#[test]
fn links_refused_by_local_policy_are_dropped() {
    // A scheme the restoring configuration does not allow: the link leaves
    // every cell and every cursor, nothing else changes.
    let mut s = base();
    s.hyperlinks[0] = Hyperlink::new(None, "javascript:alert(1)".into());
    s.hyperlinks.push(Hyperlink::new(
        Some("x".repeat(5000)),
        "https://e.com/".into(),
    ));
    s.hyperlinks
        .push(Hyperlink::new(None, "https://e.com/\u{7f}".into()));
    let t = restore(&s).expect("accepted");
    let again = t.save_state(&SaveOptions::default());
    assert!(
        again
            .hyperlinks
            .iter()
            .all(|l| l.uri().starts_with("https:"))
    );
    let row = t.primary_grid().active_row(1).expect("row");
    assert!(row.cells().all(|c| c.hyperlink().is_none()));
    // A local cap below the saved count drops the excess links.
    let mut c = config();
    c.limits.hyperlinks_max = 16;
    let mut s = base();
    for i in 0..40 {
        s.hyperlinks
            .push(Hyperlink::new(None, format!("https://e.com/{i}")));
    }
    let t = Terminal::restore_state(&s, c).expect("accepted");
    assert!(
        t.hyperlink_by_id(crabitty_vt_core::grid::HyperlinkId::new(17).expect("id"))
            .is_none()
    );
}

#[test]
fn grapheme_tails_are_capped() {
    let mut s = base();
    let g = Cell::new(Some('e'), StyleId(0), CellFlags::GRAPHEME);
    let mut cells = vec![Cell::EMPTY; 8];
    cells[0] = g;
    s.primary.history[0] = Row::from_parts(
        cells,
        false,
        LineAttr::Single,
        vec![(0, "\u{301}".repeat(1000))],
        vec![],
        vec![],
    )
    .expect("row");
    let t = restore(&s).expect("accepted");
    let tail = t
        .primary_grid()
        .history_row(0)
        .and_then(|r| r.row().grapheme_tail(0).map(str::to_owned))
        .expect("tail");
    assert_eq!(tail.chars().count(), 31);
}

#[test]
fn pen_and_style_fields_are_free_form() {
    // Any `Style` value is a valid pen.
    let t = ok(|s| {
        s.cursor = SavedCursor {
            style: Style {
                fg: Color::Rgb(1, 2, 3),
                ..Style::DEFAULT
            },
            ..s.cursor
        };
    });
    let _ = t.digest();
}

/// A small deterministic generator of corrupted states: random field
/// mutations of a valid one, each either accepted (and then consistent) or
/// refused, never a panic.
#[test]
fn random_mutations_never_panic() {
    let mut x: u64 = 0x1234_5678_9abc_def1;
    let mut next = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    for _ in 0..2000 {
        let mut s = base();
        for _ in 0..1 + next() % 3 {
            let v = next();
            let small = (v >> 8) as u16 % 12;
            match v % 14 {
                0 => s.cursor.row = small,
                1 => s.cursor.col = small,
                2 => s.margins[(v >> 20) as usize % 4] = small,
                3 => s.tab_stops.push(small),
                4 => s.primary.oldest_row_id = v >> 3,
                5 => s.primary.history_omitted = v >> 40,
                6 => s.modes.push((Mode::Dec(small * 100), v & 1 != 0)),
                7 => s.cursor.hyperlink = Some(u32::from(small)),
                8 => s.size = Size::new(small, (v >> 30) as u16 % 6),
                9 => s.active_screen = Screen::Primary,
                10 => s.parser_tail = vec![(v >> 16) as u8; usize::from(small)],
                11 => {
                    s.last_print = Some(SavedLastPrint {
                        row: small,
                        col: small,
                        grapheme_state: (v >> 32) as u32 % 300,
                    })
                }
                12 => s.primary.styles.truncate(usize::from(small)),
                _ => {
                    s.kitty_keyboard[1] =
                        vec![KittyKeyboardFlags((v >> 9) as u8); usize::from(small)]
                }
            }
        }
        let _ = restore(&s);
    }
}
