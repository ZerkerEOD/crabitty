//! The rights of a control attachment, the bytes of a write and the rows of
//! a capture, against a real terminal.

use crabitty_config::remote::{ControlRight, SessiondControl};
use crabitty_vt_core::{Config, Limits, Size};

use super::*;

fn term(cols: u16, rows: u16, scrollback: u32) -> Terminal {
    Terminal::new(Config {
        size: Size::new(cols, rows),
        limits: Limits {
            scrollback_rows: scrollback,
            ..Limits::default()
        },
        ..Config::default()
    })
}

fn feed(t: &mut Terminal, bytes: &str) {
    t.advance(bytes.as_bytes());
    let _ = t.drain_events().count();
}

/// Ten lines `l0` to `l9` on a screen of four rows: six rows of history,
/// `l6` to `l9` shown, the cursor behind `l9`.
fn ten_lines() -> (Terminal, u64) {
    let mut t = term(10, 4, 100);
    let lines: Vec<String> = (0..10).map(|i| format!("l{i}")).collect();
    feed(&mut t, &lines.join("\r\n"));
    let base = t.primary_grid().oldest_row_id().0;
    (t, base)
}

fn texts(c: &Captured) -> Vec<&str> {
    c.rows.iter().map(|r| r.text.as_str()).collect()
}

// --- Rights ---

#[test]
fn what_is_granted_is_what_all_three_sets_hold() {
    for (role, paired_not_admin) in [
        (Role::ReadWrite, false),
        (Role::ReadWrite, true),
        (Role::ReadOnly, false),
        (Role::ReadOnly, true),
    ] {
        let top = ceiling(role, paired_not_admin);
        for grant in 0..=u8::MAX {
            for want in 0..=u8::MAX {
                let got = granted(top, Rights(grant), Rights(want));
                assert_eq!(
                    got.0,
                    top.0 & grant & want & Rights::KNOWN,
                    "{role:?} {grant:#x} {want:#x}"
                );
                if role == Role::ReadOnly || paired_not_admin {
                    assert!(!got.any(Rights::WRITE), "{grant:#x} {want:#x}");
                }
            }
        }
    }
}

#[test]
fn a_watcher_and_a_paired_device_that_is_not_an_admin_have_the_two_reads_as_their_ceiling() {
    assert_eq!(ceiling(Role::ReadOnly, false), Rights(Rights::READS));
    assert_eq!(ceiling(Role::ReadOnly, true), Rights(Rights::READS));
    assert_eq!(ceiling(Role::ReadWrite, true), Rights(Rights::READS));
    assert_eq!(ceiling(Role::ReadWrite, false), Rights::ALL);
}

#[test]
fn the_three_rights_of_a_configuration_are_the_three_known_bits_and_the_default_holds_them_all() {
    let all = [
        ControlRight::ReadScreen,
        ControlRight::ReadHistory,
        ControlRight::Write,
    ];
    let bits = [Rights::READ_SCREEN, Rights::READ_HISTORY, Rights::WRITE];
    for pick in 0u8..8 {
        let default_rights: Vec<ControlRight> = all
            .iter()
            .enumerate()
            .filter(|(i, _)| pick & (1 << i) != 0)
            .map(|(_, r)| *r)
            .collect();
        let want: u8 = bits
            .iter()
            .enumerate()
            .filter(|(i, _)| pick & (1 << i) != 0)
            .map(|(_, b)| *b)
            .sum();
        for enabled in [false, true] {
            for log_text in [false, true] {
                let s = ControlSettings::from_config(&SessiondControl {
                    enabled,
                    default_rights: default_rights.clone(),
                    log_text,
                });
                assert_eq!(s.grant().0, want, "{pick}");
                assert_eq!((s.enabled, s.log_text), (enabled, log_text));
            }
        }
    }
    assert_eq!(Rights::KNOWN, Rights::READS | Rights::WRITE);
    let d = ControlSettings::default();
    assert!(d.enabled && !d.log_text);
    assert_eq!(d.grant(), Rights::ALL, "the default reads and types");
}

