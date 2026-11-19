//! History paging into a mirror (`docs/specs/remote-sessions.md` 6.6,
//! 26.2): `save_history_page` and `prepend_history`.
//!
//! The round-trip property: a mirror restored from a snapshot with part of
//! the history, then given every older page (pages of random sizes), saves
//! exactly what the engine it mirrors saves, and stays equal under further
//! bytes and resizes.

use crabitty_vt_core::grid::{Cell, CellFlags, LineAttr, LinkSpan, Row, RowError, StyleId};
use crabitty_vt_core::snapshot::{RestoreError, SaveOptions, SavedHistoryPage, SavedState};
use crabitty_vt_core::{Color, Config, Size, Style, Terminal};

/// xorshift64*: deterministic randomness for the property.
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
        self.next() % n.max(1)
    }
}

fn save(t: &Terminal) -> SavedState {
    t.save_state(&SaveOptions::default())
}

fn config(cols: u16, rows: u16, scrollback: u32) -> Config {
    let mut c = Config {
        size: Size::new(cols, rows),
        ..Config::default()
    };
    c.limits.scrollback_rows = scrollback;
    c
}

/// Lines with colours, wide characters, clusters, links and prompt marks.
fn stream(rng: &mut Rng, lines: usize) -> Vec<u8> {
    let mut s = String::new();
    for i in 0..lines {
        match rng.below(8) {
            0 => s += &format!("\x1b[3{}m", rng.below(8)),
            1 => s += "\x1b[1;4m",
            2 => s += "\x1b[0m",
            3 => {
                s += &format!(
                    "\x1b]8;id={};https://example.test/{}\x1b\\",
                    rng.below(4),
                    rng.below(6)
                )
            }
            4 => s += "\x1b]8;;\x1b\\",
            5 => s += "\x1b]133;A\x07",
            _ => {}
        }
        let words = 1 + rng.below(6);
        for _ in 0..words {
            match rng.below(5) {
                0 => s += "\u{4e00}\u{4e8c}",
                1 => s += "e\u{301}",
                _ => s += &"abcdefghij"[..1 + rng.below(9) as usize],
            }
            s.push(' ');
        }
        s += &format!("{i}\r\n");
    }
    s.into_bytes()
}

/// Pages `mirror` from `daemon` until the daemon has nothing older; pages
/// have random sizes. Returns the number of pages.
fn page_all(rng: &mut Rng, daemon: &Terminal, mirror: &mut Terminal) -> usize {
    let mut pages = 0;
    loop {
        let before = mirror.primary_grid().oldest_row_id().0;
        let page = daemon.save_history_page(before, 1 + rng.below(40) as usize);
        let added = mirror
            .prepend_history(&page)
            .unwrap_or_else(|e| panic!("page {pages}: {e:?}"));
        assert_eq!(added, page.rows.len());
        assert_eq!(
            page.older_remaining,
            page.first_row - daemon.primary_grid().oldest_row_id().0
        );
        pages += 1;
        if page.rows.is_empty() {
            assert_eq!(page.older_remaining, 0);
            return pages;
        }
        assert!(pages < 10_000);
    }
}

#[test]
fn page_save_and_prepend_round_trip_property() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for case in 0..40 {
        let cols = 8 + rng.below(40) as u16;
        let rows = 2 + rng.below(10) as u16;
        // Some cases fill the scrollback, so eviction has moved row ids.
        let cap = [50, 200, 1000][case % 3];
        let cfg = config(cols, rows, cap);
        let mut daemon = Terminal::new(cfg.clone());
        let n = 20 + rng.below(300) as usize;
        daemon.advance(&stream(&mut rng, n));
        if rng.below(3) == 0 {
            daemon.resize(Size::new(cols + 3, rows + 1));
            let n = rng.below(40) as usize;
            daemon.advance(&stream(&mut rng, n));
        }
        let keep = rng.below(daemon.primary_grid().history_len() as u64 + 2) as usize;
        let snap = daemon.save_state(&SaveOptions {
            history_rows: Some(keep),
        });
        let mut mirror = Terminal::restore_state(&snap, cfg.clone()).unwrap();
        page_all(&mut rng, &daemon, &mut mirror);
        assert_eq!(save(&mirror), save(&daemon), "case {case}: paged mirror");

        // It stays equal: same bytes, same resizes.
        let more = stream(&mut rng, 30);
        for t in [&mut daemon, &mut mirror] {
            t.advance(&more);
            t.resize(Size::new(cols.saturating_sub(3).max(2), rows + 2));
        }
        assert_eq!(save(&mirror), save(&daemon), "case {case}: after more");
        assert_eq!(mirror.digest(), daemon.digest());
    }
}

