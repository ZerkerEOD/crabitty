//! `history_prepend` target: history pages into a mirror
//! (`docs/specs/remote-sessions.md` 6.6; `Terminal::save_history_page`,
//! `Terminal::prepend_history`).
//!
//! Input: the `terminal` target's 4-byte header, a stream for the "daemon"
//! engine, then operations. A mirror is restored from the daemon's snapshot
//! with part of its history; the operations give it honest pages, pages
//! with fuzzed changes (hostile daemon), or the same bytes and resizes as
//! the daemon.
//!
//! Checks: no panic; a refused page changes nothing; an accepted page adds
//! at most its rows and keeps the grid invariants and the local scrollback
//! caps; an honest page in the right epoch is never refused; and a mirror
//! that only ever received honest pages, bytes and resizes ends, once
//! paged completely, saving exactly what the daemon saves.

use crabitty_vt_core::grid::{
    Cell, CellFlags, Hyperlink, HyperlinkId, LineAttr, LinkSpan, Row, StyleId,
};
use crabitty_vt_core::snapshot::{SaveOptions, SavedHistoryPage, SavedState};
use crabitty_vt_core::{Color, Size, Style, Terminal};

use crate::check::{self, Origin};
use crate::reader::Reader;

/// Most operations per input.
const MAX_OPS: usize = 48;

fn save(t: &Terminal) -> SavedState {
    t.save_state(&SaveOptions::default())
}

/// A row of `cols` cells decoded from the input, mostly well-formed.
fn row(r: &mut Reader<'_>, cols: u16) -> Row {
    let n = match r.u8() % 8 {
        0 => usize::from(r.u8()),
        _ => usize::from(cols),
    };
    let flags = r.u8();
    let cells: Vec<Cell> = (0..n.min(4096))
        .map(|_| {
            Cell::new(
                Some(char::from(0x20 + r.u8() % 0x5F)),
                StyleId(u32::from(r.u8() % 4)),
                if flags & 1 != 0 {
                    CellFlags::HYPERLINK
                } else {
                    CellFlags::NONE
                },
            )
        })
        .collect();
    let spans = if flags & 1 != 0 {
        vec![LinkSpan {
            start: 0,
            end: u16::try_from(cells.len()).unwrap_or(u16::MAX),
            link: HyperlinkId::new(1 + u32::from(r.u8() % 4)).unwrap_or_else(|| unreachable!()),
        }]
    } else {
        Vec::new()
    };
    Row::from_parts(
        cells,
        flags & 2 != 0,
        LineAttr::Single,
        vec![],
        spans,
        vec![],
    )
    .unwrap_or_else(|_| Row::new(cols.max(1)))
}

/// One fuzzed change to an honest page.
fn mutate(r: &mut Reader<'_>, p: &mut SavedHistoryPage, cols: u16) {
    match r.u8() % 10 {
        0 => p.geometry_epoch = p.geometry_epoch.wrapping_add(u64::from(r.u8())),
        1 => {
            p.first_row = p
                .first_row
                .wrapping_add(u64::from(r.u8()))
                .wrapping_sub(128)
        }
        2 => {
            let n = usize::from(r.u8() % 8);
            p.rows.truncate(p.rows.len().saturating_sub(n));
        }
        3 => {
            if !p.rows.is_empty() {
                let i = usize::from(r.u8()) % p.rows.len();
                p.rows[i] = row(r, cols);
            }
        }
        4 => p.styles.truncate(usize::from(r.u8() % 3)),
        5 => p.styles.push(Style {
            fg: Color::Palette(r.u8()),
            ..Style::DEFAULT
        }),
        6 => p.hyperlinks.truncate(usize::from(r.u8() % 3)),
        7 => {
            let id = r.u8().is_multiple_of(2).then(|| "x".to_owned());
            let uri = ["https://h.test/", "javascript:x", "", "file:///a"][r.below(4) as usize];
            p.hyperlinks
                .push(crabitty_vt_core::grid::Hyperlink::new(id, uri.to_owned()));
        }
        8 => {
            // Replace the whole page: rows ending right where the honest
            // page ends, with fuzzed content.
            let n = usize::from(r.u8() % 6);
            let end = p.first_row.saturating_add(p.rows.len() as u64);
            p.rows = (0..n).map(|_| row(r, cols)).collect();
            p.first_row = end.saturating_sub(n as u64);
            p.styles = vec![Style::DEFAULT];
            for _ in 0..r.u8() % 4 {
                p.styles.push(Style {
                    fg: Color::Rgb(r.u8(), r.u8(), r.u8()),
                    ..Style::DEFAULT
                });
            }
        }
        _ => p.older_remaining = u64::from(r.u32()),
    }
}

