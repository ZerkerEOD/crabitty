//! Container unit tests: hostile containers, caps and the page codec. The
//! corpus round trips and golden snapshots are in `tests/snapshot.rs`.

use hermitty_vt_core::{Config, Terminal};

use super::*;

fn term(bytes: &[u8]) -> Terminal {
    let mut t = Terminal::new(Config {
        size: Size::new(20, 5),
        ..Config::default()
    });
    t.advance(bytes);
    t
}

fn snap(t: &Terminal) -> Vec<u8> {
    let s = t.save_state(&hermitty_vt_core::snapshot::SaveOptions::default());
    encode(&s, &t.engine_params(), &EncodeOptions::default())
        .unwrap()
        .bytes
}

#[test]
fn round_trip_restores() {
    let t = term(b"hello\r\n\x1b[1;31mred\x1b[0m\r\n1\r\n2\r\n3\r\n4\r\n5\r\n6");
    let s = t.save_state(&hermitty_vt_core::snapshot::SaveOptions::default());
    let d = decode(&snap(&t), &Limits::default()).unwrap();
    assert_eq!(d.state, s);
    assert_eq!(d.params, t.engine_params());
    assert_eq!(d.history_on_daemon, s.primary.history.len() as u64);
    let back = Terminal::restore_state(&d.state, Config::default()).unwrap();
    assert_eq!(
        back.save_state(&hermitty_vt_core::snapshot::SaveOptions::default()),
        s
    );
}

/// The scrollback limits travel as varints: large values and the engine's
/// "no limit" values round-trip unchanged, and a mirror adopts them as
/// they are (no wire change was needed for unlimited scrollback).
#[test]
fn scrollback_limits_round_trip_large_and_unlimited() {
    use hermitty_vt_core::config::{UNLIMITED_SCROLLBACK_BYTES, UNLIMITED_SCROLLBACK_ROWS};
    for (rows, bytes) in [
        (5_000_000, 64 << 30),
        (UNLIMITED_SCROLLBACK_ROWS, 1 << 20),
        (25, UNLIMITED_SCROLLBACK_BYTES),
        (UNLIMITED_SCROLLBACK_ROWS, UNLIMITED_SCROLLBACK_BYTES),
    ] {
        let mut c = Config {
            size: Size::new(20, 5),
            ..Config::default()
        };
        c.limits.scrollback_rows = rows;
        c.limits.scrollback_max_bytes = bytes;
        let mut t = Terminal::new(c);
        t.advance(&b"line\r\n".repeat(40));
        let d = decode(&snap(&t), &Limits::default()).unwrap();
        assert_eq!(d.params, t.engine_params());
        assert_eq!(
            (
                d.params.limits.scrollback_rows,
                d.params.limits.scrollback_max_bytes
            ),
            (rows, bytes)
        );
        let (mirror, adopted) = Config::default().with_engine_params(&d.params);
        assert!(adopted, "{rows} rows, {bytes} bytes");
        assert_eq!(mirror.limits.scrollback_rows, rows);
        assert_eq!(mirror.limits.scrollback_max_bytes, bytes);
    }
}

#[test]
fn history_selection_counts_omitted_rows() {
    let t = term(&b"line\r\n".repeat(30));
    let s = t.save_state(&hermitty_vt_core::snapshot::SaveOptions::default());
    let total = s.primary.history.len();
    assert!(total > 10);
    let e = encode(
        &s,
        &t.engine_params(),
        &EncodeOptions {
            history_rows: Some(10),
            seq: 77,
            input_ack: 3,
            ..EncodeOptions::default()
        },
    )
    .unwrap();
    let d = decode(&e.bytes, &Limits::default()).unwrap();
    assert_eq!(d.state.primary.history, s.primary.history[total - 10..]);
    assert_eq!(d.state.primary.history_omitted, (total - 10) as u64);
    assert_eq!(d.history_on_daemon, total as u64);
    assert_eq!((d.seq, d.input_ack), (77, 3));
}

#[test]
fn unknown_sections_skipped_or_refused_and_order_enforced() {
    let b = snap(&term(b"x"));
    let with = |id: u8, flags: u8| {
        // Append after the stream section (0x30), so ids above it keep the
        // order.
        let mut v = b.clone();
        v.extend_from_slice(&[id, flags, 1, 0]);
        v
    };
    assert!(decode(&with(0x50, 0), &Limits::default()).is_ok());
    assert_eq!(
        decode(&with(0x50, 1), &Limits::default()),
        Err(ProtoError::Snapshot("unknown critical section"))
    );
    assert_eq!(
        decode(&with(0x23, 0), &Limits::default()),
        Err(ProtoError::Snapshot("section order"))
    );
    let mut wrong = b.clone();
    wrong[0] = b'X';
    assert!(decode(&wrong, &Limits::default()).is_err());
    let mut wrong = b.clone();
    wrong[4] = 2;
    assert!(decode(&wrong, &Limits::default()).is_err());
    // Every truncation is refused without a panic.
    for n in 0..b.len() {
        assert!(decode(&b[..n], &Limits::default()).is_err(), "{n}");
    }
}

