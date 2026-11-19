//! Save, restore and digest. Owned by WP-snapshot.
//!
//! The field-by-field rules (what is saved, what is derived, what is left
//! out, and when restore rejects or clamps) are documented on
//! [`crate::snapshot`].

use std::collections::BTreeMap;

use super::modes::Modes;
use super::state::{
    Charsets, ColorOverrides, Cursor, Margins, Pen, Protection, SavedCursor as LiveSavedCursor,
    TabStops,
};
use super::{KNOWN_MODES, Mode, TermState};
use crate::config::{C1Policy, Limits, MAX_COLS, MAX_ROWS};
use crate::grid::restore::{GridError, GridParts};
use crate::grid::{
    CellFlags, Color, Grid, Hyperlink, HyperlinkId, HyperlinkTable, LineAttr, Row, Screen, Style,
    StyleId, StyleTable, Underline,
};
use crate::input::{KittyKeyboardFlags, MouseEncoding, MouseTracking};
use crate::parser::{Parser, ParserMode, ParserTail};
use crate::snapshot::{
    RestoreError, SAVED_STATE_VERSION, SAVED_STATE_VERSION_NO_CHARGES,
    SAVED_STATE_VERSION_NO_IMAGES, SaveOptions, SavedCharsets, SavedCursor, SavedGrid,
    SavedHistoryPage, SavedLastPrint, SavedState,
};
use crate::term::WorkingDirectory;
use crate::unicode::GraphemeState;

/// Mouse tracking modes and the winner each selects (xterm ctlseqs).
const TRACKING: [(u16, MouseTracking); 4] = [
    (9, MouseTracking::X10),
    (1000, MouseTracking::Normal),
    (1002, MouseTracking::ButtonEvent),
    (1003, MouseTracking::AnyEvent),
];

/// Mouse encoding modes and the winner each selects.
const ENCODING: [(u16, MouseEncoding); 4] = [
    (1005, MouseEncoding::Utf8),
    (1006, MouseEncoding::Sgr),
    (1015, MouseEncoding::Urxvt),
    (1016, MouseEncoding::SgrPixels),
];

/// The alternate-screen modes (at most one reads as set).
const ALT_MODES: [u16; 3] = [47, 1047, 1049];

/// Bytes a parser tail may hold beyond the largest string cap: the
/// introducer, parameters and intermediates of the open sequence and a
/// partial UTF-8 character (`ParserTail` documents "a few hundred").
const TAIL_HEADER: usize = 1024;

// ------------------------------------------------------------------ save

/// Renumbers hyperlinks in order of first reference, so that two terminals
/// with the same content save the same table whatever their interning
/// history.
struct LinkCanon<'a> {
    table: &'a HyperlinkTable,
    map: BTreeMap<u32, Option<HyperlinkId>>,
    out: Vec<Hyperlink>,
}

impl LinkCanon<'_> {
    fn map(&mut self, id: HyperlinkId) -> Option<HyperlinkId> {
        if let Some(m) = self.map.get(&id.get()) {
            return *m;
        }
        let new = self.table.get(id).and_then(|link| {
            self.out.push(link.clone());
            HyperlinkId::new(u32::try_from(self.out.len()).ok()?)
        });
        self.map.insert(id.get(), new);
        new
    }
}

/// Copies `rows` of a grid whose styles are `src`, with style ids
/// renumbered in order of first use (dense, no unused entries) and links
/// renumbered through `links`. Returns the new style table and the rows.
fn canon_rows<'r>(
    src: &StyleTable,
    rows: impl Iterator<Item = &'r Row>,
    links: &mut LinkCanon<'_>,
) -> (Vec<Style>, Vec<Row>) {
    let mut canon = StyleTable::default();
    let mut map: Vec<u32> = vec![u32::MAX; src.slot_count()];
    let out = rows
        .map(|r| {
            let mut row = r.clone();
            row.remap_ids(
                |id| {
                    let slot = usize::try_from(id.0).ok().and_then(|i| map.get_mut(i));
                    match slot {
                        Some(m) if *m != u32::MAX => StyleId(*m),
                        _ => {
                            let style = *src.get(id);
                            let new = canon.lookup(&style).unwrap_or_else(|| canon.insert(style));
                            if let Some(m) = slot {
                                *m = new.0;
                            }
                            new
                        }
                    }
                },
                |id| links.map(id),
            );
            row
        })
        .collect();
    let styles = (0..canon.slot_count())
        .map(|i| *canon.get(StyleId(u32::try_from(i).unwrap_or(u32::MAX))))
        .collect();
    (styles, out)
}

