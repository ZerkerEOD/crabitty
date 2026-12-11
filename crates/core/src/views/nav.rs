//! The navigation of one view tab: Search, Timeline, Details, with Back
//! (`docs/specs/plugins.md` 22.5).
//!
//! [`ViewNav`] is a pure state machine. The window gives it keys
//! ([`ViewNav::key`]), scroll positions ([`ViewNav::scrolled`]), the
//! plugin's answers ([`ViewNav::answer`]) and invalidations; it answers
//! with [`ViewEffect`]s: requests to send to the plugin (each with an id;
//! search requests marked to be sent after [`SEARCH_DEBOUNCE`]), new
//! content for the display pane, a redraw of the tab's own line, or
//! closing the tab. An answer whose id is no longer outstanding is
//! dropped; moving to another screen forgets the requests of the one left.
//!
//! Replaying a timeline page is heavy: [`ViewNav::preparer`] gives what is
//! needed to do it off the UI thread, and [`ViewNav::answer_prepared`]
//! takes the result.

use std::ops::Range;
use std::time::Duration;

use super::page::{self, PageWindow, PreparedPage, Rebuild};
use super::replay;
use super::{
    BlockDetails, Direction, Hit, Hits, ViewAnswer, ViewCuts, ViewRequest, ViewStart,
    clamp_details, clamp_error, clamp_hits, limits,
};
use crate::plugin_ui::sanitize_line;
use crate::shown_time::ShownZone;

/// How long the window waits after the last key before it sends a search.
pub const SEARCH_DEBOUNCE: Duration = Duration::from_millis(150);
/// Hits asked for at a time.
pub const ASK_HITS: u32 = 200;
/// Hits a search keeps over its pages.
pub const MAX_HITS: usize = 2_000;
/// How far PageUp and PageDown move the selection.
pub const PAGE_STEP: usize = 10;
/// How close to the last hit the selection may come before the next page
/// of hits is asked for.
const MORE_HITS_AT: usize = 10;

/// A key as the tab reads it (the window maps native keys: Esc and Alt+Left
/// are [`ViewKey::Back`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewKey {
    /// A character typed.
    Char(char),
    /// Backspace.
    Backspace,
    /// Up.
    Up,
    /// Down.
    Down,
    /// Page up.
    PageUp,
    /// Page down.
    PageDown,
    /// Home.
    Home,
    /// End.
    End,
    /// Enter.
    Enter,
    /// Alt+Enter (or a double click on a block).
    AltEnter,
    /// Back.
    Back,
    /// A digit 0 to 9 (a details action; typed text in search).
    Digit(u8),
}

/// What the window does after a call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ViewEffect {
    /// Send `request` to the plugin; give its answer back with `id`. With
    /// `debounce`, wait that long and send only the last of such requests.
    Ask {
        /// The request's id.
        id: u64,
        /// The request.
        request: ViewRequest,
        /// How long to wait first.
        debounce: Option<Duration>,
    },
    /// New content for the display pane.
    Show(Rebuild),
    /// The tab's own line (query, breadcrumb, status) or the highlight
    /// changed.
    Redraw,
    /// Close the tab.
    Close,
}

/// The status under the tab's content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    /// Waiting for the plugin and nothing to show yet.
    Loading,
    /// A plain sentence (may be empty).
    Text(String),
    /// The plugin's error sentence, cleaned.
    Error(String),
}

impl Status {
    /// The text to show. An error is the plugin's sentence alone: the tab
    /// is the plugin's own, and the host's sentences name the plugin
    /// already.
    #[must_use]
    pub fn text(&self) -> String {
        match self {
            Self::Loading => "Loading…".to_owned(),
            Self::Text(t) | Self::Error(t) => t.clone(),
        }
    }
}

/// What a request was for.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Purpose {
    /// A search; `more` appends a further page.
    Search { query: String, more: bool },
    /// A timeline page.
    Page(Direction),
    /// A block's details.
    Details,
    /// A details action.
    Action,
}