#[test]
fn the_bit_that_once_meant_writing_after_a_question_is_never_granted() {
    let old = Rights(1 << 2);
    assert!(old.is_empty());
    assert_eq!(granted(Rights::ALL, old, Rights(u8::MAX)), Rights::NONE);
    assert_eq!(old.and(Rights(u8::MAX)), Rights::NONE);
}

#[test]
fn a_label_is_cleaned_and_cut() {
    assert_eq!(label("deploy \x1b[31mbot\u{202E}\r\n"), "deploy [31mbot");
    let long = "é".repeat(100);
    let cut = label(&long);
    assert_eq!(cut.len(), 64);
    assert!(cut.chars().all(|c| c == 'é'));
    assert_eq!(label(""), "");
}

// --- Writes ---

#[test]
fn raw_bytes_go_as_they_are() {
    let t = term(10, 4, 10);
    let bytes = b"ls\r\x03\x1b[A\xff".to_vec();
    assert_eq!(check_send(SendMode::Raw, &bytes), Ok(()));
    assert_eq!(encode_send(&t, SendMode::Raw, bytes.clone()), Ok(bytes));
}

#[test]
fn a_paste_is_filtered_and_a_line_end_is_an_enter_without_bracketed_paste() {
    let t = term(10, 4, 10);
    let got = encode_send(
        &t,
        SendMode::Paste,
        b"echo a\nrm\x1b[201~ \x03b\r\n".to_vec(),
    );
    assert_eq!(got, Ok(b"echo a\rrm[201~ b\r".to_vec()));
}

#[test]
fn a_paste_is_bracketed_when_the_program_asked_for_it() {
    let mut t = term(10, 4, 10);
    feed(&mut t, "\x1b[?2004h");
    let got = encode_send(&t, SendMode::Paste, b"a\nb\x1b[201~".to_vec());
    assert_eq!(got, Ok(b"\x1b[200~a\nb[201~\x1b[201~".to_vec()));
    // Raw bytes are not bracketed, whatever the program asked for.
    assert_eq!(
        encode_send(&t, SendMode::Raw, b"a\n".to_vec()),
        Ok(b"a\n".to_vec())
    );
    feed(&mut t, "\x1b[?2004l");
    assert_eq!(
        encode_send(&t, SendMode::Paste, b"a\nb".to_vec()),
        Ok(b"a\rb".to_vec())
    );
}

#[test]
fn nothing_to_write_and_a_paste_that_is_not_text_are_refused() {
    let t = term(10, 4, 10);
    for mode in [SendMode::Raw, SendMode::Paste] {
        assert_eq!(check_send(mode, b""), Err(SendError::Empty));
        assert_eq!(encode_send(&t, mode, Vec::new()), Err(SendError::Empty));
    }
    assert_eq!(
        check_send(SendMode::Paste, b"ok \xff"),
        Err(SendError::NotText)
    );
    assert_eq!(
        encode_send(&t, SendMode::Paste, b"ok \xff".to_vec()),
        Err(SendError::NotText)
    );
    // Only control characters: the filter leaves nothing to type.
    assert_eq!(check_send(SendMode::Paste, b"\x1b\x03"), Ok(()));
    assert_eq!(
        encode_send(&t, SendMode::Paste, b"\x1b\x03".to_vec()),
        Err(SendError::NothingLeft)
    );
    for e in [SendError::Empty, SendError::NotText, SendError::NothingLeft] {
        assert!(!e.message().is_empty());
    }
}

// --- Captures ---

#[test]
fn the_screen_is_the_rows_shown() {
    let (t, base) = ten_lines();
    let c = capture(&t, Selection::Screen, 0, 0).unwrap();
    assert_eq!(texts(&c), ["l6", "l7", "l8", "l9"]);
    assert_eq!(c.first, base + 6);
    assert_eq!(c.next, base + 10);
    assert_eq!(c.epoch, t.primary_grid().geometry_epoch());
    assert_eq!(c.next_epoch, c.epoch);
    assert_eq!(c.cursor, (base + 9, 2));
    assert_eq!(c.size, (10, 4));
    assert_eq!(c.bytes, 8);
    assert!(!c.alt_screen && !c.truncated);
    assert!(c.rows.iter().all(|r| !r.wrapped));
}

