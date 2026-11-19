//! Resize: truncate-and-pad for the alternate screen, reflow for the primary
//! (spec section 6, "Resize and reflow").
//!
//! Interpretation notes (where section 6 leaves room):
//! - Positions inside a logical line (cursor, saved cursor, marks, the old
//!   top of the active area) are kept as an offset into the line's content
//!   with wrap spacers removed. Without wrap spacers this is exactly rule 4's
//!   `row_in_line * old_cols + col`; with them, it keeps the cursor on the
//!   same character instead of drifting by one per removed spacer.
//! - Rule 2's cursor protection keeps the cell under the cursor as well, so
//!   the cursor always lands inside its line after rewrap.
//! - Rule 5's "blank rows below the cursor, from the bottom" removes only
//!   the contiguous run of blank rows at the bottom: blank lines between
//!   content stay.
//! - When the rows below the cursor alone exceed the new height, the active
//!   area starts at the cursor row and the rows below the new bottom are
//!   dropped (the cursor row is kept in the active area).
//! - A width of 1 column cannot hold a wide character: it is kept as a
//!   one-column cell with the same cluster, style and flags (no `WIDE`, no
//!   spacer), so no text is lost. It stays one column wide when the width
//!   grows again (spec 6 rule 3).
//! - When the width does not change, rows are not rewrapped (rule 3 is the
//!   identity then) and keep their line attributes; only rule 5 applies.
//! - Rule 8 (live prompt, ADR 0133): see [`live_prompt_start`]. Marks below
//!   the cursor row never end a live prompt: erasing keeps a row's marks,
//!   so there they can only be left from earlier content.

use std::collections::VecDeque;

use super::cell::{Cell, CellFlags};
use super::ops::{Anchor, ReflowMark};
use super::{Grid, HyperlinkId, LinkSpan, PromptKind, PromptMark, Row, Size};

/// One logical line with wrap spacers removed. Side-table data is kept
/// sparse so that a long line costs about what its rows cost.
#[derive(Default)]
struct Line {
    cells: Vec<Cell>,
    /// `(content index, tail)`, sorted.
    tails: Vec<(usize, Box<str>)>,
    /// `(start, end, link)` over content indices, sorted, non-overlapping.
    links: Vec<(usize, usize, HyperlinkId)>,
    /// `(content index, mark)`.
    marks: Vec<(usize, PromptMark)>,
    /// Queries resolved after layout: `(query id, content index)`.
    queries: Vec<(usize, usize)>,
    /// Minimum length kept by trimming (cursor protection).
    keep: usize,
}

/// Query id of the old first active row (anchors use their index).
const TOP_QUERY: usize = usize::MAX;

/// Query ids from here up are reflow marks (`MARK_QUERY + index`).
const MARK_QUERY: usize = usize::MAX / 2;

impl Line {
    /// Appends one old row (its cells and side-table data).
    fn push_row(&mut self, mut row: Row, row_queries: &[(usize, u16)]) {
        let marks = row.take_marks();
        let cells = row.cells();
        // Content index of each old column (wrap spacers map to the next
        // content cell).
        let base = self.cells.len();
        let mut idx_of = Vec::with_capacity(cells.len() + 1);
        let mut k = base;
        for c in cells {
            idx_of.push(k);
            if !c.flags().contains(CellFlags::WRAP_SPACER) {
                k += 1;
            }
        }
        idx_of.push(k);
        let at = |col: u16| idx_of[usize::from(col).min(cells.len())];
        for &(q, col) in row_queries {
            self.queries.push((q, at(col)));
        }
        for m in marks {
            self.marks.push((at(m.col), m));
        }
        for (col, tail) in row.graphemes() {
            let i = usize::from(col);
            if cells
                .get(i)
                .is_some_and(|c| !c.flags().contains(CellFlags::WRAP_SPACER))
            {
                self.tails.push((idx_of[i], Box::from(tail)));
            }
        }
        for s in row.hyperlink_spans() {
            for col in s.start..s.end {
                let i = usize::from(col);
                if cells
                    .get(i)
                    .is_none_or(|c| c.flags().contains(CellFlags::WRAP_SPACER))
                {
                    continue;
                }
                let ci = idx_of[i];
                match self.links.last_mut() {
                    Some(l) if l.2 == s.link && l.1 == ci => l.1 = ci + 1,
                    _ => self.links.push((ci, ci + 1, s.link)),
                }
            }
        }
        self.cells.extend(
            cells
                .iter()
                .filter(|c| !c.flags().contains(CellFlags::WRAP_SPACER))
                .copied(),
        );
    }