#[test]
fn pages_are_newest_rows_before_the_given_row() {
    let mut t = Terminal::new(config(10, 2, 100));
    for i in 0..10 {
        t.advance(format!("r{i}\r\n").as_bytes());
    }
    let g = t.primary_grid();
    let oldest = g.oldest_row_id().0;
    assert_eq!(g.history_len(), 9);
    let p = t.save_history_page(oldest + 5, 3);
    assert_eq!(p.first_row, oldest + 2);
    assert_eq!(p.older_remaining, 2);
    assert_eq!(p.rows.len(), 3);
    assert_eq!(p.geometry_epoch, g.geometry_epoch());
    // A row id past the scrollback means "the newest rows".
    let p = t.save_history_page(u64::MAX, 2);
    assert_eq!(p.first_row, oldest + 7);
    // Nothing older: empty, at the oldest row.
    let p = t.save_history_page(oldest, 5);
    assert!(p.rows.is_empty());
    assert_eq!((p.first_row, p.older_remaining), (oldest, 0));
    let p = t.save_history_page(0, 0);
    assert!(p.rows.is_empty());
    // The alternate screen does not change what is paged.
    t.advance(b"\x1b[?1049h");
    assert_eq!(t.save_history_page(u64::MAX, 100).rows.len(), 9);
}

#[test]
fn a_link_across_the_page_boundary_stays_one_link() {
    let mut daemon = Terminal::new(config(10, 2, 100));
    // An anonymous link wrapped over three rows, then rows that push it
    // into the scrollback.
    daemon.advance(b"\x1b]8;;https://a.test/long\x1b\\abcdefghijklmnopqrstuvwxy\x1b]8;;\x1b\\\r\n");
    daemon.advance(b"1\r\n2\r\n3\r\n");
    assert_eq!(save(&daemon).hyperlinks.len(), 1);
    // The snapshot cuts the link: its last row is held, the rest paged.
    let h = daemon.primary_grid().history_len();
    let snap = daemon.save_state(&SaveOptions {
        history_rows: Some(h - 2),
    });
    let mut mirror = Terminal::restore_state(&snap, config(10, 2, 100)).unwrap();
    let page = next_page(&daemon, &mirror);
    assert_eq!(mirror.prepend_history(&page), Ok(2));
    assert_eq!(save(&mirror), save(&daemon));
    // Still equal after a reflow that joins the rows again.
    for t in [&mut daemon, &mut mirror] {
        t.resize(Size::new(30, 3));
    }
    assert_eq!(save(&mirror), save(&daemon));
}

/// A daemon with history and a mirror holding only its newest 2 rows.
fn pair() -> (Terminal, Terminal) {
    let mut daemon = Terminal::new(config(10, 2, 100));
    daemon.advance(b"\x1b[31m");
    for i in 0..10 {
        daemon
            .advance(format!("\x1b]8;;https://a.test/{i}\x1b\\r{i}\x1b]8;;\x1b\\\r\n").as_bytes());
    }
    let snap = daemon.save_state(&SaveOptions {
        history_rows: Some(2),
    });
    let mirror = Terminal::restore_state(&snap, config(10, 2, 100)).unwrap();
    (daemon, mirror)
}

fn next_page(daemon: &Terminal, mirror: &Terminal) -> SavedHistoryPage {
    daemon.save_history_page(mirror.primary_grid().oldest_row_id().0, 3)
}

