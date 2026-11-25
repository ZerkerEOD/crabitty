//! Position pins (`Terminal::pin`): a pin follows its character through a
//! reflow, has no position once its row is gone, and the table is bounded.

mod term_support;

use crabitty_vt_core::grid::{PromptKind, RowId};
use crabitty_vt_core::{Config, Limits, Pin, PinLoss, Size, Terminal};
use term_support::*;

/// A terminal that keeps `scrollback` rows of history.
fn small(cols: u16, rows: u16, scrollback: u32) -> Terminal {
    Terminal::new(Config {
        size: Size::new(cols, rows),
        limits: Limits {
            scrollback_rows: scrollback,
            ..Limits::default()
        },
        ..Config::default()
    })
}

/// The text of the cell a pin stands on.
fn under(t: &Terminal, pin: Pin) -> Option<String> {
    let (row, col) = t.pin_position(pin)?;
    Some(t.primary_grid().row_by_id(row)?.cell(col)?.text())
}

/// The kinds of the OSC 133 marks of the row a pin stands on.
fn marks(t: &Terminal, pin: Pin) -> Vec<PromptKind> {
    let (row, _) = t.pin_position(pin).expect("the pin has a position");
    let row = t.primary_grid().row_by_id(row).expect("the row is stored");
    row.row().prompt_marks().iter().map(|m| m.kind).collect()
}

/// Pins the cursor position.
fn pin_cursor(t: &mut Terminal) -> Pin {
    let c = t.cursor();
    let row = t.primary_grid().active_row_id(c.row);
    t.pin(row, c.col).expect("a place in the table")
}

#[test]
fn a_pin_follows_its_character_through_reflow_narrower_and_wider() {
    let mut t = with(20, 6, "first line\r\n0123456789abcdefghij\r\nlast");
    let row = t.primary_grid().active_row_id(1);
    let f = t.pin(row, 15).unwrap();
    let zero = t.pin(row, 0).unwrap();
    assert_eq!(t.pin_position(f), Some((row, 15)));
    assert_eq!(under(&t, f).as_deref(), Some("f"));
    for (cols, rows) in [(8, 6), (40, 6), (7, 3), (20, 6), (3, 9), (80, 24)] {
        let epoch = t.primary_grid().geometry_epoch();
        t.resize(Size::new(cols, rows));
        assert!(t.primary_grid().geometry_epoch() > epoch);
        assert_eq!(under(&t, f).as_deref(), Some("f"), "{cols}x{rows}");
        assert_eq!(under(&t, zero).as_deref(), Some("0"), "{cols}x{rows}");
        assert_eq!(t.pin_loss(f), None);
    }
    assert_eq!(t.pins_in_use(), 2);
}

#[test]
fn a_pin_in_the_scrollback_follows_a_reflow() {
    let mut t = small(10, 3, 100);
    t.advance(b"abcdefghij");
    let k = t.pin(t.primary_grid().active_row_id(0), 4).unwrap();
    for i in 0..20 {
        t.advance(format!("\r\nline {i}").as_bytes());
    }
    assert_eq!(under(&t, k).as_deref(), Some("e"));
    t.resize(Size::new(4, 3));
    assert_eq!(under(&t, k).as_deref(), Some("e"));
    t.resize(Size::new(30, 5));
    assert_eq!(under(&t, k).as_deref(), Some("e"));
}

#[test]
fn a_pin_on_a_row_past_the_scrollback_limit_has_no_position() {
    let mut t = small(10, 3, 5);
    t.advance(b"pinned");
    let p = pin_cursor(&mut t);
    let row = t.pin_position(p).unwrap().0;
    // Still stored while fewer rows than the limit scrolled away.
    t.advance(b"\r\n1\r\n2\r\n3\r\n4");
    assert_eq!(t.pin_position(p).map(|x| x.0), Some(row));
    assert_eq!(t.pin_loss(p), None);
    for i in 0..10 {
        t.advance(format!("\r\nmore {i}").as_bytes());
    }
    assert!(t.primary_grid().oldest_row_id() > row);
    assert_eq!(t.pin_position(p), None);
    assert_eq!(t.pin_loss(p), Some(PinLoss::Evicted));
    // A dead pin still holds its place until it is released.
    assert_eq!(t.pins_in_use(), 1);
    // Dead stays dead through a resize.
    t.resize(Size::new(20, 6));
    assert_eq!(t.pin_position(p), None);
    assert_eq!(t.pin_loss(p), Some(PinLoss::Evicted));
    t.unpin(p);
    assert_eq!(t.pins_in_use(), 0);
}

