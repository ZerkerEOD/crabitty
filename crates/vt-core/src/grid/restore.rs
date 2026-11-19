//! A grid rebuilt from snapshot parts (spec 7 "restore_state treats a
//! snapshot as untrusted"; spec 8). Used only by snapshot restore.
//!
//! Every invariant [`Grid::check`] asserts is established here, from data
//! that may be hostile: the input is validated before anything is copied,
//! and nothing indexes or adds without a check.

use std::collections::VecDeque;

use super::{Grid, HyperlinkId, Row, RowError, Screen, Size, Style, StyleTable};

/// Why [`Grid::from_parts`] refused its input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GridError {
    /// Size outside `1..=4096`, wrong active row count, row ids that would
    /// overflow, or scrollback on the alternate screen.
    Geometry,
    /// A row failed validation.
    Row(RowError),
    /// The style table is malformed (entry 0 not the default, a repeated
    /// style) or a cell names a style outside it.
    Style,
    /// A link span names a link the caller does not know.
    Link,
}

impl From<RowError> for GridError {
    fn from(e: RowError) -> Self {
        Self::Row(e)
    }
}

/// The parts of a grid as a snapshot carries them.
pub(crate) struct GridParts<'a> {
    /// Primary or alternate.
    pub kind: Screen,
    /// Active area size.
    pub size: Size,
    /// Style table; index = style id.
    pub styles: &'a [Style],
    /// Scrollback, oldest first.
    pub history: &'a [Row],
    /// Active rows, top first.
    pub active: &'a [Row],
    /// Row id of `history[0]` (of `active[0]` when `history` is empty).
    pub first_id: u64,
    /// Geometry epoch.
    pub epoch: u64,
    /// Local scrollback caps (rows, bytes); the oldest rows beyond them are
    /// dropped, as eviction would.
    pub max_history_rows: u32,
    /// See `max_history_rows`.
    pub max_history_bytes: u64,
    /// Local grapheme cluster cap in code points.
    pub max_codepoints: usize,
}

impl Grid {
    /// Builds a grid from snapshot parts, validating every invariant the
    /// engine relies on. `link` maps each link id found in a row: `Err` if
    /// the id is unknown (the snapshot is rejected), `Ok(None)` to drop the
    /// link from the row, `Ok(Some(id))` to renumber it. Damage is full.
    pub(crate) fn from_parts(
        parts: &GridParts<'_>,
        link: &mut dyn FnMut(HyperlinkId) -> Result<Option<HyperlinkId>, ()>,
    ) -> Result<Self, GridError> {
        let size = parts.size;
        if !(1..=crate::config::MAX_COLS).contains(&size.cols)
            || !(1..=crate::config::MAX_ROWS).contains(&size.rows)
            || parts.active.len() != usize::from(size.rows)
            || (parts.kind == Screen::Alternate && !parts.history.is_empty())
        {
            return Err(GridError::Geometry);
        }
        // Every row width is checked before anything is copied.
        let cols = usize::from(size.cols);
        if parts
            .history
            .iter()
            .chain(parts.active)
            .any(|r| r.cells().len() != cols)
        {
            return Err(GridError::Row(RowError::BadWidth));
        }
        let max_rows = parts.max_history_rows;
        let max_bytes = parts.max_history_bytes;
        let skip = parts
            .history
            .len()
            .saturating_sub(usize::try_from(max_rows).unwrap_or(usize::MAX));
        let first_id = u64::try_from(skip)
            .ok()
            .and_then(|s| parts.first_id.checked_add(s))
            .ok_or(GridError::Geometry)?;
        // Row ids of every row must stay representable.
        let total = parts
            .history
            .len()
            .checked_add(parts.active.len())
            .and_then(|n| u64::try_from(n).ok())
            .ok_or(GridError::Geometry)?;
        parts
            .first_id
            .checked_add(total)
            .ok_or(GridError::Geometry)?;
        let styles = StyleTable::from_styles(parts.styles).ok_or(GridError::Style)?;
        let nstyles = parts.styles.len();

        let mut fix = |src: &Row| -> Result<Row, GridError> {
            let mut row = src.clone();
            row.validate_restored(size.cols, parts.max_codepoints)?;
            if row
                .cells()
                .iter()
                .any(|c| usize::try_from(c.style_id().0).map_or(true, |s| s >= nstyles))
            {
                return Err(GridError::Style);
            }
            let mut map = Vec::with_capacity(row.hyperlink_spans().len());
            for s in row.hyperlink_spans() {
                map.push((s.link, link(s.link).map_err(|()| GridError::Link)?));
            }
            if !map.is_empty() {
                row.remap_ids(
                    |s| s,
                    |id| map.iter().find(|(old, _)| *old == id).and_then(|(_, n)| *n),
                );
            }
            Ok(row)
        };

        let active = parts
            .active
            .iter()
            .map(&mut fix)
            .collect::<Result<Vec<Row>, GridError>>()?;
        let mut grid = Self {
            kind: parts.kind,
            size,
            active,
            top: 0,
            history: VecDeque::new(),
            history_bytes: 0,
            max_history_rows: max_rows,
            max_history_bytes: max_bytes,
            styles,
            first_id,
            omitted: 0,
            epoch: parts.epoch,
            full_damage: true,
            damage: vec![0; usize::from(size.rows).div_ceil(64)],
        };
        for src in parts.history.iter().skip(skip) {
            let row = fix(src)?;
            let _ = grid.push_history(row);
        }
        Ok(grid)
    }