/// Up to `max_rows` primary-screen history rows with ids below
/// `before_row` (the newest such rows), with the page's own style and link
/// numbering (remote-sessions spec 6.6).
pub(super) fn save_page(state: &TermState, before_row: u64, max_rows: usize) -> SavedHistoryPage {
    let g = &state.primary;
    let first = g.oldest_row_id().0;
    let end = usize::try_from(before_row.saturating_sub(first))
        .unwrap_or(usize::MAX)
        .min(g.history_len());
    let start = end.saturating_sub(max_rows);
    let mut links = LinkCanon {
        table: &state.hyperlinks,
        map: BTreeMap::new(),
        out: Vec::new(),
    };
    let rows = (start..end)
        .filter_map(|i| g.history_row(i))
        .map(|r| r.row());
    let (styles, rows) = canon_rows(g.styles(), rows, &mut links);
    // An empty page names the row it was asked about (clamped to the
    // scrollback's end), so it always ends where the asker's rows start.
    let first_row = if start == end {
        before_row.min(first + g.history_len() as u64)
    } else {
        first + start as u64
    };
    SavedHistoryPage {
        geometry_epoch: g.geometry_epoch(),
        first_row,
        older_remaining: start as u64,
        styles,
        hyperlinks: links.out,
        rows,
    }
}

/// Validates a history page like a restore and puts its rows in front of
/// the primary screen's scrollback (remote-sessions spec 6.6). Refused
/// (nothing changes): another geometry epoch or rows that do not end right
/// before the oldest stored row ([`RestoreError::Geometry`]); a malformed
/// style table or a style or link index out of range
/// ([`RestoreError::Index`]); a style table larger than the page's cells
/// plus one ([`RestoreError::Limits`]); a broken row
/// ([`RestoreError::Row`]). Clamped: rows beyond the local scrollback caps
/// (the oldest are left out), grapheme tails and marks as in a restore,
/// links refused by the local OSC 8 rules or a full link table (dropped
/// from their cells).
pub(super) fn prepend_page(
    state: &mut TermState,
    page: &SavedHistoryPage,
) -> Result<usize, RestoreError> {
    let g = &state.primary;
    let cols = g.size().cols;
    if page.geometry_epoch != g.geometry_epoch()
        || u64::try_from(page.rows.len())
            .ok()
            .and_then(|n| page.first_row.checked_add(n))
            != Some(g.oldest_row_id().0)
    {
        return Err(RestoreError::Geometry);
    }
    let cells = page.rows.len().saturating_mul(usize::from(cols));
    if page.styles.len() > cells.saturating_add(1) {
        return Err(RestoreError::Limits);
    }
    if StyleTable::from_styles(&page.styles).is_none() {
        return Err(RestoreError::Index);
    }
    let max_cp = state.config.limits.grapheme_max_codepoints;
    let mut rows = Vec::with_capacity(page.rows.len());
    for src in &page.rows {
        let mut row = src.clone();
        row.validate_restored(cols, max_cp)?;
        if row
            .cells()
            .iter()
            .any(|c| usize::try_from(c.style_id().0).map_or(true, |s| s >= page.styles.len()))
        {
            return Err(RestoreError::Index);
        }
        if row.hyperlink_spans().iter().any(|s| {
            usize::try_from(s.link.get())
                .ok()
                .is_none_or(|v| v == 0 || v > page.hyperlinks.len())
        }) {
            return Err(RestoreError::Index);
        }
        rows.push(row);
    }
    if rows.is_empty() {
        // Nothing older, or only `older_remaining` rows: a stale count of
        // rows not held is corrected.
        return Ok(state.primary.prepend_history(rows, page.older_remaining));
    }

    // Every check passed. Links: the local OSC 8 rules and table cap, as
    // for a link a program sends now; refused ones leave their cells.
    let mut link_ids: Vec<Option<Option<HyperlinkId>>> = vec![None; page.hyperlinks.len()];
    let mut style_ids: Vec<Option<StyleId>> = vec![None; page.styles.len()];
    let mut held: Vec<HyperlinkId> = Vec::new();
    // A link that continues across the page boundary (a long URL wrapped
    // onto the next row, or one left open across lines) is one link on the
    // saving side, but a page carries its own table and anonymous links
    // (no `id=`) are never merged by interning. So a page link without an
    // id that the newest page row uses, and that is equal in value to a
    // link of the oldest row held here, is taken to be that link. (Two
    // distinct anonymous links with the same URI on exactly those two rows
    // become one: they look alike and differ only in hover grouping.)
    {
        let g = &state.primary;
        let oldest = g.history_row(0).or_else(|| g.active_row(0));
        let held_links: Vec<HyperlinkId> = oldest
            .map(|r| r.row().hyperlink_spans().iter().map(|s| s.link).collect())
            .unwrap_or_default();
        if let Some(newest) = rows.last() {
            for span in newest.hyperlink_spans() {
                let i = span.link.get() as usize - 1;
                let link = &page.hyperlinks[i];
                if link.id().is_some() || link_ids[i].is_some() {
                    continue;
                }
                if let Some(id) = held_links
                    .iter()
                    .copied()
                    .find(|id| state.hyperlinks.get(*id) == Some(link))
                {
                    link_ids[i] = Some(Some(id));
                    held.push(id);
                }
            }
        }
    }
    for row in &mut rows {
        for span in row.hyperlink_spans() {
            let i = span.link.get() as usize - 1;
            if link_ids[i].is_none() {
                let link = &page.hyperlinks[i];
                let id = if super::osc::link_acceptable(
                    &state.config,
                    link.id().map(str::as_bytes),
                    link.uri().as_bytes(),
                ) {
                    state.intern_link(link.clone(), &held)
                } else {
                    None
                };
                held.extend(id);
                link_ids[i] = Some(id);
            }
        }
        let primary = &mut state.primary;
        row.remap_ids(
            |id| {
                let i = id.0 as usize;
                *style_ids[i].get_or_insert_with(|| primary.adopt_style(&page.styles[i]))
            },
            |id| link_ids[id.get() as usize - 1].flatten(),
        );
    }
    Ok(state.primary.prepend_history(rows, page.older_remaining))
}