#[test]
fn a_resize_that_evicts_a_row_ends_its_pin_as_evicted() {
    let mut t = small(20, 3, 4);
    t.advance(b"0123456789abcdefghij");
    let old = t.pin(t.primary_grid().active_row_id(0), 2).unwrap();
    t.advance(b"\r\nx\r\ny\r\nz\r\nw");
    let kept = pin_cursor(&mut t);
    assert!(t.pin_position(old).is_some());
    // Four columns: the first line alone needs five rows of history.
    t.resize(Size::new(4, 3));
    assert_eq!(t.pin_position(old), None);
    assert_eq!(t.pin_loss(old), Some(PinLoss::Evicted));
    assert!(t.pin_position(kept).is_some());
}

#[test]
fn clearing_the_scrollback_ends_the_pins_on_it_as_erased() {
    // ED 3 (xterm "Erase Saved Lines").
    let mut t = small(10, 3, 100);
    t.advance(b"\x1b]133;C\x07gone");
    let gone = pin_cursor(&mut t);
    t.advance(b"\r\n1\r\n2\r\n3\r\n4\r\nstays");
    let stays = pin_cursor(&mut t);
    let before = t.pin_position(stays).unwrap();
    assert!(t.pin_position(gone).is_some());
    t.advance(b"\x1b[3J");
    assert_eq!(t.primary_grid().history_len(), 0);
    assert_eq!(t.pin_position(gone), None);
    assert_eq!(t.pin_loss(gone), Some(PinLoss::Erased));
    // The active area keeps its row ids and its pins.
    assert_eq!(t.pin_position(stays), Some(before));
    assert_eq!(under(&t, stays).as_deref(), Some(""));
    // A pin that had already left at the limits stays evicted.
    let mut t = small(10, 3, 2);
    t.advance(b"old");
    let old = pin_cursor(&mut t);
    t.advance(b"\r\n1\r\n2\r\n3\r\n4\r\n5\r\n6");
    assert_eq!(t.pin_loss(old), Some(PinLoss::Evicted));
    t.advance(b"\x1b[3J");
    assert_eq!(t.pin_loss(old), Some(PinLoss::Evicted));
}

#[test]
fn clearing_the_scrollback_from_the_alternate_screen_touches_no_pin() {
    let mut t = small(10, 3, 100);
    t.advance(b"keep\r\n1\r\n2\r\n3\r\n4");
    let row = t.primary_grid().oldest_row_id();
    let p = t.pin(row, 0).unwrap();
    t.advance(b"\x1b[?1049h\x1b[3J");
    assert_eq!(t.pin_position(p), Some((row, 0)));
    t.advance(b"\x1b[?1049l");
    assert_eq!(under(&t, p).as_deref(), Some("k"));
}

#[test]
fn a_reset_ends_every_pin_as_erased() {
    for hard in [false, true] {
        let mut t = small(10, 3, 100);
        t.advance(b"a\r\nb\r\nc\r\nd\r\ne");
        let history = t.pin(t.primary_grid().oldest_row_id(), 0).unwrap();
        let active = pin_cursor(&mut t);
        if hard {
            t.reset();
        } else {
            // RIS.
            t.advance(b"\x1bc");
        }
        for p in [history, active] {
            assert_eq!(t.pin_position(p), None, "hard {hard}");
            assert_eq!(t.pin_loss(p), Some(PinLoss::Erased), "hard {hard}");
        }
        // The table works on after the reset.
        t.advance(b"new");
        let p = pin_cursor(&mut t);
        assert!(t.pin_position(p).is_some());
        assert_eq!(t.pins_in_use(), 3);
    }
}

