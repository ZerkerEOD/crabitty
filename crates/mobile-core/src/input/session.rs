//! [`SessionInput`]: the per-session input state MTERM keeps in
//! `term::Attached::input`, and the read accessors MTERM's renderer glue
//! uses (pre-edit, scroll position, selection and search highlights,
//! font size).
//!
//! Lock order: this module never takes a pane's terminal lock while
//! holding [`SessionInput`]'s own lock, so MTERM may call the accessors
//! below with the terminal locked.

// The accessors and the OSC 52 entry are seams MTERM calls (its renderer
// glue and update loop); until it does, only the tests use some of them.
#![allow(dead_code)]

use std::sync::{Arc, Mutex, MutexGuard, Weak};

use crabitty_core::Pane;
use crabitty_core::search::{Searcher, ViewRows};
use crabitty_core::selection::Selection;
use crabitty_render::{Highlight, Preedit, Span};
use crabitty_vt_core::Terminal;
use crabitty_vt_core::grid::RowId;

use crate::api::ctx::Ctx;
use crate::api::{ClipboardRequest, Osc52Policy, Rect, SelectionInfo, TerminalEvents};

/// The largest OSC 52 write offered to the shell, in bytes; larger ones
/// are dropped (our choice: a phone clipboard is for text a person
/// reads).
pub(crate) const MAX_CLIPBOARD_BYTES: usize = 1 << 20;

/// Font size bounds in points (5.5).
pub(crate) const FONT_RANGE: (f32, f32) = (6.0, 32.0);

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A pane's identity while it lives (the address of its engine).
pub(crate) fn pane_key(p: &Pane) -> usize {
    Arc::as_ptr(p.terminal()) as usize
}

/// A callback to make once the locks are released.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Emit {
    Selection(Option<SelectionInfo>),
    Cursor(Rect),
    /// The text, and whether the policy is Allow (written without asking).
    Clipboard(String, bool),
}

/// A selection of one pane in one geometry epoch.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PaneSelection {
    pub pane: usize,
    pub epoch: u64,
    pub sel: Selection,
}

/// A running search of one pane.
#[derive(Debug)]
pub(crate) struct SearchRun {
    pub pane: usize,
    pub query: String,
    pub searcher: Searcher,
}

#[derive(Debug, Default)]
pub(crate) struct Inner {
    /// The IME composition shown at the cursor (never sent).
    pub preedit: Option<Preedit>,
    /// The view's top row while scrolled back (pane, row); `None`
    /// follows the output.
    pub scroll_top: Option<(usize, RowId)>,
    /// Scroll gesture remainder in lines.
    pub scroll_accum: f32,
    pub selection: Option<PaneSelection>,
    pub search: Option<SearchRun>,
    /// The font size asked for, not yet taken by MTERM.
    pub font_pending: Option<f32>,
    pub font_size: Option<f32>,
    /// An `on_clipboard` request waits for `allow_clipboard`.
    pub clipboard_pending: bool,
}

/// What became of an OSC 52 write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipboardOutcome {
    /// `on_clipboard` fired (policy Ask or Allow).
    Offered,
    /// Dropped: policy Never, empty, or larger than 1 MiB.
    Refused,
    /// Dropped: an earlier request is still unanswered.
    Busy,
}

/// Per-session input state (composition, scroll position, selection,
/// search, the outstanding clipboard request). `Default + Send + Sync`.
///
/// MTERM builds it with [`SessionInput::new`] at attach time, so OSC 52
/// writes follow the settings and the shell's [`TerminalEvents`] get the
/// selection, cursor and clipboard callbacks. A `Default` value has no
/// callbacks and uses the policy Ask.
#[derive(Default)]
pub struct SessionInput {
    ctx: Option<Weak<Ctx>>,
    events: Mutex<Option<Arc<dyn TerminalEvents>>>,
    policy: Mutex<Option<Osc52Policy>>,
    inner: Mutex<Inner>,
}