#[derive(Clone, Debug)]
struct SearchState {
    query: String,
    /// The query the hits answer.
    shown: Option<String>,
    hits: Vec<Hit>,
    rows: Vec<Range<usize>>,
    selected: Option<usize>,
    /// The person moved the selection since these hits' query was first
    /// answered: an answer to the same query again keeps it where it is.
    /// Otherwise the page's own first selection applies.
    moved: bool,
    /// The hit the first page named that had not come yet: selected when
    /// it is appended, unless the person moved meanwhile.
    wanted: Option<usize>,
    next: Option<String>,
    note: Option<String>,
    pending: bool,
    cuts: ViewCuts,
    loading: bool,
}

impl SearchState {
    fn new(query: String) -> Self {
        Self {
            query,
            shown: None,
            hits: Vec::new(),
            rows: Vec::new(),
            selected: None,
            moved: false,
            wanted: None,
            next: None,
            note: None,
            pending: false,
            cuts: ViewCuts::default(),
            loading: false,
        }
    }
}

#[derive(Clone, Debug)]
struct TimelineState {
    /// The title known before the first page (a hit naming the source).
    hint: String,
    page: PageWindow,
    selected: Option<String>,
}

#[derive(Clone, Debug)]
struct DetailsState {
    source: String,
    block: String,
    details: Option<BlockDetails>,
    cuts: ViewCuts,
}

#[derive(Clone, Debug)]
enum Screen {
    Search(SearchState),
    Timeline(TimelineState),
    Details(DetailsState),
}

/// What a timeline answer needs to be replayed off the UI thread
/// ([`ViewNav::preparer`]).
#[derive(Clone, Debug)]
pub struct Preparer {
    zone: ShownZone,
    width: u16,
    direction: Direction,
}

/// An answer with its heavy part done ([`Preparer::prepare`]).
#[derive(Clone, Debug)]
pub enum Prepared {
    /// Hits, clamped.
    Hits(Result<(Hits, ViewCuts), String>),
    /// A timeline page, clamped, replayed and measured.
    Page(Result<PreparedPage, String>),
    /// Details, clamped.
    Details(Result<(BlockDetails, ViewCuts), String>),
    /// An action's result.
    Done(Result<(), String>),
}

impl Preparer {
    /// Clamps the answer, and replays and measures a timeline page. Errors
    /// are cleaned.
    #[must_use]
    pub fn prepare(&self, a: ViewAnswer) -> Prepared {
        let err = |e: String| clamp_error(&e);
        match a {
            ViewAnswer::Hits(r) => Prepared::Hits(r.map(clamp_hits).map_err(err)),
            ViewAnswer::Page(r) => Prepared::Page(
                r.map(|p| page::prepare_page(p, self.direction, &self.zone, self.width))
                    .map_err(err),
            ),
            ViewAnswer::Details(r) => Prepared::Details(r.map(clamp_details).map_err(err)),
            ViewAnswer::Done(r) => Prepared::Done(r.map_err(err)),
        }
    }
}

/// One view tab's navigation.
#[derive(Clone, Debug)]
pub struct ViewNav {
    screen: Screen,
    stack: Vec<Screen>,
    zone: ShownZone,
    width: u16,
    next_id: u64,
    outstanding: Vec<(u64, Purpose)>,
    error: Option<String>,
}

impl ViewNav {
    /// A tab starting at `start`, its display `width` columns wide, times
    /// shown in `zone`; the effects ask the first request.
    #[must_use]
    pub fn new(start: ViewStart, zone: ShownZone, width: u16) -> (Self, Vec<ViewEffect>) {
        let width = width.max(1);
        let mut nav = Self {
            screen: Screen::Search(SearchState::new(String::new())),
            stack: Vec::new(),
            zone,
            width,
            next_id: 1,
            outstanding: Vec::new(),
            error: None,
        };
        let fx = match start {
            ViewStart::Search(q) => {
                let q = clean_query(&q);
                nav.screen = Screen::Search(SearchState::new(q));
                vec![nav.ask_search(None)]
            }
            ViewStart::Timeline(source, block) => {
                nav.open_timeline(source, block, String::new(), true)
            }
        };
        (nav, fx)
    }

    fn id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn ask(
        &mut self,
        purpose: Purpose,
        request: ViewRequest,
        debounce: Option<Duration>,
    ) -> ViewEffect {
        let id = self.id();
        self.outstanding.push((id, purpose));
        ViewEffect::Ask {
            id,
            request,
            debounce,
        }
    }

