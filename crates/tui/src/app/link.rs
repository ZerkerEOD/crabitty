//! The client's view of a session link (spec 9, 26.2).
//!
//! The in-terminal client is written against [`ClientLink`], a narrow
//! mirror of `core::session::SessionLink` in this crate's own types: the
//! session executable adapts an attached session to it (its `client`
//! module maps [`Cmd`] to the protocol's intents and the link's updates to
//! [`Update`]), and the tests drive the client with a scripted fake. So the
//! client's logic never depends on the wire types, and every rule here is
//! testable without a daemon.

use std::sync::{Arc, Mutex};
use std::time::Instant;

pub use crabitty_core::launch::control::MoveSource;
use crabitty_core::layout::{Axis, Direction, PaneId, SplitTree, TabId};
use crabitty_core::park::TaskState;
pub use crabitty_core::session::{CallRefused, HostFigures, StatsSpec};
use crabitty_core::session::{
    ConnectionState, ControlMember, IntentId, KickOutcome, Presence, RosterMember, SessionInfoView,
};
use crabitty_vt_core::Terminal;

/// A layout change the client asks for (spec 5.6), in this process's ids.
/// The adapter turns each into the protocol's intent of the same name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cmd {
    /// `NewTab` with the default launch.
    NewTab,
    /// `CloseTab`.
    CloseTab {
        /// Tab.
        tab: TabId,
        /// The user confirmed.
        confirmed: bool,
    },
    /// `GotoTab`.
    GotoTab {
        /// Tab.
        tab: TabId,
    },
    /// `MoveTab`.
    MoveTab {
        /// Tab.
        tab: TabId,
        /// New index.
        index: u16,
    },
    /// `RenameTab` (`None` clears the name).
    RenameTab {
        /// Tab.
        tab: TabId,
        /// Name.
        name: Option<String>,
    },
    /// `DuplicateTab`.
    DuplicateTab {
        /// Tab.
        tab: TabId,
    },
    /// `Split` of `pane` with the default launch.
    Split {
        /// Pane.
        pane: PaneId,
        /// Axis of the new divider's split.
        axis: Axis,
    },
    /// `ClosePane`.
    ClosePane {
        /// Pane.
        pane: PaneId,
        /// The user confirmed.
        confirmed: bool,
    },
    /// `FocusPane`.
    FocusPane {
        /// Pane.
        pane: PaneId,
    },
    /// `FocusDirection`.
    FocusDirection {
        /// Direction.
        dir: Direction,
    },
    /// `CyclePane`.
    CyclePane {
        /// Forward.
        forward: bool,
    },
    /// `ResizePane`.
    ResizePane {
        /// Direction.
        dir: Direction,
    },
    /// `DragDivider` to `pos` (session cells).
    DragDivider {
        /// Tab.
        tab: TabId,
        /// Split path.
        path: Vec<bool>,
        /// Position.
        pos: u16,
    },
    /// `Equalize`.
    Equalize {
        /// Tab.
        tab: TabId,
    },
    /// `ToggleZoom`.
    ToggleZoom {
        /// Tab.
        tab: TabId,
    },
    /// `Park` by the user.
    Park {
        /// Pane.
        pane: PaneId,
    },
    /// `RestoreParked` of a pane.
    RestoreParked {
        /// Pane.
        pane: PaneId,
        /// How.
        how: RestoreHow,
    },
    /// `DismissParked`.
    DismissParked {
        /// Pane.
        pane: PaneId,
    },
    /// `ToggleTraySeen`.
    ToggleTraySeen,
    /// `Job`.
    Job {
        /// Pane.
        pane: PaneId,
        /// Job number.
        number: u16,
        /// `bg` instead of `fg`.
        background: bool,
    },
    /// `RenameSession`.
    RenameSession {
        /// Name.
        name: String,
    },
    /// `SetMonitor`.
    SetMonitor {
        /// Pane.
        pane: PaneId,
        /// Activity monitor.
        activity: bool,
        /// Silence monitor in seconds (0 off).
        silence_s: u32,
    },
    /// `PaneToTab`: the pane becomes a tab of its own.
    PaneToTab {
        /// Pane.
        pane: PaneId,
    },
    /// `JoinPane`: the pane joins `tab`, beside its focused pane.
    JoinPane {
        /// Pane.
        pane: PaneId,
        /// The tab it joins.
        tab: TabId,
    },
    /// `SwapPane`: the pane changes places with its neighbour.
    SwapPane {
        /// Pane.
        pane: PaneId,
        /// Direction of the neighbour.
        dir: Direction,
    },
}