impl TermState {
    /// Interns an already checked link with the table cap and collection
    /// roots an OSC 8 link gets (`osc.rs`), plus `held`: ids interned for
    /// rows not in a grid yet, which a collection must keep. `None`: the
    /// table is full.
    fn intern_link(&mut self, link: Hyperlink, held: &[HyperlinkId]) -> Option<HyperlinkId> {
        let max = self.config.limits.hyperlinks_max;
        if self.hyperlinks.len() < max as usize {
            // No collection will run, so no roots are needed.
            return self.hyperlinks.intern(link, max, &[], &[]);
        }
        let roots: Vec<HyperlinkId> = [
            self.cursor.pen.hyperlink,
            self.saved[0].and_then(|s| s.cursor.pen.hyperlink),
            self.saved[1].and_then(|s| s.cursor.pen.hyperlink),
        ]
        .into_iter()
        .flatten()
        .chain(held.iter().copied())
        .collect();
        let mut grids = vec![&self.primary];
        grids.extend(self.alternate.as_ref());
        self.hyperlinks.intern(link, max, &grids, &roots)
    }
}

/// One grid with style ids renumbered in order of first use (dense, no
/// unused entries) and links renumbered through `links`. History is cut to
/// the newest `history_rows`.
///
/// Rows left out are the ones this save cuts plus the ones this grid never
/// held ([`Grid::omitted`]: a mirror restored from a partial snapshot and not
/// paged completely). Both count in `history_omitted`, and `oldest_row_id`
/// is the oldest row that exists, so a restore of the save keeps the same
/// scrollback extent and with it the image placements on rows not held.
fn save_grid(g: &Grid, history_rows: Option<usize>, links: &mut LinkCanon<'_>) -> SavedGrid {
    let h = g.history_len();
    let n = history_rows.map_or(h, |n| n.min(h));
    let start = h - n;
    // `first_id >= omitted` holds (restore adds them, paging and eviction
    // keep it); saturating keeps a broken invariant from panicking a save.
    let not_held = g.omitted.min(g.oldest_row_id().0);
    let rows = (start..h)
        .filter_map(|i| g.history_row(i))
        .chain((0..g.size().rows).filter_map(|r| g.active_row(r)))
        .map(|r| r.row());
    let (styles, mut history) = canon_rows(g.styles(), rows, links);
    let active = history.split_off(n.min(history.len()));
    SavedGrid {
        styles,
        history,
        history_omitted: start as u64 + not_held,
        oldest_row_id: g.oldest_row_id().0 - not_held,
        active,
        geometry_epoch: g.geometry_epoch(),
    }
}

fn save_charsets(c: &Charsets) -> SavedCharsets {
    SavedCharsets {
        g: c.g,
        gl: c.gl,
        gr: c.gr,
        single_shift: c.single_shift,
    }
}

fn save_cursor(
    c: &Cursor,
    charsets: SavedCharsets,
    origin: bool,
    links: &mut LinkCanon<'_>,
) -> SavedCursor {
    SavedCursor {
        row: c.row,
        col: c.col,
        pending_wrap: c.pending_wrap,
        style: c.pen.style,
        protected: c.pen.protected,
        hyperlink: c
            .pen
            .hyperlink
            .and_then(|id| links.map(id))
            .map(HyperlinkId::get),
        charsets,
        origin,
    }
}