/// Target body.
pub fn run(data: &[u8]) {
    let mut r = Reader::new(data);
    let header = [r.u8(), r.u8(), r.u8(), r.u8()];
    let mut config = crate::terminal::config(header);
    // Room for history to page; the mirror sometimes has a smaller cap.
    config.limits.scrollback_rows = [16, 64, 200, 1000][usize::from(header[3] & 3)];
    config.size = Size::new(1 + u16::from(header[0] % 40), 1 + u16::from(header[1] % 12));
    let stream_len = usize::from(r.u16() % 4096);
    let stream = r.take(stream_len).to_vec();
    let mut daemon = Terminal::new(config.clone());
    daemon.advance(&stream);
    let _ = check::drain(&mut daemon);

    let keep = usize::from(r.u8());
    let snap = daemon.save_state(&SaveOptions {
        history_rows: Some(keep),
    });
    let mut mirror_config = config.clone();
    let small_mirror = r.u8().is_multiple_of(4);
    if small_mirror {
        mirror_config.limits.scrollback_rows = 1 + u32::from(r.u8() % 8);
    }
    let mut mirror = Terminal::restore_state(&snap, mirror_config)
        .unwrap_or_else(|e| panic!("an honest snapshot was refused: {e}"));
    // Exact equality at the end needs an honest history the mirror can
    // hold whole.
    // Placements in history the snapshot left out are not paged (pages
    // carry text only), so their loss also rules equality out.
    let mut honest = !small_mirror && save(&mirror).images == save(&daemon).images;
    // Row ids match the daemon's, so an honest page always fits.
    let mut in_step = true;

    for _ in 0..MAX_OPS {
        if r.is_empty() {
            break;
        }
        let op = r.u8();
        let before = mirror.primary_grid().oldest_row_id().0;
        let max_rows = 1 + usize::from(r.u8() % 64);
        match op % 6 {
            // Honest page.
            0 | 1 => {
                let page = daemon.save_history_page(before, max_rows);
                let len_before = mirror.primary_grid().history_len();
                let saved = save(&mirror);
                let added = match mirror.prepend_history(&page) {
                    Ok(n) => n,
                    // Once a reflow of partial history made the mirror
                    // diverge (its row ids too; the daemon's digest would
                    // ask for a resync), even an honest page may not fit.
                    Err(_) if !in_step => {
                        assert_eq!(save(&mirror), saved, "a refused page changed state");
                        continue;
                    }
                    Err(e) => panic!("an honest page was refused: {e}"),
                };
                assert!(
                    added <= page.rows.len(),
                    "added more rows than the page has"
                );
                assert_eq!(
                    mirror.primary_grid().history_len(),
                    len_before + added,
                    "history length"
                );
                check::terminal(&mirror, Origin::Restored);
            }
            // Hostile page.
            2 | 3 => {
                let mut page = daemon.save_history_page(before, max_rows);
                let cols = mirror.size().cols;
                for _ in 0..1 + r.u8() % 3 {
                    mutate(&mut r, &mut page, cols);
                }
                let saved = save(&mirror);
                let len_before = mirror.primary_grid().history_len();
                match mirror.prepend_history(&page) {
                    Ok(added) => {
                        assert!(added <= page.rows.len());
                        assert_eq!(mirror.primary_grid().history_len(), len_before + added);
                        if added > 0 {
                            honest = false;
                        }
                    }
                    Err(_) => assert_eq!(save(&mirror), saved, "a refused page changed state"),
                }
                check::terminal(&mirror, Origin::Restored);
                let (rows, _) = mirror.primary_grid().history_limits();
                assert!(mirror.primary_grid().history_len() <= rows as usize);
            }
            // The same bytes into both.
            4 => {
                let n = usize::from(r.u8());
                let bytes = r.take(n).to_vec();
                daemon.advance(&bytes);
                mirror.advance(&bytes);
                let _ = check::drain(&mut daemon);
                let _ = check::drain(&mut mirror);
            }
            // The same resize on both (a reflow starts a new epoch; the
            // mirror's partial history may reflow differently, so equality
            // is no longer expected unless it held everything).
            _ => {
                let size = Size::new(1 + u16::from(r.u8() % 40), 1 + u16::from(r.u8() % 12));
                if mirror.primary_grid().oldest_row_id() != daemon.primary_grid().oldest_row_id() {
                    honest = false;
                }
                // A mirror whose history differs from the daemon's (part of
                // it, or rows from a hostile page) may reflow differently.
                if !honest {
                    in_step = false;
                }
                daemon.resize(size);
                mirror.resize(size);
                check::terminal(&mirror, Origin::Restored);
            }
        }
    }

    if honest {
        // Page everything that is left, then compare.
        for _ in 0..100_000 {
            let before = mirror.primary_grid().oldest_row_id().0;
            let page = daemon.save_history_page(before, 512);
            // An empty page is prepended too, as a client does with the
            // answer to its last request: it says nothing older is left.
            let added = mirror
                .prepend_history(&page)
                .unwrap_or_else(|e| panic!("an honest page was refused: {e}"));
            check::terminal(&mirror, Origin::Restored);
            if page.rows.is_empty() {
                break;
            }
            assert_eq!(
                added,
                page.rows.len(),
                "a mirror with the same caps took less"
            );
        }
        // Link identity is compared by value: a page cannot carry the
        // identity of an anonymous link across its boundary
        // (`prepend_history` documents the merge rule it applies).
        assert_eq!(
            by_value(&save(&mirror)),
            by_value(&save(&daemon)),
            "fully paged mirror differs"
        );
    }
}