    /// Asks the current search's first page (any earlier search request is
    /// forgotten).
    fn ask_search(&mut self, debounce: Option<Duration>) -> ViewEffect {
        self.outstanding
            .retain(|(_, p)| !matches!(p, Purpose::Search { .. }));
        self.error = None;
        let Screen::Search(s) = &mut self.screen else {
            unreachable!("asked a search outside search")
        };
        s.loading = true;
        let query = s.query.clone();
        self.ask(
            Purpose::Search {
                query: query.clone(),
                more: false,
            },
            ViewRequest::Search {
                query,
                next: None,
                max: ASK_HITS,
            },
            debounce,
        )
    }

    /// Asks the next page of hits when the selection is near the end.
    fn maybe_more_hits(&mut self) -> Option<ViewEffect> {
        let Screen::Search(s) = &self.screen else {
            return None;
        };
        let near = s.selected.is_some_and(|i| i + MORE_HITS_AT >= s.hits.len());
        if !near
            || s.hits.len() >= MAX_HITS
            || s.loading
            || self
                .outstanding
                .iter()
                .any(|(_, p)| matches!(p, Purpose::Search { .. }))
        {
            return None;
        }
        let next = s.next.clone()?;
        let query = s.shown.clone().unwrap_or_default();
        Some(self.ask(
            Purpose::Search {
                query: query.clone(),
                more: true,
            },
            ViewRequest::Search {
                query,
                next: Some(next),
                max: ASK_HITS,
            },
            None,
        ))
    }

    /// Leaves the current screen for `next` (kept for Back).
    fn push(&mut self, next: Screen) {
        let prev = std::mem::replace(&mut self.screen, next);
        self.stack.push(prev);
        self.outstanding.clear();
        self.error = None;
    }

    /// Opens a source's timeline (`root`: the tab starts there, nothing to
    /// go back to).
    fn open_timeline(
        &mut self,
        source: String,
        block: Option<String>,
        hint: String,
        root: bool,
    ) -> Vec<ViewEffect> {
        let mut page = PageWindow::new(source, self.zone.clone(), self.width);
        let req = page.first_request(block.clone());
        let direction = match &req {
            ViewRequest::Timeline { direction, .. } => *direction,
            _ => Direction::Around,
        };
        let state = Screen::Timeline(TimelineState {
            hint: sanitize_line(&hint, limits::PAGE_TITLE),
            page,
            selected: block,
        });
        if root {
            self.screen = state;
        } else {
            self.push(state);
        }
        vec![
            self.ask(Purpose::Page(direction), req, None),
            ViewEffect::Show(Rebuild::Replace {
                bytes: Vec::new(),
                top_row: Some(0),
            }),
            ViewEffect::Redraw,
        ]
    }

    fn open_details(&mut self, source: String, block: String) -> Vec<ViewEffect> {
        self.push(Screen::Details(DetailsState {
            source: source.clone(),
            block: block.clone(),
            details: None,
            cuts: ViewCuts::default(),
        }));
        vec![
            self.ask(
                Purpose::Details,
                ViewRequest::Details { source, block },
                None,
            ),
            ViewEffect::Show(Rebuild::Replace {
                bytes: Vec::new(),
                top_row: Some(0),
            }),
            ViewEffect::Redraw,
        ]
    }

    /// Back: the previous screen as it was (asked again when its request
    /// was forgotten), a search with an empty query from a timeline the
    /// tab started in, or closing from such a search.
    fn back(&mut self) -> Vec<ViewEffect> {
        self.outstanding.clear();
        self.error = None;
        let Some(prev) = self.stack.pop() else {
            if matches!(self.screen, Screen::Search(_)) {
                return vec![ViewEffect::Close];
            }
            self.screen = Screen::Search(SearchState::new(String::new()));
            return vec![
                self.ask_search(None),
                ViewEffect::Show(Rebuild::Replace {
                    bytes: Vec::new(),
                    top_row: Some(0),
                }),
                ViewEffect::Redraw,
            ];
        };
        self.screen = prev;
        let mut fx = Vec::new();
        match &mut self.screen {
            Screen::Search(s) => {
                if s.loading || s.shown.as_deref() != Some(s.query.as_str()) {
                    fx.push(self.ask_search(None));
                }
            }
            Screen::Timeline(t) => {
                if t.page.is_asking() {
                    t.page.failed();
                }
                if t.page.is_empty() {
                    let req = t.page.invalidate();
                    fx.push(self.ask(Purpose::Page(Direction::Around), req, None));
                }
            }
            Screen::Details(d) => {
                if d.details.is_none() {
                    let req = ViewRequest::Details {
                        source: d.source.clone(),
                        block: d.block.clone(),
                    };
                    fx.push(self.ask(Purpose::Details, req, None));
                }
            }
        }
        fx.push(ViewEffect::Show(self.content()));
        fx.push(ViewEffect::Redraw);
        fx
    }