/// What leaves this session for another one of the same daemon
/// ([`ClientLink::move_to`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoveOut {
    /// The whole session: its only tab, parked panes too.
    Session,
    /// A tab.
    Tab(TabId),
    /// A pane, which arrives as a tab of its own.
    Pane(PaneId),
}

/// Where a restored parked pane goes (`RestoreHow`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestoreHow {
    /// In place of the focused pane, which goes to the tray (a swap).
    Replace,
    /// Beside the focused pane, along its longer side; a new tab when
    /// there is no room (an older daemon splits side by side).
    Split,
    /// In a new tab.
    Tab,
}

/// The answer to an intent (`IntentOutcome`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Applied.
    Applied,
    /// Needs a confirmation; the text says what would be lost.
    NeedsConfirm(String),
    /// Built on an older layout.
    Stale,
    /// Not allowed (read-only).
    Forbidden,
    /// Rate-limited.
    Limited,
    /// Failed.
    Failed(String),
}

/// A choice in a confirmation (`ConfirmChoice`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    /// Yes.
    Accept,
    /// Yes, and do not ask again.
    AcceptAlways,
    /// No.
    Decline,
}

/// The client's answer to a prompt from the link (`ClientAnswer`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    /// To [`Update::ClipboardRead`]; `None` refuses.
    Clipboard {
        /// Request id.
        id: u64,
        /// Content.
        data: Option<Vec<u8>>,
    },
    /// To [`Update::Confirm`].
    Confirm {
        /// Prompt id.
        id: u64,
        /// Choice.
        choice: Choice,
    },
}

/// One tab of a [`ViewLayout`].
#[derive(Clone, Debug, PartialEq)]
pub struct ViewTab {
    /// Tab id (this process's).
    pub id: TabId,
    /// The user's name for it, if any.
    pub name: Option<String>,
    /// Its split tree (focus, zoom, panes).
    pub tree: SplitTree,
    /// A pane in it rang while it was hidden.
    pub bell: bool,
    /// Output arrived while it was hidden.
    pub activity: bool,
}

/// One parked task (a tray card, spec 5.7).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewCard {
    /// The parked pane.
    pub pane: PaneId,
    /// The tab it was parked from.
    pub from_tab: TabId,
    /// Daemon wall-clock time it was parked (ms).
    pub parked_ms: u64,
    /// Daemon wall-clock time its task started (ms).
    pub started_ms: u64,
    /// Its task state.
    pub state: TaskState,
    /// It rang.
    pub bell: bool,
    /// It had output.
    pub activity: bool,
    /// The user has not seen it since it changed.
    pub unseen: bool,
    /// Its title (untrusted, sanitised at display).
    pub title: String,
}

/// The session layout as the client draws it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ViewLayout {
    /// Session name.
    pub name: String,
    /// Tabs in order.
    pub tabs: Vec<ViewTab>,
    /// Index of the active tab.
    pub active: usize,
    /// Parked tasks, oldest first.
    pub tray: Vec<ViewCard>,
}

impl ViewLayout {
    /// The active tab.
    #[must_use]
    pub fn active_tab(&self) -> Option<&ViewTab> {
        self.tabs.get(self.active)
    }

    /// The session's focused pane (of the active tab).
    #[must_use]
    pub fn focused(&self) -> Option<PaneId> {
        self.active_tab().map(|t| t.tree.focused())
    }

    /// The tab holding `pane`.
    #[must_use]
    pub fn tab_of(&self, pane: PaneId) -> Option<&ViewTab> {
        self.tabs.iter().find(|t| t.tree.contains(pane))
    }
}

/// Facts about one pane (`PaneFacts`), as far as the client uses them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ViewFacts {
    /// The program's name.
    pub program: String,
    /// It exited: code and signal.
    pub exited: Option<(Option<i32>, Option<i32>)>,
    /// The activity monitor is on.
    pub monitor_activity: bool,
    /// The silence monitor's seconds (0 off).
    pub monitor_silence_s: u32,
}

