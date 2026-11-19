//! The operations over a [`FocusedPane`] (one per `TerminalSession`
//! input method). None holds [`SessionInput`]'s lock while it takes the
//! pane's terminal lock.

use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_core::links::{self, LinkSource, OpenDecision};
use crabitty_core::search::{Query, Searcher};
use crabitty_core::selection::{GridPoint, Selection, SelectionMode};
use crabitty_render::CellHit;
use crabitty_vt_core::Terminal;
use crabitty_vt_core::grid::{RowId, RowRef};
use crabitty_vt_core::input::{
    Modifiers as VtMods, MouseButton, MouseEvent, MouseEventKind, MouseTracking, NamedKey,
};

use super::keys;
use super::session::{
    Emit, PaneSelection, SearchRun, SessionInput, current_selection, pane_key, view_top,
};
use crate::api::{
    KeyEvent, LinkInfo, PasteOutcome, Point, Rect, SearchState, SelectionHandle, SelectionInfo,
    TapOutcome,
};
use crate::term::FocusedPane;

/// Lines of a scroll gesture per mouse-wheel report (the desktop's
/// `mouse.scroll_lines` default).
pub(crate) const WHEEL_LINES: f32 = 3.0;

/// The most wheel reports or arrow keys one scroll call sends.
const MAX_SCROLL_STEPS: u32 = 1000;

/// Matches a search keeps (the desktop's `search.max_matches` default
/// order of magnitude; our choice for a phone).
pub(crate) const MAX_MATCHES: u32 = 10_000;

/// How long a new search waits for its first results before answering.
const SETTLE: Duration = Duration::from_millis(100);

/// Rows around a word or line selection searched for its ends.
const EXPAND_ROWS: u64 = 256;

/// The reason a paste or input is refused on a view-only attachment.
pub(crate) const VIEW_ONLY: &str = "This device can only view this session";

/// The reason when no pane is focused.
const NO_PANE: &str = "No terminal pane is shown";

pub(super) fn no_pane() -> PasteOutcome {
    PasteOutcome::Refused {
        reason: NO_PANE.to_owned(),
    }
}

/// The search thread's waker: results are polled when the shell asks
/// and when MTERM draws, so nothing needs waking.
struct NoWake;

impl crabitty_core::Waker for NoWake {
    fn wake(&self) {}
}

fn after_typing(input: &SessionInput) {
    let mut inner = input.lock();
    inner.scroll_top = None;
    inner.scroll_accum = 0.0;
}

fn write(fp: &FocusedPane<'_>, out: Vec<u8>) {
    if !out.is_empty() {
        fp.pane.write(out);
    }
}

// ----------------------------------------------------------------- keys

pub(crate) fn key(input: &SessionInput, fp: &FocusedPane<'_>, event: &KeyEvent) -> bool {
    if fp.read_only || input.lock().preedit.is_some() {
        return false;
    }
    let Some(ev) = keys::translate(event) else {
        return false;
    };
    let mut out = Vec::new();
    let wrote = keys::encode(&mut fp.pane.lock(), &ev, &mut out);
    write(fp, out);
    if wrote && !event.release {
        after_typing(input);
    }
    wrote
}

pub(crate) fn text(input: &SessionInput, fp: &FocusedPane<'_>, text: &str) {
    input.end_composition();
    if fp.read_only || text.is_empty() {
        return;
    }
    let mut out = Vec::new();
    keys::commit_bytes(&mut fp.pane.lock(), text, &mut out);
    if !out.is_empty() {
        write(fp, out);
        after_typing(input);
    }
}

pub(crate) fn delete_backward(input: &SessionInput, fp: &FocusedPane<'_>, chars: u32) {
    if fp.read_only || chars == 0 {
        return;
    }
    let ev = keys::plain(NamedKey::Backspace);
    let mut out = Vec::new();
    {
        let mut t = fp.pane.lock();
        for _ in 0..chars.min(keys::MAX_DELETE) {
            keys::encode(&mut t, &ev, &mut out);
        }
    }
    write(fp, out);
    after_typing(input);
}

/// The IME candidate rectangle: the cursor cell.
pub(crate) fn cursor_rect(_input: &SessionInput, fp: &FocusedPane<'_>) -> Option<Rect> {
    let c = fp.pane.lock().cursor();
    let g = &fp.geometry;
    let [x, y, w, h] = g.cell_rect(
        c.col.min(g.grid.cols.saturating_sub(1)),
        c.row.min(g.grid.rows.saturating_sub(1)),
    );
    Some(Rect {
        x: x as f32,
        y: y as f32,
        w: w as f32,
        h: h as f32,
    })
}