    /// The whole content of the current screen.
    fn content(&mut self) -> Rebuild {
        match &mut self.screen {
            Screen::Search(s) => {
                let (bytes, rows) = replay::replay_hits_from(&s.hits, 0, &self.zone, self.width);
                s.rows = rows;
                Rebuild::Replace {
                    bytes,
                    top_row: Some(0),
                }
            }
            Screen::Timeline(t) => t.page.full(),
            Screen::Details(d) => Rebuild::Replace {
                bytes: d
                    .details
                    .as_ref()
                    .map(|d| replay::replay_details(d, &self.zone))
                    .unwrap_or_default(),
                top_row: Some(0),
            },
        }
    }

    /// A key.
    pub fn key(&mut self, k: ViewKey) -> Vec<ViewEffect> {
        if matches!(self.screen, Screen::Search(_)) {
            self.search_key(k)
        } else if matches!(self.screen, Screen::Timeline(_)) {
            self.timeline_key(k)
        } else {
            self.details_key(k)
        }
    }

    fn search_key(&mut self, k: ViewKey) -> Vec<ViewEffect> {
        let Screen::Search(s) = &mut self.screen else {
            return Vec::new();
        };
        let len = s.hits.len();
        let moved = |sel: Option<usize>, f: &dyn Fn(usize) -> usize| -> Option<usize> {
            (len > 0).then(|| f(sel.unwrap_or(0)).min(len - 1))
        };
        let c = match k {
            ViewKey::Char(c) => Some(c),
            ViewKey::Digit(d) if d <= 9 => Some(char::from(b'0' + d)),
            _ => None,
        };
        if let Some(c) = c {
            if super::dropped(c) || s.query.chars().count() >= limits::QUERY {
                return Vec::new();
            }
            s.query.push(c);
            return vec![self.ask_search(Some(SEARCH_DEBOUNCE)), ViewEffect::Redraw];
        }
        let sel = match k {
            ViewKey::Backspace => {
                if s.query.pop().is_none() {
                    return self.back();
                }
                return vec![self.ask_search(Some(SEARCH_DEBOUNCE)), ViewEffect::Redraw];
            }
            ViewKey::Back => {
                if s.query.is_empty() {
                    return self.back();
                }
                s.query.clear();
                return vec![self.ask_search(None), ViewEffect::Redraw];
            }
            ViewKey::Up => moved(s.selected, &|i| i.saturating_sub(1)),
            ViewKey::Down => moved(s.selected, &|i| i + 1),
            ViewKey::PageUp => moved(s.selected, &|i| i.saturating_sub(PAGE_STEP)),
            ViewKey::PageDown => moved(s.selected, &|i| i + PAGE_STEP),
            ViewKey::Home => moved(s.selected, &|_| 0),
            ViewKey::End => moved(s.selected, &|_| usize::MAX),
            ViewKey::Enter | ViewKey::AltEnter => {
                let Some(hit) = s.selected.and_then(|i| s.hits.get(i)).cloned() else {
                    return Vec::new();
                };
                let hint = if hit.block.is_none() {
                    hit.title.clone()
                } else {
                    String::new()
                };
                return self.open_timeline(hit.source, hit.block, hint, false);
            }
            ViewKey::Char(_) | ViewKey::Digit(_) => return Vec::new(),
        };
        // Down from no selection selects the first hit.
        let sel = if k == ViewKey::Down && s.selected.is_none() {
            (len > 0).then_some(0)
        } else {
            sel
        };
        s.selected = sel;
        s.moved = true;
        let mut fx = vec![ViewEffect::Redraw];
        fx.extend(self.maybe_more_hits());
        fx
    }

