//! Copy mode (spec 9.6): `prefix [` freezes the focused pane's view while
//! its mirror keeps updating below. Arrow keys (and `hjkl`), `PgUp`/`PgDn`,
//! `g`/`G`, `0`/`$` move; `v` starts a selection, `y` (or Enter) copies it
//! and leaves; `/` and `?` search forward and backward with `core::search`
//! over the mirror, `n`/`N` repeat; `q` or `Esc` leaves.
//!
//! Positions are kept as engine row ids, so the view and the selection
//! stay on their text while output scrolls the live screen below them.
//! Searching covers the history the mirror holds; fetching older history
//! pages from the daemon (6.6) is the link's business and not done here.

use crabitty_core::layout::PaneId;
use crabitty_core::search::{Query, find_all};
use crabitty_core::selection::{GridPoint, Selection, SelectionMode};
use crabitty_vt_core::Terminal;
use crabitty_vt_core::grid::RowId;
use crabitty_vt_core::input::{Key, KeyEvent, KeyEventKind, Modifiers, NamedKey};

use super::prompt::{EditOutcome, LineEdit};

/// Most matches a search collects: `search.max_matches`, never more than
/// the settings allow.
pub const MAX_MATCHES: u32 = 1_000_000;

/// What a key did in copy mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CopyOutcome {
    /// Still in copy mode.
    Stay,
    /// Leave copy mode.
    Leave,
    /// Copy this text, then leave.
    Copy(String),
}

/// A search being typed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchPrompt {
    /// The query so far.
    pub edit: LineEdit,
    /// `/` (towards newer rows) rather than `?`.
    pub forward: bool,
}

/// Copy mode on one pane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyMode {
    /// The pane.
    pub pane: PaneId,
    /// Row id shown at the top.
    top: u64,
    /// Cursor: row id and column.
    cur: (u64, u16),
    /// Selection anchor.
    anchor: Option<(u64, u16)>,
    /// The search being typed.
    pub search: Option<SearchPrompt>,
    /// The last query and its direction.
    last: Option<(String, bool)>,
    /// A message for the status line (no match, clipboard unavailable).
    pub message: Option<String>,
    /// The search rules.
    rules: Rules,
}

/// `[search]` as copy mode uses it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rules {
    case: crabitty_config::model::SearchCase,
    regex: bool,
    /// After the last match, start again at the first (and the other way
    /// round).
    wrap: bool,
    max_matches: u32,
}

impl Rules {
    fn of(s: &crabitty_config::model::Search) -> Self {
        Self {
            case: s.case,
            regex: s.regex,
            wrap: s.wrap,
            max_matches: s.max_matches,
        }
    }
}

struct Bounds {
    oldest: u64,
    live_top: u64,
    rows: u16,
    cols: u16,
}

fn bounds(t: &Terminal) -> Bounds {
    let g = t.grid();
    let size = g.size();
    Bounds {
        oldest: g.oldest_row_id().0,
        live_top: g.active_row_id(0).0,
        rows: size.rows.max(1),
        cols: size.cols.max(1),
    }
}

impl CopyMode {
    /// Enters copy mode on `pane` at its cursor, the view frozen where it
    /// is now.
    #[must_use]
    pub fn new(pane: PaneId, t: &Terminal, search: &crabitty_config::model::Search) -> Self {
        let b = bounds(t);
        let c = t.cursor();
        let row = t.grid().active_row_id(c.row.min(b.rows - 1)).0;
        Self {
            pane,
            top: b.live_top,
            cur: (row, c.col.min(b.cols - 1)),
            anchor: None,
            search: None,
            last: None,
            message: None,
            rules: Rules::of(search),
        }
    }

    /// Takes new search rules (the config file changed while copy mode
    /// was on); the next search uses them.
    pub fn set_rules(&mut self, search: &crabitty_config::model::Search) {
        self.rules = Rules::of(search);
    }

    /// The row id shown at the top of the view.
    #[must_use]
    pub fn top_row(&self) -> u64 {
        self.top
    }

    /// A search is being typed or was run: the whole history is wanted.
    #[must_use]
    pub fn searching(&self) -> bool {
        self.search.is_some() || self.last.is_some()
    }

    /// Rows scrolled back from the live screen.
    #[must_use]
    pub fn scroll(&self, t: &Terminal) -> usize {
        let b = bounds(t);
        usize::try_from(b.live_top.saturating_sub(self.top.max(b.oldest))).unwrap_or(usize::MAX)
    }