    /// The id of `style` in this grid's table, inserting it without a
    /// collection (a collection now could free styles of rows about to be
    /// added). The next ordinary intern collects if the table grew past its
    /// threshold.
    pub(crate) fn adopt_style(&mut self, style: &Style) -> super::StyleId {
        match self.styles.lookup(style) {
            Some(id) => id,
            None => self.styles.insert(*style),
        }
    }

    /// Adds `rows` (oldest first, already validated for this grid and
    /// renumbered into its style table) in front of the scrollback, the
    /// newest of them first, while both scrollback caps hold. `rows` must
    /// end right before the oldest stored row (the caller checked the ids).
    /// Returns how many were added; the oldest that did not fit are left
    /// out, as eviction would have dropped them. `older_remaining` is what
    /// the page says the mirrored engine holds older than `rows`: rows not
    /// held here are then at most those plus the ones left out (it only
    /// lowers the count, which can be stale after the mirrored engine
    /// evicted by its byte cap; an empty `rows` applies just that).
    pub(crate) fn prepend_history(&mut self, rows: Vec<Row>, older_remaining: u64) -> usize {
        let offered = rows.len();
        let mut added = 0;
        for row in rows.into_iter().rev() {
            let cost = Self::history_row_cost(&row);
            if self.history.len() >= self.max_history_rows as usize
                || self.history_bytes.saturating_add(cost) > self.max_history_bytes
                || self.first_id == 0
            {
                break;
            }
            self.history_bytes += cost;
            self.history.push_front(row);
            self.first_id -= 1;
            added += 1;
        }
        let left_out = (offered - added) as u64;
        self.omitted = self
            .omitted
            .saturating_sub(added as u64)
            .min(older_remaining.saturating_add(left_out));
        self.clamp_omitted();
        added
    }