/// Exports every field of the ADR 0115 checklist (see [`crate::snapshot`]).
pub(super) fn save(state: &TermState, parser: &Parser, options: &SaveOptions) -> SavedState {
    let mut links = LinkCanon {
        table: &state.hyperlinks,
        map: BTreeMap::new(),
        out: Vec::new(),
    };
    let primary = save_grid(&state.primary, options.history_rows, &mut links);
    let alternate = state
        .alternate
        .as_ref()
        .map(|g| save_grid(g, Some(0), &mut links));
    let cursor = save_cursor(&state.cursor, SavedCharsets::default(), false, &mut links);
    let saved_cursors = state.saved.map(|s| {
        s.map(|s| save_cursor(&s.cursor, save_charsets(&s.charsets), s.origin, &mut links))
    });
    let cols = state.config.size.cols;
    let tail = parser.tail();
    SavedState {
        version: SAVED_STATE_VERSION,
        conformance_rev: crate::CONFORMANCE_REV,
        size: state.config.size,
        active_screen: state.active,
        primary,
        alternate,
        cursor,
        saved_cursors,
        charsets: save_charsets(&state.charsets),
        modes: state.modes.non_default().collect(),
        saved_modes: state.saved_modes.clone(),
        margins: [
            state.margins.top,
            state.margins.bottom,
            state.margins.left,
            state.margins.right,
        ],
        tab_stops: (0..cols).filter(|&c| state.tabs.get(c)).collect(),
        cursor_shape: state.cursor_shape,
        cursor_blink: state.cursor_blink,
        cursor_shape_chosen: state.cursor_shape_chosen,
        title: state.title.clone(),
        icon_title: state.icon_title.clone(),
        title_stack: state.title_stack.clone(),
        palette_overrides: state.colors.palette.clone(),
        foreground_override: state.colors.foreground,
        background_override: state.colors.background,
        cursor_color_override: state.colors.cursor,
        special_color_overrides: state.colors.special,
        kitty_keyboard: state.kitty.clone(),
        modify_other_keys: state.modify_other_keys,
        hyperlinks: links.out,
        working_directory: state.cwd.clone(),
        eight_bit_replies: state.reply_c1,
        ambiguous_wide: state.config.ambiguous_wide,
        mouse_tracking: state.mouse_tracking,
        mouse_encoding: state.mouse_encoding,
        conformance_level: state.conformance_level,
        protection: match state.protection {
            Protection::Off => 0,
            Protection::Iso => 1,
            Protection::Dec => 2,
        },
        attr_change_rect: state.attr_change_rect,
        last_print: state.last_print.map(|(row, col, g)| SavedLastPrint {
            row,
            col,
            grapheme_state: g.to_raw(),
        }),
        last_char: state.last_char,
        parser_mode: parser.mode(),
        parser_tail: tail.bytes.to_vec(),
        parser_discarding: tail.discarding,
        images: super::graphics_save::save_images(&state.graphics),
    }
}

// --------------------------------------------------------------- restore

fn grid_error(e: GridError) -> RestoreError {
    match e {
        GridError::Geometry => RestoreError::Geometry,
        GridError::Row(r) => RestoreError::Row(r),
        GridError::Style | GridError::Link => RestoreError::Index,
    }
}

fn restore_charsets(c: &SavedCharsets) -> Result<Charsets, RestoreError> {
    if c.gl > 3 || c.gr > 3 || !matches!(c.single_shift, None | Some(2 | 3)) {
        return Err(RestoreError::Value);
    }
    Ok(Charsets {
        g: c.g,
        gl: c.gl,
        gr: c.gr,
        single_shift: c.single_shift,
    })
}

/// A saved link reference (`index + 1`) mapped through the restored table.
fn restore_link(
    v: Option<u32>,
    ids: &[Option<HyperlinkId>],
) -> Result<Option<HyperlinkId>, RestoreError> {
    match v {
        None => Ok(None),
        Some(v) => v
            .checked_sub(1)
            .and_then(|i| ids.get(usize::try_from(i).ok()?))
            .copied()
            .ok_or(RestoreError::Index),
    }
}

fn restore_cursor(
    c: &SavedCursor,
    size: crate::grid::Size,
    ids: &[Option<HyperlinkId>],
) -> Result<Cursor, RestoreError> {
    if c.row >= size.rows || c.col >= size.cols {
        return Err(RestoreError::Position);
    }
    Ok(Cursor {
        row: c.row,
        col: c.col,
        pending_wrap: c.pending_wrap,
        pen: Pen {
            style: c.style,
            style_id: None,
            protected: c.protected,
            hyperlink: restore_link(c.hyperlink, ids)?,
        },
    })
}