    fn timeline_key(&mut self, k: ViewKey) -> Vec<ViewEffect> {
        let Screen::Timeline(t) = &mut self.screen else {
            return Vec::new();
        };
        let len = t.page.len();
        let current = t
            .selected
            .as_deref()
            .and_then(|id| t.page.index_of(id))
            .or_else(|| t.page.anchor().and_then(|a| t.page.index_of(&a.block)));
        let to = |f: &dyn Fn(usize) -> usize| -> Option<usize> {
            (len > 0).then(|| f(current.unwrap_or(len - 1)).min(len - 1))
        };
        let index = match k {
            ViewKey::Back | ViewKey::Backspace => return self.back(),
            ViewKey::Up => to(&|i| i.saturating_sub(1)),
            ViewKey::Down => to(&|i| i + 1),
            ViewKey::PageUp => to(&|i| i.saturating_sub(PAGE_STEP)),
            ViewKey::PageDown => to(&|i| i + PAGE_STEP),
            ViewKey::Home => to(&|_| 0),
            ViewKey::End => to(&|_| usize::MAX),
            ViewKey::Enter | ViewKey::AltEnter => {
                let Some(id) = current.and_then(|i| t.page.id_at(i)).map(str::to_owned) else {
                    return Vec::new();
                };
                let source = t.page.source().to_owned();
                return self.open_details(source, id);
            }
            ViewKey::Char(_) | ViewKey::Digit(_) => return Vec::new(),
        };
        t.selected = index.and_then(|i| t.page.id_at(i)).map(str::to_owned);
        vec![ViewEffect::Redraw]
    }

    fn details_key(&mut self, k: ViewKey) -> Vec<ViewEffect> {
        match k {
            ViewKey::Back | ViewKey::Backspace => self.back(),
            ViewKey::Digit(n) => {
                let Screen::Details(d) = &self.screen else {
                    return Vec::new();
                };
                let Some((action, _)) = usize::from(n)
                    .checked_sub(1)
                    .and_then(|i| d.details.as_ref()?.actions.get(i))
                else {
                    return Vec::new();
                };
                if self.outstanding.iter().any(|(_, p)| *p == Purpose::Action) {
                    return Vec::new();
                }
                let req = ViewRequest::Action {
                    source: d.source.clone(),
                    block: d.block.clone(),
                    action: action.clone(),
                };
                self.error = None;
                vec![self.ask(Purpose::Action, req, None), ViewEffect::Redraw]
            }
            _ => Vec::new(),
        }
    }

    /// The screen shows rows `top_row..=bottom_row` of the content: a
    /// timeline asks for more blocks near its ends; a search asks the next
    /// page of hits near its end.
    pub fn scrolled(&mut self, top_row: usize, bottom_row: usize) -> Vec<ViewEffect> {
        match &mut self.screen {
            Screen::Timeline(t) => {
                let Some(req) = t.page.request_for_scroll(top_row, bottom_row) else {
                    return Vec::new();
                };
                let direction = match &req {
                    ViewRequest::Timeline { direction, .. } => *direction,
                    _ => Direction::Around,
                };
                vec![self.ask(Purpose::Page(direction), req, None)]
            }
            Screen::Search(s) => {
                let end = s.rows.last().map_or(0, |r| r.end);
                if bottom_row.saturating_add(page::EDGE_ROWS) < end {
                    return Vec::new();
                }
                let keep = s.selected;
                s.selected = Some(s.hits.len().saturating_sub(1));
                let fx = self.maybe_more_hits();
                if let Screen::Search(s) = &mut self.screen {
                    s.selected = keep;
                }
                fx.into_iter().collect()
            }
            Screen::Details(_) => Vec::new(),
        }
    }

