//! The overview's model: a tree of this process's windows and the
//! daemons' sessions, tabs and panes, with a filter, a selection, keys as
//! pure functions and the targets Enter goes to.
//!
//! Nothing here draws, reads a key event, connects or reads a terminal.
//! The caller feeds it what this process's windows show
//! ([`Overview::local_changed`]), what a daemon answered
//! ([`Overview::tree_arrived`]) and whether a preview came
//! ([`Overview::preview_arrived`]), and carries out the
//! [`OverviewEffect`]s it returns: connecting to a daemon, asking for a
//! tree or a preview, opening a prompt, going to a target, closing.
//!
//! Every node has an id derived from what it is (the daemon, the session,
//! tab and pane ids), so a refresh keeps the selection and what the person
//! expanded. Every text that came from a terminal or over the wire is
//! cleaned of control and bidirectional characters, made one line and cut.
//!
//! Which rows are open when nobody chose follows `[overview] expand`; what
//! the person opened or closed is kept in an [`OpenMemory`] that the
//! window keeps for the life of the process. Who shows each session comes
//! from the daemon's list of views ([`Overview::shown_arrived`]): a view
//! of this process is told by its process tag, and a window of another
//! process that can be raised becomes the target of Enter.

use std::collections::HashMap;

use crabitty_config::model::{OverviewEnter, OverviewExpand};
use crabitty_session_proto::ids::{ClientId, PaneId as WirePane, SessionId, TabId as WireTab};
use crabitty_session_proto::move_in::MoveWhat;
use crabitty_session_proto::msg::{ClientKind, SessionInfo};
use crabitty_session_proto::overview::{TreePane, TreeSession, TreeTab};
use crabitty_session_proto::shown::{PROCESS_TAG_LEN, ShownSession, ShownView};

use crate::layout::{PaneId, TabId, WindowId};
use crate::session::{OverviewTarget, OverviewTree};

/// The action the row "End all sessions…" runs.
pub const END_ALL_ACTION: &str = "session_end_all";

/// The title of the row that ends every session of this computer.
pub const END_ALL_TITLE: &str = "End all sessions\u{2026}";

/// What a row of this process's windows says when it is to be brought
/// into a window: only what a daemon lists can move.
pub const BRING_NOT_LISTED: &str =
    "Only sessions, tabs and panes listed under a daemon can be brought into a window.";

/// What a parked pane's row says to F2: it has no tab to rename.
pub const NOTHING_TO_RENAME: &str = "A parked pane has no tab to rename.";

/// Most open-or-closed choices kept ([`OpenMemory`]).
pub const OPEN_MEMORY_MAX: usize = 512;

/// The notice under a daemon that answered with its session list only (no
/// feature `OVERVIEW`).
pub const NO_PREVIEW_OLDER: &str = "No preview: this host's daemon is older.";

/// The notice under a daemon whose answer left sessions out.
pub const TRUNCATED: &str = "Some sessions are not shown: there are too many to list.";

/// The notice under a daemon that is being asked and has not answered yet.
pub const CONNECTING: &str = "Connecting\u{2026}";

/// The notice under a daemon that runs no session.
pub const NO_SESSIONS: &str = "There are no sessions.";

/// The preview's sentence for a pane of a saved (dormant) session.
pub const NO_PREVIEW_SAVED: &str = "No preview: this session is saved and not running.";

/// Most characters of a title.
pub const TITLE_CHARS: usize = 120;
/// Most characters of a folder.
pub const FOLDER_CHARS: usize = 200;
/// Most characters of a program's name.
pub const PROGRAM_CHARS: usize = 64;
/// Most characters of a notice or an error sentence.
pub const SENTENCE_CHARS: usize = 256;
/// Most characters of the filter.
pub const FILTER_CHARS: usize = 64;
/// Most nodes of the whole tree; the rest is left out with [`TRUNCATED`].
pub const MAX_NODES: usize = 20_000;

/// A node's identity: derived from what it is, stable across refreshes.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId(pub String);

/// Where a preview comes from.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PaneSource {
    /// A pane of a window of this process.
    Local {
        /// Its window.
        window: WindowId,
        /// The pane.
        pane: PaneId,
    },
    /// A pane of a daemon's session (a peek on the overview's link).
    Remote {
        /// The daemon.
        daemon: OverviewTarget,
        /// The session.
        session: SessionId,
        /// The pane (the daemon's id).
        pane: WirePane,
    },
}

/// A row that opens a text prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PromptKind {
    /// "Another host…": an SSH alias.
    AnotherHost,
    /// "Another account…": another account of this machine (Linux).
    AnotherAccount,
}

/// A session window of this process as its daemon knows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionKey {
    /// Its daemon.
    pub daemon: OverviewTarget,
    /// The session's name (cleaned).
    pub name: String,
    /// The window's attachment is read-only.
    pub read_only: bool,
}

/// What a node is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NodeKind {
    /// The group "Windows here": this process's windows.
    ThisProcess,
    /// A window of this process (a session window when `session` is
    /// known but its daemon did not list it, or the daemon is not known).
    Window {
        /// The window.
        window: WindowId,
        /// Its session, for a session window whose daemon is known.
        session: Option<SessionKey>,
    },
    /// A tab.
    Tab,
    /// A pane.
    Pane {
        /// Where its preview comes from.
        source: PaneSource,
        /// It is parked.
        parked: bool,
    },
    /// The parked panes of a window or a session.
    Parked,
    /// A daemon.
    Daemon {
        /// Which.
        which: OverviewTarget,
    },
    /// A daemon's session.
    Session {
        /// The daemon.
        daemon: OverviewTarget,
        /// Its id.
        id: SessionId,
        /// Its name (cleaned).
        name: String,
        /// The window of this process that shows it.
        open_here: Option<WindowId>,
        /// It is saved and not running.
        dormant: bool,
        /// An adopted tmux session.
        tmux: bool,
    },
    /// A row that opens a text prompt.
    Prompt(PromptKind),
    /// One sentence under a daemon.
    Notice(String),
    /// The row that ends every session of this computer's daemon (it runs
    /// [`END_ALL_ACTION`]).
    EndAll,
}

/// A short word after a row's title.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Badge {
    /// A parked pane.
    Parked,
    /// A program other than the shell runs.
    Running,
    /// The program ended.
    Ended,
    /// The window's attachment is read-only.
    ReadOnly,
    /// An adopted tmux session.
    Tmux,
    /// A dormant session (saved before the daemon restarted).
    Saved,
    /// The window the overview is open in shows this session.
    ThisWindow,
    /// Another window of this process shows this session.
    OtherWindow,
    /// Clients other than this process's windows show this session: how
    /// many, and their kinds (each once).
    Elsewhere {
        /// How many.
        n: u32,
        /// Their kinds, in the order the daemon listed them.
        kinds: Vec<ClientKind>,
    },
    /// Nobody shows this session.
    Detached,
}

/// A kind of client in plain words, for a badge.
fn kind_word(k: ClientKind) -> &'static str {
    match k {
        ClientKind::Gui => "window",
        ClientKind::Tui => "terminal client",
        ClientKind::Mobile => "phone",
        ClientKind::Ctl => "program",
        ClientKind::Test => "test client",
    }
}

impl Badge {
    /// The words shown.
    #[must_use]
    pub fn text(&self) -> String {
        match self {
            Self::Parked => "parked".into(),
            Self::Running => "running".into(),
            Self::Ended => "ended".into(),
            Self::ReadOnly => "read-only".into(),
            Self::Tmux => "tmux".into(),
            Self::Saved => "saved".into(),
            Self::ThisWindow => "this window".into(),
            Self::OtherWindow => "another window".into(),
            Self::Elsewhere { n, kinds } => {
                let words: Vec<&str> = kinds.iter().map(|k| kind_word(*k)).collect();
                let clients = if *n == 1 { "client" } else { "clients" };
                if words.is_empty() {
                    format!("open in {n} other {clients}")
                } else {
                    format!("open in {n} other {clients}: {}", words.join(", "))
                }
            }
            Self::Detached => "detached".into(),
        }
    }
}

/// The person's own open and closed rows, by node id, oldest first; at
/// most [`OPEN_MEMORY_MAX`], the oldest going first. The window keeps one
/// for the life of the process, so that the overview opens as the person
/// left it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OpenMemory {
    entries: Vec<(NodeId, bool)>,
}

impl OpenMemory {
    /// The choice for `id`, if the person made one.
    #[must_use]
    pub fn get(&self, id: &NodeId) -> Option<bool> {
        self.entries.iter().find(|(n, _)| n == id).map(|(_, o)| *o)
    }

    /// Keeps the choice for `id` as the newest one.
    pub fn set(&mut self, id: NodeId, open: bool) {
        self.entries.retain(|(n, _)| *n != id);
        self.entries.push((id, open));
        if self.entries.len() > OPEN_MEMORY_MAX {
            let over = self.entries.len() - OPEN_MEMORY_MAX;
            self.entries.drain(..over);
        }
    }