/// One job of a pane's shell (`JobDoc`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewJob {
    /// Job number.
    pub number: u16,
    /// Running (false: stopped or done).
    pub running: bool,
    /// Stopped.
    pub stopped: bool,
    /// Command text (untrusted).
    pub command: String,
}

/// What became of a move: bringing something here
/// ([`ClientLink::bring_here`]), or a pane or tab leaving as a session of
/// its own ([`ClientLink::detach_pane`], [`ClientLink::detach_tab`]).
/// Texts are the daemon's, cleaned by the link and again at display.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MoveAnswer {
    /// Done. `name` is the session that holds what moved: this one for a
    /// bring, the new one for a pane or tab that left.
    Done {
        /// That session's name.
        name: String,
    },
    /// The daemon asks the person first; the text says why. Asking again
    /// with `confirmed` goes ahead.
    NeedsConfirm(String),
    /// Refused or failed; the sentence says why.
    Refused(String),
}

/// One session that ending every session would end
/// ([`ClientLink::end_all_list`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EndAllEntry {
    /// Its name (untrusted, sanitised at display).
    pub name: String,
    /// The programs other than a shell that run in it (untrusted).
    pub programs: Vec<String>,
}

/// What ending every session did ([`ClientLink::end_all`]). Names are
/// untrusted, sanitised at display.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EndAllReport {
    /// The sessions that ended.
    pub ended: Vec<String>,
    /// The sessions that were kept, each with the daemon's reason.
    pub refused: Vec<(String, String)>,
    /// Sessions started meanwhile, left running.
    pub appeared: Vec<String>,
}

/// What a link reports, in order (`SessionUpdate`).
pub enum Update {
    /// A new layout.
    Layout {
        /// The layout.
        layout: ViewLayout,
        /// Facts per pane.
        facts: Vec<(PaneId, ViewFacts)>,
        /// The daemon's clock when it built the document.
        daemon_now_ms: u64,
        /// When it arrived.
        received: Instant,
    },
    /// A pane's mirror is ready.
    PaneAdded {
        /// Pane.
        pane: PaneId,
        /// Its engine and input path.
        handle: Box<dyn AppPane>,
    },
    /// A pane's stream ended.
    PaneGone {
        /// Pane.
        pane: PaneId,
    },
    /// The session size changed.
    Size {
        /// Columns.
        cols: u16,
        /// Rows.
        rows: u16,
    },
    /// A pane's jobs.
    Meta {
        /// Pane.
        pane: PaneId,
        /// Jobs.
        jobs: Vec<ViewJob>,
    },
    /// Preview lines of a parked pane.
    TrayPreview {
        /// Pane.
        pane: PaneId,
        /// Lines, oldest first.
        lines: Vec<String>,
    },
    /// The answer to an intent.
    IntentResult {
        /// Id from [`ClientLink::send`].
        id: IntentId,
        /// Outcome.
        outcome: Outcome,
    },
    /// A desktop-channel delivery.
    Notify {
        /// Title (untrusted).
        title: String,
        /// Body (untrusted).
        body: String,
    },
    /// An OSC 52 write from a pane.
    ClipboardWrite {
        /// Pane.
        pane: PaneId,
        /// The primary selection rather than the clipboard.
        primary: bool,
        /// Bytes.
        data: Vec<u8>,
    },
    /// An OSC 52 read: answer with [`Answer::Clipboard`].
    ClipboardRead {
        /// Request id.
        id: u64,
        /// Pane.
        pane: PaneId,
    },
    /// A plugin or grant question: answer with [`Answer::Confirm`].
    Confirm {
        /// Prompt id.
        id: u64,
        /// Title (untrusted).
        title: String,
        /// Detail (untrusted).
        detail: String,
        /// "Always" may be offered.
        always: bool,
    },
    /// The connection state changed.
    Connection(ConnectionState),
    /// The session ended with the last pane's exit code (`Bye
    /// SessionEnded`), when the adapter knows it.
    Ended(Option<i32>),
    /// The daemon detached this client (its own detach, `detach -s`,
    /// another client's `attach -d`): the client exits as on its own
    /// detach (spec 8.4: status 0).
    Detached {
        /// Another client or a control command detached this one.
        by_other: bool,
    },
    /// The answer to [`ClientLink::list_sessions`]: the daemon's live
    /// sessions' names (untrusted, sanitised by the link).
    Sessions(Vec<String>),
    /// The answer to [`ClientLink::window_offer`]: whether a window with
    /// this session would appear in front of the user.
    WindowOffer(bool),
    /// The answer to [`ClientLink::open_window`]: the window was asked
    /// for and the request accepted, or why not (untrusted text).
    WindowOpened(Result<(), String>),
    /// Who is attached to the session now (the whole list; labels are
    /// another party's text, sanitised by the link and again at display).
    Roster(Vec<RosterMember>),
    /// The programs that control the session now (the whole list; labels
    /// and token names are the programs' own text, sanitised by the link
    /// and shown only escaped, as their claim).
    Controls(Vec<ControlMember>),
    /// The answer to [`ClientLink::control_kick`].
    ControlKicked {
        /// The program the request named.
        control: u64,
        /// The daemon's answer.
        outcome: KickOutcome,
    },
    /// The answer to [`ClientLink::bring_here`].
    Brought(MoveAnswer),
    /// The answer to [`ClientLink::detach_pane`].
    PaneDetached(MoveAnswer),
    /// The answer to [`ClientLink::detach_tab`].
    TabDetached(MoveAnswer),
    /// The answer to [`ClientLink::move_to`]; `Done` names the session
    /// that holds what moved.
    MovedTo(MoveAnswer),
    /// This session was brought into another session of the same daemon
    /// and went away; its tabs and panes run on there. The session's end
    /// and the link's close follow.
    Merged {
        /// The session that holds them now (untrusted).
        into_name: String,
    },
    /// A sample of the figures of the session's machine, after
    /// [`ClientLink::stats_subscribe`].
    HostStats(Box<HostFigures>),
    /// The answer to [`ClientLink::end_all_list`]: the sessions that
    /// ending every session would end, or why they could not be listed.
    EndAllList(Result<Vec<EndAllEntry>, String>),
    /// The answer to [`ClientLink::end_all`]: what ended and what did not,
    /// or why nothing could be asked.
    EndAllDone(Result<EndAllReport, String>),
}