    /// The cursor in view coordinates, if shown.
    #[must_use]
    pub fn cursor(&self, t: &Terminal) -> Option<(u16, u16)> {
        let b = bounds(t);
        let top = self.top.max(b.oldest);
        let r = self.cur.0.checked_sub(top)?;
        (r < u64::from(b.rows)).then(|| (r as u16, self.cur.1.min(b.cols - 1)))
    }

    /// The selection in view coordinates (start row, start column, end
    /// row, end column; inclusive), clipped to the view.
    #[must_use]
    pub fn selection(&self, t: &Terminal) -> Option<(u16, u16, u16, u16)> {
        let a = self.anchor?;
        let (s, e) = if a <= self.cur {
            (a, self.cur)
        } else {
            (self.cur, a)
        };
        let b = bounds(t);
        let top = self.top.max(b.oldest);
        let bottom = top + u64::from(b.rows) - 1;
        if e.0 < top || s.0 > bottom {
            return None;
        }
        let (sr, sc) = if s.0 < top {
            (0, 0)
        } else {
            ((s.0 - top) as u16, s.1)
        };
        let (er, ec) = if e.0 > bottom {
            (b.rows - 1, b.cols - 1)
        } else {
            ((e.0 - top) as u16, e.1)
        };
        Some((sr, sc, er, ec))
    }

    /// The selected text.
    #[must_use]
    pub fn selected_text(&self, t: &Terminal) -> Option<String> {
        let a = self.anchor?;
        let (s, e) = if a <= self.cur {
            (a, self.cur)
        } else {
            (self.cur, a)
        };
        let sel = Selection {
            anchor: GridPoint {
                row: RowId(s.0),
                col: s.1,
            },
            head: GridPoint {
                row: RowId(e.0),
                col: e.1.saturating_add(1),
            },
            mode: SelectionMode::Cells,
        };
        Some(sel.text(t, true))
    }

    fn clamp(&mut self, t: &Terminal) {
        let b = bounds(t);
        let newest = b.live_top + u64::from(b.rows) - 1;
        self.cur.0 = self.cur.0.clamp(b.oldest, newest);
        self.cur.1 = self.cur.1.min(b.cols - 1);
        if self.cur.0 < self.top {
            self.top = self.cur.0;
        } else if self.cur.0 >= self.top + u64::from(b.rows) {
            self.top = self.cur.0 + 1 - u64::from(b.rows);
        }
        self.top = self.top.clamp(b.oldest, b.live_top);
    }

    /// Moves the cursor by `rows` (negative: up), scrolling as needed.
    pub fn move_rows(&mut self, t: &Terminal, rows: i64) {
        self.cur.0 = if rows < 0 {
            self.cur.0.saturating_sub(rows.unsigned_abs())
        } else {
            self.cur.0.saturating_add(rows.unsigned_abs())
        };
        self.clamp(t);
    }

    /// Scrolls the view by `rows` (negative: towards older rows), the
    /// cursor following when it would leave the view (mouse wheel).
    pub fn scroll_by(&mut self, t: &Terminal, rows: i64) {
        let b = bounds(t);
        self.top = if rows < 0 {
            self.top.saturating_sub(rows.unsigned_abs())
        } else {
            self.top.saturating_add(rows.unsigned_abs())
        }
        .clamp(b.oldest, b.live_top);
        let bottom = self.top + u64::from(b.rows) - 1;
        self.cur.0 = self.cur.0.clamp(self.top, bottom);
    }

    /// Whether the view is back at the live screen.
    #[must_use]
    pub fn at_bottom(&self, t: &Terminal) -> bool {
        self.scroll(t) == 0
    }

    /// Places the cursor at view cell `(row, col)` (a mouse press), and
    /// starts a selection there when `select`.
    pub fn point(&mut self, t: &Terminal, row: u16, col: u16, select: bool) {
        let b = bounds(t);
        let top = self.top.max(b.oldest);
        self.cur = (top + u64::from(row.min(b.rows - 1)), col.min(b.cols - 1));
        if select {
            self.anchor = Some(self.cur);
        }
        self.clamp(t);
    }

    /// Whether a selection is open.
    #[must_use]
    pub fn selecting(&self) -> bool {
        self.anchor.is_some()
    }