// ---------------------------------------------------------------- paste

/// Lines a paste spans ("Paste N lines?").
pub(crate) fn paste_lines(text: &str) -> u32 {
    u32::try_from(text.lines().count()).unwrap_or(u32::MAX)
}

/// The paste rules (5.5): refused on a view-only attachment; with
/// bracketed paste (mode 2004) sent at once; otherwise text with a line
/// break asks first (`NeedsConfirm`), unless `confirmed`. vt-core removes
/// the control characters (except tab and line ends) and brackets or
/// turns LF into CR, as on the desktop; `CR LF` is one line end.
pub(crate) fn paste(
    input: &SessionInput,
    fp: &FocusedPane<'_>,
    text: &str,
    confirmed: bool,
) -> PasteOutcome {
    if fp.read_only {
        return PasteOutcome::Refused {
            reason: VIEW_ONLY.to_owned(),
        };
    }
    let text = text.replace("\r\n", "\n");
    if text.is_empty() {
        return PasteOutcome::Sent;
    }
    let mut out = Vec::new();
    {
        let t = fp.pane.lock();
        let multi = text.contains(['\n', '\r']);
        if multi && !confirmed && !t.input_modes().bracketed_paste {
            return PasteOutcome::NeedsConfirm {
                lines: paste_lines(&text),
            };
        }
        t.encode_paste(&text, &mut out);
    }
    write(fp, out);
    after_typing(input);
    PasteOutcome::Sent
}

// ---------------------------------------------------------- scrolling

/// One-finger vertical drag (5.5): mouse-wheel reports when the program
/// reports the mouse (one per three lines); arrow keys on the alternate
/// screen without mouse reporting (one per line; our choice, whatever
/// mode 1007 says); otherwise the scrollback. A view-only attachment
/// only scrolls the scrollback.
pub(crate) fn scroll(input: &SessionInput, fp: &FocusedPane<'_>, pixels: f32) {
    if !pixels.is_finite() || pixels == 0.0 {
        return;
    }
    let ch = f32::from(fp.geometry.cell_height.max(1));
    let key = pane_key(fp.pane);
    let (accum, scroll_top) = {
        let mut inner = input.lock();
        inner.scroll_accum = (inner.scroll_accum + pixels / ch).clamp(-1e6, 1e6);
        (inner.scroll_accum, inner.scroll_top)
    };
    let mut t = fp.pane.lock();
    let modes = t.input_modes();
    let report = !fp.read_only && modes.mouse_tracking != MouseTracking::Off;
    let arrows = !fp.read_only && !report && modes.alternate_screen;
    if report || arrows {
        let unit = if report { WHEEL_LINES } else { 1.0 };
        let steps = (accum / unit).trunc();
        if steps == 0.0 {
            return;
        }
        let n = (steps.abs() as u32).min(MAX_SCROLL_STEPS);
        let mut out = Vec::new();
        if report {
            let g = &fp.geometry;
            let ev = MouseEvent {
                kind: MouseEventKind::Press,
                button: Some(if steps > 0.0 {
                    MouseButton::WheelUp
                } else {
                    MouseButton::WheelDown
                }),
                col: g.grid.cols / 2,
                row: g.grid.rows / 2,
                pixel: (
                    u32::from(g.grid.cols / 2) * u32::from(g.cell_width),
                    u32::from(g.grid.rows / 2) * u32::from(g.cell_height),
                ),
                mods: VtMods::NONE,
            };
            for _ in 0..n {
                t.encode_mouse(&ev, &mut out);
            }
            t.take_replies(&mut out);
        } else {
            let k = keys::plain(if steps > 0.0 {
                NamedKey::Up
            } else {
                NamedKey::Down
            });
            for _ in 0..n {
                keys::encode(&mut t, &k, &mut out);
            }
        }
        drop(t);
        input.lock().scroll_accum -= steps * unit;
        write(fp, out);
        return;
    }
    if modes.alternate_screen {
        drop(t);
        input.lock().scroll_accum = 0.0;
        return;
    }
    let lines = accum.trunc();
    if lines == 0.0 {
        return;
    }
    let g = t.grid();
    let bottom = g.active_row_id(0).0;
    let current = bottom - view_top(scroll_top, key, &t).0;
    let hist = g.history_len() as i64;
    let back = (current as i64 + lines as i64).clamp(0, hist) as u64;
    drop(t);
    let mut inner = input.lock();
    inner.scroll_accum -= lines;
    inner.scroll_top = (back > 0).then(|| (key, RowId(bottom - back)));
}