    /// The plugin said what the view shows changed (`source` `None`: all of
    /// it): the current screen asks again when it shows that source.
    pub fn invalidate(&mut self, source: Option<&str>) -> Vec<ViewEffect> {
        let hit = |s: &str| source.is_none_or(|x| x == s);
        if matches!(self.screen, Screen::Search(_)) {
            return vec![self.ask_search(None)];
        }
        match &mut self.screen {
            Screen::Timeline(t) if hit(t.page.source()) => {
                self.outstanding
                    .retain(|(_, p)| !matches!(p, Purpose::Page(_)));
                let req = t.page.invalidate();
                vec![self.ask(Purpose::Page(Direction::Around), req, None)]
            }
            Screen::Details(d) if hit(&d.source) => {
                self.outstanding.retain(|(_, p)| *p != Purpose::Details);
                let req = ViewRequest::Details {
                    source: d.source.clone(),
                    block: d.block.clone(),
                };
                vec![self.ask(Purpose::Details, req, None)]
            }
            _ => Vec::new(),
        }
    }

    /// A new display width: the current content again.
    pub fn set_width(&mut self, width: u16) -> Vec<ViewEffect> {
        let width = width.max(1);
        if width == self.width {
            return Vec::new();
        }
        self.width = width;
        for s in &mut self.stack {
            if let Screen::Timeline(t) = s {
                let _ = t.page.set_width(width);
            }
        }
        let content = if let Screen::Timeline(t) = &mut self.screen {
            t.page.set_width(width)
        } else {
            self.content()
        };
        vec![ViewEffect::Show(content), ViewEffect::Redraw]
    }

    /// Whether `request_id` is still outstanding (an answer to any other is
    /// dropped).
    #[must_use]
    pub fn is_current(&self, request_id: u64) -> bool {
        self.outstanding.iter().any(|(id, _)| *id == request_id)
    }

    /// What preparing the answer to `request_id` needs, or `None` when the
    /// answer would be dropped.
    #[must_use]
    pub fn preparer(&self, request_id: u64) -> Option<Preparer> {
        let (_, purpose) = self.outstanding.iter().find(|(id, _)| *id == request_id)?;
        Some(Preparer {
            zone: self.zone.clone(),
            width: self.width,
            direction: match purpose {
                Purpose::Page(d) => *d,
                _ => Direction::Around,
            },
        })
    }

    /// The plugin's answer to `request_id` (prepared here: heavy for a
    /// timeline page; see [`ViewNav::preparer`]).
    pub fn answer(&mut self, request_id: u64, a: ViewAnswer) -> Vec<ViewEffect> {
        match self.preparer(request_id) {
            Some(p) => self.answer_prepared(request_id, p.prepare(a)),
            None => Vec::new(),
        }
    }

    /// A prepared answer to `request_id`. Dropped when the request is no
    /// longer outstanding or the answer is of another kind.
    pub fn answer_prepared(&mut self, request_id: u64, a: Prepared) -> Vec<ViewEffect> {
        let Some(at) = self
            .outstanding
            .iter()
            .position(|(id, _)| *id == request_id)
        else {
            return Vec::new();
        };
        let fits = matches!(
            (&self.outstanding[at].1, &a),
            (Purpose::Search { .. }, Prepared::Hits(_))
                | (Purpose::Page(_), Prepared::Page(_))
                | (Purpose::Details, Prepared::Details(_))
                | (Purpose::Action, Prepared::Done(_))
        );
        if !fits {
            return Vec::new();
        }
        let (_, purpose) = self.outstanding.remove(at);
        match (purpose, a) {
            (Purpose::Search { query, more }, Prepared::Hits(r)) => self.on_hits(query, more, r),
            (Purpose::Page(_), Prepared::Page(r)) => self.on_page(r),
            (Purpose::Details, Prepared::Details(r)) => {
                let Screen::Details(d) = &mut self.screen else {
                    return Vec::new();
                };
                match r {
                    Ok((details, cuts)) => {
                        let bytes = replay::replay_details(&details, &self.zone);
                        d.details = Some(details);
                        d.cuts = cuts;
                        vec![
                            ViewEffect::Show(Rebuild::Replace {
                                bytes,
                                top_row: Some(0),
                            }),
                            ViewEffect::Redraw,
                        ]
                    }
                    Err(e) => {
                        self.error = Some(e);
                        vec![ViewEffect::Redraw]
                    }
                }
            }
            (Purpose::Action, Prepared::Done(r)) => {
                if let Err(e) = r {
                    self.error = Some(e);
                }
                vec![ViewEffect::Redraw]
            }
            _ => Vec::new(),
        }
    }

