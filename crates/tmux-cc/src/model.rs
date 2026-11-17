//! What the client knows about the tmux server, kept in step with
//! notifications (spec 11.2). Seeded from `list-sessions`, `list-windows`
//! and `list-panes` replies in the formats of [`crate::commands`], then
//! updated by [`ServerModel::apply`]. Every table is bounded so a hostile
//! server cannot grow it without limit.

use std::collections::BTreeMap;

use crate::layout::{Layout, TreeSpec};
use crate::parser::{Notification, clean_text};

/// Most sessions, windows and panes the model keeps (each).
pub const MAX_ENTRIES: usize = 4096;

/// A tmux session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionInfo {
    /// `$id`.
    pub id: u32,
    /// Name (control characters replaced).
    pub name: String,
}

/// A tmux window (our tab).
#[derive(Clone, Debug, PartialEq)]
pub struct WindowInfo {
    /// `@id`.
    pub id: u32,
    /// Session it was listed under, if known.
    pub session: Option<u32>,
    /// Window index (our tab order), if known.
    pub index: Option<u32>,
    /// Name (control characters replaced).
    pub name: String,
    /// The session's current window.
    pub active: bool,
    /// Zoomed.
    pub zoomed: bool,
    /// Active pane, if known.
    pub active_pane: Option<u32>,
    /// Last layout string tmux sent.
    pub layout: Option<String>,
    /// That layout as a split tree; `None` when it is unknown or could not
    /// be represented (the caller shows the window as unsupported).
    pub tree: Option<TreeSpec>,
}

/// A tmux pane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneInfo {
    /// `%id`.
    pub id: u32,
    /// Window, if known.
    pub window: Option<u32>,
    /// Grid width from the layout.
    pub cols: u16,
    /// Grid height from the layout.
    pub rows: u16,
    /// tmux paused its output (`%pause`); recapture after `%continue`.
    pub paused: bool,
    /// A tmux mode is active (copy mode, …): show "tmux mode active".
    pub in_mode: bool,
    /// Alternate screen on, from `list-panes`.
    pub alternate: bool,
    /// History lines, from `list-panes`.
    pub history: u32,
    /// Cursor `(x, y)`, from `list-panes`.
    pub cursor: (u16, u16),
    /// The pane's first process (`pane_pid`), from `list-panes`; `None`
    /// when empty, not a number, or 0 or 1 (never a pane's own program:
    /// an ancestry check against it would admit every process).
    pub pid: Option<u32>,
}

/// What changed after a notification; the caller acts on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    /// A window appeared: list windows and panes for its name and index.
    WindowAdded(u32),
    /// A window and its panes are gone.
    WindowClosed(u32),
    /// Name changed.
    WindowRenamed(u32),
    /// Layout, zoom or pane set changed.
    Layout(u32),
    /// A layout could not be parsed or represented; the window keeps no
    /// tree.
    LayoutUnusable(u32),
    /// The window's active pane.
    ActivePane {
        /// Window.
        window: u32,
        /// Pane.
        pane: u32,
    },
    /// A pane appeared (from a layout).
    PaneAdded(u32),
    /// A pane is gone.
    PaneClosed(u32),
    /// Output paused.
    Paused(u32),
    /// Output resumed: recapture the pane and insert a gap marker.
    Continued(u32),
    /// Mode entered or left: query `pane_in_mode` (the notification does
    /// not say which).
    PaneMode(u32),
    /// The attached session or its name changed.
    Session,
    /// The session's current window.
    CurrentWindow(u32),
    /// Sessions were created or destroyed: list them again.
    SessionsChanged,
    /// tmux exited.
    Exited,
    /// A table is full; the entry was dropped.
    LimitReached,
}

/// Why a list reply was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListError(pub &'static str);

impl std::fmt::Display for ListError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "bad tmux list reply: {}", self.0)
    }
}

impl std::error::Error for ListError {}

/// What the client knows about the tmux server (sessions, windows, panes).
#[derive(Clone, Debug, Default)]
pub struct ServerModel {
    sessions: BTreeMap<u32, SessionInfo>,
    windows: BTreeMap<u32, WindowInfo>,
    panes: BTreeMap<u32, PaneInfo>,
    attached: Option<u32>,
    current_window: Option<u32>,
    exit: Option<Option<String>>,
}

impl ServerModel {
    /// An empty model.
    pub fn new() -> Self {
        Self::default()
    }

    /// Known sessions.
    pub fn sessions(&self) -> impl Iterator<Item = &SessionInfo> {
        self.sessions.values()
    }