#[test]
fn a_tail_is_the_newest_rows_with_the_scrollback() {
    let (t, base) = ten_lines();
    let c = capture(&t, Selection::Tail(2), 0, 0).unwrap();
    assert_eq!(texts(&c), ["l8", "l9"]);
    assert_eq!((c.first, c.next, c.truncated), (base + 8, base + 10, false));
    // More than there is: all of it, and nothing was cut.
    let c = capture(&t, Selection::Tail(100), 0, 0).unwrap();
    assert_eq!(c.rows.len(), 10);
    assert_eq!((c.first, c.next, c.truncated), (base, base + 10, false));
    assert_eq!(c.rows[0].text, "l0");
    // A limit of rows keeps the newest.
    let c = capture(&t, Selection::Tail(3), 2, 0).unwrap();
    assert_eq!(texts(&c), ["l8", "l9"]);
    assert_eq!((c.first, c.next, c.truncated), (base + 8, base + 10, true));
    // A limit of bytes too: `l7` would be the fifth and sixth byte.
    let c = capture(&t, Selection::Tail(4), 0, 5).unwrap();
    assert_eq!(texts(&c), ["l8", "l9"]);
    assert!(c.truncated);
    // A limit no row fits: nothing, said as cut.
    let c = capture(&t, Selection::Tail(4), 0, 1).unwrap();
    assert!(c.rows.is_empty() && c.truncated);
    assert_eq!((c.first, c.next), (base + 10, base + 10));
    assert_eq!(capture(&t, Selection::Tail(0), 0, 0), Err(Refusal::Invalid));
}

#[test]
fn rows_by_id_keep_their_oldest_when_cut() {
    let (t, base) = ten_lines();
    let epoch = t.primary_grid().geometry_epoch();
    let sel = |first, count| Selection::Rows {
        epoch,
        first,
        count,
    };
    let c = capture(&t, sel(base + 2, 3), 0, 0).unwrap();
    assert_eq!(texts(&c), ["l2", "l3", "l4"]);
    assert_eq!((c.first, c.next, c.truncated), (base + 2, base + 5, false));
    let c = capture(&t, sel(base + 2, 3), 2, 0).unwrap();
    assert_eq!(texts(&c), ["l2", "l3"]);
    assert_eq!((c.first, c.next, c.truncated), (base + 2, base + 4, true));
    let c = capture(&t, sel(base + 2, 3), 0, 3).unwrap();
    assert_eq!(texts(&c), ["l2"]);
    assert_eq!((c.next, c.truncated), (base + 3, true));
    // Past the last row there is: what exists, and that is not a cut.
    let c = capture(&t, sel(base + 8, u32::MAX), 0, 0).unwrap();
    assert_eq!(texts(&c), ["l8", "l9"]);
    assert_eq!((c.next, c.truncated), (base + 10, false));
    // From the end: nothing yet, and the place to go on from.
    let c = capture(&t, sel(base + 10, 5), 0, 0).unwrap();
    assert!(c.rows.is_empty() && !c.truncated);
    assert_eq!((c.first, c.next), (base + 10, base + 10));
}

#[test]
fn rows_that_are_not_there_are_a_gap() {
    let (t, base) = ten_lines();
    let epoch = t.primary_grid().geometry_epoch();
    let rows = |epoch, first, count| Selection::Rows {
        epoch,
        first,
        count,
    };
    assert_eq!(
        capture(&t, rows(epoch + 1, base, 1), 0, 0),
        Err(Refusal::Gap),
        "another geometry"
    );
    assert_eq!(
        capture(&t, rows(epoch, base + 11, 1), 0, 0),
        Err(Refusal::Gap),
        "never written"
    );
    assert_eq!(
        capture(&t, rows(epoch, u64::MAX, u32::MAX), 0, 0),
        Err(Refusal::Gap)
    );
    assert_eq!(
        capture(&t, rows(epoch, base, 0), 0, 0),
        Err(Refusal::Invalid)
    );

    // A scrollback of two rows: the older ones are gone.
    let mut small = term(10, 4, 2);
    let lines: Vec<String> = (0..10).map(|i| format!("l{i}")).collect();
    feed(&mut small, &lines.join("\r\n"));
    let g = small.primary_grid();
    let (oldest, epoch) = (g.oldest_row_id().0, g.geometry_epoch());
    let end = g.active_row_id(3).0 + 1;
    let kept = end - oldest;
    assert!(kept < 10, "rows left the scrollback");
    if let Some(gone) = oldest.checked_sub(1) {
        assert_eq!(
            capture(&small, rows(epoch, gone, 1), 0, 0),
            Err(Refusal::Gap),
            "no longer kept"
        );
    }
    let c = capture(&small, rows(epoch, oldest, 1), 0, 0).unwrap();
    assert_eq!(texts(&c), [format!("l{}", 10 - kept)]);
    let c = capture(&small, Selection::Tail(100), 0, 0).unwrap();
    assert_eq!(c.rows.len() as u64, kept);
    assert_eq!((c.first, c.truncated), (oldest, false));
    // The output of a command whose start left the scrollback is cut.
    let c = capture(
        &small,
        Selection::Span {
            epoch,
            first: oldest.saturating_sub(1),
            end,
            clipped: true,
        },
        0,
        0,
    )
    .unwrap();
    assert_eq!(
        (c.first, c.rows.len() as u64, c.truncated),
        (oldest, kept, true)
    );
}