    fn on_hits(
        &mut self,
        query: String,
        more: bool,
        r: Result<(Hits, ViewCuts), String>,
    ) -> Vec<ViewEffect> {
        let Screen::Search(s) = &mut self.screen else {
            return Vec::new();
        };
        if !more {
            s.loading = false;
        }
        let (h, cuts) = match r {
            Ok(v) => v,
            Err(e) => {
                self.error = Some(e);
                return vec![ViewEffect::Redraw];
            }
        };
        s.next = h.next;
        s.note = h.note;
        s.pending = h.pending;
        if more {
            let room = MAX_HITS.saturating_sub(s.hits.len());
            let new: Vec<Hit> = h.hits.into_iter().take(room).collect();
            let first = s.rows.last().map_or(0, |r| r.end);
            let (bytes, rows) = replay::replay_hits_from(&new, first, &self.zone, self.width);
            s.cuts.results += cuts.results;
            s.cuts.unreadable += cuts.unreadable;
            s.hits.extend(new);
            s.rows.extend(rows);
            // A list that was empty (its first page came while a source was
            // still loading) selects its first hit, as a first page does:
            // Enter opens what the person sees.
            if s.selected.is_none() && !s.hits.is_empty() {
                s.selected = Some(0);
            }
            // The hit the first page named has come (its first result,
            // below a line about the search): Enter opens what the person
            // looks for, not that line.
            if let Some(w) = s.wanted
                && w < s.hits.len()
            {
                s.wanted = None;
                if !s.moved {
                    s.selected = Some(w);
                }
            }
            return vec![ViewEffect::Show(Rebuild::Append(bytes)), ViewEffect::Redraw];
        }
        let same = s.shown.as_deref() == Some(query.as_str());
        s.shown = Some(query);
        s.hits = h.hits;
        s.cuts = cuts;
        // The page says which hit is selected first (a line about the
        // search above its first result, reached with Up); the person's own
        // choice on an answer to the same query again stays.
        let first = h.selected.filter(|i| *i < s.hits.len()).unwrap_or(0);
        s.wanted = h.selected.filter(|i| *i >= s.hits.len());
        if !same {
            s.moved = false;
        }
        s.selected = match (s.hits.len(), same && s.moved, s.selected) {
            (0, _, _) => None,
            (n, true, Some(i)) => Some(i.min(n - 1)),
            _ => Some(first),
        };
        let (bytes, rows) = replay::replay_hits_from(&s.hits, 0, &self.zone, self.width);
        s.rows = rows;
        vec![
            ViewEffect::Show(Rebuild::Replace {
                bytes,
                top_row: Some(0),
            }),
            ViewEffect::Redraw,
        ]
    }

    fn on_page(&mut self, r: Result<PreparedPage, String>) -> Vec<ViewEffect> {
        let Screen::Timeline(t) = &mut self.screen else {
            return Vec::new();
        };
        let p = match r {
            Ok(p) => p,
            Err(e) => {
                t.page.failed();
                self.error = Some(e);
                return vec![ViewEffect::Redraw];
            }
        };
        let rebuild = t.page.merge_prepared(p);
        let selected_loaded = t
            .selected
            .as_deref()
            .is_some_and(|id| t.page.index_of(id).is_some());
        // While the source is still being read and nothing has come, the
        // block the timeline was opened at stays the one wanted: giving it
        // up here would select another block when the rows come.
        let still_reading = t.page.pending() && t.page.is_empty();
        if !selected_loaded && !still_reading {
            let n = t.page.len();
            t.selected = t
                .page
                .anchor()
                .and_then(|a| t.page.index_of(&a.block))
                .or(n.checked_sub(1))
                .and_then(|i| t.page.id_at(i))
                .map(str::to_owned);
        }
        let mut fx = Vec::new();
        if rebuild != Rebuild::Nothing {
            fx.push(ViewEffect::Show(rebuild));
        }
        fx.push(ViewEffect::Redraw);
        fx
    }

    /// The search query (`None` outside search).
    #[must_use]
    pub fn query(&self) -> Option<&str> {
        match &self.screen {
            Screen::Search(s) => Some(&s.query),
            _ => None,
        }
    }