    /// Applies a key.
    pub fn key(&mut self, ev: &KeyEvent, t: &Terminal) -> CopyOutcome {
        if ev.kind == KeyEventKind::Release {
            return CopyOutcome::Stay;
        }
        if let Some(sp) = &mut self.search {
            match sp.edit.key(ev) {
                EditOutcome::Editing => {}
                EditOutcome::Cancel => self.search = None,
                EditOutcome::Submit(q) => {
                    let forward = sp.forward;
                    self.search = None;
                    if !q.is_empty() {
                        self.last = Some((q, forward));
                        self.find(t, forward);
                    }
                }
            }
            return CopyOutcome::Stay;
        }
        self.message = None;
        let b = bounds(t);
        let page = i64::from(b.rows.saturating_sub(1).max(1));
        let ctrl = ev.mods.contains(Modifiers::CTRL);
        let ch = match ev.key {
            Key::Char(c) if !ctrl => Some(if ev.text.is_empty() {
                if ev.mods.contains(Modifiers::SHIFT) {
                    ev.shifted.unwrap_or_else(|| c.to_ascii_uppercase())
                } else {
                    c
                }
            } else {
                ev.text.chars().next().unwrap_or(c)
            }),
            _ => None,
        };
        match (&ev.key, ch) {
            (Key::Named(NamedKey::Escape), _) | (_, Some('q')) => return CopyOutcome::Leave,
            (Key::Char('c' | 'g'), _) if ctrl => return CopyOutcome::Leave,
            (Key::Named(NamedKey::Up), _) | (_, Some('k')) => self.move_rows(t, -1),
            (Key::Named(NamedKey::Down), _) | (_, Some('j')) => self.move_rows(t, 1),
            (Key::Named(NamedKey::Left), _) | (_, Some('h')) => {
                self.cur.1 = self.cur.1.saturating_sub(1);
            }
            (Key::Named(NamedKey::Right), _) | (_, Some('l')) => {
                self.cur.1 = (self.cur.1 + 1).min(b.cols - 1);
            }
            (Key::Named(NamedKey::PageUp), _) => self.move_rows(t, -page),
            (Key::Named(NamedKey::PageDown), _) => self.move_rows(t, page),
            (Key::Char('u'), _) if ctrl => self.move_rows(t, -page / 2),
            (Key::Char('d'), _) if ctrl => self.move_rows(t, page / 2),
            (Key::Named(NamedKey::Home), _) | (_, Some('0')) => self.cur.1 = 0,
            (Key::Named(NamedKey::End), _) | (_, Some('$')) => {
                self.cur.1 = line_end(t, self.cur.0, b.cols);
            }
            (_, Some('g')) => {
                self.cur = (b.oldest, 0);
                self.clamp(t);
            }
            (_, Some('G')) => {
                self.cur = (b.live_top + u64::from(b.rows) - 1, 0);
                self.clamp(t);
            }
            (_, Some('v' | ' ')) => {
                self.anchor = if self.anchor.is_some() {
                    None
                } else {
                    Some(self.cur)
                };
            }
            (Key::Named(NamedKey::Enter), _) | (_, Some('y')) => {
                return match self.selected_text(t) {
                    Some(s) => CopyOutcome::Copy(s),
                    None => CopyOutcome::Leave,
                };
            }
            (_, Some('/')) => {
                self.search = Some(SearchPrompt {
                    edit: LineEdit::new("", false),
                    forward: true,
                });
            }
            (_, Some('?')) => {
                self.search = Some(SearchPrompt {
                    edit: LineEdit::new("", false),
                    forward: false,
                });
            }
            (_, Some('n')) => {
                if let Some((_, f)) = self.last.clone() {
                    self.find(t, f);
                }
            }
            (_, Some('N')) => {
                if let Some((_, f)) = self.last.clone() {
                    self.find(t, !f);
                }
            }
            _ => {}
        }
        CopyOutcome::Stay
    }

    /// Opens the search prompt (the `search` action).
    pub fn open_search(&mut self, forward: bool) {
        self.search = Some(SearchPrompt {
            edit: LineEdit::new("", false),
            forward,
        });
    }

