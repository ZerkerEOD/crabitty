//! Invariants checked through the public read API only.
//!
//! Every assertion cites the rule in `docs/specs/vt-core.md` it enforces. A
//! failure is a bug in vt-core or a spec ambiguity to resolve, never a reason
//! to weaken the check silently.

use hermitty_vt_core::config::{EngineRole, MAX_COLS, MAX_ROWS};
use hermitty_vt_core::event::Event;
use hermitty_vt_core::grid::{CellFlags, Grid, HyperlinkId, RowRef};
use hermitty_vt_core::{Screen, Terminal};

/// How the terminal reached its state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// Only bytes and resizes went in: every content policy of spec section 4
    /// and section 7 must hold (titles, links, cluster caps, no controls in
    /// cells).
    Stream,
    /// The state came from `restore_state` of fuzzed data, possibly followed
    /// by bytes. Restore validates structure (spec section 7, last list), not
    /// content policies, so only structural invariants are checked.
    Restored,
}

/// Structural and policy invariants of a terminal.
pub fn terminal(t: &Terminal, origin: Origin) {
    let size = t.size();
    // Spec 6: sizes are clamped to 1..=4096.
    assert!(
        (1..=MAX_COLS).contains(&size.cols) && (1..=MAX_ROWS).contains(&size.rows),
        "size {size:?} outside the hard limits"
    );
    assert_eq!(t.config().size, size, "config size disagrees with size()");
    assert_eq!(t.grid().size(), size, "active grid size");
    match t.alternate_grid() {
        Some(alt) => grid(t, alt, Screen::Alternate, origin),
        // Spec 5: the alternate grid is allocated on first use.
        None => assert_eq!(
            t.active_screen(),
            Screen::Primary,
            "alternate active but absent"
        ),
    }
    assert_eq!(
        t.grid().kind(),
        t.active_screen(),
        "grid() is not the active screen"
    );
    grid(t, t.primary_grid(), Screen::Primary, origin);

    let c = t.cursor();
    assert!(
        c.col < size.cols && c.row < size.rows,
        "cursor {c:?} outside {size:?}"
    );
    // Only DECSCUSR 1-6 leave a non-block shape, and they mark it chosen.
    assert!(
        c.shape_chosen || c.shape == hermitty_vt_core::term::CursorShape::Block,
        "cursor shape {:?} not chosen by the program",
        c.shape
    );
    for r in t.damage().rows() {
        assert!(r < size.rows, "damage row {r} outside {size:?}");
    }

    if origin == Origin::Stream {
        let limits = &t.config().limits;
        // Spec 4 "Titles": capped, truncated at a character boundary,
        // control characters removed.
        policy_text(t.title(), limits.title_max_bytes, "title");
        policy_text(t.icon_title(), limits.title_max_bytes, "icon title");
        // Spec 4 "OSC 7": path capped at cwd_max_bytes.
        if let Some(wd) = t.working_directory() {
            assert!(
                wd.path.len() <= limits.cwd_max_bytes,
                "OSC 7 path of {} bytes",
                wd.path.len()
            );
        }
    }

    // Exercise the remaining read API for panics.
    let _ = (
        t.stats(),
        t.input_modes(),
        t.synchronized_output(),
        t.at_ground(),
    );
    let _ = (t.foreground_color(), t.background_color(), t.cursor_color());
    let _ = (t.palette_color(0), t.palette_color(255), t.parser_tail());
}

fn policy_text(s: &str, cap: usize, what: &str) {
    assert!(s.len() <= cap, "{what} of {} bytes exceeds {cap}", s.len());
    assert!(
        !s.chars().any(char::is_control),
        "{what} contains a control character: {s:?}"
    );
}