    /// How many choices are kept.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether none is.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// What a row is, for the keys that act on it (Delete, F2, the menu).
/// Ids of a daemon's sessions, tabs and panes are the daemon's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowRef {
    /// A pane of a window of this process; `tab` is `None` for a parked
    /// pane.
    LocalPane {
        /// The window.
        window: WindowId,
        /// Its tab.
        tab: Option<TabId>,
        /// The pane.
        pane: PaneId,
    },
    /// A tab of a window of this process.
    LocalTab {
        /// The window.
        window: WindowId,
        /// The tab.
        tab: TabId,
    },
    /// A window of this process.
    LocalWindow {
        /// The window.
        window: WindowId,
    },
    /// A daemon's session.
    Session {
        /// The daemon.
        daemon: OverviewTarget,
        /// The session.
        id: SessionId,
        /// Its name (cleaned).
        name: String,
        /// The window of this process that shows it.
        open_here: Option<WindowId>,
        /// How many of its panes run a program other than their shell;
        /// `None` when the daemon sent its list only.
        programs: Option<u32>,
        /// A program runs in it (from the list).
        running: bool,
        /// Saved and not running.
        dormant: bool,
        /// An adopted tmux session.
        tmux: bool,
    },
    /// A tab of a daemon's session.
    SessionTab {
        /// The daemon.
        daemon: OverviewTarget,
        /// The session.
        session: SessionId,
        /// The session's name (cleaned).
        name: String,
        /// The tab.
        tab: WireTab,
        /// Its focused pane (to find the tab in a window that shows it).
        pane: Option<WirePane>,
        /// The window of this process that shows the session.
        open_here: Option<WindowId>,
    },
    /// A pane of a daemon's session; `tab` is `None` for a parked pane.
    SessionPane {
        /// The daemon.
        daemon: OverviewTarget,
        /// The session.
        session: SessionId,
        /// The session's name (cleaned).
        name: String,
        /// Its tab.
        tab: Option<WireTab>,
        /// The pane.
        pane: WirePane,
        /// The window of this process that shows the session.
        open_here: Option<WindowId>,
    },
}

/// What "bring here" moves: a session, a tab or a pane of a daemon, with
/// what the window needs to say about it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BringTarget {
    /// The daemon.
    pub daemon: OverviewTarget,
    /// The session it is in now (the daemon's id).
    pub session: SessionId,
    /// That session's name (cleaned).
    pub session_name: String,
    /// What moves, as the daemon names it (a pane goes beside the focused
    /// pane, along the longer side).
    pub what: MoveWhat,
    /// What the window calls it in its sentences: the session's, the
    /// tab's or the pane's title.
    pub label: String,
    /// One tab moves: it can be put back.
    pub single_tab: bool,
    /// The session is saved and not running.
    pub dormant: bool,
    /// The session is an adopted tmux session.
    pub tmux: bool,
    /// The window of this process that shows the session.
    pub open_here: Option<WindowId>,
}

/// Which pane a session window should focus once it shows the session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionFocus {
    /// A pane of a tab (the daemon's ids).
    Pane {
        /// The tab.
        tab: WireTab,
        /// The pane.
        pane: WirePane,
    },
    /// A parked pane: restore it beside the focused pane.
    Parked(WirePane),
}

/// Where Enter goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// A pane of a window of this process: focus the tab and the pane and
    /// present the window.
    FocusLocal {
        /// The window.
        window: WindowId,
        /// The tab.
        tab: TabId,
        /// The pane.
        pane: PaneId,
    },
    /// A parked pane of a window of this process: present the window and
    /// restore the pane beside its focused pane.
    RestoreParkedLocal {
        /// The window.
        window: WindowId,
        /// The parked pane.
        pane: PaneId,
    },
    /// A session open in a window of this process: present that window and
    /// focus the pane (or restore the parked pane beside).
    FocusSessionWindow {
        /// The window.
        window: WindowId,
        /// What to focus; `None`: the window only.
        focus: Option<SessionFocus>,
    },
    /// A session not open here: open a session window on its daemon and
    /// focus the pane once its layout arrives.
    OpenSession {
        /// The daemon.
        daemon: OverviewTarget,
        /// The session's name.
        session: String,
        /// What to focus; `None`: as the session is.
        focus: Option<SessionFocus>,
        /// What the new window says once it shows the session: where else
        /// the session is open ("Also open in: …").
        note: Option<String>,
    },
    /// A session a window of another process of this application shows
    /// and can bring to the front: the daemon asks it to; when it cannot,
    /// `open` is done instead.
    RaiseElsewhere {
        /// The daemon.
        daemon: OverviewTarget,
        /// The session.
        session: SessionId,
        /// The view to raise.
        client: ClientId,
        /// The tab and pane to show (the daemon's ids).
        focus: Option<(WireTab, WirePane)>,
        /// What to do when the window cannot be raised (an
        /// [`Target::OpenSession`]).
        open: Box<Target>,
    },
}

/// The phrase for `n` clients of kind `k` in "Also open in: …"; `host` is
/// where the daemon runs, in words.
fn note_phrase(k: ClientKind, n: usize, host: &str) -> String {
    match (k, n) {
        (ClientKind::Tui, 1) => format!("the terminal client on {host}"),
        (ClientKind::Tui, n) => format!("{n} terminal clients on {host}"),
        (ClientKind::Mobile, 1) => "a phone".into(),
        (ClientKind::Mobile, n) => format!("{n} phones"),
        (ClientKind::Gui, 1) => "another window".into(),
        (ClientKind::Gui, n) => format!("{n} other windows"),
        (ClientKind::Ctl, 1) => "a program".into(),
        (ClientKind::Ctl, n) => format!("{n} programs"),
        (ClientKind::Test, 1) => "another client".into(),
        (ClientKind::Test, n) => format!("{n} other clients"),
    }
}

/// Where a daemon runs, in words for a sentence.
fn host_words(d: &OverviewTarget) -> String {
    match d {
        OverviewTarget::Local | OverviewTarget::Account(_) => "this computer".into(),
        OverviewTarget::Ssh(a) => clean(a, TITLE_CHARS),
        OverviewTarget::Paired { name, .. } => clean(name, TITLE_CHARS),
    }
}

/// "Also open in: …" for the views `others` (connected views of other
/// clients), or `None` when there are none.
#[must_use]
pub fn also_open_note(daemon: &OverviewTarget, others: &[&ShownView]) -> Option<String> {
    if others.is_empty() {
        return None;
    }
    let host = host_words(daemon);
    let mut kinds: Vec<(ClientKind, usize)> = Vec::new();
    for v in others {
        match kinds.iter_mut().find(|(k, _)| *k == v.kind) {
            Some((_, n)) => *n += 1,
            None => kinds.push((v.kind, 1)),
        }
    }
    let parts: Vec<String> = kinds
        .iter()
        .map(|(k, n)| note_phrase(*k, *n, &host))
        .collect();
    Some(format!("Also open in: {}.", parts.join(", ")))
}

/// What F2 renames for a row: the row itself, or a pane's tab; a parked
/// pane has nothing to rename.
///
/// # Errors
/// [`NOTHING_TO_RENAME`] for a parked pane.
pub fn rename_target(r: RowRef) -> Result<RowRef, &'static str> {
    Ok(match r {
        RowRef::LocalPane {
            window,
            tab: Some(tab),
            ..
        } => RowRef::LocalTab { window, tab },
        RowRef::LocalPane { tab: None, .. } | RowRef::SessionPane { tab: None, .. } => {
            return Err(NOTHING_TO_RENAME);
        }
        RowRef::SessionPane {
            daemon,
            session,
            name,
            tab: Some(tab),
            pane,
            open_here,
        } => RowRef::SessionTab {
            daemon,
            session,
            name,
            tab,
            pane: Some(pane),
            open_here,
        },
        other => other,
    })
}

/// The two hint lines at the bottom of the overview. `enter`: what Enter
/// does; `mac`: a Mac keyboard (whose Backspace is labelled Delete).
#[must_use]
pub fn hint_lines(enter: OverviewEnter, mac: bool) -> [String; 2] {
    let (enter_does, shift_does) = match enter {
        OverviewEnter::Window => ("go there", "bring here"),
        OverviewEnter::Here => ("bring here", "go there"),
    };
    let del = if mac { "\u{2318}\u{232b}" } else { "Del" };
    [
        format!(
            "Enter: {enter_does} \u{b7} Shift+Enter: {shift_does} \u{b7} {del}: end \u{b7} F2: rename"
        ),
        "\u{2190}/\u{2192}: fold \u{b7} type to filter \u{b7} ?: all keys \u{b7} Esc: close".into(),
    ]
}

/// Every key of the overview, one line each, for its key sheet (`?`).
#[must_use]
pub fn key_sheet(enter: OverviewEnter, mac: bool) -> Vec<String> {
    let go = "go to where it is shown, or open it in a window of its own";
    let bring = "bring it into this window";
    let (enter_does, shift_does) = match enter {
        OverviewEnter::Window => (go, bring),
        OverviewEnter::Here => (bring, go),
    };
    let del = if mac { "Command+Backspace" } else { "Delete" };
    vec![
        format!("Enter: {enter_does}"),
        format!("Shift+Enter: {shift_does}"),
        "Space (with an empty filter): bring it into this window".into(),
        format!("{del}: end the session, or close the pane, tab or window"),
        "F2: rename the session or the tab".into(),
        "Right-click: a menu of what can be done with the row".into(),
        "Up, Down, Page Up, Page Down, Home, End: move".into(),
        "Right or Tab: open the row, then go to its first row".into(),
        "Left: close the row, then go to the row above it".into(),
        "Typing: filter the rows; Backspace takes a letter away".into(),
        "Ctrl+R: ask every host again".into(),
        "?: show or hide this list".into(),
        "Esc: hide this list, clear the filter, then close".into(),
    ]
}

