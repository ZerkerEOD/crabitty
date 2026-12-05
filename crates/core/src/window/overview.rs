//! The overview as a mode of the window (`docs/specs/remote-sessions.md`
//! section 32): while it is open the window draws a filter line and the
//! tree of this process's windows and the daemons' sessions, tabs and panes
//! on the left, and a live preview of the selected pane on the right,
//! instead of its own panes. The model (`overview_model`) decides rows,
//! keys and targets; this module carries out its effects, draws it with
//! the window's renderer and routes keys and the pointer to it.
//!
//! No pane is captured while the overview is open, so no pane's record of
//! changed rows is taken; a preview is a private display-only terminal
//! (`overview_preview` for this process's panes, a daemon's peek for the
//! others), drawn as a view of its own.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use crabitty_render::{
    Backend, BackendError, CaptureOutcome, ChromeItem, ChromeText, GridGeometry, GridWindow,
    RectKind, Scene, SceneView, TextAlign, ViewInput, ViewKey, Viewport,
};
use crabitty_vt_core::Terminal;
use crabitty_vt_core::input::{Key, KeyEvent, KeyEventKind, Modifiers, NamedKey};

use super::overview_model::{
    LocalWindow, NodeKind, Overview, OverviewEffect, OverviewKey, PaneSource, PreviewOk,
    PromptKind, SessionFocus, Target,
};
use super::reach::FocusAsk;
use super::{BannerKind, RenderReport, TerminalWindow};
use crate::input::{ImeEvent, MouseInput, MouseInputKind, ScrollInput};
use crate::instance::WindowRequest;
use crate::launch::{FocusHint, SessionWindow};
use crate::palette::{Palette, TextPrompt};
use crate::session::{OverviewAnswer, OverviewLink, OverviewTarget, SessionConnector};
use crate::{Host, InputEvent, PointerShape};

/// The renderer's key of the preview's view (pane ids never reach it).
const PREVIEW: ViewKey = ViewKey(u64::MAX);

/// A preview is asked this long after the selection settled.
const SETTLE: Duration = Duration::from_millis(100);
/// Then again this often for a pane of this process ...
const LOCAL_EVERY: Duration = Duration::from_millis(500);
/// ... and this often for a daemon's pane.
const REMOTE_EVERY: Duration = Duration::from_secs(1);
/// This process's windows are read again at most this often.
const WINDOWS_EVERY: Duration = Duration::from_millis(500);
/// The local daemon's tree is asked again this often ...
const LOCAL_TREE_EVERY: Duration = Duration::from_secs(2);
/// ... and the tree of any other daemon with a link this often.
const OTHER_TREE_EVERY: Duration = Duration::from_secs(5);

/// The filter line's label.
pub const FILTER_LABEL: &str = "Filter";
/// The hint on the last line.
pub const HINT: &str = "Enter: go there \u{b7} Esc: close";
/// The preview's sentence for a pane of this process that went away.
pub const PANE_CLOSED: &str = "No preview: the pane has closed.";
/// The smallest window (in cells) that shows the preview beside the tree.
const MIN_COLS: u32 = 60;
const MIN_ROWS: u32 = 12;

/// The window's own chords that still work while the overview is open
/// (whatever key they are bound to); every other key is the overview's or
/// swallowed.
pub const STILL_BOUND: &[&str] = &[
    "open_overview",
    "new_window",
    "close_window",
    "quit",
    "toggle_fullscreen",
    "open_settings",
];

#[cfg(test)]
thread_local! {
    /// The connector the tests of this thread give the overview instead of
    /// the process's.
    pub(super) static TEST_CONNECTOR: std::cell::RefCell<Option<Arc<dyn SessionConnector>>> =
        const { std::cell::RefCell::new(None) };
}

/// The connector the overview's links come from.
fn connector() -> Option<Arc<dyn SessionConnector>> {
    #[cfg(test)]
    if let Some(c) = TEST_CONNECTOR.with(|c| c.borrow().clone()) {
        return Some(c);
    }
    crate::instance::session_connector()
}

/// The wall clock in milliseconds since the Unix epoch.
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// `why` as a sentence: a capital first letter and a full stop.
fn sentence(why: &str) -> String {
    let mut s = why.trim().to_owned();
    if let Some(first) = s.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    if !s.ends_with('.') {
        s.push('.');
    }
    s
}

fn hint(f: SessionFocus) -> FocusHint {
    match f {
        SessionFocus::Pane { tab, pane } => FocusHint::Pane { tab, pane },
        SessionFocus::Parked(p) => FocusHint::Parked(p),
    }
}

/// The session window of session `name` on `daemon`, as the session
/// picker asks for it, with the pane to focus.
fn session_window(
    daemon: &OverviewTarget,
    name: String,
    focus: Option<Box<FocusHint>>,
) -> SessionWindow {
    let mut w = SessionWindow {
        session: Some(name),
        focus,
        ..SessionWindow::default()
    };
    match daemon {
        OverviewTarget::Local => {}
        OverviewTarget::Ssh(a) => w.host = Some(a.clone()),
        OverviewTarget::Paired { sel, via, .. } => {
            w.paired = Some(sel.clone());
            w.via = *via;
        }
        OverviewTarget::Account(owner) => w.of = Some(owner.clone()),
    }
    w
}