    /// Rule 2: drops trailing `Cell::EMPTY` cells, never below `keep`.
    fn trim(&mut self) {
        let mut n = self.cells.len();
        while n > self.keep && self.cells[n - 1] == Cell::EMPTY {
            n -= 1;
        }
        self.cells.truncate(n);
        // EMPTY cells carry no flags, so no tail or link is cut.
    }
}

/// Lays out `line` at `cols` columns (rule 3) and appends the rows to `out`.
/// Returns the row index (into `out`) and column of each query.
fn layout(line: Line, cols: usize, out: &mut Vec<Row>) -> Vec<(usize, usize, usize)> {
    let base = out.len();
    let n = line.cells.len();
    let mut starts: Vec<usize> = Vec::new();
    let mut rows_cells: Vec<Vec<Cell>> = Vec::new();
    let mut k = 0;
    if n == 0 {
        starts.push(0);
        rows_cells.push(Vec::new());
    }
    while k < n {
        starts.push(k);
        let mut rc = Vec::with_capacity(cols);
        while k < n && rc.len() < cols {
            let c = line.cells[k];
            let f = c.flags();
            let paired = f.contains(CellFlags::WIDE)
                && line
                    .cells
                    .get(k + 1)
                    .is_some_and(|s| s.flags().contains(CellFlags::SPACER));
            if paired {
                if cols == 1 {
                    // Can never fit: the cluster is kept in one column
                    // (spec 6 rule 3), so no text is lost. It occupies two
                    // content indices; `pos` clamps both to column 0.
                    rc.push(Cell::new(
                        c.ch(),
                        c.style_id(),
                        f.difference(CellFlags::WIDE),
                    ));
                    k += 2;
                    continue;
                }
                if rc.len() + 1 == cols {
                    // Would start in the last column: wrap spacer.
                    rc.push(Cell::new(None, c.style_id(), CellFlags::WRAP_SPACER));
                    break;
                }
                rc.push(c);
                rc.push(line.cells[k + 1]);
                k += 2;
                continue;
            }
            if f.contains(CellFlags::WIDE) || f.contains(CellFlags::SPACER) {
                // A broken pair cannot occur in a valid grid; store a blank.
                rc.push(Cell::blank(c.style_id()));
            } else {
                rc.push(c);
            }
            k += 1;
        }
        rows_cells.push(rc);
    }
    let nrows = rows_cells.len();
    let row_of = |k: usize| starts.partition_point(|&s| s <= k).saturating_sub(1);
    let pos = |k: usize| {
        let r = row_of(k);
        (r, (k - starts[r]).min(cols - 1))
    };
    // Distribute side-table data to rows.
    let mut graphemes: Vec<Vec<(u16, Box<str>)>> = vec![Vec::new(); nrows];
    let mut links: Vec<Vec<LinkSpan>> = vec![Vec::new(); nrows];
    let mut marks: Vec<Vec<PromptMark>> = vec![Vec::new(); nrows];
    for (k, tail) in line.tails {
        if k < n {
            let (r, c) = pos(k);
            graphemes[r].push((c as u16, tail));
        }
    }
    for (s, e, link) in line.links {
        let e = e.min(n);
        let mut k = s;
        while k < e {
            let (r, c) = pos(k);
            let row_end = starts.get(r + 1).copied().unwrap_or(n).min(e);
            let len = (row_end - k).min(cols - c);
            if len == 0 {
                break;
            }
            links[r].push(LinkSpan {
                start: c as u16,
                end: (c + len) as u16,
                link,
            });
            // Normally `k + len == row_end`; at one column a wide pair is
            // two content indices in one cell, so continue on the next row.
            k = row_end;
        }
    }
    for (k, mut m) in line.marks {
        let (r, c) = if k < n {
            pos(k)
        } else {
            let r = nrows - 1;
            (r, (k - starts[r]).min(cols - 1))
        };
        m.col = c as u16;
        marks[r].push(m);
    }
    let queries = line
        .queries
        .iter()
        .map(|&(q, k)| {
            if q == TOP_QUERY && k >= n && n > 0 {
                // The old top row held only trimmed blanks: start after it.
                (q, base + nrows, 0)
            } else if k < n {
                let (r, c) = pos(k);
                (q, base + r, c)
            } else {
                let r = nrows - 1;
                (q, base + r, (k - starts[r]).min(cols - 1))
            }
        })
        .collect();
    for (i, cells) in rows_cells.into_iter().enumerate() {
        out.push(Row::assemble(
            cols as u16,
            cells,
            std::mem::take(&mut graphemes[i]),
            std::mem::take(&mut links[i]),
            std::mem::take(&mut marks[i]),
            i + 1 < nrows,
        ));
    }
    queries
}

