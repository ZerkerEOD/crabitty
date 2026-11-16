//! `Terminal::digest` and `SaveOptions` (spec 8; ADR 0115 `Digest` record
//! and history paging).

use hermitty_vt_core::snapshot::SaveOptions;
use hermitty_vt_core::{Config, Size, Terminal};

fn term(cols: u16, rows: u16, bytes: &[u8]) -> Terminal {
    let mut c = Config {
        size: Size::new(cols, rows),
        ..Config::default()
    };
    c.limits.scrollback_rows = 100;
    let mut t = Terminal::new(c);
    t.advance(bytes);
    t
}

#[test]
fn digest_ignores_style_numbering_history_and_link_numbering() {
    let a = term(10, 3, b"\x1b[31mA\x1b[32mB\x1b[mC");
    // Same cells, but green is interned before red.
    let b = term(10, 3, b"\x1b[32mB\x1b[H\x1b[31mA\x1b[32mB\x1b[mC");
    assert_ne!(
        a.grid()
            .active_row(0)
            .and_then(|r| r.cell(0))
            .map(|c| c.cell().style_id()),
        b.grid()
            .active_row(0)
            .and_then(|r| r.cell(0))
            .map(|c| c.cell().style_id()),
        "the test needs different numbering"
    );
    assert_eq!(a.digest(), b.digest());
    // Same screen after scrollback was produced and cleared.
    let c = term(
        10,
        3,
        b"x\r\ny\r\nz\r\nw\r\n\x1b[3J\x1b[2J\x1b[H\x1b[31mA\x1b[32mB\x1b[mC",
    );
    assert_ne!(
        c.primary_grid().active_row_id(0),
        a.primary_grid().active_row_id(0)
    );
    assert_eq!(a.digest(), c.digest());
    // Links with different ids but the same target.
    let l1 = term(10, 3, b"\x1b]8;;https://e.com/\x07L\x1b]8;;\x07");
    let l2 = term(
        10,
        3,
        b"\x1b]8;;https://other/\x07\x1b]8;;\x07\x1b]8;;https://e.com/\x07L\x1b]8;;\x07",
    );
    assert_eq!(l1.digest(), l2.digest());
    // A save/restore round trip renumbers everything and keeps the digest.
    let r = Terminal::restore_state(&b.save_state(&SaveOptions::default()), b.config().clone())
        .expect("restore");
    assert_eq!(r.digest(), b.digest());
}

#[test]
fn digest_sees_visible_changes() {
    let base = term(10, 3, b"abc").digest();
    for other in [
        &b"abd"[..],
        b"abc\x1b[H",
        b"\x1b[1mabc",
        b"abc\x1b[?25l",
        b"abc\x1b[3 q",
        b"abc\x1b]2;t\x07",
        b"abc\x1b[?1049h\x1b[?1049l\x1b[?1049h",
        b"\x1b]8;;https://e.com/\x07abc",
        b"ab\x1b[1\"qc",
        b"abc\x1b[?2004h",
        b"ab\xe2\x80\x8bc",
    ] {
        assert_ne!(term(10, 3, other).digest(), base, "{other:?}");
    }
    assert_ne!(term(11, 3, b"abc").digest(), base);
    // DECSCUSR 0 and 1 store the same shape and blink; only whether the
    // program chose the style differs, and the renderer draws it.
    assert_ne!(
        term(10, 3, b"abc\x1b[0 q").digest(),
        term(10, 3, b"abc\x1b[1 q").digest()
    );
}

/// Hard-coded digests: a change in the encoding, or a platform difference
/// (endianness, `usize` width), fails here. The value for the empty 20x6
/// terminal was cross-checked with an independent implementation of the
/// documented byte order. Changing `KNOWN_MODES` changes every value (one
/// byte per entry); they were regenerated when DECPFF, DECPEX, DECHEBM, the
/// more(1) fix (41) and DECNRCM joined the list.
/// They were regenerated again when the cursor part gained the "shape
/// chosen" byte (`CursorView::shape_chosen`); the empty 20x6 value was
/// re-checked with an independent script over the documented byte order,
/// which also reproduces the previous value without that byte.
#[test]
fn digest_golden_values() {
    let cases: [(&[u8], u64); 5] = [
        (b"", 0xbec6_2b1d_7211_5f7d),
        (b"hello\r\nworld", 0x4a90_2137_b5ec_e3f7),
        (
            b"\x1b[1;31;48;2;1;2;3mX\x1b[m\xe4\xb8\xade\xcc\x81\x1b]8;id=a;https://e.com/\x07L\x1b]2;title\x07",
            0x0582_33d0_2739_7a3e,
        ),
        (b"\x1b[?1049h\x1b[5;5Halt\x1b[?25l\x1b[5 q", 0x1502_46dc_abe9_52f4),
        (b"\x1b#6wide\r\n\x1b(0lqqk", 0x13ad_fc75_430f_1c66),
    ];
    let got: Vec<u64> = cases.iter().map(|(b, _)| term(20, 6, b).digest()).collect();
    let want: Vec<u64> = cases.iter().map(|(_, d)| *d).collect();
    assert_eq!(got, want, "digests: {:#018x?}", got);
}

#[test]
fn history_paging_honours_history_omitted() {
    let mut s = Vec::new();
    for i in 0..40 {
        s.extend_from_slice(format!("row {i}\r\n").as_bytes());
    }
    let t = term(10, 4, &s);
    let full = t.primary_grid().history_len();
    assert!(full > 30);
    for keep in [0usize, 3, full, full + 10] {
        let snap = t.save_state(&SaveOptions {
            history_rows: Some(keep),
        });
        let kept = keep.min(full);
        assert_eq!(snap.primary.history.len(), kept);
        assert_eq!(snap.primary.history_omitted, (full - kept) as u64);
        assert_eq!(
            snap.primary.oldest_row_id,
            t.primary_grid().oldest_row_id().0
        );
        let r = Terminal::restore_state(&snap, t.config().clone()).expect("restore");
        let g = r.primary_grid();
        assert_eq!(g.history_len(), kept);
        // Row ids line up with the daemon's, so history pages can be
        // requested by id.
        assert_eq!(g.active_row_id(0), t.primary_grid().active_row_id(0));
        assert_eq!(
            g.oldest_row_id().0,
            t.primary_grid().oldest_row_id().0 + (full - kept) as u64
        );
        if kept > 0 {
            let id = g.oldest_row_id();
            assert_eq!(
                g.row_by_id(id).map(|r| r.text()),
                t.primary_grid().row_by_id(id).map(|r| r.text())
            );
        }
        assert_eq!(r.digest(), t.digest());
        // Same future behaviour on the visible screen.
        let (mut a, mut b) = (t.clone(), r);
        a.advance(b"\x1b[2Amore\r\n");
        b.advance(b"\x1b[2Amore\r\n");
        assert_eq!(a.digest(), b.digest());
    }
}