/// The overview's state in its window.
pub(super) struct OverviewState {
    model: Overview,
    /// One link per daemon the overview reaches.
    links: HashMap<OverviewTarget, Box<dyn OverviewLink>>,
    /// Daemons whose tree or link failed: not asked again (a host over SSH
    /// could ask for a password each time) until the person refreshes or
    /// expands them again.
    failed: HashSet<OverviewTarget>,
    /// When each linked daemon's tree is asked again.
    next_tree: HashMap<OverviewTarget, Instant>,
    /// The pane being previewed and when to ask for it next.
    asking: Option<(PaneSource, Instant)>,
    /// The preview terminal drawn, and whose it is.
    shown: Option<(PaneSource, Terminal)>,
    /// `shown` changed: the renderer's view of it starts anew.
    fresh: bool,
    /// This process's windows as last given to the model.
    windows: Vec<LocalWindow>,
    next_windows: Instant,
    /// The paired daemons (from the local daemon, on a thread).
    known: Option<Receiver<Vec<OverviewTarget>>>,
    paired: Vec<OverviewTarget>,
    /// The first tree row shown, and the selection it was placed for.
    top: usize,
    placed_for: Option<usize>,
    /// The overview was closed while it was taken out of the window.
    closed: bool,
}

impl std::fmt::Debug for OverviewState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OverviewState")
            .field("links", &self.links.len())
            .field("failed", &self.failed)
            .field("rows", &self.model.rows().len())
            .finish_non_exhaustive()
    }
}

/// Where the preview is drawn, the text of its cells row by row, and its
/// cursor among them ([`TerminalWindow::overview_preview_cells`]).
type PreviewCells = (GridGeometry, Vec<Vec<String>>, (u16, u16));

/// Where the overview's parts are, in pixels and cells.
#[derive(Clone, Copy, Debug)]
struct Frame {
    /// `x, y, width, height` of the whole overview.
    area: [u32; 4],
    cw: u32,
    ch: u32,
    cols: u32,
    rows: u32,
    /// Cells of the tree side (the whole width without the preview).
    tree_cols: u32,
    preview: bool,
    /// Lines of the tree (between the filter line and the hint).
    list_rows: u32,
    hint: bool,
}

impl Frame {
    fn x(&self, col: u32) -> f32 {
        (self.area[0] + col * self.cw) as f32
    }
    fn y(&self, row: u32) -> f32 {
        (self.area[1] + row * self.ch) as f32
    }
    /// The preview's area under its header line: `x, y, cols, rows`.
    fn preview_cells(&self) -> (u32, u32, u32, u32) {
        let x = self.area[0] + (self.tree_cols + 1) * self.cw;
        let y = self.area[1] + self.ch;
        (
            x,
            y,
            self.cols.saturating_sub(self.tree_cols + 1),
            self.rows.saturating_sub(1),
        )
    }
}

fn rect(r: [f32; 4], color: [u8; 4]) -> ChromeItem {
    ChromeItem::Rect {
        rect: r,
        color,
        kind: RectKind::Solid,
        border: 0.0,
    }
}

fn text(t: &str, r: [f32; 4], color: [u8; 4], align: TextAlign, bold: bool) -> ChromeItem {
    ChromeItem::Text(ChromeText {
        text: t.to_owned(),
        rect: r,
        color,
        align,
        bold,
    })
}

impl TerminalWindow {
    // ------------------------------------------------------------ public

    /// Whether the overview is open.
    pub fn overview_open(&self) -> bool {
        self.overview.is_some()
    }

    /// The overview's model while it is open (tests, the smoke run).
    pub fn overview(&self) -> Option<&Overview> {
        self.overview.as_ref().map(|o| &o.model)
    }

    /// Where the preview is drawn (its grid geometry) and the text of the
    /// cells it shows, row by row, with its cursor in those cells; `None`
    /// while no preview is shown (the smoke run judges the frame by it).
    pub fn overview_preview_cells(&self) -> Option<PreviewCells> {
        let st = self.overview.as_ref()?;
        let (src, term) = st.shown.as_ref()?;
        let p = st.model.preview()?;
        if p.source.as_ref() != Some(src) || !p.ready {
            return None;
        }
        let f = self.overview_frame();
        let (viewport, window) = Self::preview_place(&f, term)?;
        let g = GridGeometry::compute_in(
            self.renderer.geometry().surface,
            viewport,
            &self.renderer.metrics(),
        );
        let (cols, rows) =
            window.map_or((term.size().cols, term.size().rows), |w| (w.cols, w.rows));
        let cells = (0..rows)
            .map(|r| {
                term.grid()
                    .active_row(r)
                    .map(|row| {
                        row.cells()
                            .take(usize::from(cols))
                            .map(|c| c.text())
                            .collect()
                    })
                    .unwrap_or_default()
            })
            .collect();
        let c = term.cursor();
        Some((g, cells, (c.col, c.row)))
    }

    /// Selects row `index` of the tree as a click does (tests).
    #[cfg(test)]
    pub(super) fn overview_test_select(&mut self, host: &mut dyn Host, index: usize) {
        self.with_overview(host, |w, host, st| {
            let effects = st.model.select_row(index);
            w.overview_effects(host, st, effects);
        });
    }

    // ------------------------------------------------------- open, close