// ---------------------------------------------------------------- taps

fn hit(fp: &FocusedPane<'_>, at: Point) -> CellHit {
    fp.geometry.cell_at(f64::from(at.x), f64::from(at.y))
}

/// Tap (5.5): a click when the program reports the mouse; otherwise the
/// link sheet when it hits a link, or the keyboard. A tap clears the
/// selection. A view-only attachment sends no click and shows no
/// keyboard.
pub(crate) fn tap(
    input: &SessionInput,
    fp: &FocusedPane<'_>,
    at: Point,
) -> (TapOutcome, Vec<Emit>) {
    let ((), emits) = input.clear_selection();
    let h = hit(fp, at);
    if !fp.read_only {
        let mut t = fp.pane.lock();
        if t.input_modes().mouse_tracking != MouseTracking::Off {
            let mut out = Vec::new();
            for kind in [MouseEventKind::Press, MouseEventKind::Release] {
                let ev = MouseEvent {
                    kind,
                    button: Some(MouseButton::Left),
                    col: h.col,
                    row: h.row,
                    pixel: h.pixel,
                    mods: VtMods::NONE,
                };
                t.encode_mouse(&ev, &mut out);
            }
            t.take_replies(&mut out);
            drop(t);
            write(fp, out);
            return (TapOutcome::SentToProgram, emits);
        }
    }
    let outcome = match link_at(input, fp, at) {
        Some(link) => TapOutcome::Link { link },
        None if fp.read_only => TapOutcome::Nothing,
        None => TapOutcome::ShowKeyboard,
    };
    (outcome, emits)
}

// ---------------------------------------------------------------- links

/// The link policy (5.5, 15.2 P12): the sheet always shows the full
/// target (never only the visible text), so it is the confirmation; only
/// targets the desktop policy would open in a browser or mail client
/// (`http`, `https`, `mailto`) are openable; `file:`, `ftp:`, session
/// links, plugin schemes and malformed targets are copy-only.
pub(crate) fn link_policy(target: &str, explicit: bool) -> LinkInfo {
    let scheme = target
        .split_once(':')
        .map(|(s, _)| s.to_ascii_lowercase())
        .unwrap_or_default();
    let web = matches!(scheme.as_str(), "http" | "https" | "mailto");
    let openable = web
        && !links::is_session_link(target)
        && matches!(
            links::resolve_with(target, None, &[]),
            OpenDecision::Open(_)
        );
    LinkInfo {
        url: target.to_owned(),
        openable,
        explicit,
    }
}

fn view_rows<'t>(t: &'t Terminal, top: RowId) -> Vec<RowRef<'t>> {
    let g = t.grid();
    (0..u64::from(g.size().rows))
        .map_while(|i| g.row_by_id(RowId(top.0 + i)))
        .collect()
}

/// The OSC 8 link or detected URL under `at`.
pub(crate) fn link_at(input: &SessionInput, fp: &FocusedPane<'_>, at: Point) -> Option<LinkInfo> {
    let scroll_top = input.lock().scroll_top;
    let h = hit(fp, at);
    let t = fp.pane.lock();
    let top = view_top(scroll_top, pane_key(fp.pane), &t);
    let rows = view_rows(&t, top);
    let link = links::link_at(&t, &rows, usize::from(h.row), h.col, true)?;
    Some(link_policy(
        &link.target,
        matches!(link.source, LinkSource::Osc8(_)),
    ))
}

// ------------------------------------------------------------ selection

/// The resolved ends of `sel`: the boundary before the first selected
/// cell and after the last (word and line expansion done by the core).
pub(crate) fn resolved(sel: &Selection, t: &Terminal) -> Option<(GridPoint, GridPoint)> {
    if sel.is_empty(t) {
        return None;
    }
    let (lo, hi) = if sel.anchor <= sel.head {
        (sel.anchor, sel.head)
    } else {
        (sel.head, sel.anchor)
    };
    if sel.mode == SelectionMode::Cells {
        return Some((lo, hi));
    }
    let g = t.grid();
    let size = g.size();
    let newest = g.active_row_id(size.rows.saturating_sub(1)).0;
    let top = lo
        .row
        .0
        .saturating_sub(EXPAND_ROWS)
        .max(g.oldest_row_id().0);
    let bottom = (hi.row.0 + EXPAND_ROWS).min(newest).max(top);
    let rows = u16::try_from(bottom - top + 1).unwrap_or(u16::MAX);
    let spans = sel.spans(t, RowId(top), rows, size.cols);
    let (first, last) = (spans.first()?, spans.last()?);
    Some((
        GridPoint {
            row: RowId(top + u64::from(first.row)),
            col: first.start,
        },
        GridPoint {
            row: RowId(top + u64::from(last.row)),
            col: last.end,
        },
    ))
}

