//! A scripted session link and panes for the tests: the link records what
//! the client sends and hands out queued updates; a pane is a vt-core
//! engine whose input is recorded.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use crabitty_core::layout::{Axis, PaneId, SplitTree, TabId};
use crabitty_core::session::{
    ConnectionState, IntentId, Presence, Role, SessionInfoView, ViewMode,
};
use crabitty_core::session_layout::CELL_PARAMS;
use crabitty_vt_core::{Config, Size, Terminal};

use super::link::{Answer, AppPane, ClientLink, Cmd, Outcome, Update, ViewLayout, ViewTab, lock};

/// What the fake link saw and will report.
#[derive(Default)]
pub struct Script {
    pub sent: Vec<(IntentId, Cmd)>,
    pub updates: Vec<Update>,
    pub answers: Vec<Answer>,
    pub areas: Vec<(u16, u16, (u16, u16))>,
    pub presence: Vec<Presence>,
    pub detached: bool,
    pub info: Option<SessionInfoView>,
    /// The next `take_updates` panics (the exit-path tests).
    pub panic_on_take: bool,
    /// `want_history` calls: pane and view top row.
    pub history: Vec<(PaneId, u64)>,
    /// `list_sessions` calls.
    pub lists: usize,
    /// `independent_focus` calls.
    pub independent: Vec<(TabId, PaneId)>,
    /// `window_offer` calls.
    pub offers: usize,
    /// `open_window` calls.
    pub opens: usize,
    /// The daemon said this connection is no admin.
    pub no_admin: bool,
    /// Another account's session (`attach --of`): that account's name.
    pub guest_of: Option<String>,
    /// `control_kick` calls.
    pub kicks: Vec<u64>,
    next: u64,
}

/// The link side the client owns.
pub struct FakeLink(pub Arc<Mutex<Script>>);

fn guard(s: &Arc<Mutex<Script>>) -> std::sync::MutexGuard<'_, Script> {
    s.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub fn info(name: &str) -> SessionInfoView {
    SessionInfoView {
        name: name.into(),
        host: "box".into(),
        alias: None,
        role: Role::ReadWrite,
        view: ViewMode::Follow,
        state: ConnectionState::Connected { screen_mode: false },
        tmux: false,
    }
}

impl ClientLink for FakeLink {
    fn info(&self) -> SessionInfoView {
        guard(&self.0).info.clone().unwrap_or_else(|| info("work"))
    }
    fn send(&self, c: Cmd) -> IntentId {
        let mut s = guard(&self.0);
        s.next += 1;
        let id = IntentId(s.next);
        s.sent.push((id, c));
        id
    }
    fn take_updates(&self) -> Vec<Update> {
        let mut s = guard(&self.0);
        if s.panic_on_take {
            drop(s);
            panic!("scripted panic in the client");
        }
        std::mem::take(&mut s.updates)
    }
    fn report_area(&self, cols: u16, rows: u16, cell_px: (u16, u16)) {
        guard(&self.0).areas.push((cols, rows, cell_px));
    }
    fn presence(&self, p: Presence) {
        guard(&self.0).presence.push(p);
    }
    fn answer(&self, a: Answer) {
        guard(&self.0).answers.push(a);
    }
    fn detach(&self) {
        guard(&self.0).detached = true;
    }
    fn want_history(&self, pane: PaneId, view_top_row: u64) {
        guard(&self.0).history.push((pane, view_top_row));
    }
    fn list_sessions(&self) {
        guard(&self.0).lists += 1;
    }
    fn independent_focus(&self, tab: TabId, pane: PaneId) {
        guard(&self.0).independent.push((tab, pane));
    }
    fn window_offer(&self) {
        guard(&self.0).offers += 1;
    }
    fn open_window(&self) {
        guard(&self.0).opens += 1;
    }
    fn admin(&self) -> bool {
        !guard(&self.0).no_admin
    }
    fn guest_of(&self) -> Option<String> {
        guard(&self.0).guest_of.clone()
    }
    fn control_kick(&self, control: u64) -> bool {
        guard(&self.0).kicks.push(control);
        true
    }
}