    /// `open_overview`: opens the overview, or closes it when it is open.
    pub(super) fn toggle_overview(&mut self, host: &mut dyn Host) {
        if self.overview.is_some() {
            self.close_overview(host);
            return;
        }
        self.close_palette(host, false);
        self.preedit = None;
        self.mouse.selecting = None;
        self.mouse.divider = None;
        let now = Instant::now();
        let mut st = Box::new(OverviewState {
            model: Overview::new(
                super::title::home_dir(),
                cfg!(target_os = "linux"),
                Some(self.id),
            ),
            links: HashMap::new(),
            failed: HashSet::new(),
            next_tree: HashMap::new(),
            asking: None,
            shown: None,
            fresh: false,
            windows: Vec::new(),
            next_windows: now,
            known: None,
            paired: Vec::new(),
            top: 0,
            placed_for: None,
            closed: false,
        });
        // The paired daemons come from the local daemon, which is never
        // started for them: on a thread, the answer wakes the window.
        if let Some(c) = connector() {
            let (tx, rx) = std::sync::mpsc::channel();
            let waker = self.pane().waker().clone();
            let spawned = std::thread::Builder::new()
                .name("overview-paired".into())
                .spawn(move || {
                    let known = c.known_daemons().unwrap_or_default();
                    let targets: Vec<OverviewTarget> = super::session_picker::entries(&known)
                        .into_iter()
                        .filter(|e| !e.key_changed)
                        .filter_map(|e| {
                            let d = known.iter().find(|d| d.key_id == e.key_id)?;
                            Some(OverviewTarget::Paired {
                                sel: d.selector(),
                                via: Some(match e.via {
                                    super::session_picker::Via::Direct => {
                                        crate::launch::PairedVia::Direct
                                    }
                                    super::session_picker::Via::Hosted => {
                                        crate::launch::PairedVia::Hosted
                                    }
                                }),
                                name: e.title,
                            })
                        })
                        .collect();
                    let _ = tx.send(targets);
                    waker.wake();
                });
            if spawned.is_ok() {
                st.known = Some(rx);
            }
        }
        let windows = self.overview_local(&st.paired);
        let mut effects = st.model.local_changed(windows.clone(), now_ms());
        st.windows = windows;
        st.next_windows = now + WINDOWS_EVERY;
        effects.extend(st.model.start());
        self.overview = Some(st);
        self.pointer = PointerShape::Default;
        host.set_pointer(PointerShape::Default);
        host.schedule_wake(now + WINDOWS_EVERY);
        self.overview_run(host, effects);
        host.request_redraw();
    }

    /// Closes the overview: its links (and so their connections) and the
    /// preview go; the panes are drawn again from the next frame.
    pub(super) fn close_overview(&mut self, host: &mut dyn Host) {
        if self.overview.take().is_none() {
            return;
        }
        self.overview_closed(host);
    }

    fn overview_closed(&mut self, host: &mut dyn Host) {
        let mut keep: Vec<ViewKey> = self.panes.keys().map(|p| ViewKey(p.0)).collect();
        keep.push(ViewKey::PRIMARY);
        self.renderer.retain_views(&keep);
        self.preedit = None;
        let shape = self.pointer_for_modes(self.focused_pane());
        self.pointer = shape;
        host.set_pointer(shape);
        host.request_redraw();
    }

    /// Runs `f` with the overview taken out of the window, and puts it back
    /// unless it was closed meanwhile.
    fn with_overview<R>(
        &mut self,
        host: &mut dyn Host,
        f: impl FnOnce(&mut Self, &mut dyn Host, &mut OverviewState) -> R,
    ) -> Option<R> {
        let mut st = self.overview.take()?;
        let r = f(self, &mut *host, &mut st);
        if st.closed {
            self.overview_closed(host);
        } else if self.overview.is_none() {
            self.overview = Some(st);
        }
        Some(r)
    }

    /// This process's windows, a paired daemon's session window listed
    /// under the name the overview lists that daemon by.
    fn overview_local(&mut self, paired: &[OverviewTarget]) -> Vec<LocalWindow> {
        let mut windows = self.overview_windows();
        for w in &mut windows {
            let Some(k) = w.session.as_mut() else {
                continue;
            };
            let OverviewTarget::Paired { sel, via, .. } = &k.daemon else {
                continue;
            };
            let known = paired.iter().find(|p| match p {
                OverviewTarget::Paired {
                    sel: s,
                    via: v,
                    name,
                } => (s == sel || name == sel) && (via.is_none() || v == via),
                _ => false,
            });
            if let Some(p) = known {
                k.daemon = p.clone();
            }
        }
        windows
    }

    // ------------------------------------------------------------ effects

    /// Carries out the model's effects (and the ones they lead to).
    fn overview_run(&mut self, host: &mut dyn Host, effects: Vec<OverviewEffect>) {
        self.with_overview(host, |w, host, st| w.overview_effects(host, st, effects));
    }

    fn overview_effects(
        &mut self,
        host: &mut dyn Host,
        st: &mut OverviewState,
        effects: Vec<OverviewEffect>,
    ) {
        let now = Instant::now();
        let mut queue: VecDeque<OverviewEffect> = effects.into();
        while let Some(e) = queue.pop_front() {
            if st.closed {
                return;
            }
            match e {
                OverviewEffect::Redraw => host.request_redraw(),
                OverviewEffect::Close => st.closed = true,
                OverviewEffect::Connect(t) => queue.extend(self.overview_link(st, &t)),
                OverviewEffect::AskTree(t) => queue.extend(self.overview_ask_tree(st, &t, now)),
                OverviewEffect::AskPreview(s) => {
                    let at = match &st.asking {
                        // The same pane again (a refresh): now.
                        Some((a, _)) if *a == s => now,
                        _ => now + SETTLE,
                    };
                    st.asking = Some((s, at));
                    host.schedule_wake(at);
                }
                OverviewEffect::Prompt(p) => {
                    let prompt = match p {
                        PromptKind::AnotherHost => TextPrompt::SessionHost,
                        PromptKind::AnotherAccount => TextPrompt::SessionAccount,
                    };
                    self.palette = Some(super::PaletteState {
                        palette: Palette::text_prompt(prompt, ""),
                        previewing: false,
                    });
                    self.preedit = None;
                    host.request_redraw();
                }
                OverviewEffect::Go(target) => self.overview_go(host, target),
            }
        }
    }