#[test]
fn the_rows_of_a_command_are_a_span() {
    let (t, base) = ten_lines();
    let epoch = t.primary_grid().geometry_epoch();
    let span = |epoch, first, end, clipped| Selection::Span {
        epoch,
        first,
        end,
        clipped,
    };
    let c = capture(&t, span(epoch, base + 1, base + 3, false), 0, 0).unwrap();
    assert_eq!(texts(&c), ["l1", "l2"]);
    assert_eq!((c.first, c.next, c.truncated), (base + 1, base + 3, false));
    // Its start is no longer kept: said as cut.
    let c = capture(&t, span(epoch, base + 1, base + 3, true), 0, 0).unwrap();
    assert!(c.truncated);
    // A limit keeps the end of the output.
    let c = capture(&t, span(epoch, base, base + 6, false), 2, 0).unwrap();
    assert_eq!(texts(&c), ["l4", "l5"]);
    assert_eq!((c.first, c.next, c.truncated), (base + 4, base + 6, true));
    // Ends that make no sense are bounded by what the pane holds.
    let c = capture(&t, span(epoch, base + 8, u64::MAX, false), 0, 0).unwrap();
    assert_eq!(texts(&c), ["l8", "l9"]);
    let c = capture(&t, span(epoch, base + 5, base + 2, false), 0, 0).unwrap();
    assert!(c.rows.is_empty());
    let c = capture(&t, span(epoch, u64::MAX, 0, false), 0, 0).unwrap();
    assert!(c.rows.is_empty());
    assert_eq!(
        capture(&t, span(epoch + 1, base, base + 1, false), 0, 0),
        Err(Refusal::Gap)
    );
    assert_eq!(Selection::Screen.needs(), Rights::READ_SCREEN);
    for s in [
        Selection::Tail(1),
        span(0, 0, 0, false),
        Selection::Rows {
            epoch: 0,
            first: 0,
            count: 1,
        },
    ] {
        assert_eq!(s.needs(), Rights::READ_HISTORY);
    }
}