/// The handles of `sel` in surface pixels for the view starting at `top`
/// (module docs: start at the top of its row, end at the bottom of its
/// row; rows outside the view give points outside the surface).
pub(crate) fn selection_info(
    sel: &Selection,
    t: &Terminal,
    top: RowId,
    fp: &FocusedPane<'_>,
) -> Option<SelectionInfo> {
    let (s, e) = resolved(sel, t)?;
    let g = &fp.geometry;
    let (cw, ch) = (f64::from(g.cell_width), f64::from(g.cell_height));
    let (ox, oy) = (f64::from(g.origin.0), f64::from(g.origin.1));
    let row_y = |r: RowId| (r.0 as i64 - top.0 as i64) as f64 * ch + oy;
    let text = sel.text(t, true);
    Some(SelectionInfo {
        start: Point {
            x: (ox + f64::from(s.col) * cw) as f32,
            y: row_y(s.row) as f32,
        },
        end: Point {
            x: (ox + f64::from(e.col) * cw) as f32,
            y: (row_y(e.row) + ch) as f32,
        },
        chars: u32::try_from(text.chars().count()).unwrap_or(u32::MAX),
    })
}

/// Stores `sel` (or clears) and reports the handles.
fn set_selection(
    input: &SessionInput,
    fp: &FocusedPane<'_>,
    make: impl FnOnce(&Terminal, RowId, Option<Selection>) -> Option<Selection>,
) -> ((), Vec<Emit>) {
    let key = pane_key(fp.pane);
    let (scroll_top, current) = {
        let inner = input.lock();
        (inner.scroll_top, inner.selection)
    };
    let (stored, info) = {
        let t = fp.pane.lock();
        let top = view_top(scroll_top, key, &t);
        let current = current_selection(current, key, &t);
        let sel = make(&t, top, current);
        let info = sel.and_then(|s| selection_info(&s, &t, top, fp));
        let stored = sel.filter(|_| info.is_some()).map(|sel| PaneSelection {
            pane: key,
            epoch: t.grid().geometry_epoch(),
            sel,
        });
        (stored, info)
    };
    input.lock().selection = stored;
    ((), vec![Emit::Selection(info)])
}

fn point_in_view(fp: &FocusedPane<'_>, top: RowId, at: Point) -> (CellHit, RowId) {
    let h = hit(fp, at);
    (h, RowId(top.0 + u64::from(h.row)))
}

/// Long press: the word at `at`.
pub(crate) fn long_press(input: &SessionInput, fp: &FocusedPane<'_>, at: Point) -> ((), Vec<Emit>) {
    set_selection(input, fp, |_, top, _| {
        let (h, row) = point_in_view(fp, top, at);
        Some(Selection::new(
            GridPoint { row, col: h.col },
            SelectionMode::Words,
        ))
    })
}

/// Double tap: the word at `at`; on a word already selected, its line
/// (following soft wraps).
pub(crate) fn double_tap(input: &SessionInput, fp: &FocusedPane<'_>, at: Point) -> ((), Vec<Emit>) {
    set_selection(input, fp, |t, top, current| {
        let (h, row) = point_in_view(fp, top, at);
        let p = GridPoint { row, col: h.col };
        let on_word = current
            .filter(|s| s.mode == SelectionMode::Words)
            .is_some_and(|s| resolved(&s, t).is_some_and(|(a, b)| a <= p && p < b));
        let mode = if on_word {
            SelectionMode::Lines
        } else {
            SelectionMode::Words
        };
        Some(Selection::new(p, mode))
    })
}

/// A handle moved to `to`: the selection becomes character-wise between
/// the other end and the cell boundary nearest `to`.
pub(crate) fn move_handle(
    input: &SessionInput,
    fp: &FocusedPane<'_>,
    handle: SelectionHandle,
    to: Point,
) -> ((), Vec<Emit>) {
    if input.lock().selection.is_none() {
        return ((), Vec::new());
    }
    set_selection(input, fp, |t, top, current| {
        let (s, e) = resolved(&current?, t)?;
        let (h, row) = point_in_view(fp, top, to);
        let col = (h.col + u16::from(h.right_half)).min(t.grid().size().cols);
        let p = GridPoint { row, col };
        let fixed = match handle {
            SelectionHandle::Start => e,
            SelectionHandle::End => s,
        };
        Some(Selection {
            anchor: fixed,
            head: p,
            mode: SelectionMode::Cells,
        })
    })
}