/// Rule 8: the active row where the live prompt starts, if the cursor is in
/// one. `active` are the active rows in order and `cursor` the cursor's
/// (active row, column).
///
/// The prompt is live when the newest `OSC 133 ; A` at or before the cursor
/// lies in the active area and no `C` or `D` follows it up to the cursor's
/// row, and the
/// shell is known to mark input starts: a `B` arrived after that `A`, or
/// before it anywhere in `history` or the active area (the shell may be
/// between the two, redrawing its prompt; an `ED` while it redraws can also
/// erase the `B` it wrote last). Such a shell is reading a command line,
/// which it redraws itself on `SIGWINCH` starting from where it left the
/// cursor and counting rows as it drew them. A shell that sends only `A`
/// gives no way to tell its prompt from a command's output, so its lines
/// reflow. Marks of one row are kept in arrival order.
fn live_prompt_start(
    history: &[Row],
    active: &[Row],
    cursor: Option<(usize, u16)>,
) -> Option<usize> {
    let (cursor_row, cursor_col) = cursor?;
    let mut start: Option<(usize, usize)> = None;
    for (r, row) in active.iter().enumerate().take(cursor_row + 1) {
        for (k, m) in row.prompt_marks().iter().enumerate() {
            if m.kind == PromptKind::PromptStart && (r < cursor_row || m.col <= cursor_col) {
                start = Some((r, k));
            }
        }
    }
    let (p, pk) = start?;
    let is_b = |m: &PromptMark| m.kind == PromptKind::CommandStart;
    let mut input = history
        .iter()
        .chain(&active[..p])
        .any(|r| r.prompt_marks().iter().any(is_b))
        || active[p].prompt_marks()[..pk].iter().any(is_b);
    for (r, row) in active.iter().enumerate().skip(p) {
        let skip = if r == p { pk + 1 } else { 0 };
        for m in row.prompt_marks().iter().skip(skip) {
            match m.kind {
                PromptKind::CommandStart => input = true,
                // Below the cursor a mark can only be stale (erasing keeps
                // a row's marks); up to it, an output or end mark means a
                // command ran after this prompt.
                PromptKind::OutputStart | PromptKind::CommandEnd if r <= cursor_row => {
                    return None;
                }
                _ => {}
            }
        }
    }
    input.then_some(p)
}

impl Grid {
    /// Puts the ring in logical order (`top == 0`).
    pub(super) fn linearize(&mut self) {
        let t = self.top;
        self.active.rotate_left(t);
        self.top = 0;
    }

    /// Alternate screen (never reflows):
    /// - width: every row is cut or padded; a wide character whose spacer
    ///   would fall outside becomes a blank; wrap flags are cleared;
    /// - height: rows are removed from, or blank rows added at, the bottom;
    ///   if the cursor row would fall outside, rows are removed from the top
    ///   instead, as many as needed; nothing goes to scrollback;
    /// - anchors move with their rows and are clamped by the caller.
    pub(super) fn resize_truncate(
        &mut self,
        size: Size,
        anchors: &mut [Anchor],
        marks: &mut [ReflowMark],
    ) {
        self.linearize();
        let mut removed_top = 0usize;
        if size.cols != self.size.cols {
            for r in &mut self.active {
                r.truncate_or_pad(size.cols);
                r.set_wrapped(false);
            }
        }
        let old_rows = self.active.len();
        let new_rows = usize::from(size.rows);
        if new_rows < old_rows {
            let cursor = anchors
                .first()
                .map_or(0, |a| usize::from(a.row).min(old_rows - 1));
            let from_top = (cursor + 1)
                .saturating_sub(new_rows)
                .min(old_rows - new_rows);
            self.active.drain(..from_top);
            self.active.truncate(new_rows);
            for a in anchors.iter_mut() {
                a.row = a.row.saturating_sub(from_top as u16);
            }
            removed_top = from_top;
        } else {
            self.active.resize_with(new_rows, || Row::new(size.cols));
        }
        self.active.shrink_to_fit();
        let new_rows = new_rows as i64;
        for m in marks.iter_mut() {
            m.row -= removed_top as i64;
            m.alive = m.alive && (0..new_rows).contains(&m.row);
            m.col = m.col.min(size.cols - 1);
        }
    }