    /// Style id of every cell is in the table and dense (for tests).
    #[cfg(test)]
    pub(crate) fn style_ids_dense(&self) -> bool {
        let n = self.styles.slot_count();
        let mut ok = true;
        self.for_each_row(|r| {
            ok &= r
                .cells()
                .iter()
                .all(|c| (c.style_id().0 as usize) < n && self.styles.contains(c.style_id()));
        });
        ok && (0..n).all(|i| self.styles.contains(super::StyleId(i as u32)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grid::{Cell, CellFlags, LineAttr, LinkSpan, PromptKind, PromptMark, StyleId};

    fn parts<'a>(styles: &'a [Style], history: &'a [Row], active: &'a [Row]) -> GridParts<'a> {
        GridParts {
            kind: Screen::Primary,
            size: Size::new(3, u16::try_from(active.len()).unwrap_or(0)),
            styles,
            history,
            active,
            first_id: 10,
            epoch: 2,
            max_history_rows: 100,
            max_history_bytes: 1 << 20,
            max_codepoints: 32,
        }
    }

    fn ok(_: HyperlinkId) -> Result<Option<HyperlinkId>, ()> {
        Ok(HyperlinkId::new(7))
    }

    fn red() -> Style {
        Style {
            fg: crate::grid::Color::Palette(1),
            ..Style::DEFAULT
        }
    }

    fn text_row(s: &str, style: u32) -> Row {
        let cells = s
            .chars()
            .map(|c| Cell::new(Some(c), StyleId(style), CellFlags::NONE))
            .collect();
        Row::from_parts(cells, false, LineAttr::Single, vec![], vec![], vec![]).unwrap()
    }

    #[test]
    fn valid_parts_build_a_checked_grid() {
        let styles = [Style::DEFAULT, red()];
        let hist = [text_row("abc", 1), text_row("def", 0)];
        let act = [text_row("ghi", 1), Row::new(3)];
        let g = Grid::from_parts(&parts(&styles, &hist, &act), &mut ok).unwrap();
        g.check().unwrap();
        assert!(g.style_ids_dense());
        assert_eq!(g.history_len(), 2);
        assert_eq!(g.oldest_row_id().0, 10);
        assert_eq!(g.active_row_id(0).0, 12);
        assert_eq!(g.geometry_epoch(), 2);
        assert!(g.damage().is_full());
        assert_eq!(*g.styles().get(StyleId(1)), red());
        assert_eq!(g.active_row(0).unwrap().text(), "ghi");
    }

    #[test]
    fn history_is_capped_to_the_local_limits() {
        let styles = [Style::DEFAULT];
        let hist: Vec<Row> = (0..5).map(|_| text_row("abc", 0)).collect();
        let act = [Row::new(3)];
        let mut p = parts(&styles, &hist, &act);
        p.max_history_rows = 2;
        let g = Grid::from_parts(&p, &mut ok).unwrap();
        g.check().unwrap();
        assert_eq!(g.history_len(), 2);
        assert_eq!(g.oldest_row_id().0, 13);
        assert_eq!(g.active_row_id(0).0, 15);
        let mut p = parts(&styles, &hist, &act);
        p.max_history_bytes = 1;
        let g = Grid::from_parts(&p, &mut ok).unwrap();
        g.check().unwrap();
        assert_eq!(g.history_len(), 0);
        assert_eq!(g.active_row_id(0).0, 15);
    }

    #[test]
    fn hostile_parts_are_refused() {
        let styles = [Style::DEFAULT, red()];
        let act = [text_row("abc", 0)];
        let geo = |p: GridParts<'_>| Grid::from_parts(&p, &mut ok).map(|_| ()).unwrap_err();
        let mut p = parts(&styles, &[], &act);
        p.size = Size::new(3, 2);
        assert_eq!(geo(p), GridError::Geometry);
        let mut p = parts(&styles, &[], &act);
        p.size = Size::new(0, 1);
        assert_eq!(geo(p), GridError::Geometry);
        let mut p = parts(&styles, &act, &act);
        p.kind = Screen::Alternate;
        assert_eq!(geo(p), GridError::Geometry);
        let mut p = parts(&styles, &[], &act);
        p.first_id = u64::MAX;
        assert_eq!(geo(p), GridError::Geometry);
        let wide = [Row::new(4)];
        assert_eq!(
            geo(parts(&styles, &[], &wide)).clone(),
            GridError::Row(RowError::BadWidth)
        );
        let bad_style = [text_row("abc", 2)];
        assert_eq!(geo(parts(&styles, &[], &bad_style)), GridError::Style);
        let dup = [Style::DEFAULT, red(), red()];
        assert_eq!(geo(parts(&dup, &[], &act)), GridError::Style);
        let no_default = [red()];
        assert_eq!(geo(parts(&no_default, &[], &act)), GridError::Style);
        assert_eq!(geo(parts(&[], &[], &act)), GridError::Style);
        // A wrap spacer holding text.
        let ws = Cell::new(Some('x'), StyleId(0), CellFlags::WRAP_SPACER);
        let r = Row::from_parts(
            vec![Cell::EMPTY, Cell::EMPTY, ws],
            false,
            LineAttr::Single,
            vec![],
            vec![],
            vec![],
        )
        .unwrap();
        assert_eq!(
            geo(parts(&styles, &[], &[r])),
            GridError::Row(RowError::BrokenWide)
        );
        // A zero-width row made with `Row::new(0)`.
        let mut p = parts(&styles, &[], &act);
        let empty = [Row::new(0)];
        p.history = &empty;
        assert_eq!(geo(p), GridError::Row(RowError::BadWidth));
    }

    #[test]
    fn links_are_mapped_dropped_or_refused() {
        let styles = [Style::DEFAULT];
        let l = |n| HyperlinkId::new(n).unwrap();
        let h = Cell::new(Some('a'), StyleId(0), CellFlags::HYPERLINK);
        let r = Row::from_parts(
            vec![h, h, h],
            false,
            LineAttr::Single,
            vec![],
            vec![
                LinkSpan {
                    start: 0,
                    end: 1,
                    link: l(1),
                },
                LinkSpan {
                    start: 1,
                    end: 2,
                    link: l(2),
                },
                LinkSpan {
                    start: 2,
                    end: 3,
                    link: l(3),
                },
            ],
            vec![PromptMark {
                kind: PromptKind::PromptStart,
                col: 0,
                exit_code: None,
            }],
        )
        .unwrap();
        let act = [r];
        // 1 and 2 both become 9 (merged into one span); 3 is dropped.
        let mut map = |id: HyperlinkId| match id.get() {
            1 | 2 => Ok(Some(l(9))),
            3 => Ok(None),
            _ => Err(()),
        };
        let g = Grid::from_parts(&parts(&styles, &[], &act), &mut map).unwrap();
        g.check().unwrap();
        let row = g.active_row(0).unwrap().row();
        assert_eq!(
            row.hyperlink_spans(),
            &[LinkSpan {
                start: 0,
                end: 2,
                link: l(9)
            }]
        );
        assert!(!row.cells()[2].flags().contains(CellFlags::HYPERLINK));
        let mut refuse = |_: HyperlinkId| Err(());
        assert_eq!(
            Grid::from_parts(&parts(&styles, &[], &act), &mut refuse).unwrap_err(),
            GridError::Link
        );
    }

    #[test]
    fn grapheme_tails_are_cut_to_the_local_cap() {
        let styles = [Style::DEFAULT];
        let g = Cell::new(Some('e'), StyleId(0), CellFlags::GRAPHEME);
        let r = Row::from_parts(
            vec![g, Cell::EMPTY, Cell::EMPTY],
            false,
            LineAttr::Single,
            vec![(0, "\u{301}".repeat(10))],
            vec![],
            vec![],
        )
        .unwrap();
        let act = [r];
        let mut p = parts(&styles, &[], &act);
        p.max_codepoints = 4;
        let grid = Grid::from_parts(&p, &mut ok).unwrap();
        grid.check().unwrap();
        let tail = grid.active_row(0).unwrap().row().grapheme_tail(0).unwrap();
        assert_eq!(tail.chars().count(), 3);
    }
}