impl std::fmt::Debug for SessionInput {
    // Content (pre-edit, clipboard text, queries) is never printed.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionInput").finish_non_exhaustive()
    }
}

impl SessionInput {
    /// The state of a new attachment: the settings come from `ctx`, the
    /// callbacks go to `events`.
    pub fn new(ctx: &Arc<Ctx>, events: Arc<dyn TerminalEvents>) -> Self {
        Self {
            ctx: Some(Arc::downgrade(ctx)),
            events: Mutex::new(Some(events)),
            ..Self::default()
        }
    }

    /// Replaces the callbacks (MTERM, when it builds `Attached` before the
    /// shell's events are known).
    pub fn set_events(&self, events: Arc<dyn TerminalEvents>) {
        *lock(&self.events) = Some(events);
    }

    /// A fixed OSC 52 policy instead of the settings (tests).
    #[cfg(test)]
    pub(crate) fn set_policy(&self, p: Osc52Policy) {
        *lock(&self.policy) = Some(p);
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, Inner> {
        lock(&self.inner)
    }

    /// Makes the callbacks, with no lock of this module held.
    pub(crate) fn emit(&self, emits: Vec<Emit>) {
        if emits.is_empty() {
            return;
        }
        let Some(events) = lock(&self.events).clone() else {
            return;
        };
        for e in emits {
            match e {
                Emit::Selection(s) => events.on_selection(s),
                Emit::Cursor(r) => events.on_cursor(r),
                Emit::Clipboard(text, allowed) => {
                    events.on_clipboard(ClipboardRequest { text, allowed });
                }
            }
        }
    }

    /// Emits the callbacks of an operation and returns its result.
    pub(crate) fn finish<R>(&self, r: Option<(R, Vec<Emit>)>) -> Option<R> {
        let (r, emits) = r?;
        self.emit(emits);
        Some(r)
    }

    // ------------------------------------------------------------ IME

    /// The composition changed; `cursor` counts `char`s, clamped.
    pub(crate) fn compose(&self, preedit: &str, cursor: u32) {
        let mut inner = self.lock();
        if preedit.is_empty() {
            inner.preedit = None;
            return;
        }
        // The desktop's rule: control characters are not drawn, and the
        // caret only stands when nothing was removed.
        let had_controls = preedit.chars().any(char::is_control);
        let text: String = preedit.chars().filter(|c| !c.is_control()).collect();
        let n = text.chars().count();
        let at = usize::try_from(cursor).unwrap_or(usize::MAX).min(n);
        let caret = text.char_indices().nth(at).map_or(text.len(), |(b, _)| b);
        inner.preedit = Some(Preedit {
            text,
            caret: (!had_controls).then_some(caret),
            highlight: None,
        });
    }

    pub(crate) fn end_composition(&self) {
        self.lock().preedit = None;
    }

    /// The composition to draw at the cursor (MTERM's renderer glue).
    pub fn preedit(&self) -> Option<Preedit> {
        self.lock().preedit.clone()
    }

    // ---------------------------------------------------------- view

    /// Rows the view of `pane` is scrolled back from the bottom (0: it
    /// follows the output). MTERM draws the view from here.
    pub fn scrolled_back(&self, pane: &Pane, term: &Terminal) -> u32 {
        let top = self.lock().scroll_top;
        let t = view_top(top, pane_key(pane), term);
        let bottom = term.grid().active_row_id(0).0;
        u32::try_from(bottom.saturating_sub(t.0)).unwrap_or(u32::MAX)
    }

    /// The selection highlight for the view of `pane` whose top row is
    /// `top` (`rows` by `cols`).
    pub fn selection_spans(
        &self,
        pane: &Pane,
        term: &Terminal,
        top: RowId,
        rows: u16,
        cols: u16,
    ) -> Vec<Span> {
        match current_selection(self.lock().selection, pane_key(pane), term) {
            Some(s) => s.spans(term, top, rows, cols),
            None => Vec::new(),
        }
    }

    /// Appends the search highlights for the view of `pane` scrolled back
    /// by `scrolled` rows; takes the search thread's new results first.
    pub fn search_highlights(
        &self,
        pane: &Pane,
        term: &Terminal,
        scrolled: usize,
        out: &mut Vec<Highlight>,
    ) {
        let mut inner = self.lock();
        if let Some(run) = inner.search.as_mut().filter(|r| r.pane == pane_key(pane)) {
            run.searcher.poll();
            run.searcher.highlights(&ViewRows::of(term, scrolled), out);
        }
    }

    // ------------------------------------------------------- settings

    pub(crate) fn set_font_size(&self, points: f32) {
        if !points.is_finite() {
            return;
        }
        let p = points.clamp(FONT_RANGE.0, FONT_RANGE.1);
        let mut inner = self.lock();
        inner.font_pending = Some(p);
        inner.font_size = Some(p);
    }

    /// The font size asked for since the last call (MTERM applies it to
    /// the surface; the shell persists it through the settings).
    pub fn take_font_size(&self) -> Option<f32> {
        self.lock().font_pending.take()
    }

    /// The last font size asked for in this session.
    pub fn font_size(&self) -> Option<f32> {
        self.lock().font_size
    }

    // ------------------------------------------------------ selection

    pub(crate) fn clear_selection(&self) -> ((), Vec<Emit>) {
        let had = self.lock().selection.take().is_some();
        (
            (),
            if had {
                vec![Emit::Selection(None)]
            } else {
                Vec::new()
            },
        )
    }

    pub(crate) fn search_end(&self) {
        // Dropping the searcher stops its thread.
        let run = self.lock().search.take();
        drop(run);
    }

    // ------------------------------------------------------- OSC 52

    fn osc52_policy(&self) -> Osc52Policy {
        if let Some(p) = *lock(&self.policy) {
            return p;
        }
        match self.ctx.as_ref().and_then(Weak::upgrade) {
            Some(ctx) => super::State::osc52(&ctx),
            None => Osc52Policy::Ask,
        }
    }

    /// An OSC 52 write from the program (module docs: Ask and Allow
    /// offer it to the shell, Never drops it; one at a time).
    pub(crate) fn clipboard_write(&self, data: &[u8]) -> ClipboardOutcome {
        let policy = self.osc52_policy();
        if data.is_empty() || data.len() > MAX_CLIPBOARD_BYTES || policy == Osc52Policy::Never {
            return ClipboardOutcome::Refused;
        }
        // Allow: the shell writes at once and answers nothing, so nothing
        // waits; Ask: one question at a time.
        let allowed = policy == Osc52Policy::Allow;
        if !allowed {
            let mut inner = self.lock();
            if inner.clipboard_pending {
                return ClipboardOutcome::Busy;
            }
            inner.clipboard_pending = true;
        }
        let text = String::from_utf8_lossy(data).into_owned();
        self.emit(vec![Emit::Clipboard(text, allowed)]);
        ClipboardOutcome::Offered
    }

    /// The shell answered the outstanding request.
    pub(crate) fn answer_clipboard(&self, allow: bool) {
        let _ = allow; // the shell wrote the text itself when allowed
        self.lock().clipboard_pending = false;
    }
}

/// The top row of the view of pane `key`: the scrolled-back row, kept
/// inside the history, or the first active row.
pub(crate) fn view_top(scroll_top: Option<(usize, RowId)>, key: usize, term: &Terminal) -> RowId {
    let g = term.grid();
    let bottom = g.active_row_id(0);
    if term.active_screen() != crabitty_vt_core::Screen::Primary {
        return bottom;
    }
    match scroll_top {
        Some((k, top)) if k == key => RowId(top.0.max(g.oldest_row_id().0).min(bottom.0)),
        _ => bottom,
    }
}

/// The selection, when it belongs to pane `key` and the current geometry.
pub(crate) fn current_selection(
    s: Option<PaneSelection>,
    key: usize,
    term: &Terminal,
) -> Option<Selection> {
    s.filter(|s| s.pane == key && s.epoch == term.grid().geometry_epoch())
        .map(|s| s.sel)
}