impl std::fmt::Debug for Update {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Layout { layout, .. } => write!(f, "Layout({} tabs)", layout.tabs.len()),
            Self::PaneAdded { pane, .. } => write!(f, "PaneAdded({pane:?})"),
            Self::PaneGone { pane } => write!(f, "PaneGone({pane:?})"),
            Self::Size { cols, rows } => write!(f, "Size({cols}x{rows})"),
            Self::Meta { pane, .. } => write!(f, "Meta({pane:?})"),
            Self::TrayPreview { pane, .. } => write!(f, "TrayPreview({pane:?})"),
            Self::IntentResult { id, outcome } => write!(f, "IntentResult({id:?}, {outcome:?})"),
            Self::Notify { .. } => f.write_str("Notify"),
            Self::ClipboardWrite { pane, .. } => write!(f, "ClipboardWrite({pane:?})"),
            Self::ClipboardRead { id, .. } => write!(f, "ClipboardRead({id})"),
            Self::Confirm { id, .. } => write!(f, "Confirm({id})"),
            Self::Connection(s) => write!(f, "Connection({s:?})"),
            Self::Ended(c) => write!(f, "Ended({c:?})"),
            Self::Detached { by_other } => write!(f, "Detached(by_other: {by_other})"),
            Self::Sessions(s) => write!(f, "Sessions({})", s.len()),
            Self::WindowOffer(yes) => write!(f, "WindowOffer({yes})"),
            Self::WindowOpened(r) => write!(f, "WindowOpened(ok: {})", r.is_ok()),
            Self::Roster(r) => write!(f, "Roster({})", r.len()),
            Self::Controls(l) => write!(f, "Controls({})", l.len()),
            Self::ControlKicked { control, outcome } => {
                write!(f, "ControlKicked({control}, {outcome:?})")
            }
            Self::Brought(a) => write!(f, "Brought({a:?})"),
            Self::PaneDetached(a) => write!(f, "PaneDetached({a:?})"),
            Self::TabDetached(a) => write!(f, "TabDetached({a:?})"),
            Self::MovedTo(a) => write!(f, "MovedTo({a:?})"),
            Self::Merged { .. } => f.write_str("Merged"),
            Self::HostStats(_) => f.write_str("HostStats"),
            Self::EndAllList(r) => write!(f, "EndAllList(ok: {})", r.is_ok()),
            Self::EndAllDone(r) => write!(f, "EndAllDone(ok: {})", r.is_ok()),
        }
    }
}