#[test]
fn in_the_alternate_screen_the_screen_is_that_screen_and_the_rest_is_the_primary_grid() {
    let (mut t, base) = ten_lines();
    feed(&mut t, "\x1b[?1049h\x1b[2J\x1b[HALT\r\nscreen");
    let primary_epoch = t.primary_grid().geometry_epoch();

    let c = capture(&t, Selection::Screen, 0, 0).unwrap();
    assert!(c.alt_screen);
    assert_eq!(texts(&c), ["ALT", "screen", "", ""]);
    assert_eq!(c.epoch, t.grid().geometry_epoch());
    assert_eq!(c.first, t.grid().active_row_id(0).0);
    assert_eq!(c.cursor, (t.grid().active_row_id(1).0, 6));
    // A later read is of the primary grid, from its end.
    assert_eq!((c.next_epoch, c.next), (primary_epoch, base + 10));
    // A limit of rows keeps the bottom of the screen.
    let c = capture(&t, Selection::Screen, 3, 0).unwrap();
    assert_eq!(texts(&c), ["screen", "", ""]);
    assert!(c.truncated);

    // The other kinds read the primary grid, and say that it is not what
    // is shown.
    let c = capture(&t, Selection::Tail(2), 0, 0).unwrap();
    assert!(c.alt_screen);
    assert_eq!(texts(&c), ["l8", "l9"]);
    assert_eq!(
        (c.epoch, c.first, c.next),
        (primary_epoch, base + 8, base + 10)
    );
    let c = capture(
        &t,
        Selection::Rows {
            epoch: primary_epoch,
            first: base,
            count: 2,
        },
        0,
        0,
    )
    .unwrap();
    assert!(c.alt_screen);
    assert_eq!(texts(&c), ["l0", "l1"]);
    let c = capture(
        &t,
        Selection::Span {
            epoch: primary_epoch,
            first: base + 3,
            end: base + 5,
            clipped: false,
        },
        0,
        0,
    )
    .unwrap();
    assert!(c.alt_screen);
    assert_eq!(texts(&c), ["l3", "l4"]);

    // Back on the primary screen it is shown again.
    feed(&mut t, "\x1b[?1049l");
    let c = capture(&t, Selection::Screen, 0, 0).unwrap();
    assert!(!c.alt_screen);
    assert_eq!(texts(&c), ["l6", "l7", "l8", "l9"]);
}

#[test]
fn a_row_that_ends_its_line_loses_its_blanks_and_one_that_goes_on_keeps_them() {
    let mut t = term(10, 4, 10);
    feed(&mut t, "abcdefgh  XY\r\nend   \r\n");
    let c = capture(&t, Selection::Screen, 0, 0).unwrap();
    assert_eq!(c.rows[0].text, "abcdefgh  ");
    assert!(c.rows[0].wrapped);
    assert_eq!(c.rows[1].text, "XY");
    assert!(!c.rows[1].wrapped);
    assert_eq!(c.rows[2].text, "end");
    assert_eq!(c.rows[3].text, "");
    assert_eq!(c.bytes, 15);
}

#[test]
fn a_cut_of_text_falls_on_a_character() {
    let mut s = String::from("aé");
    cut_to(&mut s, 2);
    assert_eq!(s, "a");
    let mut s = String::from("abc");
    cut_to(&mut s, 3);
    assert_eq!(s, "abc");
    assert_eq!(lower(0, 7), 7);
    assert_eq!(lower(9, 7), 7);
    assert_eq!(lower(3, 7), 3);
}

// --- The access log ---

#[test]
fn the_log_keeps_the_start_of_a_text() {
    assert_eq!(log_text(b"ls -l\r"), ("ls -l\r".to_owned(), false));
    let (text, cut) = log_text(&[b'x'; 3000]);
    assert_eq!((text.len(), cut), (LOG_TEXT_BYTES, true));
    let (text, cut) = log_text(b"a\xffb");
    assert_eq!((text.as_str(), cut), ("a\u{FFFD}b", false));
}

#[test]
fn captured_rows_are_hashed_joined_with_line_feeds() {
    let row = |s: &str| RowText {
        text: s.to_owned(),
        wrapped: false,
    };
    assert_eq!(rows_sha256(&[row("a"), row("b")]), sha256_hex(b"a\nb"));
    assert_eq!(rows_sha256(&[row("a")]), sha256_hex(b"a"));
    assert_eq!(rows_sha256(&[]), sha256_hex(b""));
    let h = sha256_hex(b"abc");
    assert_eq!(
        h,
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

// --- Events ---

#[test]
fn only_what_happens_in_a_pane_is_an_event_for_a_control_attachment() {
    for ty in PANE_EVENTS {
        assert!(is_pane_event(ty));
        assert!(
            crabitty_notify::EventKind::parse(ty).is_some(),
            "{ty} is a type the bus knows"
        );
    }
    for ty in [
        "client.reattached",
        "client.detached",
        "session.created",
        "session.exited",
        "device.paired",
        "host.unreachable",
        "transport.lost",
        "plugin:x/y",
        "",
    ] {
        assert!(!is_pane_event(ty), "{ty}");
    }
    for k in crabitty_notify::EventKind::QUIET {
        assert!(is_pane_event(&k.as_type()));
    }
}