/// Invariants of one grid.
pub fn grid(t: &Terminal, g: &Grid, kind: Screen, origin: Origin) {
    let size = t.size();
    assert_eq!(g.kind(), kind, "grid kind");
    assert_eq!(g.size(), size, "{kind:?} grid size");
    let styles = g.styles().len();
    assert!(styles >= 1, "style table lost the default entry");
    for r in 0..size.rows {
        let row = g
            .active_row(r)
            .unwrap_or_else(|| panic!("{kind:?} active row {r} missing"));
        row_check(t, row, size.cols, styles, origin);
        assert!(
            g.row_by_id(g.active_row_id(r)).is_some(),
            "row id of active row {r} does not resolve"
        );
    }
    assert!(g.active_row(size.rows).is_none(), "active row past the end");

    let h = g.history_len();
    match kind {
        // Spec 5: the alternate grid has no scrollback.
        Screen::Alternate => assert_eq!(h, 0, "alternate grid has scrollback"),
        // Spec 5 "Caps".
        Screen::Primary => {
            assert!(
                h as u64 <= u64::from(t.config().limits.scrollback_rows),
                "{h} history rows exceed the cap"
            );
            // Whichever limit is reached first evicts: the byte cap holds
            // too, also when the row limit is unlimited.
            let (_, max_bytes) = g.history_limits();
            assert!(
                g.history_bytes() <= max_bytes,
                "{} history bytes exceed the cap {max_bytes}",
                g.history_bytes()
            );
        }
    }
    // Rows a mirror does not hold (`Grid::omitted`'s invariant): their ids
    // are below the oldest held one, and with the held ones they fit the
    // row cap; the alternate grid has none.
    let unheld = g.unheld_history_rows();
    match kind {
        Screen::Alternate => assert_eq!(unheld, 0, "alternate grid has unheld rows"),
        Screen::Primary => {
            assert!(
                unheld <= g.oldest_row_id().0,
                "{unheld} unheld rows but the oldest held row is {}",
                g.oldest_row_id().0
            );
            assert!(
                h as u64 + unheld <= u64::from(g.history_limits().0),
                "{h} held and {unheld} unheld rows exceed the row cap"
            );
        }
    }
    let span = g.active_row_id(0).0.checked_sub(g.oldest_row_id().0);
    assert_eq!(span, Some(h as u64), "row ids do not match history length");
    for i in 0..h {
        let row = g
            .history_row(i)
            .unwrap_or_else(|| panic!("history row {i} of {h} missing"));
        row_check(t, row, size.cols, styles, origin);
    }
    assert!(g.history_row(h).is_none(), "history row past the end");
    let _ = (g.memory_bytes(), g.geometry_epoch(), g.damage().is_full());
}

/// Invariants of one row (spec 5, "Wide characters", "Clusters", "Hyperlinks",
/// "Rows").
pub fn row_check(t: &Terminal, row: RowRef<'_>, cols: u16, styles: usize, origin: Origin) {
    assert_eq!(row.cols(), cols, "row width");
    let r = row.row();
    let cells = r.cells();
    assert_eq!(cells.len(), usize::from(cols), "row cell count");
    let mut last_link: Option<HyperlinkId> = None;
    // Fast path: most rows have no side table, so skip per-cell lookups.
    let has_graphemes = r.graphemes().next().is_some();
    let has_links = !r.hyperlink_spans().is_empty();
    for (i, cell) in cells.iter().enumerate() {
        let col = u16::try_from(i).unwrap_or(u16::MAX);
        let f = cell.flags();
        if f.contains(CellFlags::WIDE) {
            assert!(
                !f.contains(CellFlags::SPACER),
                "cell {i} is wide and spacer"
            );
            assert!(
                cells
                    .get(i + 1)
                    .is_some_and(|n| n.flags().contains(CellFlags::SPACER)),
                "wide cell at {i} without its spacer"
            );
        }
        if f.contains(CellFlags::SPACER) {
            assert!(
                i > 0 && cells[i - 1].flags().contains(CellFlags::WIDE),
                "spacer at {i} without a wide cell before it"
            );
            assert!(cell.ch().is_none(), "spacer at {i} holds a code point");
        }
        if has_graphemes {
            assert_eq!(
                f.contains(CellFlags::GRAPHEME),
                r.grapheme_tail(col).is_some(),
                "GRAPHEME flag and side table disagree at {i}"
            );
        } else {
            assert!(
                !f.contains(CellFlags::GRAPHEME),
                "GRAPHEME at {i} with no table"
            );
        }
        if f.contains(CellFlags::GRAPHEME) {
            assert!(cell.ch().is_some(), "grapheme cell {i} has no base");
        }
        // A spacer's link membership is not specified; every other cell's
        // flag must agree with the span table.
        if !has_links {
            assert!(
                f.contains(CellFlags::SPACER) || !f.contains(CellFlags::HYPERLINK),
                "HYPERLINK at {i} with no span table"
            );
        } else if !f.contains(CellFlags::SPACER) {
            assert_eq!(
                f.contains(CellFlags::HYPERLINK),
                r.hyperlink(col).is_some(),
                "HYPERLINK flag and span table disagree at {i}"
            );
        }
        if has_links
            && let Some(id) = r.hyperlink(col)
            && last_link != Some(id)
        {
            hyperlink(t, id, origin);
            last_link = Some(id);
        }
        assert!(
            usize::try_from(cell.style_id().0).is_ok_and(|s| s < styles),
            "style id {:?} at {i} outside the table of {styles}",
            cell.style_id()
        );
        if origin == Origin::Stream
            && let Some(c) = cell.ch()
        {
            // Spec 3: the parser never prints a control.
            assert!(!c.is_control(), "control {c:?} stored in cell {i}");
        }
    }

    let max_tail = t.config().limits.grapheme_max_codepoints;
    let mut prev: Option<u16> = None;
    for (col, tail) in r.graphemes() {
        assert!(col < cols, "grapheme entry at column {col} of {cols}");
        assert!(prev.is_none_or(|p| p < col), "grapheme entries unsorted");
        assert!(!tail.is_empty(), "empty grapheme tail at {col}");
        if origin == Origin::Stream {
            // Spec 4: joins past grapheme_max_codepoints are dropped.
            assert!(
                tail.chars().count() < max_tail,
                "cluster at {col} longer than {max_tail} code points"
            );
        }
        prev = Some(col);
    }

    let mut end = 0u16;
    for s in r.hyperlink_spans() {
        assert!(
            s.start < s.end && s.end <= cols,
            "link span {s:?} in a row of {cols}"
        );
        assert!(s.start >= end, "link spans unsorted or overlapping");
        end = s.end;
    }
    for m in r.prompt_marks() {
        assert!(m.col < cols, "prompt mark {m:?} in a row of {cols}");
    }
}