/// One session attachment as the client sees it. Every method returns at
/// once; results arrive through [`ClientLink::take_updates`] after the
/// link wakes the event loop.
pub trait ClientLink: Send {
    /// What the status line shows about the link.
    fn info(&self) -> SessionInfoView;
    /// Sends a layout intent.
    fn send(&self, c: Cmd) -> IntentId;
    /// Everything that happened since the last call.
    fn take_updates(&self) -> Vec<Update>;
    /// The available area for panes, and the outer cell size in pixels.
    fn report_area(&self, cols: u16, rows: u16, cell_px: (u16, u16));
    /// The client's presence (spec 12.4).
    fn presence(&self, p: Presence);
    /// Answers a prompt.
    fn answer(&self, a: Answer);
    /// Detaches; the session lives on. Idempotent.
    fn detach(&self);
    /// Copy mode's view of `pane` reached `view_top_row` (a row id of its
    /// primary screen): fetch older history from the daemon when it is
    /// near the oldest row held; `0` fetches all of it (a search; spec
    /// 6.6, 9.6).
    fn want_history(&self, pane: PaneId, view_top_row: u64) {
        let _ = (pane, view_top_row);
    }
    /// Asks for the daemon's sessions ([`Update::Sessions`]; the session
    /// picker, spec 9.4).
    fn list_sessions(&self) {}
    /// Asks whether this session could be opened as a window in front of
    /// the user ([`Update::WindowOffer`]). A link that cannot open one
    /// never answers.
    fn window_offer(&self) {}
    /// Asks for this session to be opened as a window
    /// ([`Update::WindowOpened`]).
    fn open_window(&self) {}
    /// Independent view only: this client's own active tab and focus, so
    /// the daemon routes its input and visibility by them (spec 5.5); the
    /// session's own focus does not change.
    fn independent_focus(&self, tab: TabId, pane: PaneId) {
        let _ = (tab, pane);
    }
    /// Whether this connection may manage the session (rename it); the
    /// daemon refuses that from anybody else, and the client does not
    /// offer what would be refused. A link that cannot know says yes.
    fn admin(&self) -> bool {
        true
    }
    /// The account whose session this is when the client reached another
    /// account's sessions (`attach --of OWNER`); `None` for one's own.
    fn guest_of(&self) -> Option<String> {
        None
    }
    /// Asks the daemon to disconnect the program `control` from the
    /// session ([`Update::ControlKicked`] answers). `false`: this link
    /// cannot ask, and no answer follows.
    fn control_kick(&self, control: u64) -> bool {
        let _ = control;
        false
    }
    /// Asks the daemon to bring the session, tab or pane `source` names
    /// into this session ([`Update::Brought`] answers). The link resolves
    /// the names against the daemon's sessions; `confirmed` says the person
    /// agreed to what an earlier [`MoveAnswer::NeedsConfirm`] asked. `Err`:
    /// nothing was asked and no answer follows; the sentence says why.
    fn bring_here(&self, source: MoveSource, confirmed: bool) -> Result<(), String> {
        let _ = (source, confirmed);
        Err(NO_MOVES.to_owned())
    }
    /// Asks the daemon to make `pane` a session of its own, named `name`
    /// or, when that is taken, the next free name after it (`None`: the
    /// daemon's choice). [`Update::PaneDetached`] answers. `Err` as
    /// [`ClientLink::bring_here`].
    fn detach_pane(&self, pane: PaneId, name: Option<String>) -> Result<(), String> {
        let _ = (pane, name);
        Err(NO_MOVES.to_owned())
    }
    /// Asks the daemon to make `tab` a session of its own, named after
    /// `stem` ([`Update::TabDetached`] answers). `Err` as
    /// [`ClientLink::bring_here`].
    fn detach_tab(&self, tab: TabId, stem: &str) -> Result<(), String> {
        let _ = (tab, stem);
        Err(NO_MOVES.to_owned())
    }
    /// Whether the daemon moves panes (feature `PANE_MOVES`): a pane to a
    /// tab of its own, into another tab, swapped with a neighbour, or into
    /// another session as a tab. `false`: the client says the daemon is
    /// older and sends none of them.
    fn pane_moves(&self) -> bool {
        false
    }
    /// Asks the daemon to move `what` of this session into the session
    /// named `session` of the same daemon ([`Update::MovedTo`] answers);
    /// what moved is selected there. `confirmed` as in
    /// [`ClientLink::bring_here`]. `Err` as [`ClientLink::bring_here`].
    fn move_to(&self, session: &str, what: MoveOut, confirmed: bool) -> Result<(), String> {
        let _ = (session, what, confirmed);
        Err(NO_MOVES.to_owned())
    }
    /// Asks the daemon for the figures of its machine
    /// ([`Update::HostStats`] brings them), replacing an earlier request;
    /// kept for every reconnect. `Err(Unsupported)`: the daemon is older
    /// and sends none.
    fn stats_subscribe(&self, spec: StatsSpec) -> Result<(), CallRefused> {
        let _ = spec;
        Err(CallRefused::Unsupported)
    }
    /// Ends the request of [`ClientLink::stats_subscribe`].
    fn stats_unsubscribe(&self) {}
    /// Lists the sessions that ending every session would end
    /// ([`Update::EndAllList`] answers). `Err`: nothing was asked.
    fn end_all_list(&self) -> Result<(), String> {
        Err(NO_END_ALL.to_owned())
    }
    /// Ends every session of this session's daemon that may be ended, this
    /// one included ([`Update::EndAllDone`] answers). `Err`: nothing was
    /// asked.
    fn end_all(&self) -> Result<(), String> {
        Err(NO_END_ALL.to_owned())
    }
    /// Opens a reading of the audit log for the History screen
    /// ([`super::history`]): the session daemon's log over this
    /// attachment, this computer's windows when the client runs on the
    /// daemon's computer as its account, and the marked computers of the
    /// computer the client runs on. `Err`: nothing was opened; the
    /// sentence says why.
    fn history(&self) -> Result<Box<dyn super::history::HistoryReader>, String> {
        Err(NO_HISTORY.to_owned())
    }
}