/// Which erase paths remove a row's OSC 133 marks, and what each does to a
/// pin on the row. A pin names a position, not the text on it: only the
/// loss of the row itself ends it. A reader that wants to know whether the
/// row is still the one it pinned looks at the row's marks.
#[test]
fn erasing_inside_the_screen_keeps_the_pin_and_says_what_it_does_to_the_marks() {
    // ED 0, 1, 2 and EL 0, 1, 2 blank cells; the row, its marks and the pin
    // stay.
    for seq in [
        "\x1b[J", "\x1b[1J", "\x1b[2J", "\x1b[K", "\x1b[1K", "\x1b[2K",
    ] {
        let mut t = small(10, 4, 100);
        t.advance(b"a\r\n\x1b]133;C\x07out");
        let p = pin_cursor(&mut t);
        let at = t.pin_position(p).unwrap();
        t.advance(seq.as_bytes());
        assert_eq!(t.pin_position(p), Some(at), "{seq:?}");
        assert_eq!(marks(&t, p), [PromptKind::OutputStart], "{seq:?}");
    }
    // The usual `clear`: home, ED 2, ED 3. The screen rows stay.
    let mut t = small(10, 4, 100);
    t.advance(b"a\r\n\x1b]133;C\x07out");
    let p = pin_cursor(&mut t);
    let at = t.pin_position(p).unwrap();
    t.advance(b"\x1b[H\x1b[2J\x1b[3J");
    assert_eq!(t.pin_position(p), Some(at));
    assert_eq!(marks(&t, p), [PromptKind::OutputStart]);

    // A scroll region that reuses the row: the row id stays with the
    // position, the row that scrolls in is a new one without marks.
    let mut t = small(10, 5, 100);
    t.advance(b"top\r\n\x1b]133;C\x07one\r\ntwo\r\nthree\r\nbottom");
    let row = t.primary_grid().active_row_id(1);
    let p = t.pin(row, 0).unwrap();
    assert_eq!(marks(&t, p), [PromptKind::OutputStart]);
    // Rows 2 to 4 scroll; three line feeds at the region's bottom.
    t.advance(b"\x1b[2;4r\x1b[4;1H\n\n\n");
    assert_eq!(t.pin_position(p), Some((row, 0)));
    assert_eq!(marks(&t, p), []);
    assert_eq!(line(&t, 0), "top");
    assert_eq!(line(&t, 4), "bottom");

    // DL at the pinned row: the next row moves in with its own marks.
    let mut t = small(10, 5, 100);
    t.advance(b"top\r\n\x1b]133;C\x07one\r\n\x1b]133;D;0\x07two\r\nthree");
    let row = t.primary_grid().active_row_id(1);
    let p = t.pin(row, 0).unwrap();
    t.advance(b"\x1b[2;1H\x1b[M");
    assert_eq!(t.pin_position(p), Some((row, 0)));
    assert_eq!(marks(&t, p), [PromptKind::CommandEnd]);

    // A full-screen scroll into the scrollback moves the row with its id
    // and its marks.
    let mut t = small(10, 3, 100);
    t.advance(b"\x1b]133;C\x07one");
    let p = t.pin(t.primary_grid().active_row_id(0), 2).unwrap();
    let at = t.pin_position(p).unwrap();
    t.advance(b"\r\n1\r\n2\r\n3\r\n4");
    assert_eq!(t.pin_position(p), Some(at));
    assert_eq!(marks(&t, p), [PromptKind::OutputStart]);
    assert_eq!(under(&t, p).as_deref(), Some("e"));
}