    /// Primary screen: rules 1 to 7 of spec section 6.
    pub(super) fn resize_reflow(
        &mut self,
        size: Size,
        anchors: &mut [Anchor],
        marks: &mut [ReflowMark],
    ) {
        self.linearize();
        let old_cols = self.size.cols;
        let new_cols = usize::from(size.cols);
        let new_rows = usize::from(size.rows);
        let hist_len = self.history.len();
        let old_active = self.active.len();
        // Anchor positions as absolute (row, col) in the old row space.
        let abs: Vec<(usize, u16)> = anchors
            .iter()
            .map(|a| {
                (
                    hist_len + usize::from(a.row).min(old_active - 1),
                    a.col.min(old_cols - 1),
                )
            })
            .collect();
        // Marks as absolute rows in the old row space, sorted, so the
        // per-row loop below walks them once.
        let total_old = hist_len + old_active;
        let mark_abs: Vec<Option<(usize, u16)>> = marks
            .iter()
            .map(|m| {
                let r = hist_len as i64 + m.row;
                (m.alive && r >= 0 && (r as usize) < total_old)
                    .then(|| (r as usize, m.col.min(old_cols - 1)))
            })
            .collect();
        let mut mark_order: Vec<usize> = (0..marks.len())
            .filter(|&i| mark_abs[i].is_some())
            .collect();
        mark_order.sort_by_key(|&i| mark_abs[i].map_or(0, |(r, _)| r));
        let mut mark_new: Vec<Option<(usize, usize)>> = vec![None; marks.len()];
        let old_rows: Vec<Row> = std::mem::take(&mut self.history)
            .into_iter()
            .chain(std::mem::take(&mut self.active))
            .collect();
        self.history_bytes = 0;

        // New rows, the new index of the old top row, and anchor positions.
        let mut rows: Vec<Row>;
        let mut top: usize;
        let mut new_abs: Vec<(usize, usize)> = vec![(0, 0); abs.len()];
        if usize::from(old_cols) == new_cols {
            rows = old_rows;
            top = hist_len;
            for (i, &(r, c)) in abs.iter().enumerate() {
                new_abs[i] = (r, usize::from(c));
            }
            for &i in &mark_order {
                mark_new[i] = mark_abs[i].map(|(r, c)| (r, usize::from(c)));
            }
        } else {
            let mut next_mark = 0usize;
            rows = Vec::with_capacity(old_rows.len());
            top = 0;
            let mut line = Line::default();
            let total = old_rows.len();
            // Rule 8: the live prompt is cut or padded, not rewrapped.
            let live = live_prompt_start(
                &old_rows[..hist_len],
                &old_rows[hist_len..],
                abs.first().map(|&(r, c)| (r - hist_len, c)),
            )
            .map(|p| hist_len + p);
            for (i, mut row) in old_rows.into_iter().enumerate() {
                if live.is_some_and(|p| i >= p) {
                    let r = rows.len();
                    let clamp = |c: u16| usize::from(c).min(new_cols - 1);
                    for (a, &(ar, c)) in abs.iter().enumerate() {
                        if ar == i {
                            new_abs[a] = (r, clamp(c));
                        }
                    }
                    while let Some(&m) = mark_order.get(next_mark) {
                        match mark_abs[m] {
                            Some((mr, c)) if mr == i => {
                                mark_new[m] = Some((r, clamp(c)));
                                next_mark += 1;
                            }
                            Some((mr, _)) if mr < i => next_mark += 1,
                            _ => break,
                        }
                    }
                    if i == hist_len {
                        top = r;
                    }
                    row.truncate_or_pad(size.cols);
                    row.set_wrapped(false);
                    rows.push(row);
                    continue;
                }
                if live.is_some_and(|p| i + 1 == p) {
                    // The line before the prompt ends where the prompt starts.
                    row.set_wrapped(false);
                }
                let mut q: Vec<(usize, u16)> = Vec::new();
                for (a, &(r, c)) in abs.iter().enumerate() {
                    if r == i {
                        q.push((a, c));
                    }
                }
                if i == hist_len {
                    q.push((TOP_QUERY, 0));
                }
                while let Some(&m) = mark_order.get(next_mark) {
                    match mark_abs[m] {
                        Some((r, c)) if r == i => {
                            q.push((MARK_QUERY + m, c));
                            next_mark += 1;
                        }
                        Some((r, _)) if r < i => next_mark += 1,
                        _ => break,
                    }
                }
                if let Some(&(_, c)) = q.iter().find(|(a, _)| *a == 0) {
                    // Rule 2: never trim left of (or at) the cursor.
                    let k_col = usize::from(c).min(row.cells().len());
                    let ws = row.cells()[..k_col]
                        .iter()
                        .filter(|c| c.flags().contains(CellFlags::WRAP_SPACER))
                        .count();
                    line.keep = line.cells.len() + k_col - ws + 1;
                }
                let wrapped = row.wrapped();
                line.push_row(row, &q);
                if !wrapped || i + 1 == total {
                    let mut done = std::mem::take(&mut line);
                    done.trim();
                    for (qid, r, c) in layout(done, new_cols, &mut rows) {
                        if qid == TOP_QUERY {
                            top = r;
                        } else if qid >= MARK_QUERY {
                            if let Some(slot) = mark_new.get_mut(qid - MARK_QUERY) {
                                *slot = Some((r, c));
                            }
                        } else if let Some(slot) = new_abs.get_mut(qid) {
                            *slot = (r, c);
                        }
                    }
                }
            }
            if hist_len == total {
                top = rows.len();
            }
        }
        let cursor = new_abs.first().map(|&(r, _)| r);

        // Rule 5: height.
        top = top.min(rows.len());
        let active_count = rows.len() - top;
        if active_count > new_rows {
            let mut k = active_count - new_rows;
            while k > 0
                && rows.len() > top
                && rows.last().is_some_and(Row::is_blank)
                && cursor.is_none_or(|c| rows.len() - 1 > c)
            {
                rows.pop();
                k -= 1;
            }
            top += k;
        } else if active_count < new_rows {
            let k = new_rows - active_count;
            top -= k.min(top);
        }
        if let Some(c) = cursor {
            if c < top {
                top = c;
            } else if c >= top + new_rows {
                top = c + 1 - new_rows;
            }
        }
        if rows.len() > top + new_rows {
            rows.truncate(top + new_rows);
            if let Some(last) = rows.last_mut() {
                last.set_wrapped(false);
            }
        }
        while rows.len() < top + new_rows {
            rows.push(Row::new(size.cols));
        }
        for (a, &(r, c)) in anchors.iter_mut().zip(&new_abs) {
            a.row = u16::try_from(r.saturating_sub(top)).unwrap_or(u16::MAX);
            a.col = u16::try_from(c).unwrap_or(u16::MAX);
        }
        let kept = top + new_rows;
        self.active = rows.split_off(top);
        self.active.shrink_to_fit();
        self.history = VecDeque::from(rows);
        self.history_bytes = self.history.iter().map(Self::history_row_cost).sum();
        // Rule 6: caps after reflow.
        let _ = self.enforce_history_caps();
        self.first_id = 0;
        // Row ids restart in the new epoch: rows not held (a mirror's) can
        // no longer be paged in or named.
        self.omitted = 0;
        let hist_after = self.history.len() as i64;
        for (m, new) in marks.iter_mut().zip(mark_new) {
            match new {
                Some((r, c)) if r < kept => {
                    m.row = r as i64 - top as i64;
                    m.col = u16::try_from(c).unwrap_or(u16::MAX).min(size.cols - 1);
                    m.alive = m.row >= -hist_after;
                }
                _ => m.alive = false,
            }
        }
    }
}