#[test]
fn snapshot_cap_and_cell_cap() {
    let b = snap(&term(b"x"));
    let l = Limits {
        snapshot_bytes: b.len() - 1,
        ..Limits::default()
    };
    assert!(matches!(
        decode(&b, &l),
        Err(ProtoError::TooLarge {
            what: "snapshot",
            ..
        })
    ));
    // 200 × 50 blank cells encode in a few hundred bytes; a 1000-byte
    // cap allows 500 cells.
    let t = Terminal::new(Config {
        size: Size::new(200, 50),
        ..Config::default()
    });
    let b = snap(&t);
    assert!(b.len() <= 1000, "{}", b.len());
    let l = Limits {
        snapshot_bytes: 1000,
        ..Limits::default()
    };
    assert_eq!(decode(&b, &l), Err(ProtoError::Snapshot("too many cells")));
    let l = Limits {
        snapshot_bytes: 20_000,
        ..Limits::default()
    };
    assert!(decode(&b, &l).is_ok());
}

#[test]
fn a_tiny_container_cannot_expand_to_a_huge_grid() {
    // A primary section claiming 4096 rows of 4096 identical cells each
    // (16 Mi cells in about 25 KiB), twice: over the cell cap.
    let t = term(b"");
    let s = t.save_state(&hermitty_vt_core::snapshot::SaveOptions::default());
    let mut out = container();
    let mut header = w_header(&SavedState {
        size: Size::new(4096, 4096),
        ..s.clone()
    });
    header.var(4096);
    section(&mut out, section::HEADER, &header);
    section(&mut out, section::EXECUTOR, &w_executor(&s));
    section(&mut out, section::HYPERLINKS, &{
        let mut w = W::default();
        w.usize(0);
        w
    });
    let mut g = W::default();
    w_styles(&mut g, &[Style::default()]);
    g.usize(4096);
    g.usize(4096);
    for _ in 0..8192 {
        g.u8(0);
        g.usize(4096);
        g.usize(4096 << 1);
        g.var(0);
        g.usize(0);
        g.usize(0);
        g.usize(0);
    }
    section(&mut out, section::PRIMARY, &g);
    let r = decode(&out.0, &Limits::default());
    assert_eq!(r, Err(ProtoError::Snapshot("too many cells")));
}

#[test]
fn broken_rows_are_refused() {
    let mut w = W::default();
    // flags, 2 cells: a wide cell without its spacer.
    w.u8(0);
    w.usize(2);
    w.usize(2);
    w.var(u64::from(u32::from('漢')) | (1 << 21));
    w.usize(2);
    w.var(u64::from(u32::from('a')));
    w.usize(0);
    w.usize(0);
    w.usize(0);
    let mut b = Budget(100);
    assert_eq!(
        r_row(&mut Rd::new(&w.0), &mut b),
        Err(ProtoError::Snapshot("row"))
    );
    // A run past the row's width.
    let mut w = W::default();
    w.u8(0);
    w.usize(2);
    w.usize(3 << 1);
    assert!(r_row(&mut Rd::new(&w.0), &mut Budget(100)).is_err());
    // A surrogate code point.
    let mut w = W::default();
    w.u8(0);
    w.usize(1);
    w.usize(2);
    w.var(0xD800);
    assert!(r_row(&mut Rd::new(&w.0), &mut Budget(100)).is_err());
}

#[test]
fn pages_round_trip_and_obey_their_caps() {
    let t = term(b"\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\ \xe6\xbc\xa2\r\n");
    let s = t.save_state(&hermitty_vt_core::snapshot::SaveOptions::default());
    let page = SavedHistoryPage {
        geometry_epoch: 4,
        first_row: 100,
        older_remaining: 7,
        styles: s.primary.styles.clone(),
        hyperlinks: s.hyperlinks.clone(),
        rows: s.primary.active.clone(),
    };
    let b = encode_page(&page).unwrap();
    assert_eq!(decode_page(&b, &Limits::default()).unwrap(), page);
    let l = Limits {
        history_rows: page.rows.len() - 1,
        ..Limits::default()
    };
    assert!(matches!(
        decode_page(&b, &l),
        Err(ProtoError::TooLarge {
            what: "history rows",
            ..
        })
    ));
    let l = Limits {
        history_bytes: b.len() - 1,
        ..Limits::default()
    };
    assert!(matches!(
        decode_page(&b, &l),
        Err(ProtoError::TooLarge {
            what: "history page",
            ..
        })
    ));
    for n in 0..b.len() {
        assert!(decode_page(&b[..n], &Limits::default()).is_err());
    }
}