/// The mode bits, checked: every mode known and changeable, none repeated.
fn restore_modes(list: &[(Mode, bool)]) -> Result<Modes, RestoreError> {
    let mut modes = Modes::default();
    let mut seen: Vec<Mode> = Vec::with_capacity(list.len().min(KNOWN_MODES.len()));
    for &(m, on) in list {
        if seen.contains(&m) || !modes.set(m, on) {
            return Err(RestoreError::Value);
        }
        seen.push(m);
    }
    Ok(modes)
}

/// The winner of a "last set wins" family must be one of its set modes, or
/// the default when none is set.
fn winner_consistent<T: PartialEq + Copy>(
    modes: &Modes,
    family: &[(u16, T)],
    winner: T,
    none: T,
) -> bool {
    let any = family.iter().any(|(m, _)| modes.get(Mode::Dec(*m)));
    if winner == none {
        return !any;
    }
    family
        .iter()
        .any(|(m, t)| *t == winner && modes.get(Mode::Dec(*m)))
}

/// OSC 7 rules re-applied to a saved directory; `None` drops it.
fn restore_cwd(wd: &WorkingDirectory, limits: &Limits) -> Option<WorkingDirectory> {
    let path_ok = wd.path.len() <= limits.cwd_max_bytes && !wd.path.chars().any(char::is_control);
    let host_ok = wd.host.as_ref().is_none_or(|h| {
        !h.is_empty()
            && h.len() <= 255
            && h.bytes()
                .all(|b| (0x21..=0x7e).contains(&b) && !matches!(b, b'?' | b'#' | b'@'))
    });
    (path_ok && host_ok).then(|| wd.clone())
}

/// The conformance revisions an exact restore accepts for each saved-state
/// version. Version 6 needs this revision. Version 5 (images, no charges)
/// also restores from revision 8: the only behaviour revision 9 adds is the
/// fixed image charge, which restore derives for a version 5 state. Version
/// 4 (no images) also restores from revisions 7 and 8, whose only additions
/// are APC G handling and the charge (ADR 0115, ADR 0129).
fn revision_accepted(version: u32, rev: u32) -> bool {
    let current = crate::CONFORMANCE_REV;
    match version {
        SAVED_STATE_VERSION => rev == current,
        SAVED_STATE_VERSION_NO_CHARGES => (current - 1..=current).contains(&rev),
        SAVED_STATE_VERSION_NO_IMAGES => (current - 2..=current).contains(&rev),
        _ => false,
    }
}