/// `s` with every link reference replaced by the index of its value in a
/// sorted list of distinct link values, adjacent spans of one value
/// merged: two states that differ only in which equal-valued links are the
/// same link compare equal.
fn by_value(s: &SavedState) -> SavedState {
    let mut s = s.clone();
    let mut values: Vec<Hyperlink> = s.hyperlinks.clone();
    values.sort_by(|a, b| (a.id(), a.uri()).cmp(&(b.id(), b.uri())));
    values.dedup();
    let old = std::mem::replace(&mut s.hyperlinks, values.clone());
    let map = |id: u32| -> Option<u32> {
        let link = old.get(usize::try_from(id).ok()?.checked_sub(1)?)?;
        let i = values.iter().position(|v| v == link)?;
        u32::try_from(i + 1).ok()
    };
    let fix = |r: &Row| -> Row {
        let mut spans: Vec<LinkSpan> = Vec::new();
        for sp in r.hyperlink_spans() {
            let link = map(sp.link.get())
                .and_then(HyperlinkId::new)
                .unwrap_or(sp.link);
            match spans.last_mut() {
                Some(l) if l.link == link && l.end == sp.start => l.end = sp.end,
                _ => spans.push(LinkSpan { link, ..*sp }),
            }
        }
        Row::from_parts(
            r.cells().to_vec(),
            r.wrapped(),
            r.line_attr(),
            r.graphemes().map(|(c, t)| (c, t.to_owned())).collect(),
            spans,
            r.prompt_marks().to_vec(),
        )
        .unwrap_or_else(|_| r.clone())
    };
    for g in std::iter::once(&mut s.primary).chain(s.alternate.as_mut()) {
        for r in g.history.iter_mut().chain(g.active.iter_mut()) {
            *r = fix(r);
        }
    }
    for c in std::iter::once(&mut s.cursor).chain(s.saved_cursors.iter_mut().flatten()) {
        c.hyperlink = c.hyperlink.and_then(map);
    }
    s
}