/// Why a link that cannot read the audit log does not.
pub const NO_HISTORY: &str = "The audit log cannot be read from this session.";

/// Why a link that cannot move tabs and panes between sessions does not.
pub const NO_MOVES: &str = "This session cannot move tabs or panes to or from other sessions.";

/// Why a link that cannot end every session does not.
pub const NO_END_ALL: &str = "This client cannot end every session of this daemon.";

/// A mirrored pane: its engine and the path of input to its program.
pub trait AppPane: Send {
    /// The engine (locked briefly by the client to draw and encode).
    fn terminal(&self) -> &Arc<Mutex<Terminal>>;
    /// Queues input bytes for the program.
    fn write(&self, bytes: Vec<u8>);
    /// Whether the pane rang since the last call (drains engine events).
    fn take_bell(&self) -> bool;
}

impl AppPane for crabitty_core::Pane {
    fn terminal(&self) -> &Arc<Mutex<Terminal>> {
        crabitty_core::Pane::terminal(self)
    }

    fn write(&self, bytes: Vec<u8>) {
        crabitty_core::Pane::write(self, bytes);
    }

    fn take_bell(&self) -> bool {
        let mut bell = false;
        while let Some(e) = self.try_event() {
            if matches!(
                e,
                crabitty_core::PaneEvent::Engine(crabitty_vt_core::Event::Bell)
            ) {
                bell = true;
            }
        }
        self.wake_handled();
        bell
    }
}

/// Locks an engine, recovering from a poisoned lock (a panicked writer
/// leaves a usable engine: vt-core keeps its state consistent per byte).
pub(crate) fn lock(t: &Arc<Mutex<Terminal>>) -> std::sync::MutexGuard<'_, Terminal> {
    t.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