#[test]
fn hostile_or_stale_pages_are_refused_and_change_nothing() {
    let (daemon, mut mirror) = pair();
    let good = next_page(&daemon, &mirror);
    assert_eq!(good.rows.len(), 3);
    assert!(!good.hyperlinks.is_empty());
    let before = save(&mirror);
    let refused = |m: &mut Terminal, f: &dyn Fn(&mut SavedHistoryPage)| {
        let mut p = good.clone();
        f(&mut p);
        m.prepend_history(&p).err()
    };
    let geo = Some(RestoreError::Geometry);
    assert_eq!(refused(&mut mirror, &|p| p.geometry_epoch += 1), geo);
    assert_eq!(refused(&mut mirror, &|p| p.first_row -= 1), geo);
    assert_eq!(refused(&mut mirror, &|p| p.first_row = u64::MAX), geo);
    assert_eq!(
        refused(&mut mirror, &|p| {
            p.rows.pop();
        }),
        geo
    );
    assert_eq!(
        refused(&mut mirror, &|p| p.styles[0] = Style {
            fg: Color::Palette(2),
            ..Style::DEFAULT
        }),
        Some(RestoreError::Index)
    );
    assert_eq!(
        refused(&mut mirror, &|p| {
            let s = p.styles[1];
            p.styles.push(s);
        }),
        Some(RestoreError::Index)
    );
    assert_eq!(
        refused(&mut mirror, &|p| p.styles = vec![Style::DEFAULT; 1000]),
        Some(RestoreError::Limits)
    );
    assert_eq!(
        refused(&mut mirror, &|p| p.styles.truncate(1)),
        Some(RestoreError::Index)
    );
    assert_eq!(
        refused(&mut mirror, &|p| p.hyperlinks.clear()),
        Some(RestoreError::Index)
    );
    assert_eq!(
        refused(&mut mirror, &|p| p.rows[0] = Row::new(9)),
        Some(RestoreError::Row(RowError::BadWidth))
    );
    // A wrap spacer holding text.
    let ws = Cell::new(Some('x'), StyleId(0), CellFlags::WRAP_SPACER);
    let mut cells = vec![Cell::EMPTY; 10];
    cells[9] = ws;
    let broken = Row::from_parts(cells, false, LineAttr::Single, vec![], vec![], vec![]).unwrap();
    assert_eq!(
        refused(&mut mirror, &|p| p.rows[1] = broken.clone()),
        Some(RestoreError::Row(RowError::BrokenWide))
    );
    // A link span naming link 0 or one past the table.
    let linked = |n: u32| {
        let cells = vec![Cell::new(Some('a'), StyleId(0), CellFlags::HYPERLINK); 10];
        let span = LinkSpan {
            start: 0,
            end: 10,
            link: crabitty_vt_core::grid::HyperlinkId::new(n).unwrap(),
        };
        Row::from_parts(cells, false, LineAttr::Single, vec![], vec![span], vec![]).unwrap()
    };
    let n = u32::try_from(good.hyperlinks.len()).unwrap();
    assert_eq!(
        refused(&mut mirror, &|p| p.rows[2] = linked(n + 1)),
        Some(RestoreError::Index)
    );
    assert!(refused(&mut mirror, &|p| p.rows[2] = linked(n)).is_none());
    // The accepted one above changed the mirror; the refused ones did not.
    let (daemon, mut mirror) = pair();
    for f in [
        &(|p: &mut SavedHistoryPage| p.geometry_epoch += 1) as &dyn Fn(&mut SavedHistoryPage),
        &|p| p.styles.truncate(1),
        &|p| p.rows[0] = Row::new(9),
    ] {
        let mut p = next_page(&daemon, &mirror);
        f(&mut p);
        assert!(mirror.prepend_history(&p).is_err());
        assert_eq!(save(&mirror), before);
    }
}

#[test]
fn a_reflow_makes_older_pages_stale() {
    let (mut daemon, mut mirror) = pair();
    let old = next_page(&daemon, &mirror);
    // Both resize at the same byte offset (a `Resized` record).
    daemon.resize(Size::new(12, 2));
    mirror.resize(Size::new(12, 2));
    assert_eq!(mirror.prepend_history(&old), Err(RestoreError::Geometry));
    // A page of the new epoch is accepted.
    let fresh = next_page(&daemon, &mirror);
    assert_eq!(fresh.geometry_epoch, daemon.primary_grid().geometry_epoch());
    assert_eq!(mirror.prepend_history(&fresh), Ok(fresh.rows.len()));
}