#[test]
fn the_table_holds_max_pins_and_no_more() {
    let mut t = small(10, 3, 100);
    let row = t.primary_grid().active_row_id(0);
    let pins: Vec<Pin> = (0..Terminal::MAX_PINS)
        .map(|i| t.pin(row, (i % 10) as u16).expect("room"))
        .collect();
    assert_eq!(Terminal::MAX_PINS, 512);
    assert_eq!(t.pins_in_use(), 512);
    assert_eq!(t.pin(row, 0), None);
    assert_eq!(t.pin(row, 0), None);
    assert_eq!(t.pins_in_use(), 512);
    // Every handle is its own.
    let mut sorted = pins.clone();
    sorted.sort_by_key(|p| format!("{p:?}"));
    sorted.dedup();
    assert_eq!(sorted.len(), 512);
    // Dead pins hold their places too: nothing is freed behind the
    // holder's back.
    t.advance(b"\x1bc");
    let row = t.primary_grid().active_row_id(0);
    assert_eq!(t.pin(row, 0), None);
    for p in &pins[..7] {
        t.unpin(*p);
    }
    assert_eq!(t.pins_in_use(), 505);
    for _ in 0..7 {
        assert!(t.pin(row, 0).is_some());
    }
    assert_eq!(t.pin(row, 0), None);
}

#[test]
fn unpin_frees_the_place_and_an_old_handle_names_nothing() {
    let mut t = small(10, 3, 100);
    t.advance(b"abc");
    let row = t.primary_grid().active_row_id(0);
    let a = t.pin(row, 1).unwrap();
    t.unpin(a);
    assert_eq!(t.pins_in_use(), 0);
    assert_eq!(t.pin_position(a), None);
    assert_eq!(t.pin_loss(a), None);
    // Releasing twice, or releasing a handle never given, does nothing.
    t.unpin(a);
    let b = t.pin(row, 2).unwrap();
    assert_ne!(a, b);
    t.unpin(a);
    assert_eq!(t.pin_position(a), None);
    assert_eq!(t.pin_position(b), Some((row, 2)));
    assert_eq!(t.pins_in_use(), 1);
    // The place is reused: many pins and releases never fill the table.
    for i in 0..5000u32 {
        let p = t.pin(row, (i % 3) as u16).unwrap();
        t.unpin(p);
    }
    assert_eq!(t.pins_in_use(), 1);
}

#[test]
fn a_row_that_is_not_stored_cannot_be_pinned_and_the_column_is_clamped() {
    let mut t = small(10, 3, 2);
    t.advance(b"1\r\n2\r\n3\r\n4\r\n5\r\n6\r\n7");
    let oldest = t.primary_grid().oldest_row_id();
    assert!(oldest.0 > 0);
    assert_eq!(t.pin(RowId(oldest.0 - 1), 0), None);
    let past = RowId(t.primary_grid().active_row_id(2).0 + 1);
    assert_eq!(t.pin(past, 0), None);
    assert_eq!(t.pin(RowId(u64::MAX), 0), None);
    assert_eq!(t.pins_in_use(), 0);
    let p = t.pin(oldest, 999).unwrap();
    assert_eq!(t.pin_position(p), Some((oldest, 9)));
}

#[test]
fn pins_are_not_saved_state() {
    use crabitty_vt_core::snapshot::SaveOptions;
    let mut t = small(10, 3, 100);
    t.advance(b"abc\r\ndef");
    let before = t.save_state(&SaveOptions::default());
    let p = pin_cursor(&mut t);
    assert_eq!(t.save_state(&SaveOptions::default()), before);
    let back = Terminal::restore_state(&before, t.config().clone()).unwrap();
    assert_eq!(back.pins_in_use(), 0);
    assert_eq!(back.pin_position(p), None);
}