pub(crate) fn select_all(input: &SessionInput, fp: &FocusedPane<'_>) -> ((), Vec<Emit>) {
    set_selection(input, fp, |t, _, _| Some(Selection::all(t)))
}

pub(crate) fn selection_text(input: &SessionInput, fp: &FocusedPane<'_>) -> Option<String> {
    let current = input.lock().selection;
    let t = fp.pane.lock();
    let sel = current_selection(current, pane_key(fp.pane), &t)?;
    let text = sel.text(&t, true);
    (!text.is_empty()).then_some(text)
}

// --------------------------------------------------------------- search

fn search_state(s: &Searcher) -> SearchState {
    let st = s.status();
    SearchState {
        matches: st.found,
        current: s
            .current_index()
            .map_or(0, |i| u32::try_from(i).unwrap_or(u32::MAX)),
        complete: st.complete,
    }
}

/// Searches the pane's history (5.5; the core's search thread, plain
/// text, smart case). A new query starts a search and waits up to
/// 100 ms for results, then selects the newest match; the same query
/// again steps to the next older (`backwards`) or newer match, wrapping.
/// The view scrolls to the current match.
pub(crate) fn search(
    input: &SessionInput,
    fp: &FocusedPane<'_>,
    query: &str,
    backwards: bool,
) -> SearchState {
    let done = SearchState {
        matches: 0,
        current: 0,
        complete: true,
    };
    if query.is_empty() {
        input.search_end();
        return done;
    }
    let key = pane_key(fp.pane);
    let (current, state) = {
        let mut inner = input.lock();
        match inner.search.as_mut() {
            Some(run) if run.pane == key && run.query == query => {
                run.searcher.poll();
                let m = run.searcher.step(!backwards, true);
                (m, search_state(&run.searcher))
            }
            _ => {
                inner.search = None;
                drop(inner);
                let q = Query {
                    text: query.to_owned(),
                    case: Default::default(),
                    regex: false,
                };
                let Ok(mut searcher) = Searcher::start(
                    Arc::clone(fp.pane.terminal()),
                    q,
                    MAX_MATCHES,
                    Arc::new(NoWake),
                ) else {
                    return done;
                };
                let deadline = Instant::now() + SETTLE;
                loop {
                    searcher.poll();
                    if searcher.is_settled() {
                        searcher.poll();
                        break;
                    }
                    if Instant::now() >= deadline {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                let m = searcher.step(!backwards, true);
                let state = search_state(&searcher);
                input.lock().search = Some(SearchRun {
                    pane: key,
                    query: query.to_owned(),
                    searcher,
                });
                (m, state)
            }
        }
    };
    if let Some(m) = current {
        reveal(input, fp, m.start.row);
    }
    state
}

/// Scrolls so `row` is in view (a third from the top), when it is not.
fn reveal(input: &SessionInput, fp: &FocusedPane<'_>, row: RowId) {
    let key = pane_key(fp.pane);
    let scroll_top = input.lock().scroll_top;
    let new_top = {
        let t = fp.pane.lock();
        if t.active_screen() != crabitty_vt_core::Screen::Primary {
            return;
        }
        let g = t.grid();
        let rows = u64::from(g.size().rows);
        let top = view_top(scroll_top, key, &t).0;
        if (top..top + rows).contains(&row.0) {
            return;
        }
        let bottom = g.active_row_id(0).0;
        let want = row.0.saturating_sub(rows / 3).max(g.oldest_row_id().0);
        (want < bottom).then_some(RowId(want))
    };
    input.lock().scroll_top = new_top.map(|t| (key, t));
}

// -------------------------------------------------------- accessibility

/// The rows shown, top to bottom, trailing spaces trimmed (14.4).
pub(crate) fn visible_text(input: &SessionInput, fp: &FocusedPane<'_>) -> String {
    let scroll_top = input.lock().scroll_top;
    let t = fp.pane.lock();
    let top = view_top(scroll_top, pane_key(fp.pane), &t);
    let mut out = String::new();
    for (i, r) in view_rows(&t, top).iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(r.text().trim_end());
    }
    out.truncate(out.trim_end_matches('\n').len());
    out
}