    /// Searches for the last query from the cursor; moves to the match.
    fn find(&mut self, t: &Terminal, forward: bool) {
        let Some((text, _)) = &self.last else {
            return;
        };
        let q = Query {
            text: text.clone(),
            case: self.rules.case,
            regex: self.rules.regex,
        };
        let most = self.rules.max_matches.clamp(1, MAX_MATCHES);
        let matches = match find_all(t, &q, most) {
            Ok(m) => m,
            Err(e) => {
                self.message = Some(format!("search: {e}"));
                return;
            }
        };
        let here = (self.cur.0, self.cur.1);
        let key = |m: &crabitty_core::search::Match| (m.start.row.0, m.start.col);
        // Past the last match the search starts again at the first (and
        // the other way round) only when `search.wrap` says so.
        let wrap = self.rules.wrap;
        let next = if forward {
            matches
                .iter()
                .find(|m| key(m) > here)
                .or_else(|| matches.first().filter(|_| wrap))
        } else {
            matches
                .iter()
                .rev()
                .find(|m| key(m) < here)
                .or_else(|| matches.last().filter(|_| wrap))
        };
        match next {
            Some(m) => {
                self.cur = key(m);
                self.anchor = None;
                self.clamp(t);
                let end = (m.end.row.0, m.end.col.saturating_sub(1));
                // Show the match as the selection, so `y` copies it.
                if end >= self.cur {
                    self.anchor = Some(self.cur);
                    self.cur = end;
                    self.clamp(t);
                }
            }
            None if matches.is_empty() => self.message = Some(format!("not found: {text}")),
            None => {
                self.message = Some(format!(
                    "no more matches {}: {text}",
                    if forward { "below" } else { "above" }
                ));
            }
        }
    }
}