/// A small generator (xorshift64*), so the property below needs no crate.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// Random output (printable text and line ends, appended as a shell's
/// output is), resizes, clears and pins. Whatever happens: a pin with a
/// position stands on the character it was put on, a pin without one never
/// gets one again and says why, a pin below the oldest stored row has no
/// position, and the table never holds more than its limit.
#[test]
fn random_output_resizes_and_pins() {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    for seed in 1..=40u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let mut t = small(
            2 + rng.below(40) as u16,
            2 + rng.below(12) as u16,
            rng.below(60) as u32,
        );
        // (pin, the character under it, dead already).
        let mut held: Vec<(Pin, String, bool)> = Vec::new();
        for step in 0..600 {
            match rng.below(100) {
                0..=59 => {
                    let n = 1 + rng.below(30);
                    let text: Vec<u8> = (0..n)
                        .map(|_| ALPHABET[rng.below(ALPHABET.len() as u64) as usize])
                        .collect();
                    t.advance(&text);
                }
                60..=79 => t.advance(b"\r\n"),
                80..=84 => {
                    t.resize(Size::new(
                        2 + rng.below(40) as u16,
                        2 + rng.below(12) as u16,
                    ));
                }
                85 => t.advance(b"\x1b[3J"),
                86 if rng.below(8) == 0 => t.advance(b"\x1bc"),
                87..=89 if !held.is_empty() => {
                    let i = rng.below(held.len() as u64) as usize;
                    let (p, _, _) = held.swap_remove(i);
                    t.unpin(p);
                    assert_eq!(t.pin_position(p), None);
                }
                _ => {
                    // Pin a character somewhere in what is stored.
                    let g = t.primary_grid();
                    let stored = g.history_len() as u64 + u64::from(g.size().rows);
                    let row = RowId(g.oldest_row_id().0 + rng.below(stored));
                    let col = rng.below(u64::from(g.size().cols)) as u16;
                    let text = g.row_by_id(row).unwrap().cell(col).unwrap().text();
                    if text.is_empty() || text == " " {
                        continue;
                    }
                    match t.pin(row, col) {
                        Some(p) => held.push((p, text, false)),
                        None => assert_eq!(held.len(), Terminal::MAX_PINS),
                    }
                }
            }
            assert_eq!(t.pins_in_use(), held.len(), "seed {seed} step {step}");
            assert!(held.len() <= Terminal::MAX_PINS);
            let oldest = t.primary_grid().oldest_row_id();
            for (p, text, dead) in &mut held {
                match t.pin_position(*p) {
                    Some((row, col)) => {
                        assert!(!*dead, "seed {seed} step {step}: a pin came back");
                        assert!(row >= oldest);
                        let now = t.primary_grid().row_by_id(row).unwrap().cell(col);
                        assert_eq!(
                            now.map(|c| c.text()).as_deref(),
                            Some(text.as_str()),
                            "seed {seed} step {step}"
                        );
                        assert_eq!(t.pin_loss(*p), None);
                    }
                    None => {
                        *dead = true;
                        assert!(t.pin_loss(*p).is_some(), "seed {seed} step {step}");
                    }
                }
            }
        }
    }
}

/// A resize of a 10 000 row grid with no pin and with a full table. Not a
/// pass or fail: it prints both times. Run in release:
///
/// ```text
/// cargo test --release -p crabitty-vt-core --test term_pins -- --ignored --nocapture
/// ```
#[test]
#[ignore = "timing measurement; run in release with --ignored --nocapture"]
fn resize_time_with_and_without_pins() {
    fn filled() -> Terminal {
        let mut t = small(80, 24, 10_000);
        let line = b"drwxr-xr-x  2 user user   4096 Nov 16 12:00 some-directory-name-here\r\n";
        for _ in 0..10_100 {
            t.advance(line);
        }
        t
    }
    fn measure(mut t: Terminal) -> std::time::Duration {
        let mut best = std::time::Duration::MAX;
        for _ in 0..5 {
            for cols in [61, 80] {
                let start = std::time::Instant::now();
                t.resize(Size::new(cols, 24));
                best = best.min(start.elapsed());
            }
        }
        best
    }
    let none = measure(filled());
    let mut t = filled();
    let g = t.primary_grid();
    let (first, stored) = (g.oldest_row_id().0, g.history_len() as u64 + 24);
    for i in 0..Terminal::MAX_PINS as u64 {
        let row = RowId(first + i * (stored - 1) / (Terminal::MAX_PINS as u64 - 1));
        t.pin(row, (i % 60) as u16).unwrap();
    }
    assert_eq!(t.pins_in_use(), Terminal::MAX_PINS);
    let full = measure(t);
    println!(
        "resize of {stored} rows, best of 10: {:.3} ms with no pin, {:.3} ms with {} pins",
        none.as_secs_f64() * 1e3,
        full.as_secs_f64() * 1e3,
        Terminal::MAX_PINS
    );
}