    /// The session the control client is attached to.
    pub fn attached(&self) -> Option<&SessionInfo> {
        self.attached.and_then(|s| self.sessions.get(&s))
    }

    /// The attached session's id, even before it was listed.
    pub fn attached_id(&self) -> Option<u32> {
        self.attached
    }

    /// The attached session's current window.
    pub fn current_window(&self) -> Option<u32> {
        self.current_window
    }

    /// Windows of the attached session (or all windows when unknown), in
    /// index order (unknown indexes last, by id).
    pub fn windows(&self) -> Vec<&WindowInfo> {
        let mut v: Vec<&WindowInfo> = self
            .windows
            .values()
            .filter(|w| {
                self.attached.is_none() || w.session.is_none() || w.session == self.attached
            })
            .collect();
        v.sort_by_key(|w| (w.index.is_none(), w.index, w.id));
        v
    }

    /// A window.
    pub fn window(&self, id: u32) -> Option<&WindowInfo> {
        self.windows.get(&id)
    }

    /// A pane.
    pub fn pane(&self, id: u32) -> Option<&PaneInfo> {
        self.panes.get(&id)
    }

    /// Panes of a window, ordered by id.
    pub fn panes_of(&self, window: u32) -> Vec<&PaneInfo> {
        self.panes
            .values()
            .filter(|p| p.window == Some(window))
            .collect()
    }

    /// `Some(reason)` once tmux sent `%exit`.
    pub fn exited(&self) -> Option<&Option<String>> {
        self.exit.as_ref()
    }

    fn window_mut(&mut self, id: u32, out: &mut Vec<Change>) -> Option<&mut WindowInfo> {
        if !self.windows.contains_key(&id) {
            if self.windows.len() >= MAX_ENTRIES {
                out.push(Change::LimitReached);
                return None;
            }
            self.windows.insert(
                id,
                WindowInfo {
                    id,
                    session: self.attached,
                    index: None,
                    name: String::new(),
                    active: false,
                    zoomed: false,
                    active_pane: None,
                    layout: None,
                    tree: None,
                },
            );
        }
        self.windows.get_mut(&id)
    }

    fn close_window(&mut self, id: u32, out: &mut Vec<Change>) {
        if self.windows.remove(&id).is_some() {
            let gone: Vec<u32> = self
                .panes
                .values()
                .filter(|p| p.window == Some(id))
                .map(|p| p.id)
                .collect();
            for p in gone {
                self.panes.remove(&p);
                out.push(Change::PaneClosed(p));
            }
            if self.current_window == Some(id) {
                self.current_window = None;
            }
            out.push(Change::WindowClosed(id));
        }
    }

    fn set_layout(&mut self, window: u32, layout: &str, zoomed: bool, out: &mut Vec<Change>) {
        let parsed = Layout::parse(layout);
        let tree = parsed.as_ref().ok().and_then(|l| l.to_tree().ok());
        let Some(w) = self.window_mut(window, out) else {
            return;
        };
        w.layout = Some(layout.to_owned());
        w.zoomed = zoomed;
        w.tree = tree.clone();
        let Ok(parsed) = parsed else {
            out.push(Change::LayoutUnusable(window));
            return;
        };
        let now = parsed.panes();
        // Panes that left this window's layout.
        let gone: Vec<u32> = self
            .panes
            .values()
            .filter(|p| p.window == Some(window) && !now.iter().any(|(id, _, _)| *id == p.id))
            .map(|p| p.id)
            .collect();
        for p in gone {
            self.panes.remove(&p);
            out.push(Change::PaneClosed(p));
        }
        for (id, cols, rows) in now {
            match self.panes.get_mut(&id) {
                Some(p) => {
                    p.window = Some(window);
                    p.cols = cols;
                    p.rows = rows;
                }
                None => {
                    if self.panes.len() >= MAX_ENTRIES {
                        out.push(Change::LimitReached);
                        continue;
                    }
                    self.panes
                        .insert(id, new_pane(id, Some(window), cols, rows));
                    out.push(Change::PaneAdded(id));
                }
            }
        }
        out.push(if tree.is_some() {
            Change::Layout(window)
        } else {
            Change::LayoutUnusable(window)
        });
    }