/// The last non-blank column of row `id`.
fn line_end(t: &Terminal, id: u64, cols: u16) -> u16 {
    let Some(row) = t.grid().row_by_id(RowId(id)) else {
        return 0;
    };
    let text = row.text();
    let trimmed = text.trim_end_matches(' ');
    let w = super::status::width(trimmed);
    w.saturating_sub(1).min(cols - 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_vt_core::{Config, Size};

    fn term(cols: u16, rows: u16, bytes: &[u8]) -> Terminal {
        let mut t = Terminal::new(Config {
            size: Size::new(cols, rows),
            ..Config::default()
        });
        t.advance(bytes);
        t
    }

    fn k(c: char) -> KeyEvent {
        KeyEvent {
            key: Key::Char(c),
            mods: if c.is_ascii_uppercase() {
                Modifiers::SHIFT
            } else {
                Modifiers::NONE
            },
            kind: KeyEventKind::Press,
            shifted: None,
            base_layout: None,
            text: c.to_string(),
        }
    }

    fn named(n: NamedKey) -> KeyEvent {
        KeyEvent {
            key: Key::Named(n),
            mods: Modifiers::NONE,
            kind: KeyEventKind::Press,
            shifted: None,
            base_layout: None,
            text: String::new(),
        }
    }

    fn lines(n: usize) -> Vec<u8> {
        let mut v = Vec::new();
        for i in 0..n {
            v.extend_from_slice(format!("line {i}\r\n").as_bytes());
        }
        v
    }

    #[test]
    fn view_freezes_while_output_continues() {
        let mut t = term(20, 5, &lines(10));
        let mut c = CopyMode::new(PaneId(1), &t, &Default::default());
        c.move_rows(&t, -6);
        let s = c.scroll(&t);
        assert!(s > 0);
        let before = c.cursor(&t);
        t.advance(&lines(3));
        assert_eq!(c.scroll(&t), s + 3, "frozen: scrolled further back");
        assert_eq!(c.cursor(&t), before);
    }

    #[test]
    fn select_and_copy() {
        let t = term(20, 5, b"hello world\r\nsecond");
        let mut c = CopyMode::new(PaneId(1), &t, &Default::default());
        c.key(&k('g'), &t);
        assert_eq!(c.cursor(&t), Some((0, 0)));
        c.key(&k('v'), &t);
        for _ in 0..4 {
            c.key(&k('l'), &t);
        }
        assert_eq!(c.selection(&t), Some((0, 0, 0, 4)));
        assert_eq!(c.key(&k('y'), &t), CopyOutcome::Copy("hello".into()));
    }

    #[test]
    fn copy_across_lines() {
        let t = term(20, 5, b"abc\r\ndef");
        let mut c = CopyMode::new(PaneId(1), &t, &Default::default());
        c.key(&k('g'), &t);
        c.key(&k('v'), &t);
        c.key(&k('j'), &t);
        c.key(&k('$'), &t);
        assert_eq!(
            c.key(&named(NamedKey::Enter), &t),
            CopyOutcome::Copy("abc\ndef".into())
        );
    }

    #[test]
    fn search_forward_backward_and_repeat() {
        let t = term(30, 4, &lines(12));
        let mut c = CopyMode::new(PaneId(1), &t, &Default::default());
        c.key(&k('g'), &t);
        c.key(&k('/'), &t);
        for ch in "line 1".chars() {
            c.key(&k(ch), &t);
        }
        assert!(c.search.is_some());
        c.key(&named(NamedKey::Enter), &t);
        assert!(c.search.is_none());
        let first = c.selected_text(&t).unwrap();
        assert_eq!(first, "line 1");
        c.key(&k('n'), &t); // "line 10"
        c.key(&k('n'), &t); // "line 11"
        let third = c.selected_text(&t).unwrap();
        assert_eq!(third, "line 1", "the match itself is selected");
        assert!(c.cursor(&t).is_some(), "the match is in view");
        c.key(&k('N'), &t);
        assert!(c.selected_text(&t).is_some());
        c.key(&k('/'), &t);
        for ch in "nothing here".chars() {
            c.key(&k(ch), &t);
        }
        c.key(&named(NamedKey::Enter), &t);
        assert_eq!(c.message.as_deref(), Some("not found: nothing here"));
    }

    /// Broken, this shows the terminal client wrapping round to the first
    /// match although `search.wrap` is off (it once ignored the setting),
    /// keeping the old rules after the config file changed while copy mode
    /// was on, or counting more matches than `search.max_matches`.
    #[test]
    fn search_follows_wrap_and_the_most_matches_and_takes_new_rules() {
        let t = term(30, 4, &lines(12));
        let rules = |wrap: bool, max_matches: u32| crabitty_config::model::Search {
            wrap,
            max_matches,
            ..Default::default()
        };
        let mut c = CopyMode::new(PaneId(1), &t, &rules(true, 100));
        c.key(&k('g'), &t);
        c.key(&k('/'), &t);
        for ch in "line 11".chars() {
            c.key(&k(ch), &t);
        }
        c.key(&named(NamedKey::Enter), &t);
        assert_eq!(c.selected_text(&t).as_deref(), Some("line 11"));
        // Wrapping: the one match is found again from below it.
        c.key(&k('n'), &t);
        assert_eq!(c.message, None);
        assert_eq!(c.selected_text(&t).as_deref(), Some("line 11"));
        // The rules change while copy mode is on: no wrapping now.
        c.set_rules(&rules(false, 100));
        c.key(&k('n'), &t);
        assert_eq!(c.message.as_deref(), Some("no more matches below: line 11"));
        // At most one match, the newest: "line 1" finds the one in
        // "line 11" only, so nothing follows it (with every match counted,
        // "line 1" and "line 10" would come first from the top).
        let mut c = CopyMode::new(PaneId(1), &t, &rules(false, 1));
        c.key(&k('g'), &t);
        c.key(&k('/'), &t);
        for ch in "line 1".chars() {
            c.key(&k(ch), &t);
        }
        c.key(&named(NamedKey::Enter), &t);
        assert_eq!(c.selected_text(&t).as_deref(), Some("line 1"));
        c.key(&k('n'), &t);
        assert_eq!(c.message.as_deref(), Some("no more matches below: line 1"));
    }

    #[test]
    fn leave_keys() {
        let t = term(10, 3, b"x");
        let mut c = CopyMode::new(PaneId(1), &t, &Default::default());
        assert_eq!(c.key(&k('q'), &t), CopyOutcome::Leave);
        assert_eq!(c.key(&named(NamedKey::Escape), &t), CopyOutcome::Leave);
        assert_eq!(c.key(&k('y'), &t), CopyOutcome::Leave, "nothing selected");
        // Escape inside the search prompt only closes the prompt.
        c.open_search(true);
        assert_eq!(c.key(&named(NamedKey::Escape), &t), CopyOutcome::Stay);
        assert!(c.search.is_none());
    }

    #[test]
    fn mouse_point_and_wheel() {
        let t = term(20, 5, &lines(30));
        let mut c = CopyMode::new(PaneId(1), &t, &Default::default());
        c.scroll_by(&t, -10);
        assert_eq!(c.scroll(&t), 10);
        c.point(&t, 1, 2, true);
        c.point(&t, 2, 3, false);
        assert_eq!(c.selection(&t), Some((1, 2, 2, 3)));
        c.scroll_by(&t, 100);
        assert!(c.at_bottom(&t));
    }
}