    /// The breadcrumb: "Search › {source title} › Details".
    #[must_use]
    pub fn breadcrumb(&self) -> String {
        self.stack
            .iter()
            .chain(std::iter::once(&self.screen))
            .map(|s| match s {
                Screen::Search(_) => "Search".to_owned(),
                Screen::Timeline(t) => timeline_title(t),
                Screen::Details(_) => "Details".to_owned(),
            })
            .collect::<Vec<_>>()
            .join(" › ")
    }

    /// The status under the content.
    #[must_use]
    pub fn status(&self) -> Status {
        if let Some(e) = &self.error {
            return Status::Error(e.clone());
        }
        let waiting = self.outstanding.iter().any(|(_, p)| *p != Purpose::Action);
        let mut parts: Vec<String> = Vec::new();
        let (cuts, note) = match &self.screen {
            Screen::Search(s) => {
                if s.shown.is_none() {
                    return if waiting {
                        Status::Loading
                    } else {
                        Status::Text(String::new())
                    };
                }
                parts.push(match s.hits.len() {
                    0 => "No results".to_owned(),
                    1 => "1 result".to_owned(),
                    n => format!("{n} results"),
                });
                if s.pending {
                    parts.push("Still searching…".to_owned());
                }
                (s.cuts, s.note.clone())
            }
            Screen::Timeline(t) => {
                if t.page.is_empty() && waiting {
                    return Status::Loading;
                }
                parts.push(match t.page.len() {
                    1 => "1 command".to_owned(),
                    n => format!("{n} commands"),
                });
                if t.page.pending() {
                    parts.push("Still loading…".to_owned());
                }
                (t.page.cuts(), t.page.note().map(str::to_owned))
            }
            Screen::Details(d) => {
                let Some(details) = &d.details else {
                    return if waiting {
                        Status::Loading
                    } else {
                        Status::Text(String::new())
                    };
                };
                if !details.actions.is_empty() {
                    parts.push("Press a number to run an action.".to_owned());
                }
                (d.cuts, None)
            }
        };
        if waiting {
            parts.push("Loading…".to_owned());
        }
        parts.extend(note);
        parts.extend(cuts.note());
        Status::Text(parts.join(" · "))
    }

    /// The rows to highlight: the selected hit, or the selected block's
    /// header.
    #[must_use]
    pub fn selected_rows(&self) -> Option<Range<usize>> {
        match &self.screen {
            Screen::Search(s) => s.selected.and_then(|i| s.rows.get(i)).cloned(),
            Screen::Timeline(t) => {
                let r = t.page.block_rows(t.selected.as_deref()?)?;
                Some(r.start..r.start + r.header)
            }
            Screen::Details(_) => None,
        }
    }

    /// The selected hit of a search.
    #[must_use]
    pub fn selected_hit(&self) -> Option<&Hit> {
        match &self.screen {
            Screen::Search(s) => s.selected.and_then(|i| s.hits.get(i)),
            _ => None,
        }
    }

    /// The selected block of a timeline (its id).
    #[must_use]
    pub fn selected_block(&self) -> Option<&str> {
        match &self.screen {
            Screen::Timeline(t) => t.selected.as_deref(),
            _ => None,
        }
    }

    /// The timeline's page window, when a timeline is shown.
    #[must_use]
    pub fn page(&self) -> Option<&PageWindow> {
        match &self.screen {
            Screen::Timeline(t) => Some(&t.page),
            _ => None,
        }
    }

    /// The details shown, when details are.
    #[must_use]
    pub fn details(&self) -> Option<&BlockDetails> {
        match &self.screen {
            Screen::Details(d) => d.details.as_ref(),
            _ => None,
        }
    }

    /// The hits shown, when a search is.
    #[must_use]
    pub fn hits_shown(&self) -> Option<&[Hit]> {
        match &self.screen {
            Screen::Search(s) => Some(&s.hits),
            _ => None,
        }
    }
}

fn timeline_title(t: &TimelineState) -> String {
    if !t.page.title().is_empty() {
        t.page.title().to_owned()
    } else if !t.hint.is_empty() {
        t.hint.clone()
    } else {
        "Timeline".to_owned()
    }
}

/// A query as the tab keeps it: without dropped characters, at most
/// [`limits::QUERY`] characters.
fn clean_query(q: &str) -> String {
    q.chars()
        .filter(|c| !super::dropped(*c))
        .take(limits::QUERY)
        .collect()
}