/// Validates `saved` against the local configuration and loads it (rules in
/// [`crate::snapshot`]). Nothing in `state` changes unless every check
/// passes, except the parser tail replay at the very end. `display` is the
/// display-mode restore (remote-sessions spec 6.5): any conformance
/// revision is accepted, since the terminal will never parse further bytes.
#[allow(clippy::too_many_lines)]
pub(super) fn restore(
    state: &mut TermState,
    parser: &mut Parser,
    saved: &SavedState,
    display: bool,
) -> Result<(), RestoreError> {
    let version = saved.version;
    if !matches!(
        version,
        SAVED_STATE_VERSION | SAVED_STATE_VERSION_NO_CHARGES | SAVED_STATE_VERSION_NO_IMAGES
    ) {
        return Err(RestoreError::Version(version));
    }
    if !display && !revision_accepted(version, saved.conformance_rev) {
        return Err(RestoreError::ConformanceRev(saved.conformance_rev));
    }
    if version == SAVED_STATE_VERSION_NO_IMAGES
        && saved.images != crate::snapshot::SavedImages::default()
    {
        return Err(RestoreError::Value);
    }
    // A version 5 state has no charges and no deferred data.
    if version == SAVED_STATE_VERSION_NO_CHARGES
        && saved.images.images.iter().any(|i| {
            i.charge != 0 || matches!(i.data, crate::snapshot::SavedImageData::Deferred { .. })
        })
    {
        return Err(RestoreError::Value);
    }
    let size = saved.size;
    if !(1..=MAX_COLS).contains(&size.cols) || !(1..=MAX_ROWS).contains(&size.rows) {
        return Err(RestoreError::Geometry);
    }
    let config = state.config.clone();
    let limits = &config.limits;
    let tail_max = limits
        .osc_max_bytes
        .max(limits.apc_max_bytes)
        .max(limits.dcs_max_bytes)
        .saturating_add(TAIL_HEADER);
    if saved.parser_tail.len() > tail_max {
        return Err(RestoreError::ParserTail);
    }

    // Modes and the fields that must agree with them.
    let modes = restore_modes(&saved.modes)?;
    let mut saved_modes: Vec<(Mode, bool)> = Vec::with_capacity(saved.saved_modes.len().min(64));
    for &(m, on) in &saved.saved_modes {
        let known = matches!(m, Mode::Dec(_)) && KNOWN_MODES.iter().any(|(k, _)| *k == m);
        if !known || saved_modes.iter().any(|(s, _)| *s == m) {
            return Err(RestoreError::Value);
        }
        saved_modes.push((m, on));
    }
    let alt_bits = ALT_MODES
        .iter()
        .filter(|m| modes.get(Mode::Dec(**m)))
        .count();
    let alt_active = saved.active_screen == Screen::Alternate;
    if alt_bits > 1 || (alt_bits == 1) != alt_active {
        return Err(RestoreError::Value);
    }
    if alt_active && saved.alternate.is_none() {
        return Err(RestoreError::Geometry);
    }
    if (saved.parser_mode == ParserMode::Vt52) == modes.get(Mode::Dec(2)) {
        return Err(RestoreError::Value);
    }
    if !winner_consistent(&modes, &TRACKING, saved.mouse_tracking, MouseTracking::Off)
        || !winner_consistent(
            &modes,
            &ENCODING,
            saved.mouse_encoding,
            MouseEncoding::Default,
        )
    {
        return Err(RestoreError::Value);
    }
    if !(61..=65).contains(&saved.conformance_level) || saved.modify_other_keys > 2 {
        return Err(RestoreError::Value);
    }
    // Only DECSCUSR 1-6 can leave a shape other than the block, and they
    // set the flag; power-on, RIS and DECSCUSR 0 all give a block.
    if !saved.cursor_shape_chosen && saved.cursor_shape != super::CursorShape::Block {
        return Err(RestoreError::Value);
    }
    let protection = match saved.protection {
        0 => Protection::Off,
        1 => Protection::Iso,
        2 => Protection::Dec,
        _ => return Err(RestoreError::Value),
    };
    let charsets = restore_charsets(&saved.charsets)?;
    let last_print = match saved.last_print {
        None => None,
        Some(lp) => {
            if lp.row >= size.rows || lp.col >= size.cols {
                return Err(RestoreError::Position);
            }
            let g = GraphemeState::from_raw(lp.grapheme_state).ok_or(RestoreError::Value)?;
            Some((lp.row, lp.col, g))
        }
    };

    // Margins and tab stops.
    let [top, bottom, left, right] = saved.margins;
    if top > bottom || bottom >= size.rows || left > right || right >= size.cols {
        return Err(RestoreError::Position);
    }
    let mut tabs = TabStops {
        bits: vec![0; usize::from(size.cols).div_ceil(64)],
    };
    for &c in &saved.tab_stops {
        if c >= size.cols {
            return Err(RestoreError::Position);
        }
        tabs.set(c, true);
    }

    // Hyperlinks: re-apply the OSC 8 rules of the local configuration and
    // its table cap; a refused link is dropped from every cell and cursor.
    let mut hyperlinks = HyperlinkTable::default();
    let mut ids: Vec<Option<HyperlinkId>> = Vec::with_capacity(saved.hyperlinks.len());
    for link in &saved.hyperlinks {
        let acceptable = hyperlinks.len() < limits.hyperlinks_max as usize
            && super::osc::link_acceptable(
                &config,
                link.id().map(str::as_bytes),
                link.uri().as_bytes(),
            );
        ids.push(if acceptable {
            hyperlinks.intern(link.clone(), u32::MAX, &[], &[])
        } else {
            None
        });
    }
    let mut map_link = |id: HyperlinkId| -> Result<Option<HyperlinkId>, ()> {
        usize::try_from(id.get())
            .ok()
            .and_then(|v| v.checked_sub(1))
            .and_then(|i| ids.get(i))
            .copied()
            .ok_or(())
    };

    // Cursors.
    let cursor = restore_cursor(&saved.cursor, size, &ids)?;
    let mut saved_cursors: [Option<LiveSavedCursor>; 2] = [None, None];
    for (slot, s) in saved_cursors.iter_mut().zip(&saved.saved_cursors) {
        if let Some(s) = s {
            *slot = Some(LiveSavedCursor {
                cursor: restore_cursor(s, size, &ids)?,
                charsets: restore_charsets(&s.charsets)?,
                origin: s.origin,
            });
        }
    }

    // Grids. A saved style table holds only styles its cells use (plus the
    // default), so a larger one is refused before it is copied.
    let cells = |g: &SavedGrid| {
        (g.history.len().saturating_add(usize::from(size.rows)))
            .saturating_mul(usize::from(size.cols))
    };
    if saved
        .alternate
        .iter()
        .chain(std::iter::once(&saved.primary))
        .any(|g| g.styles.len() > cells(g).saturating_add(1))
    {
        return Err(RestoreError::Limits);
    }
    let max_cp = limits.grapheme_max_codepoints;
    let pg = &saved.primary;
    let mut primary = Grid::from_parts(
        &GridParts {
            kind: Screen::Primary,
            size,
            styles: &pg.styles,
            history: &pg.history,
            active: &pg.active,
            first_id: pg
                .oldest_row_id
                .checked_add(pg.history_omitted)
                .ok_or(RestoreError::Geometry)?,
            epoch: pg.geometry_epoch,
            max_history_rows: limits.scrollback_rows,
            max_history_bytes: limits.scrollback_max_bytes,
            max_codepoints: max_cp,
        },
        &mut map_link,
    )
    .map_err(grid_error)?;
    let alternate = match &saved.alternate {
        None => None,
        Some(ag) => {
            if ag.history_omitted != 0 {
                return Err(RestoreError::Geometry);
            }
            let defaults = Limits::default();
            Some(
                Grid::from_parts(
                    &GridParts {
                        kind: Screen::Alternate,
                        size,
                        styles: &ag.styles,
                        history: &ag.history,
                        active: &ag.active,
                        first_id: ag.oldest_row_id,
                        epoch: ag.geometry_epoch,
                        max_history_rows: defaults.scrollback_rows,
                        max_history_bytes: defaults.scrollback_max_bytes,
                        max_codepoints: max_cp,
                    },
                    &mut map_link,
                )
                .map_err(grid_error)?,
            )
        }
    };

    // Strings, re-capped and cleaned like their OSC and XTWINOPS setters.
    let tmax = limits.title_max_bytes;
    let clean = |s: &str| super::osc::clean_text(s.as_bytes(), tmax);
    let depth = limits.title_stack_depth;
    let title_stack = saved
        .title_stack
        .get(saved.title_stack.len().saturating_sub(depth)..)
        .unwrap_or_default()
        .iter()
        .map(|(t, i)| (clean(t), clean(i)))
        .collect();
    let mut palette: Vec<(u8, crate::grid::Rgb)> = Vec::new();
    for &(i, c) in &saved.palette_overrides {
        match palette.iter_mut().find(|(j, _)| *j == i) {
            Some(e) => e.1 = c,
            None => palette.push((i, c)),
        }
    }
    let kdepth = limits.kitty_keyboard_stack_depth.max(1);
    let kitty = saved.kitty_keyboard.clone().map(|stack| {
        stack
            .get(stack.len().saturating_sub(kdepth)..)
            .unwrap_or_default()
            .iter()
            .map(|f| KittyKeyboardFlags(f.0 & KittyKeyboardFlags::ALL.0))
            .collect()
    });

    // Rows the saving side holds but did not include: placements on them
    // stay (a mirror pages those rows in later).
    primary.omitted = pg.history_omitted;
    primary.clamp_omitted();
    let graphics = super::graphics_save::restore_images(
        &saved.images,
        &limits.images,
        version == SAVED_STATE_VERSION,
        [
            primary.logical_history_len(),
            alternate.as_ref().map_or(0, Grid::history_len),
        ],
        size.rows,
        size.cols,
        alternate.is_some(),
    )?;

    // Every check passed: commit.
    state.config.size = size;
    state.graphics = graphics;
    state.config.ambiguous_wide = saved.ambiguous_wide;
    state.primary = primary;
    state.alternate = alternate;
    state.active = saved.active_screen;
    state.cursor = cursor;
    state.saved = saved_cursors;
    state.charsets = charsets;
    state.modes = modes;
    state.saved_modes = saved_modes;
    state.margins = Margins {
        top,
        bottom,
        left,
        right,
    };
    state.tabs = tabs;
    state.cursor_shape = saved.cursor_shape;
    state.cursor_blink = saved.cursor_blink;
    state.cursor_shape_chosen = saved.cursor_shape_chosen;
    state.title = clean(&saved.title);
    state.icon_title = clean(&saved.icon_title);
    state.title_stack = title_stack;
    state.colors = ColorOverrides {
        palette,
        foreground: saved.foreground_override,
        background: saved.background_override,
        cursor: saved.cursor_color_override,
        special: saved.special_color_overrides,
    };
    state.kitty = kitty;
    state.modify_other_keys = saved.modify_other_keys;
    state.hyperlinks = hyperlinks;
    state.mouse_tracking = saved.mouse_tracking;
    state.mouse_encoding = saved.mouse_encoding;
    state.last_mouse = None;
    state.cwd = saved
        .working_directory
        .as_ref()
        .and_then(|wd| restore_cwd(wd, limits));
    state.last_print = last_print;
    state.last_char = saved.last_char;
    state.reply_c1 = saved.eight_bit_replies && config.c1 == C1Policy::Execute;
    state.protection = protection;
    state.attr_change_rect = saved.attr_change_rect;
    state.conformance_level = saved.conformance_level;

    // The tail comes from a snapshot and is untrusted; the parser accepts any
    // bytes. Whatever the replay queued is not part of the restored state.
    parser.set_mode(saved.parser_mode);
    parser.restore_tail(
        state,
        ParserTail {
            bytes: &saved.parser_tail,
            discarding: saved.parser_discarding,
        },
    );
    state.events.clear();
    state.replies.clear();
    state.clipboard_requests.clear();
    state.mode_request = None;
    Ok(())
}