/// A referenced hyperlink exists and, for stream-built state, satisfies the
/// OSC 8 rules of spec section 4.
pub fn hyperlink(t: &Terminal, id: HyperlinkId, origin: Origin) {
    let link = t
        .hyperlink_by_id(id)
        .unwrap_or_else(|| panic!("cell refers to unknown hyperlink {id:?}"));
    if origin == Origin::Restored {
        return;
    }
    let limits = &t.config().limits;
    let uri = link.uri();
    assert!(uri.len() <= limits.hyperlink_uri_max_bytes, "URI too long");
    assert!(
        uri.bytes().all(|b| (0x21..=0x7E).contains(&b)),
        "URI has bytes outside 0x21..=0x7E: {uri:?}"
    );
    let scheme = uri.split(':').next().unwrap_or_default();
    assert!(
        uri.contains(':')
            && t.config()
                .hyperlink_schemes
                .iter()
                .any(|s| s.eq_ignore_ascii_case(scheme)),
        "URI scheme not allowed: {uri:?}"
    );
    if let Some(i) = link.id() {
        assert!(i.len() <= limits.hyperlink_id_max_bytes, "link id too long");
    }
}

/// Takes replies and events, checking their caps (spec section 7), and
/// returns the events.
pub fn drain(t: &mut Terminal) -> Vec<Event> {
    let limits = t.config().limits.clone();
    let role = t.config().role;
    let mut replies = Vec::new();
    t.take_replies(&mut replies);
    assert!(
        replies.len() <= limits.replies_max_bytes,
        "{} reply bytes exceed the cap",
        replies.len()
    );
    // Spec 4 "Reports": a mirror computes replies and discards them.
    if role == EngineRole::Mirror {
        assert!(replies.is_empty(), "mirror engine emitted replies");
    }
    assert!(!t.has_replies(), "replies left after take_replies");
    let events: Vec<Event> = t.drain_events().collect();
    assert!(
        events.len() <= limits.events_max,
        "{} events exceed the cap",
        events.len()
    );
    for e in &events {
        match e {
            Event::ClipboardWrite { data, .. } => assert!(
                data.len() <= limits.osc_max_bytes * 3 / 4,
                "clipboard write of {} bytes",
                data.len()
            ),
            Event::Notification { title, body, .. } => assert!(
                title.len() <= limits.notification_max_bytes
                    && body.len() <= limits.notification_max_bytes,
                "notification over the cap"
            ),
            Event::SizeChanged { cols, rows } => assert!(
                (1..=MAX_COLS).contains(cols) && (1..=MAX_ROWS).contains(rows),
                "SizeChanged outside the hard limits"
            ),
            _ => {}
        }
    }
    assert!(t.pop_event().is_none(), "events left after drain");
    events
}