    /// Makes the link to `t` (once); a refusal is that daemon's failure.
    fn overview_link(&mut self, st: &mut OverviewState, t: &OverviewTarget) -> Vec<OverviewEffect> {
        if st.links.contains_key(t) {
            return Vec::new();
        }
        let waker = self.pane().waker().clone();
        let made = match connector() {
            Some(c) => c.overview(t.clone(), waker),
            None => Err(crate::session::OVERVIEW_UNAVAILABLE.to_owned()),
        };
        match made {
            Ok(link) => {
                st.links.insert(t.clone(), link);
                Vec::new()
            }
            Err(why) => {
                st.failed.insert(t.clone());
                st.model.tree_arrived(t, Err(why), now_ms())
            }
        }
    }

    /// Asks `t` for its tree, unless it failed (the person refreshes or
    /// expands it to ask again); a missing link is made first.
    fn overview_ask_tree(
        &mut self,
        st: &mut OverviewState,
        t: &OverviewTarget,
        now: Instant,
    ) -> Vec<OverviewEffect> {
        if st.failed.contains(t) {
            return Vec::new();
        }
        let out = self.overview_link(st, t);
        if let Some(link) = st.links.get_mut(t) {
            link.ask_tree(true);
            let every = if *t == OverviewTarget::Local {
                LOCAL_TREE_EVERY
            } else {
                OTHER_TREE_EVERY
            };
            st.next_tree.insert(t.clone(), now + every);
        }
        out
    }

    /// Daemons the person asks again: a refresh asks every one, an
    /// expansion the one expanded.
    fn overview_retry(&mut self, st: &mut OverviewState, which: Option<&OverviewTarget>) {
        match which {
            Some(t) => {
                st.failed.remove(t);
            }
            None => st.failed.clear(),
        }
    }

    /// The overview's Enter.
    fn overview_go(&mut self, host: &mut dyn Host, target: Target) {
        let (window, ask) = match target {
            Target::FocusLocal { window, tab, pane } => (window, FocusAsk::Local { tab, pane }),
            Target::RestoreParkedLocal { window, pane } => (window, FocusAsk::Parked(pane)),
            Target::FocusSessionWindow { window, focus } => {
                (window, FocusAsk::Session(focus.map(hint)))
            }
            Target::OpenSession {
                daemon,
                session,
                focus,
            } => {
                host.request_window(WindowRequest {
                    session: Some(session_window(
                        &daemon,
                        session,
                        focus.map(|f| Box::new(hint(f))),
                    )),
                    ..WindowRequest::default()
                });
                return;
            }
        };
        if window == self.id {
            self.focus_asked(host, ask, false);
        } else if !self.process.with_windows(|b| b.ask_focus(window, ask)) {
            self.show_banner("That window has closed.".into(), BannerKind::Warning);
            host.request_redraw();
        }
    }

    /// Carries out what an overview asked of this window (its own, or
    /// another window's: then the window is brought to the front). Its own
    /// overview closes.
    pub(super) fn focus_asked(&mut self, host: &mut dyn Host, ask: FocusAsk, present: bool) {
        self.close_overview(host);
        let failed = match ask {
            FocusAsk::Local { tab, pane } => {
                self.select_tab_id(host, tab);
                self.focus_pane(host, pane);
                None
            }
            FocusAsk::Parked(pane) => self
                .restore_parked(
                    host,
                    crate::park::TaskSelector::Id(pane.0),
                    super::park::RestoreTarget::Beside,
                )
                .err()
                .map(|e| match e {
                    crate::action::ActionError::Unavailable(why) => why.to_owned(),
                    e => e.to_string(),
                }),
            FocusAsk::Session(Some(h)) => self
                .session_focus(h, Instant::now())
                .err()
                .map(str::to_owned),
            FocusAsk::Session(None) => None,
        };
        if let Some(why) = failed {
            self.show_banner(sentence(&why), BannerKind::Warning);
        }
        if present {
            host.present_window(None);
        }
        host.request_redraw();
    }

    /// A daemon the person named in the overview's prompt ("Another
    /// host…", "Another account…"); `false` when no overview is open (the
    /// session picker takes it).
    pub(super) fn overview_daemon_chosen(
        &mut self,
        host: &mut dyn Host,
        which: OverviewTarget,
    ) -> bool {
        self.with_overview(host, |w, host, st| {
            w.overview_retry(st, Some(&which));
            let effects = st.model.add_and_open(which.clone());
            // Listed before: its link exists, so it is asked here.
            let mut effects = effects;
            if !effects
                .iter()
                .any(|e| matches!(e, OverviewEffect::AskTree(_)))
            {
                effects.push(OverviewEffect::AskTree(which));
            }
            w.overview_effects(host, st, effects);
        })
        .is_some()
    }

    // --------------------------------------------------------------- wake

    /// Once per wake while the overview is open: the paired daemons, the
    /// links' answers, this process's windows, the trees and the preview
    /// due. Returns whether to redraw.
    pub(super) fn overview_wake(&mut self, host: &mut dyn Host, now: Instant) -> bool {
        self.with_overview(host, |w, host, st| w.overview_tick(host, st, now))
            .unwrap_or(false)
    }