/// A fake link and the script the test keeps.
pub fn link() -> (Box<dyn ClientLink>, Arc<Mutex<Script>>) {
    let s = Arc::new(Mutex::new(Script::default()));
    (Box::new(FakeLink(s.clone())), s)
}

impl Script {
    pub fn push(&mut self, u: Update) {
        self.updates.push(u);
    }

    pub fn last_sent(&self) -> Option<&Cmd> {
        self.sent.last().map(|(_, c)| c)
    }

    pub fn reply_last(&mut self, outcome: Outcome) {
        if let Some((id, _)) = self.sent.last() {
            let id = *id;
            self.updates.push(Update::IntentResult { id, outcome });
        }
    }
}

/// A pane: an engine fed by the test, its input recorded.
pub struct FakePane {
    pub term: Arc<Mutex<Terminal>>,
    pub written: Arc<Mutex<Vec<u8>>>,
    pub bell: Arc<Mutex<bool>>,
}

impl AppPane for FakePane {
    fn terminal(&self) -> &Arc<Mutex<Terminal>> {
        &self.term
    }
    fn write(&self, bytes: Vec<u8>) {
        self.written
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend_from_slice(&bytes);
    }
    fn take_bell(&self) -> bool {
        std::mem::take(
            &mut *self
                .bell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}

/// The test's handles on a [`FakePane`].
#[derive(Clone)]
pub struct PaneHandle {
    pub term: Arc<Mutex<Terminal>>,
    pub written: Arc<Mutex<Vec<u8>>>,
    pub bell: Arc<Mutex<bool>>,
}

impl PaneHandle {
    pub fn feed(&self, b: &[u8]) {
        lock(&self.term).advance(b);
    }
    pub fn take_written(&self) -> Vec<u8> {
        std::mem::take(
            &mut *self
                .written
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
    pub fn ring(&self) {
        *self
            .bell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
    }
}

/// A pane of `cols × rows` and its handle (a mirror engine, as the
/// session client's).
pub fn pane(cols: u16, rows: u16) -> (Box<dyn AppPane>, PaneHandle) {
    let term = Arc::new(Mutex::new(Terminal::new(Config {
        size: Size::new(cols, rows),
        ..Config::default()
    })));
    let written = Arc::new(Mutex::new(Vec::new()));
    let bell = Arc::new(Mutex::new(false));
    let h = PaneHandle {
        term: term.clone(),
        written: written.clone(),
        bell: bell.clone(),
    };
    (
        Box::new(FakePane {
            term,
            written,
            bell,
        }),
        h,
    )
}

/// A tab with one pane.
pub fn tab(id: u64, pane: u64) -> ViewTab {
    ViewTab {
        id: TabId(id),
        name: None,
        tree: SplitTree::single(PaneId(pane)),
        bell: false,
        activity: false,
    }
}

/// A tab split side by side (`left | right`, right focused) in a session of
/// `cols × rows`.
pub fn split_tab(id: u64, left: u64, right: u64, cols: u16, rows: u16) -> ViewTab {
    let mut t = SplitTree::single(PaneId(left));
    t.split(
        PaneId(left),
        Axis::Horizontal,
        PaneId(right),
        [0, 0, u32::from(cols), u32::from(rows)],
        &CELL_PARAMS,
    )
    .expect("split");
    ViewTab {
        id: TabId(id),
        name: None,
        tree: t,
        bell: false,
        activity: false,
    }
}

/// A layout update.
pub fn layout(name: &str, tabs: Vec<ViewTab>, active: usize) -> Update {
    Update::Layout {
        layout: ViewLayout {
            name: name.into(),
            tabs,
            active,
            tray: Vec::new(),
        },
        facts: Vec::new(),
        daemon_now_ms: 0,
        received: Instant::now(),
    }
}