#[test]
fn local_caps_and_link_rules_clamp_a_page() {
    let (daemon, _) = pair();
    let snap = daemon.save_state(&SaveOptions {
        history_rows: Some(2),
    });
    // A mirror whose own scrollback cap is 4 rows takes the 2 newest of a
    // 3-row page, then nothing.
    let mut small = Terminal::restore_state(&snap, config(10, 2, 4)).unwrap();
    let p = next_page(&daemon, &small);
    assert_eq!(small.prepend_history(&p), Ok(2));
    assert_eq!(small.primary_grid().history_len(), 4);
    assert_eq!(
        small.primary_grid().oldest_row_id().0,
        p.first_row + 1,
        "the oldest row of the page was left out"
    );
    let p = next_page(&daemon, &small);
    assert_eq!(small.prepend_history(&p), Ok(0));

    // A mirror that refuses the scheme drops the links, keeps the text.
    let mut cfg = config(10, 2, 100);
    cfg.hyperlink_schemes = vec!["file".into()];
    let mut strict = Terminal::restore_state(&snap, cfg).unwrap();
    let p = next_page(&daemon, &strict);
    assert_eq!(strict.prepend_history(&p), Ok(3));
    let row = strict.primary_grid().history_row(0).unwrap();
    assert!(row.row().hyperlink_spans().is_empty());
    assert!(row.text().starts_with('r'));
}

/// An image placed on a row a snapshot left out (partial history) is kept
/// by the mirror and is in place once the row is paged in: the paged
/// mirror equals the engine it mirrors (spec 23.2; found by the
/// integration's resume exit test, where placements far up the history
/// were dropped by every snapshot restore).
#[test]
fn placements_on_rows_not_paged_in_yet_survive() {
    let mut rng = Rng(0x1234_5678_9abc_def1);
    let cfg = config(40, 8, 2000);
    let mut daemon = Terminal::new(cfg.clone());
    daemon.advance(&stream(&mut rng, 20));
    // A 1×1 RGBA image, transmitted and placed (no reply: q=2).
    daemon.advance(b"\x1b_Ga=T,f=32,s=1,v=1,i=5,q=2;AAAAAA==\x1b\\\r\n");
    daemon.advance(&stream(&mut rng, 300));
    let snap = daemon.save_state(&SaveOptions {
        history_rows: Some(50),
    });
    let mut mirror = Terminal::restore_state(&snap, cfg.clone()).unwrap();
    assert_eq!(
        mirror.save_state(&SaveOptions::default()).images.placements[0].len(),
        1,
        "the placement above the included rows is kept"
    );
    // More output scrolls on both sides before the mirror pages.
    let more = stream(&mut rng, 30);
    daemon.advance(&more);
    mirror.advance(&more);
    page_all(&mut rng, &daemon, &mut mirror);
    assert_eq!(save(&mirror), save(&daemon), "paged mirror");
    assert_eq!(mirror.digest(), daemon.digest());
    // A scrollback cap that drops the row drops the placement on both.
    let small = config(40, 8, 60);
    let mut daemon = Terminal::new(small.clone());
    daemon.advance(b"\x1b_Ga=T,f=32,s=1,v=1,i=6,q=2;AAAAAA==\x1b\\\r\n");
    daemon.advance(&stream(&mut rng, 40));
    let snap = daemon.save_state(&SaveOptions {
        history_rows: Some(5),
    });
    let mut mirror = Terminal::restore_state(&snap, small).unwrap();
    let more = stream(&mut rng, 80);
    daemon.advance(&more);
    mirror.advance(&more);
    assert!(daemon.save_state(&SaveOptions::default()).images.placements[0].is_empty());
    assert!(mirror.save_state(&SaveOptions::default()).images.placements[0].is_empty());
}

/// A scrollback held to its byte cap: unlimited rows, `bytes` bytes.
fn byte_capped(cols: u16, rows: u16, bytes: u64) -> Config {
    let mut c = config(
        cols,
        rows,
        crabitty_vt_core::config::UNLIMITED_SCROLLBACK_ROWS,
    );
    c.limits.scrollback_max_bytes = bytes;
    c
}