// ---------------------------------------------------------------- digest

/// FNV-1a 64 with explicit little-endian integer encoding.
struct Fnv(u64);

impl Fnv {
    fn bytes(&mut self, b: &[u8]) {
        for &x in b {
            self.0 ^= u64::from(x);
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
    }
    fn u8(&mut self, v: u8) {
        self.bytes(&[v]);
    }
    fn u16(&mut self, v: u16) {
        self.bytes(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.bytes(&v.to_le_bytes());
    }
    fn bool(&mut self, v: bool) {
        self.u8(u8::from(v));
    }
    /// Length (u32, saturating) then UTF-8 bytes.
    fn str(&mut self, s: &str) {
        self.u32(u32::try_from(s.len()).unwrap_or(u32::MAX));
        self.bytes(s.as_bytes());
    }
    fn color(&mut self, c: Color) {
        match c {
            Color::Default => self.bytes(&[0, 0, 0, 0]),
            Color::Palette(i) => self.bytes(&[1, i, 0, 0]),
            Color::Rgb(r, g, b) => self.bytes(&[2, r, g, b]),
        }
    }
    fn style(&mut self, s: &Style) {
        self.color(s.fg);
        self.color(s.bg);
        self.color(s.underline_color);
        let a = s.attributes;
        self.u8(u8::from(a.bold)
            | u8::from(a.faint) << 1
            | u8::from(a.italic) << 2
            | u8::from(a.blink) << 3
            | u8::from(a.inverse) << 4
            | u8::from(a.invisible) << 5
            | u8::from(a.strikethrough) << 6
            | u8::from(a.overline) << 7);
        self.u8(match s.underline {
            Underline::None => 0,
            Underline::Single => 1,
            Underline::Double => 2,
            Underline::Curly => 3,
            Underline::Dotted => 4,
            Underline::Dashed => 5,
        });
    }
}

/// Cell flags that the digest covers (the rest are implied by content).
const DIGEST_FLAGS: u16 = CellFlags::WIDE.bits()
    | CellFlags::SPACER.bits()
    | CellFlags::WRAP_SPACER.bits()
    | CellFlags::PROTECTED.bits();

/// FNV-1a 64 over the visible state, in the byte order documented on
/// [`Terminal::digest`](crate::Terminal::digest).
pub(super) fn digest(state: &TermState) -> u64 {
    let mut h = Fnv(0xcbf2_9ce4_8422_2325);
    h.bytes(b"vt-digest-1");
    let size = state.config.size;
    h.u16(size.cols);
    h.u16(size.rows);
    h.bool(state.active == Screen::Alternate);
    let c = &state.cursor;
    h.u16(c.row);
    h.u16(c.col);
    h.bool(c.pending_wrap);
    h.bool(state.modes.get(Mode::Dec(25)));
    h.u8(match state.cursor_shape {
        super::CursorShape::Block => 0,
        super::CursorShape::Underline => 1,
        super::CursorShape::Bar => 2,
    });
    h.bool(state.cursor_blink);
    h.bool(state.cursor_shape_chosen);
    for (m, _) in KNOWN_MODES {
        h.bool(state.modes.get(*m));
    }
    h.str(&state.title);
    let g = state.grid();
    let digest_images = state
        .graphics
        .has_placements(usize::from(state.active == Screen::Alternate));
    let mut text = String::new();
    for r in 0..size.rows {
        let Some(row) = g.active_row(r) else {
            h.u8(0xff);
            continue;
        };
        h.u8(match row.row().line_attr() {
            LineAttr::Single => 0,
            LineAttr::DoubleWidth => 1,
            LineAttr::DoubleHeightTop => 2,
            LineAttr::DoubleHeightBottom => 3,
        });
        h.bool(row.wrapped());
        for cell in row.cells() {
            h.u16(cell.flags().bits() & DIGEST_FLAGS);
            text.clear();
            cell.write_text(&mut text);
            h.str(&text);
            h.style(cell.style());
            match cell.hyperlink().and_then(|id| state.hyperlinks.get(id)) {
                None => h.u8(0),
                Some(link) => {
                    h.u8(if link.id().is_some() { 2 } else { 1 });
                    h.str(link.id().unwrap_or_default());
                    h.str(link.uri());
                }
            }
        }
    }
    // Placements only when some exist, so image-free digests are unchanged
    // (inline-images spec 7.5).
    if digest_images {
        state.digest_images(|b| h.bytes(b));
    }
    h.0
}