/// One node of the tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    /// Its identity.
    pub id: NodeId,
    /// What it is.
    pub kind: NodeKind,
    /// Its title (cleaned, at most [`TITLE_CHARS`]).
    pub title: String,
    /// Its detail line (cleaned).
    pub detail: String,
    /// Its badges.
    pub badges: Vec<Badge>,
    /// Its children.
    pub children: Vec<Node>,
    /// Shown expanded when no filter is on (the person's choice, else the
    /// kind's default).
    pub expanded: bool,
    /// It can be expanded (it has children, or a daemon that may get some).
    pub expandable: bool,
    go: Option<Target>,
    shows: Option<PaneSource>,
    /// The preview's sentence when it shows nothing.
    no_preview: Option<&'static str>,
    header: Vec<String>,
    /// What "bring here" moves for this row.
    bring: Option<BringTarget>,
    /// What the row is, for Delete, F2 and the menu.
    reference: Option<RowRef>,
}

/// One visible row, in display order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    /// The node.
    pub id: NodeId,
    /// Its depth (0 for a group or a daemon).
    pub depth: u16,
    /// What it is.
    pub kind: NodeKind,
    /// Its title.
    pub title: String,
    /// Its detail line.
    pub detail: String,
    /// Its badges.
    pub badges: Vec<Badge>,
    /// It can be expanded or collapsed.
    pub expandable: bool,
    /// It shows its children.
    pub expanded: bool,
    /// It matches the filter itself (not only kept for a descendant); true
    /// when no filter is on.
    pub matched: bool,
}

/// A key as the overview takes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverviewKey {
    /// A typed character: the filter.
    Char(char),
    /// Removes the filter's last character.
    Backspace,
    /// Up one row.
    Up,
    /// Down one row.
    Down,
    /// Up a page.
    PageUp,
    /// Down a page.
    PageDown,
    /// The first row.
    Home,
    /// The last row.
    End,
    /// Collapse, else the parent.
    Left,
    /// Expand, else the first child.
    Right,
    /// As [`OverviewKey::Right`].
    Tab,
    /// Go (or bring here, with `[overview] enter = "here"`).
    Enter,
    /// Shift+Enter: bring here (or go, with `enter = "here"`).
    Bring,
    /// Delete: end the row's session, or close its pane, tab or window.
    Delete,
    /// F2: rename the row's session or tab.
    Rename,
    /// Hide the key sheet, else clear the filter, else close.
    Esc,
    /// Ask every connected daemon again.
    Refresh,
}

/// What the caller does after a call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OverviewEffect {
    /// Draw again.
    Redraw,
    /// Close the overview.
    Close,
    /// Make the link to this daemon (only ever after the person expanded
    /// it, or for the local daemon when the overview opens).
    Connect(OverviewTarget),
    /// Ask this daemon for its tree (dormant sessions too; a link to
    /// another account never asks for them).
    AskTree(OverviewTarget),
    /// Ask for a preview of this pane: about 100 ms after the selection
    /// settles, then every second while it stays selected.
    AskPreview(PaneSource),
    /// Open this text prompt.
    Prompt(PromptKind),
    /// Go there (the overview closes too: [`OverviewEffect::Close`]
    /// follows, except for [`Target::RaiseElsewhere`], which waits for the
    /// daemon's answer).
    Go(Target),
    /// Bring this into the window the overview is open in.
    Bring(BringTarget),
    /// End this row's session, or close its pane, tab or window, after
    /// the question that goes with it.
    End(RowRef),
    /// Rename this session, tab or window (a pane's row names its tab).
    Rename(RowRef),
    /// Run this action of the window once the overview has closed
    /// ([`OverviewEffect::Close`] follows).
    Action(&'static str),
    /// Say this sentence; nothing else happens.
    Refuse(&'static str),
}

/// A preview that arrived: the caller holds the terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreviewOk {
    /// The pane's columns.
    pub cols: u16,
    /// The pane's rows.
    pub rows: u16,
}

/// What the model keeps of the selected row's preview.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preview {
    /// The pane it is of; `None` when the selected row has no pane to show.
    pub source: Option<PaneSource>,
    /// The header line: title · folder · program · cols×rows · idle time ·
    /// clients, the parts that are known.
    pub header: String,
    /// Why nothing is shown (a failure, an older daemon, a saved session).
    pub error: Option<String>,
    /// A preview arrived for this pane.
    pub ready: bool,
}

/// A pane of a window of this process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalPane {
    /// The pane.
    pub id: PaneId,
    /// The title its program set (or a parked card's title).
    pub title: String,
    /// The program's name.
    pub program: String,
    /// Its folder, as the program reported it.
    pub cwd: Option<String>,
    /// Columns.
    pub cols: u16,
    /// Rows.
    pub rows: u16,
    /// Its program ended.
    pub exited: bool,
}

/// A tab of a window of this process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalTab {
    /// The tab.
    pub id: TabId,
    /// Its title, as the tab strip shows it.
    pub title: String,
    /// Its focused pane.
    pub focused: Option<PaneId>,
    /// Its panes in layout order.
    pub panes: Vec<LocalPane>,
}

/// A window of this process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalWindow {
    /// The window.
    pub id: WindowId,
    /// Its name (a session window's: its session's).
    pub name: String,
    /// For a session window whose daemon is known: the daemon and session.
    pub session: Option<SessionKey>,
    /// Its tabs in order.
    pub tabs: Vec<LocalTab>,
    /// The active tab.
    pub active_tab: Option<TabId>,
    /// Its parked panes in tray order.
    pub parked: Vec<LocalPane>,
}

/// What a daemon said last.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Data {
    None,
    Tree(Vec<TreeSession>, bool),
    Flat(Vec<SessionInfo>),
    Failed(String),
}

#[derive(Clone, Debug)]
struct Daemon {
    which: OverviewTarget,
    connected: bool,
    asking: bool,
    data: Data,
    /// Who shows its sessions, as it last said; `None` from a daemon that
    /// does not say (an older one), or before it said.
    shown: Option<Vec<ShownSession>>,
}

/// The overview's model.
#[derive(Debug)]
pub struct Overview {
    home: Option<String>,
    accounts: bool,
    here: Option<WindowId>,
    now_ms: u64,
    windows: Vec<LocalWindow>,
    daemons: Vec<Daemon>,
    /// The person's own expansions and collapses.
    open: OpenMemory,
    /// Which rows are open when the person did not choose.
    expand: OverviewExpand,
    /// What Enter does.
    enter: OverviewEnter,
    /// This process's tag: views of a session that carry it are this
    /// process's own windows.
    process: [u8; PROCESS_TAG_LEN],
    /// The key sheet shows.
    help: bool,
    filter: String,
    selected: Option<NodeId>,
    /// Where the selection was last seen: the row taken when it is gone.
    selected_at: usize,
    /// The first window list selected the opening window's pane.
    placed: bool,
    page: usize,
    roots: Vec<Node>,
    rows: Vec<Row>,
    preview: Option<Preview>,
}

/// Untrusted text as one clean line of at most `max` characters.
fn clean(s: &str, max: usize) -> String {
    crate::notify::sanitize(s, max)
}

/// `path` with this account's home folder shown as `~`.
pub(super) fn tilde(path: &str, home: Option<&str>) -> String {
    let home = home
        .map(|h| h.trim_end_matches('/'))
        .filter(|h| !h.is_empty());
    let shown = match home {
        Some(h) if path == h || path.trim_end_matches('/') == h => "~".to_owned(),
        Some(h) => match path.strip_prefix(h) {
            Some(rest) if rest.starts_with('/') => format!("~{rest}"),
            _ => path.to_owned(),
        },
        None => path.to_owned(),
    };
    clean(&shown, FOLDER_CHARS)
}

fn size_text(cols: u16, rows: u16) -> Option<String> {
    (cols > 0 && rows > 0).then(|| format!("{cols}\u{d7}{rows}"))
}

fn join(parts: &[String]) -> String {
    parts
        .iter()
        .filter(|p| !p.is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join(" \u{b7} ")
}

fn clients_text(n: u32) -> String {
    match n {
        0 => "detached".to_owned(),
        1 => "1 client".to_owned(),
        n => format!("{n} clients"),
    }
}

/// A daemon's part of node ids.
fn daemon_key(d: &OverviewTarget) -> String {
    match d {
        OverviewTarget::Local => "d:local".to_owned(),
        OverviewTarget::Ssh(a) => format!("d:ssh:{a}"),
        OverviewTarget::Paired { sel, via, .. } => format!("d:paired:{sel}:{via:?}"),
        OverviewTarget::Account(o) => format!("d:account:{o}"),
    }
}

fn class(d: &OverviewTarget) -> u8 {
    match d {
        OverviewTarget::Local => 0,
        OverviewTarget::Ssh(_) => 1,
        OverviewTarget::Paired { .. } => 2,
        OverviewTarget::Account(_) => 3,
    }
}

fn node(id: String, kind: NodeKind, title: String) -> Node {
    Node {
        id: NodeId(id),
        kind,
        title,
        detail: String::new(),
        badges: Vec::new(),
        children: Vec::new(),
        expanded: false,
        expandable: false,
        go: None,
        shows: None,
        no_preview: None,
        header: Vec::new(),
        bring: None,
        reference: None,
    }
}

/// What a session's row knows of where it is shown.
#[derive(Clone, Copy)]
struct Seen<'a> {
    /// The window of this process that shows it, and whether its
    /// attachment is read-only.
    open: Option<(WindowId, bool)>,
    /// Every view the daemon listed for it; `None` when the daemon does
    /// not say.
    views: Option<&'a [ShownView]>,
}