    /// Applies one notification; returns what changed.
    pub fn apply(&mut self, n: &Notification) -> Vec<Change> {
        let mut out = Vec::new();
        match n {
            Notification::LayoutChange {
                window,
                layout,
                zoomed,
            } => self.set_layout(*window, layout, *zoomed, &mut out),
            Notification::WindowAdd { window } => {
                if !self.windows.contains_key(window)
                    && self.window_mut(*window, &mut out).is_some()
                {
                    out.push(Change::WindowAdded(*window));
                }
            }
            Notification::WindowClose { window } => self.close_window(*window, &mut out),
            Notification::WindowRenamed { window, name } => {
                if let Some(w) = self.windows.get_mut(window) {
                    w.name.clone_from(name);
                    out.push(Change::WindowRenamed(*window));
                }
            }
            Notification::WindowPaneChanged { window, pane } => {
                if let Some(w) = self.windows.get_mut(window) {
                    w.active_pane = Some(*pane);
                    out.push(Change::ActivePane {
                        window: *window,
                        pane: *pane,
                    });
                }
            }
            Notification::SessionChanged { session, name } => {
                self.attached = Some(*session);
                if self.sessions.len() < MAX_ENTRIES || self.sessions.contains_key(session) {
                    self.sessions.insert(
                        *session,
                        SessionInfo {
                            id: *session,
                            name: name.clone(),
                        },
                    );
                } else {
                    out.push(Change::LimitReached);
                }
                // A different session: its windows arrive by listing.
                let keep = *session;
                let gone: Vec<u32> = self
                    .windows
                    .values()
                    .filter(|w| w.session.is_some_and(|s| s != keep))
                    .map(|w| w.id)
                    .collect();
                for w in gone {
                    self.close_window(w, &mut out);
                }
                self.current_window = None;
                out.push(Change::Session);
            }
            Notification::SessionRenamed { session, name } => {
                if let Some(id) = session.or(self.attached)
                    && let Some(s) = self.sessions.get_mut(&id)
                {
                    s.name.clone_from(name);
                    out.push(Change::Session);
                }
            }
            Notification::SessionWindowChanged { session, window } => {
                if Some(*session) == self.attached {
                    self.current_window = Some(*window);
                    for w in self.windows.values_mut() {
                        if w.session.is_none() || w.session == Some(*session) {
                            w.active = w.id == *window;
                        }
                    }
                    out.push(Change::CurrentWindow(*window));
                }
            }
            Notification::SessionsChanged => out.push(Change::SessionsChanged),
            Notification::Pause { pane } => {
                if let Some(p) = self.panes.get_mut(pane) {
                    p.paused = true;
                    out.push(Change::Paused(*pane));
                }
            }
            Notification::Continue { pane } => {
                if let Some(p) = self.panes.get_mut(pane) {
                    p.paused = false;
                    out.push(Change::Continued(*pane));
                }
            }
            Notification::PaneModeChanged { pane } => {
                if self.panes.contains_key(pane) {
                    out.push(Change::PaneMode(*pane));
                }
            }
            Notification::Exit { reason } => {
                self.exit = Some(reason.clone());
                out.push(Change::Exited);
            }
            _ => {}
        }
        out
    }

    /// Replaces the session table from a `list-sessions` reply in
    /// [`crate::commands::SESSIONS_FORMAT`].
    pub fn load_sessions(&mut self, lines: &[Vec<u8>]) -> Result<(), ListError> {
        let mut t = BTreeMap::new();
        for l in lines.iter().take(MAX_ENTRIES) {
            let (id, name) = split1(l);
            let id = sigil_id(id, b'$').ok_or(ListError("session id"))?;
            t.insert(
                id,
                SessionInfo {
                    id,
                    name: clean_text(name.unwrap_or_default()),
                },
            );
        }
        self.sessions = t;
        Ok(())
    }