#[test]
fn a_paged_mirror_evicts_by_the_byte_cap_like_its_engine() {
    // Rows the engine built itself may keep spare buffer capacity that rows
    // from a page (exact) do not have. The byte cap charges what a row
    // holds, so both sides evict the same rows: a mirror that held more (or
    // fewer) rows would also drop a placement at another time, and the
    // digest that covers placements would make the client resync.
    let mut rng = Rng(0x0bad_cafe_f00d_d00d);
    for cols in [1, 3, 80] {
        let cfg = byte_capped(cols, 4, 24 << 10);
        let mut daemon = Terminal::new(cfg.clone());
        daemon.advance(b"\x1b_Ga=T,f=32,s=1,v=1,i=5,q=2;AAAAAA==\x1b\\\r\n");
        daemon.advance(&b"s\r\n".repeat(150));
        let snap = daemon.save_state(&SaveOptions {
            history_rows: Some(10),
        });
        let mut mirror = Terminal::restore_state(&snap, cfg).unwrap();
        page_all(&mut rng, &daemon, &mut mirror);
        assert_eq!(save(&mirror), save(&daemon), "{cols} cols: paged");
        // Output scrolls on both until the oldest rows go.
        for _ in 0..8 {
            let more = stream(&mut rng, 60);
            daemon.advance(&more);
            mirror.advance(&more);
            assert_eq!(
                mirror.primary_grid().oldest_row_id(),
                daemon.primary_grid().oldest_row_id(),
                "{cols} cols: same rows evicted"
            );
            assert_eq!(save(&mirror), save(&daemon), "{cols} cols: after more");
            assert_eq!(mirror.digest(), daemon.digest(), "{cols} cols: digest");
        }
        assert!(
            daemon.primary_grid().oldest_row_id().0 > 0,
            "nothing evicted"
        );
    }
}

#[test]
fn rows_not_held_follow_clears_and_evictions() {
    let mut rng = Rng(0x5eed_0f0d_dc0f_fee1);
    // ED 3 clears the rows a mirror never held, on both sides.
    let cfg = config(20, 4, 500);
    let mut daemon = Terminal::new(cfg.clone());
    daemon.advance(&stream(&mut rng, 100));
    let snap = daemon.save_state(&SaveOptions {
        history_rows: Some(5),
    });
    let mut mirror = Terminal::restore_state(&snap, cfg).unwrap();
    assert!(mirror.primary_grid().unheld_history_rows() > 0);
    for t in [&mut daemon, &mut mirror] {
        t.advance(b"\x1b[3J");
    }
    assert_eq!(mirror.primary_grid().unheld_history_rows(), 0);
    assert_eq!(save(&mirror), save(&daemon), "after ED 3");

    // The engine evicts by its byte cap rows the mirror never held: the
    // mirror cannot know their size and over-counts them until a page
    // (here an empty one: nothing older is left) says what is left.
    let cfg = byte_capped(20, 4, 24 << 10);
    let mut daemon = Terminal::new(cfg.clone());
    daemon.advance(&b"s\r\n".repeat(100));
    let snap = daemon.save_state(&SaveOptions {
        history_rows: Some(5),
    });
    let mut mirror = Terminal::restore_state(&snap, cfg).unwrap();
    assert_eq!(
        mirror.primary_grid().unheld_history_rows(),
        daemon.primary_grid().history_len() as u64 - 5
    );
    loop {
        let more = stream(&mut rng, 20);
        daemon.advance(&more);
        mirror.advance(&more);
        let lost = daemon.primary_grid().oldest_row_id().0;
        if lost > 0 && lost < mirror.primary_grid().oldest_row_id().0 {
            break;
        }
    }
    page_all(&mut rng, &daemon, &mut mirror);
    assert_eq!(mirror.primary_grid().unheld_history_rows(), 0);
    assert_eq!(save(&mirror), save(&daemon), "paged after byte evictions");

    // Once the mirror evicts a row it holds, the engine (holding that row
    // and every older one, charged alike) has evicted every older row.
    let cfg = byte_capped(20, 4, 24 << 10);
    let mut daemon = Terminal::new(cfg.clone());
    daemon.advance(&b"s\r\n".repeat(100));
    let snap = daemon.save_state(&SaveOptions {
        history_rows: Some(5),
    });
    let mut mirror = Terminal::restore_state(&snap, cfg).unwrap();
    let held_oldest = mirror.primary_grid().oldest_row_id();
    while mirror.primary_grid().oldest_row_id() == held_oldest {
        let more = stream(&mut rng, 20);
        daemon.advance(&more);
        mirror.advance(&more);
    }
    assert_eq!(mirror.primary_grid().unheld_history_rows(), 0);
    assert_eq!(save(&mirror), save(&daemon), "mirror evicted a held row");
}