impl<'a> Seen<'a> {
    /// The connected views of clients other than this process's windows.
    fn others(&self, process: &[u8; PROCESS_TAG_LEN]) -> Vec<&'a ShownView> {
        self.views
            .unwrap_or_default()
            .iter()
            .filter(|v| v.connected && v.process.as_ref() != Some(process))
            .collect()
    }

    /// A window of another process of this application that can be
    /// brought to the front.
    fn raisable(&self, process: &[u8; PROCESS_TAG_LEN]) -> Option<&'a ShownView> {
        self.others(process)
            .into_iter()
            .find(|v| v.raise && v.kind == ClientKind::Gui && v.process.is_some())
    }
}

/// The views daemon `d` listed for session `id`: none when it listed
/// none for it; `None` when the daemon does not say.
fn views_of(d: &Daemon, id: SessionId) -> Option<&[ShownView]> {
    let shown = d.shown.as_ref()?;
    Some(
        shown
            .iter()
            .find(|s| s.session == id)
            .map_or(&[][..], |s| s.views.as_slice()),
    )
}

/// How many panes of a tree session run a program other than their
/// shell.
fn programs_of(s: &TreeSession) -> u32 {
    let n = s
        .tabs
        .iter()
        .flat_map(|t| t.panes.iter())
        .chain(s.parked.iter())
        .filter(|p| p.running == Some(true) && !p.exited)
        .count();
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// Counts nodes while the tree is built ([`MAX_NODES`]).
struct Budget(usize);

impl Budget {
    fn take(&mut self, n: usize) -> bool {
        if self.0 + n > MAX_NODES {
            return false;
        }
        self.0 += n;
        true
    }
}

impl Overview {
    /// An empty overview. `home`: this account's home folder (folders of
    /// this machine's panes are shown from `~`); `accounts`: offer
    /// "Another account…" (Linux); `here`: the window it opened in (its
    /// focused pane is selected first).
    #[must_use]
    pub fn new(home: Option<String>, accounts: bool, here: Option<WindowId>) -> Self {
        let mut o = Self {
            home,
            accounts,
            here,
            now_ms: 0,
            windows: Vec::new(),
            daemons: vec![Daemon {
                which: OverviewTarget::Local,
                connected: false,
                asking: false,
                data: Data::None,
                shown: None,
            }],
            open: OpenMemory::default(),
            expand: OverviewExpand::default(),
            enter: OverviewEnter::default(),
            process: crate::session::process_tag(),
            help: false,
            filter: String::new(),
            selected: None,
            selected_at: 0,
            placed: false,
            page: 10,
            roots: Vec::new(),
            rows: Vec::new(),
            preview: None,
        };
        o.rebuild();
        o
    }

    /// `[overview] expand` and `enter`: which rows are open when the person
    /// did not choose, and what Enter does.
    pub fn configure(&mut self, expand: OverviewExpand, enter: OverviewEnter) {
        self.expand = expand;
        self.enter = enter;
        self.rebuild();
    }

    /// What Enter does.
    #[must_use]
    pub fn enter_does(&self) -> OverviewEnter {
        self.enter
    }

    /// The tag views of this process carry ([`crate::session::process_tag`]
    /// unless a test says otherwise).
    pub fn set_process(&mut self, tag: [u8; PROCESS_TAG_LEN]) {
        self.process = tag;
        self.rebuild();
    }

    /// The person's choices from an earlier opening.
    pub fn set_memory(&mut self, memory: OpenMemory) {
        self.open = memory;
        self.rebuild();
    }

    /// The person's choices, to keep for the next opening.
    #[must_use]
    pub fn memory(&self) -> &OpenMemory {
        &self.open
    }

    /// Whether the key sheet shows.
    #[must_use]
    pub fn help_open(&self) -> bool {
        self.help
    }

    /// Shows or hides the key sheet.
    pub fn toggle_help(&mut self) -> Vec<OverviewEffect> {
        self.help = !self.help;
        vec![OverviewEffect::Redraw]
    }

    /// Where Enter's "go there" goes for row `index`.
    #[must_use]
    pub fn row_go(&self, index: usize) -> Option<Target> {
        self.row_node(index)?.go.clone()
    }

    /// What "bring here" moves for row `index`.
    #[must_use]
    pub fn row_bring(&self, index: usize) -> Option<BringTarget> {
        self.row_node(index)?.bring.clone()
    }

    /// What row `index` is, for Delete, F2 and the menu.
    #[must_use]
    pub fn row_ref(&self, index: usize) -> Option<RowRef> {
        self.row_node(index)?.reference.clone()
    }

    fn row_node(&self, index: usize) -> Option<&Node> {
        let id = &self.rows.get(index)?.id;
        Self::find(&self.roots, id)
    }

    /// Who shows the sessions of `which`, as the daemon said right after
    /// its tree (feature `SHOWN`).
    pub fn shown_arrived(
        &mut self,
        which: &OverviewTarget,
        sessions: Vec<ShownSession>,
    ) -> Vec<OverviewEffect> {
        let Some(d) = self.daemons.iter_mut().find(|d| &d.which == which) else {
            return Vec::new();
        };
        d.shown = Some(sessions);
        self.rebuild();
        self.after_change()
    }

    /// The overview opened: the local daemon is connected and asked.
    pub fn start(&mut self) -> Vec<OverviewEffect> {
        let mut out = self.connect(&OverviewTarget::Local);
        out.extend(self.after_change());
        out
    }

    /// The visible rows, in display order.
    #[must_use]
    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    /// The whole tree (filter and expansion not applied).
    #[must_use]
    pub fn tree(&self) -> &[Node] {
        &self.roots
    }

    /// The filter.
    #[must_use]
    pub fn filter(&self) -> &str {
        &self.filter
    }

    /// The selected row's position in [`Overview::rows`].
    #[must_use]
    pub fn selected_index(&self) -> Option<usize> {
        let id = self.selected.as_ref()?;
        self.rows.iter().position(|r| &r.id == id)
    }

    /// The selected node.
    #[must_use]
    pub fn selected(&self) -> Option<&NodeId> {
        self.selected.as_ref()
    }

    /// The preview of the selected row.
    #[must_use]
    pub fn preview(&self) -> Option<&Preview> {
        self.preview.as_ref()
    }

    /// The daemons the overview has links to (made with
    /// [`OverviewEffect::Connect`]).
    #[must_use]
    pub fn connected(&self) -> Vec<OverviewTarget> {
        self.daemons
            .iter()
            .filter(|d| d.connected)
            .map(|d| d.which.clone())
            .collect()
    }

    /// Rows a Page key moves (the caller's visible rows).
    pub fn set_page(&mut self, rows: usize) {
        self.page = rows.max(1);
    }

    // ------------------------------------------------------------- input

    /// This process's windows, as they are now (`now_ms`: the wall clock).
    pub fn local_changed(&mut self, windows: Vec<LocalWindow>, now_ms: u64) -> Vec<OverviewEffect> {
        self.now_ms = now_ms;
        for w in &windows {
            if let Some(s) = &w.session {
                self.ensure(&s.daemon);
            }
        }
        self.windows = windows;
        self.rebuild();
        if !self.placed
            && let Some(id) = self.here_focus()
        {
            self.placed = true;
            self.selected = Some(id);
        }
        self.after_change()
    }

    /// Daemons to list collapsed (the paired daemons, hosts typed earlier):
    /// added when not listed yet, never connected here.
    pub fn add_daemons(&mut self, daemons: &[OverviewTarget]) -> Vec<OverviewEffect> {
        for d in daemons {
            self.ensure(d);
        }
        self.rebuild();
        self.after_change()
    }

    /// A daemon the person named in a prompt: listed, expanded, selected
    /// and connected.
    pub fn add_and_open(&mut self, which: OverviewTarget) -> Vec<OverviewEffect> {
        self.ensure(&which);
        let id = NodeId(daemon_key(&which));
        self.open.set(id.clone(), true);
        let mut out = Vec::new();
        if !self.daemon(&which).is_some_and(|d| d.connected) {
            out.extend(self.connect(&which));
        }
        self.rebuild();
        self.selected = Some(id);
        out.extend(self.after_change());
        out
    }

    /// A daemon answered (or its link failed: the sentence).
    pub fn tree_arrived(
        &mut self,
        which: &OverviewTarget,
        answer: Result<OverviewTree, String>,
        now_ms: u64,
    ) -> Vec<OverviewEffect> {
        self.now_ms = now_ms;
        let Some(d) = self.daemons.iter_mut().find(|d| &d.which == which) else {
            return Vec::new();
        };
        d.asking = false;
        d.data = match answer {
            Ok(OverviewTree::Tree {
                sessions,
                truncated,
            }) => Data::Tree(sessions, truncated),
            Ok(OverviewTree::Flat(list)) => {
                // A daemon without the overview says nothing of views.
                d.shown = None;
                Data::Flat(list)
            }
            Err(why) => Data::Failed(clean(&why, SENTENCE_CHARS)),
        };
        self.rebuild();
        self.after_change()
    }

    /// A preview arrived for `source` (or failed: the sentence). Returns
    /// whether it is the selected row's: one for another pane is dropped
    /// (the caller drops its terminal too).
    pub fn preview_arrived(&mut self, source: &PaneSource, r: Result<PreviewOk, String>) -> bool {
        let Some(p) = self.preview.as_mut() else {
            return false;
        };
        if p.source.as_ref() != Some(source) {
            return false;
        }
        let header = self.selected_node().map(|n| n.header.clone());
        let Some(p) = self.preview.as_mut() else {
            return false;
        };
        match r {
            Ok(ok) => {
                if let Some(mut parts) = header {
                    let at = parts.len().min(3);
                    if let Some(s) = size_text(ok.cols, ok.rows) {
                        parts.insert(at, s);
                    }
                    p.header = join(&parts);
                }
                p.error = None;
                p.ready = true;
            }
            Err(why) => {
                p.error = Some(clean(&why, SENTENCE_CHARS));
                p.ready = false;
            }
        }
        true
    }

    /// A row was clicked: it is selected.
    pub fn select_row(&mut self, index: usize) -> Vec<OverviewEffect> {
        let Some(r) = self.rows.get(index) else {
            return Vec::new();
        };
        self.selected = Some(r.id.clone());
        self.after_change()
    }

    /// A row was double-clicked: selected, then Enter.
    pub fn activate_row(&mut self, index: usize) -> Vec<OverviewEffect> {
        let mut out = self.select_row(index);
        out.extend(self.key(OverviewKey::Enter));
        out
    }

    /// A key.
    pub fn key(&mut self, k: OverviewKey) -> Vec<OverviewEffect> {
        match k {
            // Space and `?` act while the filter is empty; once something
            // is typed they are part of the filter.
            OverviewKey::Char(' ') if self.filter.is_empty() => self.bring(),
            OverviewKey::Char('?') if self.filter.is_empty() => self.toggle_help(),
            OverviewKey::Char(c) => {
                if c.is_control() || self.filter.chars().count() >= FILTER_CHARS {
                    return Vec::new();
                }
                self.filter.push(c);
                self.filter_changed()
            }
            OverviewKey::Bring => match self.enter {
                OverviewEnter::Window => self.bring(),
                OverviewEnter::Here => self.enter(),
            },
            OverviewKey::Delete => self.delete(),
            OverviewKey::Rename => self.rename(),
            OverviewKey::Backspace => {
                if self.filter.pop().is_none() {
                    return Vec::new();
                }
                self.filter_changed()
            }
            OverviewKey::Up => self.move_by(-1),
            OverviewKey::Down => self.move_by(1),
            OverviewKey::PageUp => self.move_by(-(self.page as isize)),
            OverviewKey::PageDown => self.move_by(self.page as isize),
            OverviewKey::Home => self.move_to(0),
            OverviewKey::End => self.move_to(self.rows.len().saturating_sub(1)),
            OverviewKey::Left => self.left(),
            OverviewKey::Right | OverviewKey::Tab => self.right(),
            OverviewKey::Enter => match self.enter {
                OverviewEnter::Window => self.enter(),
                // Rows that have nothing to bring do what Enter does.
                OverviewEnter::Here if self.selected_node().is_some_and(|n| n.bring.is_some()) => {
                    self.bring()
                }
                OverviewEnter::Here => self.enter(),
            },
            OverviewKey::Esc if self.help => self.toggle_help(),
            OverviewKey::Esc => {
                if self.filter.is_empty() {
                    vec![OverviewEffect::Close]
                } else {
                    self.filter.clear();
                    self.filter_changed()
                }
            }
            OverviewKey::Refresh => {
                let mut out: Vec<OverviewEffect> = Vec::new();
                for d in &mut self.daemons {
                    if d.connected {
                        d.asking = true;
                        out.push(OverviewEffect::AskTree(d.which.clone()));
                    }
                }
                if let Some(s) = self.preview.as_ref().and_then(|p| p.source.clone()) {
                    out.push(OverviewEffect::AskPreview(s));
                }
                out.push(OverviewEffect::Redraw);
                out
            }
        }
    }

    // ------------------------------------------------------------ keys

    fn filter_changed(&mut self) -> Vec<OverviewEffect> {
        self.layout_rows();
        if !self.filter.is_empty() {
            let visible = self.selected_index().is_some_and(|i| self.rows[i].matched);
            if !visible {
                self.selected = self
                    .rows
                    .iter()
                    .find(|r| r.matched)
                    .or_else(|| self.rows.first())
                    .map(|r| r.id.clone());
            }
        }
        self.after_change()
    }

    fn move_to(&mut self, i: usize) -> Vec<OverviewEffect> {
        if let Some(r) = self.rows.get(i) {
            self.selected = Some(r.id.clone());
        }
        self.after_change()
    }

    fn move_by(&mut self, delta: isize) -> Vec<OverviewEffect> {
        if self.rows.is_empty() {
            return Vec::new();
        }
        let at = self.selected_index().unwrap_or(0);
        let last = self.rows.len() - 1;
        let to = at.saturating_add_signed(delta).min(last);
        self.move_to(to)
    }

    fn left(&mut self) -> Vec<OverviewEffect> {
        let Some(i) = self.selected_index() else {
            return Vec::new();
        };
        let r = &self.rows[i];
        if self.filter.is_empty() && r.expandable && r.expanded {
            let id = r.id.clone();
            self.open.set(id, false);
            self.rebuild();
            return self.after_change();
        }
        let depth = r.depth;
        if depth == 0 {
            return Vec::new();
        }
        let parent = self.rows[..i].iter().rposition(|p| p.depth < depth);
        match parent {
            Some(p) => self.move_to(p),
            None => Vec::new(),
        }
    }

    fn right(&mut self) -> Vec<OverviewEffect> {
        let Some(i) = self.selected_index() else {
            return Vec::new();
        };
        let r = self.rows[i].clone();
        if r.expandable && !r.expanded {
            return self.expand(&r);
        }
        match self.rows.get(i + 1) {
            Some(next) if next.depth > r.depth => self.move_to(i + 1),
            _ => Vec::new(),
        }
    }

    /// Expands `r`; a daemon not connected yet is connected and asked.
    fn expand(&mut self, r: &Row) -> Vec<OverviewEffect> {
        let mut out = Vec::new();
        if let NodeKind::Daemon { which } = &r.kind
            && !self.daemon(which).is_some_and(|d| d.connected)
        {
            out.extend(self.connect(which));
        }
        self.open.set(r.id.clone(), true);
        self.rebuild();
        out.extend(self.after_change());
        out
    }

    fn enter(&mut self) -> Vec<OverviewEffect> {
        let Some(i) = self.selected_index() else {
            return Vec::new();
        };
        let r = self.rows[i].clone();
        if let NodeKind::Prompt(p) = r.kind {
            return vec![OverviewEffect::Prompt(p)];
        }
        if r.kind == NodeKind::EndAll {
            return vec![
                OverviewEffect::Action(END_ALL_ACTION),
                OverviewEffect::Close,
            ];
        }
        if let Some(go) = self.selected_node().and_then(|n| n.go.clone()) {
            // A raise waits for the daemon's answer before the overview
            // closes.
            if matches!(go, Target::RaiseElsewhere { .. }) {
                return vec![OverviewEffect::Go(go)];
            }
            return vec![OverviewEffect::Go(go), OverviewEffect::Close];
        }
        if !r.expandable {
            return Vec::new();
        }
        if r.expanded && self.filter.is_empty() {
            self.open.set(r.id.clone(), false);
            self.rebuild();
            self.after_change()
        } else {
            self.expand(&r)
        }
    }

    /// Bring here: the selected row's session, tab or pane; a row of this
    /// process's windows says that only a daemon's rows move; any other
    /// row does nothing.
    fn bring(&mut self) -> Vec<OverviewEffect> {
        let Some(n) = self.selected_node() else {
            return Vec::new();
        };
        if let Some(b) = &n.bring {
            return vec![OverviewEffect::Bring(b.clone())];
        }
        match n.reference {
            Some(
                RowRef::LocalPane { .. } | RowRef::LocalTab { .. } | RowRef::LocalWindow { .. },
            ) => vec![OverviewEffect::Refuse(BRING_NOT_LISTED)],
            _ => Vec::new(),
        }
    }

    /// Delete: the selected row's session ends, or its pane, tab or window
    /// closes (each after its question).
    fn delete(&mut self) -> Vec<OverviewEffect> {
        self.selected_node()
            .and_then(|n| n.reference.clone())
            .map(|r| vec![OverviewEffect::End(r)])
            .unwrap_or_default()
    }

    /// F2: the selected row's session, tab or window is renamed; a pane's
    /// row renames its tab.
    fn rename(&mut self) -> Vec<OverviewEffect> {
        let Some(r) = self.selected_node().and_then(|n| n.reference.clone()) else {
            return Vec::new();
        };
        match rename_target(r) {
            Ok(named) => vec![OverviewEffect::Rename(named)],
            Err(why) => vec![OverviewEffect::Refuse(why)],
        }
    }

    // ----------------------------------------------------------- state

    fn daemon(&self, which: &OverviewTarget) -> Option<&Daemon> {
        self.daemons.iter().find(|d| &d.which == which)
    }

    fn ensure(&mut self, which: &OverviewTarget) {
        if self.daemon(which).is_some() {
            return;
        }
        let d = Daemon {
            which: which.clone(),
            connected: false,
            asking: false,
            data: Data::None,
            shown: None,
        };
        // In their class's place, after the ones listed before.
        let at = self
            .daemons
            .iter()
            .rposition(|x| class(&x.which) <= class(which))
            .map_or(self.daemons.len(), |p| p + 1);
        self.daemons.insert(at, d);
    }

    fn connect(&mut self, which: &OverviewTarget) -> Vec<OverviewEffect> {
        self.ensure(which);
        let Some(d) = self.daemons.iter_mut().find(|d| &d.which == which) else {
            return Vec::new();
        };
        d.connected = true;
        d.asking = true;
        self.rebuild();
        vec![
            OverviewEffect::Connect(which.clone()),
            OverviewEffect::AskTree(which.clone()),
        ]
    }

    fn here_focus(&self) -> Option<NodeId> {
        let w = self.windows.iter().find(|w| Some(w.id) == self.here)?;
        let tab = w
            .tabs
            .iter()
            .find(|t| Some(t.id) == w.active_tab)
            .or(w.tabs.first())?;
        let pane = tab.focused.or(tab.panes.first().map(|p| p.id))?;
        let id = NodeId(format!("w{}/p{}", w.id.0, pane.0));
        // A merged session window's panes are listed under its daemon.
        self.rows.iter().any(|r| r.id == id).then_some(id)
    }

    fn find<'a>(nodes: &'a [Node], id: &NodeId) -> Option<&'a Node> {
        for n in nodes {
            if &n.id == id {
                return Some(n);
            }
            if let Some(f) = Self::find(&n.children, id) {
                return Some(f);
            }
        }
        None
    }

    /// The ids of `id`'s ancestors, outermost first.
    fn path_to(nodes: &[Node], id: &NodeId) -> Option<Vec<NodeId>> {
        for n in nodes {
            if &n.id == id {
                return Some(Vec::new());
            }
            if let Some(mut p) = Self::path_to(&n.children, id) {
                p.insert(0, n.id.clone());
                return Some(p);
            }
        }
        None
    }

    fn selected_node(&self) -> Option<&Node> {
        Self::find(&self.roots, self.selected.as_ref()?)
    }

    /// After anything changed: the selection is a visible row, and a new
    /// pane to preview is asked for.
    fn after_change(&mut self) -> Vec<OverviewEffect> {
        if self.selected_index().is_none() {
            // Hidden: its nearest shown ancestor. Gone: the row now at its
            // place.
            let up = self.selected.as_ref().and_then(|id| {
                let path = Self::path_to(&self.roots, id)?;
                path.into_iter()
                    .rev()
                    .find(|a| self.rows.iter().any(|r| &r.id == a))
            });
            self.selected = up.or_else(|| {
                let at = self.selected_at.min(self.rows.len().saturating_sub(1));
                self.rows.get(at).map(|r| r.id.clone())
            });
        }
        if let Some(i) = self.selected_index() {
            self.selected_at = i;
        }
        let mut out = vec![OverviewEffect::Redraw];
        let Some(n) = self.selected_node() else {
            self.preview = None;
            return out;
        };
        let shows = n.shows.clone();
        let header = join(&n.header);
        let no_preview = n.no_preview;
        match &mut self.preview {
            Some(p) if p.source == shows && shows.is_some() => {
                if !p.ready {
                    p.header = header;
                }
            }
            _ => {
                self.preview = Some(Preview {
                    source: shows.clone(),
                    header,
                    error: no_preview.map(str::to_owned),
                    ready: false,
                });
                if let Some(s) = shows {
                    out.push(OverviewEffect::AskPreview(s));
                }
            }
        }
        out
    }

    // ----------------------------------------------------------- build

    fn is_open(&self, id: &str, default: bool) -> bool {
        self.open.get(&NodeId(id.to_owned())).unwrap_or(default)
    }

    /// Whether tabs and groups of parked panes are open when the person
    /// did not choose: closed only with `expand = "sessions"`.
    fn tabs_open(&self) -> bool {
        self.expand != OverviewExpand::Sessions
    }

    /// Whether sessions are open when the person did not choose: closed
    /// only with `expand = "none"`.
    fn sessions_open(&self) -> bool {
        self.expand != OverviewExpand::None
    }

    fn rebuild(&mut self) {
        let mut budget = Budget(0);
        // Which session windows their daemon lists: merged there.
        let mut merged: HashMap<WindowId, ()> = HashMap::new();
        let mut daemons = Vec::new();
        for d in &self.daemons {
            daemons.push(self.daemon_node(d, &mut merged, &mut budget));
        }
        let mut here = node(
            "here".to_owned(),
            NodeKind::ThisProcess,
            "Windows here".to_owned(),
        );
        here.expandable = true;
        here.expanded = self.is_open("here", true);
        for w in &self.windows {
            if merged.contains_key(&w.id) {
                continue;
            }
            if let Some(n) = self.window_node(w, &mut budget) {
                here.children.push(n);
            }
        }
        let mut roots = vec![here];
        roots.extend(daemons);
        let mut host = node(
            "prompt:host".to_owned(),
            NodeKind::Prompt(PromptKind::AnotherHost),
            "Another host\u{2026}".to_owned(),
        );
        host.detail = "Sessions on a host over SSH".to_owned();
        roots.push(host);
        if self.accounts {
            let mut acct = node(
                "prompt:account".to_owned(),
                NodeKind::Prompt(PromptKind::AnotherAccount),
                "Another account\u{2026}".to_owned(),
            );
            acct.detail = "Sessions another account of this computer shares".to_owned();
            roots.push(acct);
        }
        self.roots = roots;
        self.layout_rows();
    }

    fn local_pane(
        &self,
        w: &LocalWindow,
        p: &LocalPane,
        n: usize,
        parked: bool,
        tab: Option<TabId>,
    ) -> Node {
        let title = [p.title.as_str(), p.program.as_str()]
            .into_iter()
            .map(|t| clean(t, TITLE_CHARS))
            .find(|t| !t.is_empty())
            .unwrap_or_else(|| format!("Pane {n}"));
        let folder = p
            .cwd
            .as_deref()
            .map(|c| tilde(c, self.home.as_deref()))
            .unwrap_or_default();
        let program = clean(&p.program, PROGRAM_CHARS);
        let mut x = node(
            format!("w{}/p{}", w.id.0, p.id.0),
            NodeKind::Pane {
                source: PaneSource::Local {
                    window: w.id,
                    pane: p.id,
                },
                parked,
            },
            title.clone(),
        );
        x.detail = join(&[
            folder.clone(),
            program.clone(),
            size_text(p.cols, p.rows).unwrap_or_default(),
        ]);
        if parked {
            x.badges.push(Badge::Parked);
        }
        if p.exited {
            x.badges.push(Badge::Ended);
        }
        x.shows = Some(PaneSource::Local {
            window: w.id,
            pane: p.id,
        });
        x.header = vec![title, folder, program];
        x.reference = Some(RowRef::LocalPane {
            window: w.id,
            tab: if parked { None } else { tab },
            pane: p.id,
        });
        x.go = match (parked, tab) {
            (true, _) => Some(Target::RestoreParkedLocal {
                window: w.id,
                pane: p.id,
            }),
            (false, Some(tab)) => Some(Target::FocusLocal {
                window: w.id,
                tab,
                pane: p.id,
            }),
            (false, None) => None,
        };
        x
    }

    fn window_node(&self, w: &LocalWindow, budget: &mut Budget) -> Option<Node> {
        let panes: usize = w.tabs.iter().map(|t| t.panes.len()).sum::<usize>() + w.parked.len();
        if !budget.take(1 + w.tabs.len() + panes + usize::from(!w.parked.is_empty())) {
            return None;
        }
        let wid = format!("w{}", w.id.0);
        let name = clean(&w.name, TITLE_CHARS);
        let mut x = node(
            wid.clone(),
            NodeKind::Window {
                window: w.id,
                session: w.session.clone(),
            },
            if name.is_empty() {
                format!("Window {}", w.id.0)
            } else {
                name
            },
        );
        x.expandable = true;
        x.expanded = self.is_open(&wid, true);
        x.detail = format!(
            "{} tab{}",
            w.tabs.len(),
            if w.tabs.len() == 1 { "" } else { "s" }
        );
        if w.session.as_ref().is_some_and(|s| s.read_only) {
            x.badges.push(Badge::ReadOnly);
        }
        x.reference = Some(RowRef::LocalWindow { window: w.id });
        let mut n = 0;
        let mut active: Option<(Target, Option<PaneSource>, Vec<String>)> = None;
        for (i, t) in w.tabs.iter().enumerate() {
            let tid = format!("{wid}/t{}", t.id.0);
            let title = clean(&t.title, TITLE_CHARS);
            let mut tab = node(
                tid.clone(),
                NodeKind::Tab,
                if title.is_empty() {
                    format!("Tab {}", i + 1)
                } else {
                    title
                },
            );
            tab.expandable = !t.panes.is_empty();
            tab.expanded = self.is_open(&tid, self.tabs_open());
            tab.detail = format!(
                "{} pane{}",
                t.panes.len(),
                if t.panes.len() == 1 { "" } else { "s" }
            );
            tab.reference = Some(RowRef::LocalTab {
                window: w.id,
                tab: t.id,
            });
            let focus = t.focused.or(t.panes.first().map(|p| p.id));
            for p in &t.panes {
                n += 1;
                let pn = self.local_pane(w, p, n, false, Some(t.id));
                if Some(p.id) == focus {
                    tab.go = pn.go.clone();
                    tab.shows = pn.shows.clone();
                    tab.header = pn.header.clone();
                }
                tab.children.push(pn);
            }
            if (Some(t.id) == w.active_tab || active.is_none())
                && let Some(go) = tab.go.clone()
            {
                active = Some((go, tab.shows.clone(), tab.header.clone()));
            }
            x.children.push(tab);
        }
        if let Some((go, shows, header)) = active {
            x.go = Some(go);
            x.shows = shows;
            x.header = header;
        }
        if !w.parked.is_empty() {
            let pid = format!("{wid}/parked");
            let mut g = node(pid.clone(), NodeKind::Parked, "Parked".to_owned());
            g.expandable = true;
            g.expanded = self.is_open(&pid, self.tabs_open());
            g.detail = format!(
                "{} pane{}",
                w.parked.len(),
                if w.parked.len() == 1 { "" } else { "s" }
            );
            for p in &w.parked {
                n += 1;
                g.children.push(self.local_pane(w, p, n, true, None));
            }
            x.children.push(g);
        }
        Some(x)
    }

    fn daemon_title(which: &OverviewTarget) -> (String, String) {
        match which {
            OverviewTarget::Local => (
                "Sessions on this computer".to_owned(),
                "the session daemon".to_owned(),
            ),
            OverviewTarget::Ssh(a) => (clean(a, TITLE_CHARS), "host over SSH".to_owned()),
            OverviewTarget::Paired { name, .. } => {
                (clean(name, TITLE_CHARS), "paired host".to_owned())
            }
            OverviewTarget::Account(o) => (
                format!("Sessions of {}", clean(o, TITLE_CHARS)),
                "another account".to_owned(),
            ),
        }
    }

    fn notice(base: &str, i: usize, text: &str) -> Node {
        node(
            format!("{base}/notice{i}"),
            NodeKind::Notice(text.to_owned()),
            clean(text, SENTENCE_CHARS),
        )
    }

    fn daemon_node(
        &self,
        d: &Daemon,
        merged: &mut HashMap<WindowId, ()>,
        budget: &mut Budget,
    ) -> Node {
        let base = daemon_key(&d.which);
        let (title, detail) = Self::daemon_title(&d.which);
        let mut x = node(
            base.clone(),
            NodeKind::Daemon {
                which: d.which.clone(),
            },
            title,
        );
        x.detail = detail;
        x.expandable = true;
        // Another host is reached only when the person opens it.
        x.expanded = self.is_open(&base, d.which == OverviewTarget::Local);
        let _ = budget.take(1);
        let mut notices: Vec<&str> = Vec::new();
        let mut running = 0usize;
        match &d.data {
            Data::None if d.asking => notices.push(CONNECTING),
            Data::None => {}
            Data::Failed(why) => notices.push(why),
            Data::Flat(list) => {
                notices.push(NO_PREVIEW_OLDER);
                let mut list: Vec<&SessionInfo> = list.iter().collect();
                self.order(&d.which, &mut list, |s| s);
                for s in list {
                    if !budget.take(1) {
                        notices.push(TRUNCATED);
                        break;
                    }
                    let seen = Seen {
                        open: self.open_here(&d.which, s, merged),
                        views: None,
                    };
                    let mut n = self.session_node(&base, &d.which, s, seen, None);
                    n.no_preview = Some(NO_PREVIEW_OLDER);
                    running += usize::from(!s.dormant);
                    x.children.push(n);
                }
                if x.children.is_empty() {
                    notices.push(NO_SESSIONS);
                }
            }
            Data::Tree(sessions, truncated) => {
                if *truncated {
                    notices.push(TRUNCATED);
                }
                let mut list: Vec<&TreeSession> = sessions.iter().collect();
                self.order(&d.which, &mut list, |s| &s.info);
                for s in list {
                    let panes: usize =
                        s.tabs.iter().map(|t| t.panes.len()).sum::<usize>() + s.parked.len();
                    if !budget.take(1 + s.tabs.len() + panes + 1) {
                        if !notices.contains(&TRUNCATED) {
                            notices.push(TRUNCATED);
                        }
                        break;
                    }
                    let seen = Seen {
                        open: self.open_here(&d.which, &s.info, merged),
                        views: views_of(d, s.info.id),
                    };
                    running += usize::from(!s.info.dormant);
                    x.children.push(self.tree_session(&base, &d.which, s, seen));
                }
                if x.children.is_empty() && !*truncated {
                    notices.push(NO_SESSIONS);
                }
            }
        }
        let mut kids: Vec<Node> = notices
            .iter()
            .enumerate()
            .map(|(i, t)| Self::notice(&base, i, t))
            .collect();
        kids.append(&mut x.children);
        x.children = kids;
        // This computer's sessions can all be ended from their last row.
        if d.which == OverviewTarget::Local && running > 0 {
            let mut end = node(
                format!("{base}/end-all"),
                NodeKind::EndAll,
                END_ALL_TITLE.into(),
            );
            end.detail = "Ends every session of this computer's daemon".into();
            x.children.push(end);
        }
        x
    }

    /// Sessions open here first, then the most recently active, then by
    /// name.
    fn order<T>(&self, which: &OverviewTarget, list: &mut [&T], info: impl Fn(&T) -> &SessionInfo) {
        let here = |s: &SessionInfo| {
            let name = clean(&s.name, TITLE_CHARS);
            self.windows.iter().any(|w| {
                w.session
                    .as_ref()
                    .is_some_and(|k| &k.daemon == which && k.name == name)
            })
        };
        list.sort_by(|a, b| {
            let (a, b) = (info(a), info(b));
            here(b)
                .cmp(&here(a))
                .then(b.last_active_ms.cmp(&a.last_active_ms))
                .then(a.name.cmp(&b.name))
        });
    }

    /// The window of this process that shows session `s` of `which` (the
    /// window the overview is open in first), and marks every such window
    /// merged.
    fn open_here(
        &self,
        which: &OverviewTarget,
        s: &SessionInfo,
        merged: &mut HashMap<WindowId, ()>,
    ) -> Option<(WindowId, bool)> {
        let name = clean(&s.name, TITLE_CHARS);
        let mut first = None;
        for w in &self.windows {
            if let Some(k) = &w.session
                && &k.daemon == which
                && k.name == name
            {
                merged.insert(w.id, ());
                if first.is_none() || Some(w.id) == self.here {
                    first = Some((w.id, k.read_only));
                }
            }
        }
        first
    }

    /// Where Enter goes for a session's row or one of its panes: the
    /// window of this process that shows it; else a window of another
    /// process that can be raised; else a new window, which says where
    /// else the session is open.
    fn go_for(
        &self,
        which: &OverviewTarget,
        s: &SessionInfo,
        seen: Seen<'_>,
        focus: Option<SessionFocus>,
    ) -> Target {
        if let Some((window, _)) = seen.open {
            return Target::FocusSessionWindow { window, focus };
        }
        let others = seen.others(&self.process);
        let open = Target::OpenSession {
            daemon: which.clone(),
            session: clean(&s.name, TITLE_CHARS),
            focus,
            note: also_open_note(which, &others),
        };
        match seen.raisable(&self.process) {
            Some(v) => Target::RaiseElsewhere {
                daemon: which.clone(),
                session: s.id,
                client: v.client,
                focus: match focus {
                    Some(SessionFocus::Pane { tab, pane }) => Some((tab, pane)),
                    _ => None,
                },
                open: Box::new(open),
            },
            None => open,
        }
    }

    fn session_node(
        &self,
        base: &str,
        which: &OverviewTarget,
        s: &SessionInfo,
        seen: Seen<'_>,
        programs: Option<u32>,
    ) -> Node {
        let open = seen.open;
        let name = clean(&s.name, TITLE_CHARS);
        let sid = format!("{base}/s{}", s.id.0);
        let mut x = node(
            sid.clone(),
            NodeKind::Session {
                daemon: which.clone(),
                id: s.id,
                name: name.clone(),
                open_here: open.map(|o| o.0),
                dormant: s.dormant,
                tmux: s.tmux,
            },
            if name.is_empty() {
                format!("Session {}", s.id.0)
            } else {
                name.clone()
            },
        );
        x.expanded = self.is_open(&sid, self.sessions_open());
        let idle = if s.running {
            None
        } else {
            s.last_active_ms
                .and_then(|t| super::sessions_ui::idle_words(self.now_ms, t))
        };
        let mut detail = Vec::new();
        detail.extend(size_text(s.cols, s.rows));
        detail.push(clients_text(s.clients));
        detail.extend(idle.clone());
        x.detail = join(&detail);
        if s.running {
            x.badges.push(Badge::Running);
        }
        // Where it is shown: this window, another window of this process,
        // other clients (when the daemon says), or nowhere.
        match open {
            Some((w, _)) if Some(w) == self.here => x.badges.push(Badge::ThisWindow),
            Some(_) => x.badges.push(Badge::OtherWindow),
            None => {}
        }
        let others = seen.others(&self.process);
        if !others.is_empty() {
            let mut kinds = Vec::new();
            for v in &others {
                if !kinds.contains(&v.kind) {
                    kinds.push(v.kind);
                }
            }
            x.badges.push(Badge::Elsewhere {
                n: u32::try_from(others.len()).unwrap_or(u32::MAX),
                kinds,
            });
        }
        let nobody = match seen.views {
            Some(v) => !v.iter().any(|v| v.connected),
            None => s.clients == 0,
        };
        if open.is_none() && nobody && !s.dormant {
            x.badges.push(Badge::Detached);
        }
        if open.is_some_and(|o| o.1) {
            x.badges.push(Badge::ReadOnly);
        }
        if s.tmux {
            x.badges.push(Badge::Tmux);
        }
        if s.dormant {
            x.badges.push(Badge::Saved);
            x.no_preview = Some(NO_PREVIEW_SAVED);
        }
        x.header = vec![
            x.title.clone(),
            String::new(),
            String::new(),
            idle.unwrap_or_default(),
            clients_text(s.clients),
        ];
        x.go = Some(self.go_for(which, s, seen, None));
        x.reference = Some(RowRef::Session {
            daemon: which.clone(),
            id: s.id,
            name: name.clone(),
            open_here: open.map(|o| o.0),
            programs,
            running: s.running,
            dormant: s.dormant,
            tmux: s.tmux,
        });
        x.bring = Some(BringTarget {
            daemon: which.clone(),
            session: s.id,
            session_name: name.clone(),
            what: MoveWhat::Session(s.id),
            label: x.title.clone(),
            single_tab: false,
            dormant: s.dormant,
            tmux: s.tmux,
            open_here: open.map(|o| o.0),
        });
        x
    }

    #[allow(clippy::too_many_arguments)]
    fn remote_pane(
        &self,
        sid: &str,
        which: &OverviewTarget,
        s: &TreeSession,
        seen: Seen<'_>,
        p: &TreePane,
        n: usize,
        tab: Option<WireTab>,
        session_header: &[String],
    ) -> Node {
        let open = seen.open;
        let title = [p.title.as_str(), p.program.as_str()]
            .into_iter()
            .map(|t| clean(t, TITLE_CHARS))
            .find(|t| !t.is_empty())
            .unwrap_or_else(|| format!("Pane {n}"));
        let home = (which == &OverviewTarget::Local)
            .then_some(self.home.as_deref())
            .flatten();
        let folder = p.cwd.as_deref().map(|c| tilde(c, home)).unwrap_or_default();
        let program = clean(&p.program, PROGRAM_CHARS);
        let source = PaneSource::Remote {
            daemon: which.clone(),
            session: s.info.id,
            pane: p.pane,
        };
        let mut x = node(
            format!("{sid}/p{}", p.pane.0),
            NodeKind::Pane {
                source: source.clone(),
                parked: tab.is_none(),
            },
            title.clone(),
        );
        x.detail = join(&[
            folder.clone(),
            program.clone(),
            size_text(p.cols, p.rows).unwrap_or_default(),
        ]);
        if tab.is_none() {
            x.badges.push(Badge::Parked);
        }
        if p.running == Some(true) && !p.exited {
            x.badges.push(Badge::Running);
        }
        if p.exited {
            x.badges.push(Badge::Ended);
        }
        if s.info.dormant {
            x.no_preview = Some(NO_PREVIEW_SAVED);
        } else {
            x.shows = Some(source);
        }
        let mut header = vec![title.clone(), folder, program];
        header.extend(session_header.iter().skip(3).cloned());
        x.header = header;
        let focus = Some(match tab {
            Some(tab) => SessionFocus::Pane { tab, pane: p.pane },
            None => SessionFocus::Parked(p.pane),
        });
        x.go = Some(self.go_for(which, &s.info, seen, focus));
        let name = clean(&s.info.name, TITLE_CHARS);
        x.reference = Some(RowRef::SessionPane {
            daemon: which.clone(),
            session: s.info.id,
            name: name.clone(),
            tab,
            pane: p.pane,
            open_here: open.map(|o| o.0),
        });
        x.bring = Some(BringTarget {
            daemon: which.clone(),
            session: s.info.id,
            session_name: name,
            what: MoveWhat::Pane {
                session: s.info.id,
                pane: p.pane,
                beside: None,
                axis: None,
            },
            label: title,
            single_tab: false,
            dormant: s.info.dormant,
            tmux: s.info.tmux,
            open_here: open.map(|o| o.0),
        });
        x
    }

    fn tree_session(
        &self,
        base: &str,
        which: &OverviewTarget,
        s: &TreeSession,
        seen: Seen<'_>,
    ) -> Node {
        let mut x = self.session_node(base, which, &s.info, seen, Some(programs_of(s)));
        let sid = x.id.0.clone();
        x.expandable = !s.tabs.is_empty() || !s.parked.is_empty();
        let header = x.header.clone();
        let mut n = 0;
        let mut active = None;
        for (i, t) in s.tabs.iter().enumerate() {
            let tab = self.remote_tab(&sid, which, s, seen, t, i, &mut n, &header);
            if t.active || active.is_none() {
                active = Some((tab.shows.clone(), tab.header.clone(), tab.no_preview));
            }
            x.children.push(tab);
        }
        if let Some((shows, h, none)) = active {
            x.shows = shows;
            x.header = h;
            x.no_preview = x.no_preview.or(none);
        }
        if !s.parked.is_empty() {
            let pid = format!("{sid}/parked");
            let mut g = node(pid.clone(), NodeKind::Parked, "Parked".to_owned());
            g.expandable = true;
            g.expanded = self.is_open(&pid, self.tabs_open());
            g.detail = format!(
                "{} pane{}",
                s.parked.len(),
                if s.parked.len() == 1 { "" } else { "s" }
            );
            for p in &s.parked {
                n += 1;
                g.children
                    .push(self.remote_pane(&sid, which, s, seen, p, n, None, &header));
            }
            x.children.push(g);
        }
        x
    }

    #[allow(clippy::too_many_arguments)]
    fn remote_tab(
        &self,
        sid: &str,
        which: &OverviewTarget,
        s: &TreeSession,
        seen: Seen<'_>,
        t: &TreeTab,
        i: usize,
        n: &mut usize,
        header: &[String],
    ) -> Node {
        let tid = format!("{sid}/t{}", t.tab.0);
        let name = t
            .name
            .as_deref()
            .map(|n| clean(n, TITLE_CHARS))
            .filter(|n| !n.is_empty());
        let focus = t
            .panes
            .iter()
            .find(|p| p.focused)
            .or(t.panes.first())
            .map(|p| p.pane);
        // A tab without a name of its own shows its focused pane's title.
        let mut tab = node(tid.clone(), NodeKind::Tab, String::new());
        tab.expandable = !t.panes.is_empty();
        tab.expanded = self.is_open(&tid, self.tabs_open());
        tab.detail = format!(
            "{} pane{}",
            t.panes.len(),
            if t.panes.len() == 1 { "" } else { "s" }
        );
        let mut focus_title = None;
        for p in &t.panes {
            *n += 1;
            let pn = self.remote_pane(sid, which, s, seen, p, *n, Some(t.tab), header);
            if Some(p.pane) == focus {
                tab.go = pn.go.clone();
                tab.shows = pn.shows.clone();
                tab.header = pn.header.clone();
                tab.no_preview = pn.no_preview;
                focus_title = Some(pn.title.clone());
            }
            tab.children.push(pn);
        }
        tab.title = name
            .or(focus_title)
            .unwrap_or_else(|| format!("Tab {}", i + 1));
        let session_name = clean(&s.info.name, TITLE_CHARS);
        tab.reference = Some(RowRef::SessionTab {
            daemon: which.clone(),
            session: s.info.id,
            name: session_name.clone(),
            tab: t.tab,
            pane: focus,
            open_here: seen.open.map(|o| o.0),
        });
        tab.bring = Some(BringTarget {
            daemon: which.clone(),
            session: s.info.id,
            session_name,
            what: MoveWhat::Tab {
                session: s.info.id,
                tab: t.tab,
            },
            label: tab.title.clone(),
            single_tab: true,
            dormant: s.info.dormant,
            tmux: s.info.tmux,
            open_here: seen.open.map(|o| o.0),
        });
        tab
    }

    /// The visible rows from the tree, the filter and the expansions.
    fn layout_rows(&mut self) {
        let mut rows = Vec::new();
        let filter = self.filter.clone();
        for n in &self.roots {
            Self::push_rows(n, 0, &filter, &mut rows);
        }
        self.rows = rows;
    }

    fn matches(n: &Node, filter: &str) -> bool {
        filter.is_empty()
            || crate::action::fuzzy_score(filter, &format!("{} {}", n.title, n.detail)).is_some()
    }

    fn keeps(n: &Node, filter: &str) -> bool {
        Self::matches(n, filter) || n.children.iter().any(|c| Self::keeps(c, filter))
    }

    fn push_rows(n: &Node, depth: u16, filter: &str, out: &mut Vec<Row>) {
        let filtering = !filter.is_empty();
        let matched = Self::matches(n, filter);
        if filtering && !Self::keeps(n, filter) {
            return;
        }
        let shown: Vec<&Node> = if filtering {
            n.children
                .iter()
                .filter(|c| Self::keeps(c, filter))
                .collect()
        } else if n.expanded {
            n.children.iter().collect()
        } else {
            Vec::new()
        };
        out.push(Row {
            id: n.id.clone(),
            depth,
            kind: n.kind.clone(),
            title: n.title.clone(),
            detail: n.detail.clone(),
            badges: n.badges.clone(),
            expandable: n.expandable
                && (!n.children.is_empty() || matches!(n.kind, NodeKind::Daemon { .. })),
            expanded: if filtering {
                !shown.is_empty()
            } else {
                n.expanded
            },
            matched,
        });
        for c in shown {
            Self::push_rows(c, depth.saturating_add(1), filter, out);
        }
    }
}

#[cfg(test)]
#[path = "overview_model_tests.rs"]
mod tests;