    /// Replaces the windows of `session` from a `list-windows` reply in
    /// [`crate::commands::WINDOWS_FORMAT`]; panes are taken from the
    /// layouts (sizes) and refined by [`Self::load_panes`].
    pub fn load_windows(
        &mut self,
        session: u32,
        lines: &[Vec<u8>],
    ) -> Result<Vec<Change>, ListError> {
        let mut rows = Vec::new();
        for l in lines.iter().take(MAX_ENTRIES) {
            let mut rest = l.as_slice();
            let mut f: Vec<&[u8]> = Vec::with_capacity(6);
            for _ in 0..6 {
                let (a, r) = split1(rest);
                f.push(a);
                rest = r.ok_or(ListError("short window line"))?;
            }
            let s = sigil_id(f[0], b'$').ok_or(ListError("session id"))?;
            let w = sigil_id(f[1], b'@').ok_or(ListError("window id"))?;
            let index = number(f[2]).ok_or(ListError("window index"))?;
            let active = flag(f[3]).ok_or(ListError("window active"))?;
            let zoomed = flag(f[4]).ok_or(ListError("window zoomed"))?;
            let layout = std::str::from_utf8(f[5]).map_err(|_| ListError("layout"))?;
            if s != session {
                continue;
            }
            rows.push((
                w,
                index,
                active,
                zoomed,
                layout.to_owned(),
                clean_text(rest),
            ));
        }
        let mut out = Vec::new();
        let listed: Vec<u32> = rows.iter().map(|r| r.0).collect();
        let stale: Vec<u32> = self
            .windows
            .values()
            .filter(|w| {
                (w.session == Some(session) || w.session.is_none()) && !listed.contains(&w.id)
            })
            .map(|w| w.id)
            .collect();
        for w in stale {
            self.close_window(w, &mut out);
        }
        for (w, index, active, zoomed, layout, name) in rows {
            self.set_layout(w, &layout, zoomed, &mut out);
            if let Some(win) = self.windows.get_mut(&w) {
                win.session = Some(session);
                win.index = Some(index);
                win.active = active;
                win.name = name;
                if active && self.attached == Some(session) {
                    self.current_window = Some(w);
                }
            }
        }
        Ok(out)
    }

    /// Updates panes from a `list-panes` reply in
    /// [`crate::commands::PANES_FORMAT`].
    pub fn load_panes(&mut self, lines: &[Vec<u8>]) -> Result<(), ListError> {
        for l in lines.iter().take(MAX_ENTRIES) {
            let f: Vec<&[u8]> = l.split(|&b| b == b' ').collect();
            if f.len() != 11 {
                return Err(ListError("pane line"));
            }
            let id = sigil_id(f[0], b'%').ok_or(ListError("pane id"))?;
            let window = sigil_id(f[1], b'@').ok_or(ListError("window id"))?;
            let active = flag(f[2]).ok_or(ListError("pane active"))?;
            let cols = side(f[3]).ok_or(ListError("pane width"))?;
            let rows = side(f[4]).ok_or(ListError("pane height"))?;
            let in_mode = flag(f[5]).ok_or(ListError("pane mode"))?;
            let alternate = flag(f[6]).ok_or(ListError("alternate"))?;
            let cx = side(f[7]).ok_or(ListError("cursor x"))?;
            let cy = side(f[8]).ok_or(ListError("cursor y"))?;
            let history = number(f[9]).ok_or(ListError("history"))?;
            // Optional: a pane whose process is gone may print nothing.
            let pid = number(f[10]).filter(|&p| p > 1);
            if !self.panes.contains_key(&id) && self.panes.len() >= MAX_ENTRIES {
                continue;
            }
            let p = self
                .panes
                .entry(id)
                .or_insert_with(|| new_pane(id, Some(window), cols, rows));
            p.window = Some(window);
            p.cols = cols;
            p.rows = rows;
            p.in_mode = in_mode;
            p.alternate = alternate;
            p.cursor = (cx, cy);
            p.history = history;
            p.pid = pid;
            if active && let Some(w) = self.windows.get_mut(&window) {
                w.active_pane = Some(id);
            }
        }
        Ok(())
    }

    /// Records `pane_in_mode` after a [`Change::PaneMode`] query.
    pub fn set_pane_mode(&mut self, pane: u32, in_mode: bool) {
        if let Some(p) = self.panes.get_mut(&pane) {
            p.in_mode = in_mode;
        }
    }
}

fn new_pane(id: u32, window: Option<u32>, cols: u16, rows: u16) -> PaneInfo {
    PaneInfo {
        id,
        window,
        cols,
        rows,
        paused: false,
        in_mode: false,
        alternate: false,
        history: 0,
        cursor: (0, 0),
        pid: None,
    }
}

fn split1(s: &[u8]) -> (&[u8], Option<&[u8]>) {
    match s.iter().position(|&b| b == b' ') {
        Some(i) => (&s[..i], Some(&s[i + 1..])),
        None => (s, None),
    }
}

fn number(s: &[u8]) -> Option<u32> {
    if s.is_empty() || s.len() > 10 || !s.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(s).ok()?.parse().ok()
}

fn side(s: &[u8]) -> Option<u16> {
    number(s).and_then(|v| u16::try_from(v).ok())
}

fn flag(s: &[u8]) -> Option<bool> {
    match s {
        b"0" => Some(false),
        b"1" => Some(true),
        _ => None,
    }
}

fn sigil_id(s: &[u8], sigil: u8) -> Option<u32> {
    number(s.strip_prefix(&[sigil])?)
}