    fn overview_tick(&mut self, host: &mut dyn Host, st: &mut OverviewState, now: Instant) -> bool {
        let mut redraw = false;
        let mut effects = Vec::new();
        let ms = now_ms();
        if let Some(rx) = &st.known {
            match rx.try_recv() {
                Ok(paired) => {
                    st.known = None;
                    effects.extend(st.model.add_daemons(&paired));
                    st.paired = paired;
                    // Their session windows are listed under them now.
                    st.next_windows = now;
                }
                Err(TryRecvError::Disconnected) => st.known = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        // The links' answers.
        let targets: Vec<OverviewTarget> = st.links.keys().cloned().collect();
        for t in targets {
            let answers = st
                .links
                .get_mut(&t)
                .map(|l| l.take_answers())
                .unwrap_or_default();
            for a in answers {
                match a {
                    OverviewAnswer::Tree(r) => {
                        if r.is_err() {
                            st.failed.insert(t.clone());
                        }
                        effects.extend(st.model.tree_arrived(&t, r, ms));
                    }
                    OverviewAnswer::Peek {
                        session,
                        pane,
                        result,
                    } => {
                        let src = PaneSource::Remote {
                            daemon: t.clone(),
                            session,
                            pane,
                        };
                        redraw |= Self::preview_answer(
                            st,
                            src,
                            result.map(|p| (p.cols, p.rows, *p.terminal)),
                        );
                    }
                    // r7: O fills this (who shows each session, and the
                    // answer to a raise). Until then neither is used.
                    OverviewAnswer::Shown(_) | OverviewAnswer::RaiseDone { .. } => {}
                }
            }
        }
        // This process's windows, at most twice a second.
        if now >= st.next_windows {
            st.next_windows = now + WINDOWS_EVERY;
            let windows = self.overview_local(&st.paired);
            if windows != st.windows {
                effects.extend(st.model.local_changed(windows.clone(), ms));
                st.windows = windows;
            }
        }
        host.schedule_wake(st.next_windows);
        // The trees due.
        let due: Vec<OverviewTarget> = st
            .next_tree
            .iter()
            .filter(|(_, at)| now >= **at)
            .map(|(t, _)| t.clone())
            .collect();
        for t in due {
            effects.extend(self.overview_ask_tree(st, &t, now));
        }
        if let Some(at) = st.next_tree.values().min() {
            host.schedule_wake(*at);
        }
        // The preview due.
        let selected = st.model.preview().and_then(|p| p.source.clone());
        if st.asking.as_ref().map(|(s, _)| s) != selected.as_ref() {
            st.asking = None;
        }
        if let Some((src, at)) = st.asking.clone() {
            if now >= at {
                let every = self.overview_ask_preview(st, &src);
                st.asking = Some((src, now + every));
                redraw = true;
            }
            if let Some((_, at)) = &st.asking {
                host.schedule_wake(*at);
            }
        }
        if !effects.is_empty() {
            redraw = true;
            self.overview_effects(host, st, effects);
        }
        redraw
    }

    /// Asks for `src`'s screen; returns when to ask again.
    fn overview_ask_preview(&mut self, st: &mut OverviewState, src: &PaneSource) -> Duration {
        match src {
            PaneSource::Local { window, pane } => {
                let r = self
                    .overview_preview(*window, *pane)
                    .map(|t| (t.size().cols, t.size().rows, t))
                    .ok_or_else(|| PANE_CLOSED.to_owned());
                Self::preview_answer(st, src.clone(), r);
                LOCAL_EVERY
            }
            PaneSource::Remote {
                daemon,
                session,
                pane,
            } => {
                // A daemon that failed is not reached again for a preview.
                if !st.failed.contains(daemon)
                    && let Some(link) = st.links.get_mut(daemon)
                {
                    link.ask_peek(*session, *pane);
                }
                REMOTE_EVERY
            }
        }
    }

    /// A preview arrived: kept when the model takes it. Returns whether it
    /// did (redraw).
    fn preview_answer(
        st: &mut OverviewState,
        src: PaneSource,
        r: Result<(u16, u16, Terminal), String>,
    ) -> bool {
        match r {
            Ok((cols, rows, term)) => {
                if st.model.preview_arrived(&src, Ok(PreviewOk { cols, rows })) {
                    st.shown = Some((src, term));
                    st.fresh = true;
                    true
                } else {
                    false
                }
            }
            Err(why) => st.model.preview_arrived(&src, Err(why)),
        }
    }

    // ------------------------------------------------------------- input

    /// An input event while the overview is open: `true` when the overview
    /// took it (every key, typed text and pointer event; a focus change
    /// and the palette's keys and pre-edit go on).
    pub(super) fn overview_input(&mut self, host: &mut dyn Host, event: &InputEvent) -> bool {
        if self.overview.is_none() {
            return false;
        }
        let palette = self.palette.is_some();
        match event {
            InputEvent::Focus(_) => false,
            InputEvent::Key(_) | InputEvent::Ime(_) if palette => false,
            // The pre-edit shows in the filter (`grid_preedit` keeps it
            // off the panes' views, which are not drawn anyway).
            InputEvent::Ime(ImeEvent::Preedit { .. }) => false,
            InputEvent::Ime(ImeEvent::Commit(t)) => {
                self.preedit = None;
                let keys: Vec<OverviewKey> = super::strip_controls(t)
                    .chars()
                    .map(OverviewKey::Char)
                    .collect();
                self.overview_keys(host, keys);
                host.request_redraw();
                true
            }
            InputEvent::Key(k) => {
                self.overview_key(host, &k.event);
                true
            }
            InputEvent::Mouse(m) => {
                if !palette {
                    self.overview_mouse(host, m);
                }
                true
            }
            InputEvent::Scroll(s) => {
                if !palette {
                    self.overview_scroll(host, s);
                }
                true
            }
        }
    }

    fn overview_key(&mut self, host: &mut dyn Host, ev: &KeyEvent) {
        if ev.kind == KeyEventKind::Release {
            self.consumed_keys.remove(&ev.key);
            return;
        }
        self.consumed_keys.insert(ev.key);
        if let Some(action) = self.keymap.lookup(ev)
            && STILL_BOUND.contains(&action.id())
        {
            if let Err(e) = self.perform(host, &action) {
                self.show_banner(format!("{}: {e}", action.as_str()), BannerKind::Warning);
                host.request_redraw();
            }
            return;
        }
        let held = ev.mods.0 & (Modifiers::CTRL.0 | Modifiers::ALT.0 | Modifiers::SUPER.0);
        let k = match &ev.key {
            Key::Char(c)
                if held == Modifiers::CTRL.0
                    && (c.eq_ignore_ascii_case(&'r') || ev.base_layout == Some('r')) =>
            {
                Some(OverviewKey::Refresh)
            }
            Key::Named(n) if held == 0 => match n {
                NamedKey::Up => Some(OverviewKey::Up),
                NamedKey::Down => Some(OverviewKey::Down),
                NamedKey::PageUp => Some(OverviewKey::PageUp),
                NamedKey::PageDown => Some(OverviewKey::PageDown),
                NamedKey::Home => Some(OverviewKey::Home),
                NamedKey::End => Some(OverviewKey::End),
                NamedKey::Left => Some(OverviewKey::Left),
                NamedKey::Right => Some(OverviewKey::Right),
                NamedKey::Tab => Some(OverviewKey::Tab),
                NamedKey::Enter => Some(OverviewKey::Enter),
                NamedKey::Escape => Some(OverviewKey::Esc),
                NamedKey::Backspace => Some(OverviewKey::Backspace),
                _ => None,
            },
            _ => None,
        };
        match k {
            Some(k) => self.overview_keys(host, vec![k]),
            None => {
                if let Some(t) = crate::palette::typed_text(ev) {
                    self.overview_keys(host, t.chars().map(OverviewKey::Char).collect());
                }
            }
        }
    }

    /// Keys for the model, in order.
    fn overview_keys(&mut self, host: &mut dyn Host, keys: Vec<OverviewKey>) {
        self.with_overview(host, |w, host, st| {
            for k in keys {
                if st.closed {
                    break;
                }
                if k == OverviewKey::Refresh {
                    w.overview_retry(st, None);
                }
                let again = matches!(
                    k,
                    OverviewKey::Right | OverviewKey::Tab | OverviewKey::Enter
                )
                .then(|| Self::failed_collapsed(st))
                .flatten();
                let effects = st.model.key(k);
                w.overview_after(host, st, again, effects);
            }
        });
    }

    /// The selected row, when it is a failed daemon shown collapsed: one
    /// the person expands again.
    fn failed_collapsed(st: &OverviewState) -> Option<OverviewTarget> {
        let r = st.model.rows().get(st.model.selected_index()?)?;
        match &r.kind {
            NodeKind::Daemon { which } if !r.expanded && st.failed.contains(which) => {
                Some(which.clone())
            }
            _ => None,
        }
    }

    /// The model's effects after a key or a click; a failed daemon expanded
    /// again is asked again.
    fn overview_after(
        &mut self,
        host: &mut dyn Host,
        st: &mut OverviewState,
        again: Option<OverviewTarget>,
        mut effects: Vec<OverviewEffect>,
    ) {
        if let Some(t) = again {
            self.overview_retry(st, Some(&t));
            effects.push(OverviewEffect::AskTree(t));
        }
        self.overview_effects(host, st, effects);
    }

    fn overview_mouse(&mut self, host: &mut dyn Host, m: &MouseInput) {
        self.mouse.pos = (m.x, m.y);
        // The strip (and a drawn caption) works as without the overview.
        if (self.strip_height_now() > 0 || self.mouse.tab_drag.is_some())
            && self.strip_mouse(host, m)
        {
            return;
        }
        if self.pointer != PointerShape::Default {
            self.pointer = PointerShape::Default;
            host.set_pointer(PointerShape::Default);
        }
        let MouseInputKind::Press(crabitty_vt_core::input::MouseButton::Left) = m.kind else {
            return;
        };
        let Some(index) = self.overview_row_at(m.x, m.y) else {
            return;
        };
        let double = m.clicks >= 2;
        self.with_overview(host, |w, host, st| {
            let mut effects = st.model.select_row(index);
            let again = double.then(|| Self::failed_collapsed(st)).flatten();
            if double {
                effects.extend(st.model.key(OverviewKey::Enter));
            }
            w.overview_after(host, st, again, effects);
        });
    }

    /// The tree row under a surface point.
    fn overview_row_at(&self, x: f64, y: f64) -> Option<usize> {
        let f = self.overview_frame();
        let st = self.overview.as_ref()?;
        let left = f64::from(f.area[0]);
        let right = f64::from(f.area[0] + f.tree_cols * f.cw);
        let top = f64::from(f.y(1));
        let bottom = top + f64::from(f.list_rows * f.ch);
        if x < left || x >= right || y < top || y >= bottom {
            return None;
        }
        let line = ((y - top) / f64::from(f.ch)) as usize;
        let index = st.top + line;
        (index < st.model.rows().len()).then_some(index)
    }

    fn overview_scroll(&mut self, host: &mut dyn Host, s: &ScrollInput) {
        if !s.lines.is_finite() || s.lines == 0.0 {
            return;
        }
        self.mouse.scroll_accum = (self.mouse.scroll_accum + s.lines).clamp(-1e6, 1e6);
        let lines = self.mouse.scroll_accum.trunc();
        if lines == 0.0 {
            return;
        }
        self.mouse.scroll_accum -= lines;
        let f = self.overview_frame();
        let Some(st) = self.overview.as_mut() else {
            return;
        };
        let last = st.model.rows().len().saturating_sub(f.list_rows as usize);
        // Positive lines go up (towards the first row).
        let top = st.top as i64 - lines as i64;
        st.top = top.clamp(0, last as i64) as usize;
        host.request_redraw();
    }

    // ------------------------------------------------------------- render

    /// The overview's parts for the window's size and font.
    fn overview_frame(&self) -> Frame {
        let g = self.renderer.geometry();
        let strip = self.strip_height_now();
        let area = [
            0,
            strip,
            g.surface.width,
            g.surface.height.saturating_sub(strip),
        ];
        let cw = u32::from(g.cell_width.max(1));
        let ch = u32::from(g.cell_height.max(1));
        let cols = (area[2] / cw).max(1);
        let rows = (area[3] / ch).max(1);
        let preview = cols >= MIN_COLS && rows >= MIN_ROWS;
        let tree_cols = if preview {
            (cols * 2 / 5).max(24).min(cols.saturating_sub(2))
        } else {
            cols
        };
        let hint = rows >= 8;
        let list_rows = rows.saturating_sub(1 + u32::from(hint)).max(1);
        Frame {
            area,
            cw,
            ch,
            cols,
            rows,
            tree_cols,
            preview,
            list_rows,
            hint,
        }
    }

    /// Where the preview terminal goes: its viewport, and the part of its
    /// grid drawn when it is larger than the area (its top-left part);
    /// a smaller one is centred.
    fn preview_place(f: &Frame, term: &Terminal) -> Option<(Viewport, Option<GridWindow>)> {
        if !f.preview {
            return None;
        }
        let (x, y, ac, ar) = f.preview_cells();
        if ac == 0 || ar == 0 {
            return None;
        }
        let size = term.size();
        let (tc, tr) = (u32::from(size.cols), u32::from(size.rows));
        let (c, r) = (tc.min(ac), tr.min(ar));
        let ox = (ac - c) / 2;
        let oy = (ar - r) / 2;
        let viewport = Viewport {
            rect: [x + ox * f.cw, y + oy * f.ch, c * f.cw, r * f.ch],
            padding: 0,
        };
        let window = (tc > ac || tr > ar).then(|| GridWindow {
            col: 0,
            row: 0,
            cols: u16::try_from(c).unwrap_or(u16::MAX),
            rows: u16::try_from(r).unwrap_or(u16::MAX),
        });
        Some((viewport, window))
    }

    /// Draws the overview instead of the panes (one branch of `render`).
    pub(super) fn render_overview<B: Backend>(
        &mut self,
        backend: &mut B,
        target: B::Target<'_>,
        now: Instant,
    ) -> Result<RenderReport, BackendError> {
        let toast_wake = self.toast_frame(now);
        let Some(mut st) = self.overview.take() else {
            return Ok(RenderReport::default());
        };
        let f = self.overview_frame();
        st.model.set_page(f.list_rows as usize);
        // The selection stays in sight; the wheel moves the rows alone.
        let len = st.model.rows().len();
        let page = f.list_rows as usize;
        if let Some(sel) = st.model.selected_index()
            && st.placed_for != Some(sel)
        {
            if sel < st.top {
                st.top = sel;
            } else if sel >= st.top + page {
                st.top = sel + 1 - page;
            }
            st.placed_for = Some(sel);
        }
        st.top = st.top.min(len.saturating_sub(page));
        if st.fresh {
            let mut keep: Vec<ViewKey> = self.panes.keys().map(|p| ViewKey(p.0)).collect();
            keep.push(ViewKey::PRIMARY);
            self.renderer.retain_views(&keep);
            st.fresh = false;
        }
        let mut views = Vec::new();
        let mut outcome = CaptureOutcome::default();
        let ready = st
            .model
            .preview()
            .filter(|p| p.ready)
            .and_then(|p| p.source.clone());
        if let Some((src, term)) = st.shown.as_mut()
            && ready.as_ref() == Some(&*src)
            && let Some((viewport, window)) = Self::preview_place(&f, term)
        {
            let input = ViewInput {
                scroll_back: 0,
                selection: &[],
                preedit: None,
                banner: None,
                focused: false,
                cursor_blink_on: true,
                highlights: &[],
            };
            outcome = self
                .renderer
                .capture_view(PREVIEW, term, &input, viewport, now);
            views.push(SceneView {
                key: PREVIEW,
                viewport,
                dim: 0.0,
                window,
            });
        }
        let mut chrome = Vec::new();
        if self.strip_height_now() > 0 {
            let colors = self.chrome_colors();
            let scale = self.renderer.geometry().surface.scale.0;
            let model = self.chrome_model();
            let strip = self.strip_layout();
            chrome.extend(crate::chrome::strip_items(
                &model,
                &strip,
                &colors,
                &self.chrome_state,
                scale,
                self.transparent_strip,
            ));
        }
        chrome.extend(self.overview_items(&st, &f, !views.is_empty()));
        let mut overlay = self.toast_items();
        if let Some(p) = &self.palette {
            let area = f.area.map(|v| v as f32);
            let preedit = self.preedit.as_ref().map(|p| p.text.as_str());
            overlay.extend(p.palette.overlay(
                area,
                &self.overlay_metrics(),
                &self.overlay_style(),
                preedit,
            ));
        }
        self.overview = Some(st);
        let scene = Scene {
            views: &views,
            chrome: &chrome,
            overlay: &overlay,
            clear_outside_views: self.transparent_strip || self.glass,
        };
        let prepared = self.renderer.prepare_scene(backend.caps(), &scene);
        let result = backend.draw(&prepared.frame(), target);
        match result {
            Ok(_) => {}
            Err(BackendError::Lost) => {
                backend.reset();
                self.renderer.invalidate_gpu();
                return Err(BackendError::Lost);
            }
            Err(e) => return Err(e),
        }
        self.frames += 1;
        let wake_at = [toast_wake, outcome.wake_at].into_iter().flatten().min();
        Ok(RenderReport {
            drew: true,
            first_content: false,
            wake_at,
        })
    }

    /// The filter, the tree, the divider, the header, the preview's
    /// sentence and the hint, as chrome items.
    fn overview_items(&self, st: &OverviewState, f: &Frame, drawn: bool) -> Vec<ChromeItem> {
        let style = self.overlay_style();
        let m = self.overlay_metrics();
        let width = |s: &str| self.renderer.chrome_text_width(s) as f32;
        let (cw, ch) = (f.cw as f32, f.ch as f32);
        let mut out = Vec::new();
        let tree_w = f.tree_cols as f32 * cw;
        let area_h = f.area[3] as f32;
        out.push(rect([f.x(0), f.y(0), tree_w, area_h], style.background));
        // The filter line.
        let label_w = width(FILTER_LABEL) + cw;
        out.push(text(
            FILTER_LABEL,
            [f.x(1), f.y(0), label_w, ch],
            style.dim,
            TextAlign::Start,
            false,
        ));
        let fx = f.x(1) + label_w;
        let fw = (tree_w - label_w - 2.0 * cw).max(cw);
        let preedit = self.preedit.as_ref().map(|p| p.text.as_str());
        crate::palette::field(
            &mut out,
            [fx, f.y(0), fw, ch],
            st.model.filter(),
            preedit,
            style.foreground,
            &style,
            &m,
        );
        // The tree.
        let rows = st.model.rows();
        let selected = st.model.selected_index();
        let end = (st.top + f.list_rows as usize).min(rows.len());
        let bar = (f.cw / 4).max(2) as f32;
        let right = f.x(0) + tree_w - bar - cw / 2.0;
        for (line, i) in (st.top..end).enumerate() {
            let r = &rows[i];
            let y = f.y(1 + line as u32);
            if Some(i) == selected {
                out.push(rect([f.x(0), y, tree_w, ch], style.selected_background));
            }
            let mut x = f.x(1) + f32::from(r.depth) * 2.0 * cw;
            if r.expandable {
                let mark = if r.expanded { "\u{25be}" } else { "\u{25b8}" };
                out.push(text(
                    mark,
                    [x, y, cw, ch],
                    style.dim,
                    TextAlign::Start,
                    false,
                ));
            }
            x += 2.0 * cw;
            let color = if matches!(r.kind, NodeKind::Notice(_)) {
                style.dim
            } else {
                style.foreground
            };
            let mut put = |s: &str, color: [u8; 4], x: &mut f32| {
                if s.is_empty() || *x >= right {
                    return;
                }
                let w = width(s).min(right - *x);
                out.push(text(s, [*x, y, w, ch], color, TextAlign::Start, false));
                *x += w + 2.0 * cw;
            };
            put(&r.title, color, &mut x);
            let badges: Vec<&str> = r.badges.iter().map(|b| b.text()).collect();
            put(&badges.join(" "), style.accent, &mut x);
            put(&r.detail, style.dim, &mut x);
        }
        // Where the rows shown are among all of them.
        if rows.len() > f.list_rows as usize {
            let track = f.list_rows as f32 * ch;
            let h = (track * f.list_rows as f32 / rows.len() as f32).max(ch / 2.0);
            let y =
                f.y(1) + (track - h) * st.top as f32 / (rows.len() - f.list_rows as usize) as f32;
            out.push(rect([f.x(0) + tree_w - bar, y, bar, h], style.dim));
        }
        // The hint, or the window's banner.
        if f.hint {
            let y = f.y(f.rows - 1);
            match self.banner.as_ref() {
                Some(b) => out.push(text(
                    &b.text,
                    [f.x(1), y, tree_w - 2.0 * cw, ch],
                    style.foreground,
                    TextAlign::Start,
                    false,
                )),
                None => out.push(text(
                    HINT,
                    [f.x(1), y, tree_w - 2.0 * cw, ch],
                    style.dim,
                    TextAlign::Start,
                    false,
                )),
            }
        }
        if !f.preview {
            return out;
        }
        // The divider, the header and the preview's sentence.
        let line = self.renderer.geometry().surface.scale.0.max(1.0).round();
        out.push(rect(
            [f.x(f.tree_cols) + (cw - line) / 2.0, f.y(0), line, area_h],
            style.border,
        ));
        let px = f.x(f.tree_cols + 1);
        let pw = (f.cols.saturating_sub(f.tree_cols + 1)) as f32 * cw;
        out.push(rect([px, f.y(0), pw, ch], style.background));
        let Some(p) = st.model.preview() else {
            return out;
        };
        out.push(text(
            &p.header,
            [px + cw, f.y(0), (pw - 2.0 * cw).max(cw), ch],
            style.foreground,
            TextAlign::Start,
            true,
        ));
        if !drawn && let Some(e) = &p.error {
            let (_, _, _, ar) = f.preview_cells();
            out.push(text(
                e,
                [px + cw, f.y(1 + ar / 2), (pw - 2.0 * cw).max(cw), ch],
                style.dim,
                TextAlign::Center,
                false,
            ));
        }
        out
    }
}
