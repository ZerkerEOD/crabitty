//! Layout files in the running instance: a file the command line named is
//! admitted here before any window opens ([`admit`]), and the open windows
//! are written as a file ([`saved`]).
//!
//! # Programs
//!
//! A layout file may name a program for a pane. Nothing else that
//! describes windows may: a window brought back at start comes from a
//! record that has no field for a command
//! ([`crate::window_restore::PaneStart`]), and it starts what a new tab of
//! its profile starts. To keep the two apart in the types, a pane's
//! program is a [`Program`], and the only code that makes one is
//! [`admit`], after the file's bytes matched the hash the command line
//! sent and, for a file that is not one of the user's own layouts, after
//! the trust list said yes for this path and these bytes. A [`Program`]
//! cannot be built anywhere else:
//!
//! ```compile_fail
//! let p = crabitty_core::instance::layouts::Program(vec!["sh".into()]);
//! ```
//!
//! A program is an argument list. It is handed to the path a command line
//! of a new window takes, which starts it without a shell.
//!
//! # What is checked
//!
//! The request, the file and the trust list are input from outside. The
//! path is bounded and resolved here, the file is read once and those
//! bytes are hashed, parsed and applied, every count is counted again
//! after the parser, and every folder and profile is asked about now, at
//! use, before any window opens.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use crabitty_config::layout::{
    self, IfExists, Layout, LayoutError, LayoutKind, LayoutNode, LayoutPane, LayoutSource,
    LayoutSplit, LayoutTab, LayoutWindow, SplitSide, WasRunning, quoted, shown_path,
};
use crabitty_config::layout_trust::{self, TrustKey, TrustStore};
use crabitty_ipc::{
    ApplyLayout, LayoutOutcome, LayoutReport, LayoutSaved, LayoutWindowReport,
    MAX_LAYOUT_LINE_BYTES, MAX_LAYOUT_LINES, MAX_LAYOUT_PATH_BYTES, MAX_LAYOUT_WINDOWS, SaveLayout,
    SavedLayout,
};
use crabitty_session_proto::ids as wire;
use crabitty_session_proto::intent::{Axis, SizePolicy};
use crabitty_session_proto::layout::{LayoutDoc, Node, PaneFacts, Progress, TabDoc};

use crate::window_registry::{WindowState, WorkspaceRecord};
use crate::window_restore::{Place, Shape};

#[cfg(test)]
mod tests;

/// The name every window's document carries: a document needs one and
/// nothing reads it.
const DOCUMENT_NAME: &str = "layout";

/// How many names `if_exists = "new"` tries before it gives up.
const MAX_NAME_TRIES: u32 = 1000;

// ---------------------------------------------------------------- folders

/// The folders a layout is judged against.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Folders {
    /// The folder of the user's settings; the user's own layouts are in
    /// its layouts folder.
    pub config: PathBuf,
    /// The state folder, where the trust list is.
    pub state: PathBuf,
    /// The home folder.
    pub home: PathBuf,
}

impl Folders {
    /// The folders of this process, from its environment.
    #[must_use]
    pub fn from_env() -> Option<Self> {
        let dirs = crabitty_config::dirs::AppDirs::from_env()?;
        let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
        let home = std::env::var_os(var)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)?;
        Some(Self {
            config: dirs.config,
            state: dirs.state,
            home,
        })
    }
}

/// The path under which `path` is one of the user's own layouts, when it
/// is one: a `NAME.toml` directly inside the layouts folder, whether the
/// path names it there (as the name of a layout does, through a link too)
/// or `canonical`, the file it leads to, is there.
#[must_use]
pub fn own_layout(path: &Path, canonical: &Path, config: &Path) -> Option<PathBuf> {
    let own = std::fs::canonicalize(layout::user_layouts_dir(config)).ok()?;
    let named = std::path::absolute(path).ok().and_then(|absolute| {
        let folder = std::fs::canonicalize(absolute.parent()?).ok()?;
        Some(folder.join(absolute.file_name()?))
    });
    [Some(canonical.to_path_buf()), named]
        .into_iter()
        .flatten()
        .find(|file| {
            file.parent() == Some(own.as_path())
                && file
                    .file_name()
                    .and_then(OsStr::to_str)
                    .and_then(|name| name.strip_suffix(".toml"))
                    .is_some_and(layout::valid_layout_name)
        })
}

/// What [`admit`] asks about at use.
pub struct Checks<'a> {
    /// The folders.
    pub folders: &'a Folders,
    /// Whether a profile of this name can be used now.
    pub profile_exists: &'a dyn Fn(&str) -> bool,
    /// Whether a pane can start in this folder now.
    pub folder_usable: &'a dyn Fn(&Path) -> bool,
}

// ---------------------------------------------------------------- program

/// The program of a pane of an admitted layout: its argument list, the
/// program first. Only [`admit`] makes one (see the module's text).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Program(Vec<OsString>);

impl Program {
    /// The argument list, the program first; never empty.
    #[must_use]
    pub fn argv(&self) -> &[OsString] {
        &self.0
    }
}

// ------------------------------------------------------------------ plans

/// One pane of an admitted layout.
#[derive(Clone, Debug, PartialEq)]
pub struct PanePlan {
    folder: Option<PathBuf>,
    profile: Option<String>,
    program: Option<Program>,
    focus: bool,
    split: Option<LayoutSplit>,
}

impl PanePlan {
    /// The folder the pane starts in; `None`: the profile's own.
    #[must_use]
    pub fn folder(&self) -> Option<&Path> {
        self.folder.as_deref()
    }

    /// The profile; `None`: the default one.
    #[must_use]
    pub fn profile(&self) -> Option<&str> {
        self.profile.as_deref()
    }

    /// The program the file names for the pane; `None`: the profile's.
    #[must_use]
    pub fn program(&self) -> Option<&Program> {
        self.program.as_ref()
    }
}

/// One tab of an admitted layout.
#[derive(Clone, Debug, PartialEq)]
pub struct TabPlan {
    name: Option<String>,
    focus: bool,
    panes: Vec<PanePlan>,
}

impl TabPlan {
    /// The panes, in file order; at least one.
    #[must_use]
    pub fn panes(&self) -> &[PanePlan] {
        &self.panes
    }
}

/// The session of a window of an admitted layout.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SessionPlan {
    /// The name the file gives.
    wanted: String,
    /// The name that is used.
    name: String,
    if_exists: IfExists,
    /// The session exists and the window only attaches.
    attach: bool,
}

/// How a window of a layout opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Opening<'a> {
    /// A plain window with the layout's tabs and panes.
    Plain,
    /// A window of a new session of this name on the local service.
    Create(&'a str),
    /// A window of the session of this name, which exists; nothing else
    /// of the window is applied.
    Attach(&'a str),
}

/// One window of an admitted layout.
#[derive(Clone, Debug, PartialEq)]
pub struct WindowPlan {
    session: Option<SessionPlan>,
    workspace: Option<String>,
    monitor: Option<String>,
    size: Option<(u16, u16)>,
    state: Option<WindowState>,
    focus: bool,
    tabs: Vec<TabPlan>,
}

/// A plain window's tabs and splits as a layout document, with the pane
/// of the plan each of its pane ids stands for.
#[derive(Debug)]
pub struct WindowDocument<'a> {
    /// The document; its ids are numbers from 1.
    pub doc: LayoutDoc,
    /// The document's pane ids and their panes, in file order.
    pub panes: Vec<(u64, &'a PanePlan)>,
}

impl WindowPlan {
    /// How the window opens.
    #[must_use]
    pub fn opening(&self) -> Opening<'_> {
        match &self.session {
            None => Opening::Plain,
            Some(s) if s.attach => Opening::Attach(&s.name),
            Some(s) => Opening::Create(&s.name),
        }
    }

    /// The size and state the window opens with, in the form a window
    /// brought back at start gets them.
    #[must_use]
    pub fn shape(&self) -> Shape {
        Shape {
            cells: self.size,
            state: self.state.unwrap_or(WindowState::Normal),
        }
    }

    /// The workspace the file names, for the code that places windows.
    #[must_use]
    pub fn workspace(&self) -> Option<&str> {
        self.workspace.as_deref()
    }

    /// The monitor the file names, for the code that places windows.
    #[must_use]
    pub fn monitor(&self) -> Option<&str> {
        self.monitor.as_deref()
    }

    /// Where the desktop is asked to put this window, in the form a
    /// window brought back at start is placed. `monitors` are the
    /// connectors of the monitors that are there now.
    ///
    /// The window of a session that exists stays as it is: nothing is
    /// asked for it. A monitor that is not there is not asked for. Both
    /// names are checked once more with the rule of a layout file, and a
    /// name that does not pass is not handed on.
    #[must_use]
    pub fn place(&self, monitors: &[String]) -> Place {
        if matches!(self.opening(), Opening::Attach(_)) {
            return Place::default();
        }
        let checked = |name: &Option<String>| name.clone().filter(|n| layout::valid_place_name(n));
        Place {
            workspace: checked(&self.workspace).map(|name| WorkspaceRecord {
                number: workspace_number(&name),
                name,
            }),
            monitor: checked(&self.monitor).filter(|m| monitors.contains(m)),
            ..Place::default()
        }
    }

    /// Whether this window is to have the focus.
    #[must_use]
    pub fn focus(&self) -> bool {
        self.focus
    }

    /// The tabs, in file order; at least one.
    #[must_use]
    pub fn tabs(&self) -> &[TabPlan] {
        &self.tabs
    }

    /// The first pane of the first tab.
    #[must_use]
    pub fn first_pane(&self) -> Option<&PanePlan> {
        self.tabs.first()?.panes.first()
    }

    /// The request that opens this window when it is a session's window;
    /// `None` for a plain one. A session that exists is attached and
    /// nothing of the file goes with the request. A new session gets the
    /// first pane's profile, folder and program, the program as the
    /// argument list the file has.
    ///
    /// `folder_usable` asks about the folder again, now: a session whose
    /// folder is gone starts in the usual folder, and the file's program
    /// is not started in a place the file did not name.
    #[must_use]
    pub fn session_request(
        &self,
        folder_usable: &dyn Fn(&Path) -> bool,
    ) -> Option<super::WindowRequest> {
        let window = |name: &str, new: bool| crate::launch::SessionWindow {
            session: Some(name.to_owned()),
            new,
            ..crate::launch::SessionWindow::default()
        };
        match self.opening() {
            Opening::Plain => None,
            Opening::Attach(name) => Some(super::WindowRequest {
                session: Some(window(name, false)),
                ..super::WindowRequest::default()
            }),
            Opening::Create(name) => {
                let pane = self.first_pane();
                let folder = pane.and_then(PanePlan::folder);
                let there = folder.is_none_or(folder_usable);
                let program = pane.and_then(PanePlan::program).filter(|_| there);
                Some(super::WindowRequest {
                    profile: pane.and_then(PanePlan::profile).map(str::to_owned),
                    command: program.map(|p| p.argv().to_vec()).unwrap_or_default(),
                    working_directory: folder.filter(|_| there).map(Path::to_path_buf),
                    session: Some(window(name, true)),
                    ..super::WindowRequest::default()
                })
            }
        }
    }

    /// This window as a new session of the local service with every tab
    /// and split at once ([`crate::session::LayoutSession`], for
    /// `TerminalWindow::open_layout_session`): a plain window when new
    /// windows are kept running (a session named `layout-1`, the next free
    /// name when it is taken), or a window the file names a new session for
    /// (that name, chosen free already). Each pane gets its profile, folder
    /// and program as [`session_request`](Self::session_request) gives the
    /// first pane: `folder_usable` is asked again now, and a program does
    /// not start in a folder that is gone. `None` for a window that only
    /// attaches, and for a plan that does not hold together.
    #[must_use]
    pub fn session_layout(
        &self,
        folder_usable: &dyn Fn(&Path) -> bool,
    ) -> Option<crate::session::LayoutSession> {
        let (name, free_name) = match self.opening() {
            Opening::Plain => (format!("{DOCUMENT_NAME}-1"), true),
            Opening::Create(name) => (name.to_owned(), false),
            Opening::Attach(_) => return None,
        };
        let document = self.document()?;
        let launches = document
            .panes
            .iter()
            .map(|(_, pane)| {
                let folder = pane.folder();
                let there = folder.is_none_or(folder_usable);
                crabitty_session_proto::intent::Launch {
                    profile: pane.profile().map(str::to_owned),
                    cwd: folder
                        .filter(|_| there)
                        .and_then(Path::to_str)
                        .map(str::to_owned),
                    argv: pane.program().filter(|_| there).map(|p| {
                        p.argv()
                            .iter()
                            .map(|a| a.to_string_lossy().into_owned())
                            .collect()
                    }),
                }
            })
            .collect();
        Some(crate::session::LayoutSession {
            layout: document.doc,
            launches,
            name: Some(name),
            free_name,
            preludes: Vec::new(),
            kept_text: false,
            // The window that opens it names its connections.
            remotes: Vec::new(),
        })
    }

    fn panes(&self) -> impl Iterator<Item = &PanePlan> {
        self.tabs.iter().flat_map(|t| t.panes.iter())
    }

    /// The programs this window starts when it opens as [`opening`]
    /// says.
    ///
    /// [`opening`]: Self::opening
    fn programs(&self) -> usize {
        match self.opening() {
            Opening::Plain => self.panes().filter(|p| p.program.is_some()).count(),
            Opening::Create(_) => self
                .first_pane()
                .map_or(0, |p| usize::from(p.program.is_some())),
            Opening::Attach(_) => 0,
        }
    }

    /// The window's tabs and splits as a layout document. `None` when the
    /// plan does not hold together (a split of a pane that is not there),
    /// which [`admit`] never lets through.
    #[must_use]
    pub fn document(&self) -> Option<WindowDocument<'_>> {
        let mut panes = Vec::new();
        let mut tabs = Vec::with_capacity(self.tabs.len());
        let mut next = 1u64;
        let mut active = None;
        for (t, tab) in self.tabs.iter().enumerate() {
            let tab_id = wire::TabId(u64::try_from(t).ok()?.checked_add(1)?);
            let mut ids = Vec::with_capacity(tab.panes.len());
            let mut root: Option<Node> = None;
            for pane in &tab.panes {
                let id = wire::PaneId(next);
                next = next.checked_add(1)?;
                root = Some(match (root, pane.split) {
                    (None, _) => Node::Leaf(id),
                    (Some(_), None) => return None,
                    (Some(mut tree), Some(split)) => {
                        let of = *ids.get(split.of)?;
                        if !split_leaf(&mut tree, of, id, split) {
                            return None;
                        }
                        tree
                    }
                });
                ids.push(id);
                panes.push((id.0, pane));
            }
            let focused = tab
                .panes
                .iter()
                .position(|p| p.focus)
                .and_then(|i| ids.get(i).copied())
                .or_else(|| ids.first().copied())?;
            let mut history: Vec<wire::PaneId> =
                ids.iter().copied().filter(|p| *p != focused).collect();
            history.push(focused);
            if tab.focus && active.is_none() {
                active = Some(tab_id);
            }
            tabs.push(TabDoc {
                id: tab_id,
                name: tab.name.clone(),
                root: root?,
                focused,
                zoomed: None,
                history,
                bell: false,
                activity: false,
                progress: Progress::default(),
            });
        }
        let active_tab = active.or_else(|| tabs.first().map(|t| t.id))?;
        let facts = panes
            .iter()
            .map(|(id, pane): &(u64, &PanePlan)| PaneFacts {
                pane: wire::PaneId(*id),
                instance: wire::Instance(1),
                profile: pane.profile.clone(),
                program: String::new(),
                integrated: false,
                exited: None,
                command_since_ms: None,
                program_running: None,
                monitor_activity: false,
                monitor_silence_s: 0,
            })
            .collect();
        let (cols, rows) = self.size.unwrap_or((80, 24));
        Some(WindowDocument {
            doc: LayoutDoc {
                rev: 0,
                daemon_now_ms: 0,
                session: wire::SessionId(0),
                name: DOCUMENT_NAME.to_owned(),
                cols,
                rows,
                policy: SizePolicy::default(),
                tabs,
                active_tab,
                tray: Vec::new(),
                panes: facts,
            },
            panes,
        })
    }

    /// What is said about this window in the answer.
    fn report(&self, opened: Opened) -> LayoutWindowReport {
        let mut placed = Vec::new();
        let mut not_placed = Vec::new();
        let mut part = |name: &str, given: bool, done: bool| {
            if given {
                let list = if done { &mut placed } else { &mut not_placed };
                list.push(name.to_owned());
            }
        };
        let (open, desktop) = match opened {
            Opened::Yes(d) => (true, d),
            Opened::No => (false, Placed::default()),
        };
        let attach = matches!(self.opening(), Opening::Attach(_));
        let ours = open && !attach;
        let state = self.state.unwrap_or(WindowState::Normal);
        part(
            "workspace",
            self.workspace.is_some(),
            ours && desktop.workspace,
        );
        part("monitor", self.monitor.is_some(), ours && desktop.monitor);
        part("state", self.state.is_some(), ours);
        part(
            "size",
            self.size.is_some(),
            ours && state == WindowState::Normal,
        );
        let note = if !open {
            Some(NOT_OPENED.to_owned())
        } else {
            match (&self.session, self.opening()) {
                (_, Opening::Attach(name)) => Some(format!(
                    "The session {name} exists already, so its window was opened and nothing \
                     else of this window was applied."
                )),
                (Some(s), Opening::Create(name)) => {
                    let mut note = String::new();
                    if s.wanted != s.name {
                        note = format!(
                            "The session {} exists already, so this window's session is named \
                             {name}.",
                            s.wanted
                        );
                    }
                    // The window is made with every tab and split at once
                    // (`session_layout`); only a plan that gives no such
                    // document opens with its first pane alone.
                    if self.panes().count() > 1 && self.document().is_none() {
                        if !note.is_empty() {
                            note.push(' ');
                        }
                        note.push_str(FIRST_PANE_ONLY);
                    }
                    (!note.is_empty()).then_some(note)
                }
                _ => None,
            }
        };
        LayoutWindowReport {
            name: self.session.as_ref().map(|s| s.name.clone()),
            session: self.session.is_some(),
            placed,
            not_placed,
            note,
        }
    }
}

/// The number of the workspace a layout names `name`: a whole number
/// from 1, written the one way the reader of a layout file writes a
/// number. Any other name is a workspace's name.
fn workspace_number(name: &str) -> Option<i32> {
    let number: i32 = name.parse().ok()?;
    (number >= 1 && number.to_string() == name).then_some(number)
}

/// The note of a window that did not open.
const NOT_OPENED: &str = "This window could not be opened.";

/// The note of a new session's window whose layout has more than one
/// pane and could not be made a session's layout.
const FIRST_PANE_ONLY: &str = "Only the first pane of this window was opened: the other tabs and \
                               panes of a session's window are not opened from a layout yet.";

/// Splits the leaf `of` of `tree` for the new pane `new`. `false` when
/// `of` is not a leaf of the tree.
fn split_leaf(tree: &mut Node, of: wire::PaneId, new: wire::PaneId, split: LayoutSplit) -> bool {
    // Walked with a stack: the tree's depth is the file's, at most the
    // panes of a tab, but nothing here recurses on it.
    let mut stack = vec![tree];
    while let Some(node) = stack.pop() {
        match node {
            Node::Leaf(p) if *p == of => {
                let share = ratio_of(split.ratio);
                let (axis, new_first) = match split.side {
                    SplitSide::Right => (Axis::Horizontal, false),
                    SplitSide::Down => (Axis::Vertical, false),
                    SplitSide::Left => (Axis::Horizontal, true),
                    SplitSide::Up => (Axis::Vertical, true),
                };
                let (first, second, first_share) = if new_first {
                    (new, of, share)
                } else {
                    (of, new, 1.0 - share)
                };
                *node = Node::Split {
                    axis,
                    ratio_bits: first_share.to_bits(),
                    first: Box::new(Node::Leaf(first)),
                    second: Box::new(Node::Leaf(second)),
                };
                return true;
            }
            Node::Leaf(_) => {}
            Node::Split { first, second, .. } => {
                stack.push(first);
                stack.push(second);
            }
        }
    }
    false
}

/// The new pane's share as the tree keeps it, inside the file's bounds
/// whatever the number was.
fn ratio_of(ratio: f64) -> f32 {
    let r = if ratio.is_finite() {
        ratio.clamp(layout::MIN_RATIO, layout::MAX_RATIO)
    } else {
        layout::DEFAULT_RATIO
    };
    #[allow(
        clippy::cast_possible_truncation,
        reason = "a share between 0.1 and 0.9"
    )]
    let narrow = r as f32;
    narrow
}

// -------------------------------------------------------------- admission

/// A layout file that may be applied: it is the file the command line
/// read, it is trusted or the user's own, it has no error, and its
/// folders and profiles exist. Its sessions are not looked at yet
/// ([`planned`](Self::planned)).
#[derive(Clone, Debug, PartialEq)]
pub struct Admitted {
    shown: String,
    /// The file's canonical path.
    file: PathBuf,
    windows: Vec<WindowPlan>,
}

/// An admitted layout whose sessions were compared with the sessions
/// that exist: what opens, window by window.
#[derive(Clone, Debug, PartialEq)]
pub struct Planned {
    shown: String,
    windows: Vec<WindowPlan>,
}

/// What the desktop did for a window that opened. A part is `true` only
/// when the desktop said so: a window that was asked to go somewhere and
/// got no answer has neither.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Placed {
    /// The window is on the workspace the file names.
    pub workspace: bool,
    /// The window is on the monitor the file names.
    pub monitor: bool,
}

/// Whether a window of a layout opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Opened {
    /// It opened.
    Yes(Placed),
    /// It could not be opened.
    No,
}

fn report(outcome: LayoutOutcome, message: String) -> LayoutReport {
    LayoutReport::refused(outcome, message).bounded()
}

/// One line of a message, with any character that is never shown raw
/// written as `\u{…}` and no longer than a line of an answer may be.
fn plain_line(text: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        let mut piece = String::new();
        if c.is_control() || layout::is_never_raw(c) {
            let _ = write!(piece, "\\u{{{:x}}}", u32::from(c));
        } else {
            piece.push(c);
        }
        if out.len() + piece.len() > MAX_LAYOUT_LINE_BYTES {
            break;
        }
        out.push_str(&piece);
    }
    out
}

fn errors(found: &[LayoutError]) -> LayoutReport {
    LayoutReport {
        outcome: LayoutOutcome::Errors,
        message: "The layout file has errors, so nothing was opened.".to_owned(),
        details: found
            .iter()
            .take(MAX_LAYOUT_LINES.min(layout::MAX_ERRORS))
            .map(|e| plain_line(&e.to_string()))
            .collect(),
        ..LayoutReport::default()
    }
    .bounded()
}

/// Whether every count of `tree` is inside the limits of a layout file.
/// The parser checked them; they are counted again here, where the tree
/// is used.
fn within_limits(tree: &Layout) -> bool {
    let name = |n: &Option<String>| n.as_ref().is_none_or(|n| n.len() <= layout::MAX_NAME_BYTES);
    let mut panes = 0usize;
    let mut programs = 0usize;
    if tree.windows.is_empty() || tree.windows.len() > layout::MAX_WINDOWS {
        return false;
    }
    for window in &tree.windows {
        if window.tabs.is_empty() || window.tabs.len() > layout::MAX_TABS {
            return false;
        }
        if window
            .session
            .as_ref()
            .is_some_and(|s| !layout::valid_layout_name(s))
        {
            return false;
        }
        let place = |p: &Option<String>| p.as_ref().is_none_or(|p| layout::valid_place_name(p));
        if !place(&window.workspace) || !place(&window.monitor) {
            return false;
        }
        for tab in &window.tabs {
            if tab.panes.is_empty() || tab.panes.len() > layout::MAX_PANES_PER_TAB {
                return false;
            }
            if !name(&tab.name) {
                return false;
            }
            for (index, pane) in tab.panes.iter().enumerate() {
                panes += 1;
                let split_ok = match pane.split {
                    None => index == 0,
                    Some(s) => index > 0 && s.of < index && s.ratio.is_finite(),
                };
                let folder_ok = pane.cwd.as_ref().is_none_or(|f| {
                    f.is_absolute() && f.as_os_str().len() <= layout::MAX_FOLDER_BYTES
                });
                if !split_ok || !folder_ok || !name(&pane.profile) {
                    return false;
                }
                if let Some(run) = &pane.run {
                    programs += 1;
                    let args_ok = !run.is_empty()
                        && run.len() <= layout::MAX_ARGS
                        && !run[0].is_empty()
                        && run
                            .iter()
                            .all(|a| a.len() <= layout::MAX_ARG_BYTES && !a.contains('\0'));
                    if !args_ok {
                        return false;
                    }
                }
            }
        }
    }
    panes <= layout::MAX_PANES && programs <= layout::MAX_PROGRAMS
}

/// The folders and profiles of `parsed` that cannot be used now, each
/// with the place in the file that names it.
fn unusable(parsed: &layout::ParsedLayout, named: &Path, checks: &Checks<'_>) -> Vec<LayoutError> {
    let mut found = Vec::new();
    for (w, window) in parsed.layout.windows.iter().enumerate() {
        let window_pos = parsed.positions.windows.get(w);
        for (t, tab) in window.tabs.iter().enumerate() {
            for (p, pane) in tab.panes.iter().enumerate() {
                let pos = window_pos
                    .and_then(|wp| wp.tabs.get(t))
                    .and_then(|tp| tp.panes.get(p));
                let at = pos
                    .map(|pp| pp.at)
                    .or_else(|| window_pos.map(|wp| wp.at))
                    .unwrap_or_default();
                let node = LayoutNode::pane(w, t, p);
                if let Some(folder) = &pane.cwd
                    && !(checks.folder_usable)(folder)
                {
                    found.push(LayoutError::new(
                        named,
                        pos.and_then(|pp| pp.cwd).unwrap_or(at),
                        node,
                        format!(
                            "the folder {} does not exist or cannot be used",
                            shown_path(folder)
                        ),
                    ));
                }
                if let Some(profile) = &pane.profile
                    && !(checks.profile_exists)(profile)
                {
                    found.push(LayoutError::new(
                        named,
                        pos.and_then(|pp| pp.profile).unwrap_or(at),
                        node,
                        format!("there is no profile named {}", quoted(profile)),
                    ));
                }
                if found.len() >= layout::MAX_ERRORS {
                    return found;
                }
            }
        }
    }
    found
}

fn pane_plan(pane: &LayoutPane) -> PanePlan {
    PanePlan {
        folder: pane.cwd.clone(),
        profile: pane.profile.clone(),
        // The one place a program of a file becomes a program to start.
        program: pane
            .run
            .as_ref()
            .map(|run| Program(run.iter().map(OsString::from).collect())),
        focus: pane.focus,
        split: pane.split,
    }
}

fn tab_plan(tab: &LayoutTab) -> TabPlan {
    TabPlan {
        name: tab.name.clone(),
        focus: tab.focus,
        panes: tab.panes.iter().map(pane_plan).collect(),
    }
}

fn window_plan(window: &LayoutWindow) -> WindowPlan {
    WindowPlan {
        session: window.session.as_ref().map(|name| SessionPlan {
            wanted: name.clone(),
            name: name.clone(),
            if_exists: window.if_exists,
            attach: false,
        }),
        workspace: window.workspace.clone(),
        monitor: window.monitor.clone(),
        size: window.size,
        state: window.state.map(|s| match s {
            layout::WindowState::Normal => WindowState::Normal,
            layout::WindowState::Maximized => WindowState::Maximized,
            layout::WindowState::Fullscreen => WindowState::Fullscreen,
        }),
        focus: window.focus,
        tabs: window.tabs.iter().map(tab_plan).collect(),
    }
}

/// Admits the layout file of `request`, or says why nothing is opened.
///
/// The file is found and read here, once. It is refused when its bytes
/// are not the bytes the command line hashed, when the command line calls
/// it one of the user's own layouts and it is not, and when it is not one
/// of them and the trust list has no record for this path and these
/// bytes. Then it is parsed, its folders and profiles are asked about,
/// and its counts are counted again. Nothing is opened or started here.
///
/// # Errors
///
/// The answer for the command line: refused, failed, or the errors of
/// the file.
pub fn admit(request: &ApplyLayout, checks: &Checks<'_>) -> Result<Admitted, LayoutReport> {
    let path = request.path.as_path();
    let shown = shown_path(path);
    let refused = |m: String| report(LayoutOutcome::Refused, m);
    let failed = |m: String| report(LayoutOutcome::Failed, m);
    if !path.is_absolute() || path.as_os_str().len() > MAX_LAYOUT_PATH_BYTES {
        return Err(refused(
            "The layout file's path is not an absolute path of a usable length, so nothing was \
             opened."
                .to_owned(),
        ));
    }
    let canonical = std::fs::canonicalize(path).map_err(|e| {
        failed(format!(
            "The layout file {shown} could not be found, so nothing was opened: {}.",
            e.kind()
        ))
    })?;
    let own_dir = layout::user_layouts_dir(&checks.folders.config);
    let (kind, file, folder) = match own_layout(path, &canonical, &checks.folders.config) {
        Some(own) => (LayoutKind::User, own, own_dir),
        None => {
            let folder = canonical
                .parent()
                .map_or_else(|| canonical.clone(), Path::to_path_buf);
            (LayoutKind::Project, canonical.clone(), folder)
        }
    };
    if request.user && kind == LayoutKind::Project {
        return Err(refused(format!(
            "{shown} is not one of your own layouts here, so nothing was opened."
        )));
    }
    let bytes = layout::read_layout_file(&file).map_err(|mut e| {
        e.file = path.to_path_buf();
        let mut r = failed(format!(
            "The layout file {shown} could not be read, so nothing was opened."
        ));
        r.details = vec![plain_line(&e.to_string())];
        r.bounded()
    })?;
    if layout_trust::sha256(&bytes) != request.file_hash {
        return Err(refused(format!(
            "{shown} changed after it was read, so nothing was opened. Apply it again."
        )));
    }
    if kind == LayoutKind::Project {
        let key = TrustKey::new(&canonical, &bytes);
        match TrustStore::new(&checks.folders.state).is_trusted(&key) {
            Ok(true) => {}
            Ok(false) => {
                return Err(refused(format!(
                    "{shown} is not trusted, so nothing was opened. Run this in a terminal: {} \
                     layout trust {shown}",
                    crabitty_brand::BINARY_NAME
                )));
            }
            Err(e) => {
                return Err(failed(format!(
                    "The list of trusted layout files could not be read, so nothing was opened: \
                     {}.",
                    plain_line(&e.to_string())
                )));
            }
        }
    }
    let source = LayoutSource {
        kind,
        file: path,
        folder: &folder,
        home: &checks.folders.home,
    };
    let parsed = layout::parse_layout(&bytes, &source).map_err(|e| errors(&e))?;
    let bad = unusable(&parsed, path, checks);
    if !bad.is_empty() {
        return Err(errors(&bad));
    }
    if !within_limits(&parsed.layout) {
        return Err(refused(format!(
            "{shown} is over a limit of layout files, so nothing was opened."
        )));
    }
    let windows: Vec<WindowPlan> = parsed.layout.windows.iter().map(window_plan).collect();
    if windows.iter().any(|w| w.document().is_none()) {
        return Err(refused(format!(
            "{shown} is over a limit of layout files, so nothing was opened."
        )));
    }
    Ok(Admitted {
        shown,
        file: canonical,
        windows,
    })
}

impl super::Instance {
    /// [`admit`] with what this process knows now: the settings in force,
    /// the profiles they offer with the detected ones, and the rule for a
    /// folder a new window may start in.
    ///
    /// Detection runs after the first frame. A file that is admitted
    /// before that and names a detected profile makes the process read
    /// the list the last run left, as a first window with such a profile
    /// does; the windows of the file are then built with the same list.
    ///
    /// # Errors
    ///
    /// As [`admit`], and when the settings or their folders are not
    /// known.
    pub fn admit_layout(&self, request: &ApplyLayout) -> Result<Admitted, LayoutReport> {
        let Some(folders) = Folders::from_env() else {
            return Err(no_folders());
        };
        self.admit_layout_in(request, &folders)
    }

    /// [`admit_layout`](Self::admit_layout) with the folders given.
    fn admit_layout_in(
        &self,
        request: &ApplyLayout,
        folders: &Folders,
    ) -> Result<Admitted, LayoutReport> {
        let service = self.process.config();
        let Some(config) = service.current() else {
            return Err(no_settings());
        };
        let asked = std::cell::Cell::new(false);
        let profile_exists = |name: &str| {
            if crate::profile::needs_detected(&config, name)
                && !asked.replace(true)
                && self.process.with(|u| u.detected.is_none())
            {
                let list = service
                    .cache_path()
                    .or_else(crate::cache::default_path)
                    .map(|c| c.with_file_name(crate::profile::CACHE_FILE_NAME))
                    .and_then(|c| {
                        crate::profile::load_cache(&c, crate::profile::inputs_fingerprint())
                    });
                if let Some(list) = list {
                    self.process.with(|u| {
                        if u.detected.is_none() {
                            u.detected = Some(std::sync::Arc::new(list));
                            u.detected_generation += 1;
                        }
                    });
                }
            }
            crate::profile::exists(&config, name, &self.process.detected())
        };
        admit(
            request,
            &Checks {
                folders,
                profile_exists: &profile_exists,
                folder_usable: &super::working_directory_is_acceptable,
            },
        )
    }
}

/// Whether a session's window of a layout may start in `folder` now, for
/// [`WindowPlan::session_request`].
#[must_use]
pub fn folder_usable(folder: &Path) -> bool {
    super::working_directory_is_acceptable(folder)
}

impl Admitted {
    /// The file's canonical path: what a project's layout file is known
    /// by when it is offered.
    #[must_use]
    pub fn file(&self) -> &Path {
        &self.file
    }

    /// Whether a window of the layout names a session, so the sessions
    /// that exist must be known before anything opens.
    #[must_use]
    pub fn names_sessions(&self) -> bool {
        self.windows.iter().any(|w| w.session.is_some())
    }

    /// Decides what each window of a session does, given the sessions
    /// that exist: attach, or a new session under the name or the next
    /// free one. A name taken by an earlier window of this layout counts
    /// as one that exists.
    ///
    /// # Errors
    ///
    /// The answer for the command line when a window says to stop if its
    /// session exists and it does, or when no free name is left.
    pub fn planned(mut self, exists: &dyn Fn(&str) -> bool) -> Result<Planned, LayoutReport> {
        let mut taken: HashSet<String> = HashSet::new();
        for window in &mut self.windows {
            let Some(session) = &mut window.session else {
                continue;
            };
            let there = |name: &str, taken: &HashSet<String>| taken.contains(name) || exists(name);
            if !there(&session.wanted, &taken) {
                taken.insert(session.name.clone());
                continue;
            }
            match session.if_exists {
                IfExists::Attach => session.attach = true,
                IfExists::Fail => {
                    return Err(report(
                        LayoutOutcome::Refused,
                        format!(
                            "The session {} exists already and the layout says to stop then, so \
                             nothing was opened.",
                            session.wanted
                        ),
                    ));
                }
                IfExists::New => {
                    let free = (2..=MAX_NAME_TRIES)
                        .map(|n| format!("{}-{n}", session.wanted))
                        .take_while(|name| layout::valid_layout_name(name))
                        .find(|name| !there(name, &taken));
                    let Some(free) = free else {
                        return Err(report(
                            LayoutOutcome::Refused,
                            format!(
                                "The session {} exists already and no further name for it is \
                                 free, so nothing was opened.",
                                session.wanted
                            ),
                        ));
                    };
                    taken.insert(free.clone());
                    session.name = free;
                }
            }
        }
        Ok(Planned {
            shown: self.shown,
            windows: self.windows,
        })
    }
}

impl Planned {
    /// The windows, in file order.
    #[must_use]
    pub fn windows(&self) -> &[WindowPlan] {
        &self.windows
    }

    /// The answer for the command line. `opened` has one entry per window
    /// that was tried, in file order; a window without one did not open.
    #[must_use]
    pub fn report(&self, opened: &[Opened]) -> LayoutReport {
        let of = |i: usize| opened.get(i).copied().unwrap_or(Opened::No);
        let total = self.windows.len();
        let open = (0..total).filter(|i| of(*i) != Opened::No).count();
        let programs: usize = self
            .windows
            .iter()
            .enumerate()
            .filter(|(i, _)| of(*i) != Opened::No)
            .map(|(_, w)| w.programs())
            .sum();
        let windows = |n: usize| {
            if n == 1 {
                "1 window".to_owned()
            } else {
                format!("{n} windows")
            }
        };
        let (outcome, message) = if open == total {
            (
                LayoutOutcome::Done,
                format!("Opened {} from {}.", windows(total), self.shown),
            )
        } else {
            (
                LayoutOutcome::Failed,
                format!(
                    "Opened {open} of the {} of {}; the others could not be opened.",
                    windows(total),
                    self.shown
                ),
            )
        };
        LayoutReport {
            outcome,
            message,
            details: Vec::new(),
            windows: self
                .windows
                .iter()
                .enumerate()
                .map(|(i, w)| w.report(of(i)))
                .collect(),
            programs: u32::try_from(programs).unwrap_or(u32::MAX),
        }
        .bounded()
    }
}

/// The answer when the sessions that exist could not be listed and the
/// layout names one.
#[must_use]
pub fn sessions_unknown(reason: &str) -> LayoutReport {
    report(
        LayoutOutcome::Failed,
        format!(
            "The sessions that exist could not be listed, so nothing was opened: {}.",
            plain_line(reason).trim_end_matches('.')
        ),
    )
}

/// The answer when this instance has no folders to judge a layout by.
#[must_use]
pub fn no_folders() -> LayoutReport {
    report(
        LayoutOutcome::Failed,
        "The folders of the settings could not be found, so nothing was opened.".to_owned(),
    )
}

/// The answer when the settings in force are not known to this instance.
#[must_use]
pub fn no_settings() -> LayoutReport {
    report(
        LayoutOutcome::Failed,
        "The settings in force are not known yet, so nothing was opened.".to_owned(),
    )
}

/// The answer when too many layouts wait to be applied.
#[must_use]
pub fn busy() -> LayoutReport {
    report(
        LayoutOutcome::Failed,
        "Other layouts are still being applied, so nothing was opened. Apply it again in a moment."
            .to_owned(),
    )
}

// ------------------------------------------------------------------- save

/// One pane of an open window, as it is now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OpenPane {
    /// The pane's id in the window's document.
    pub pane: u64,
    /// The profile it was started with.
    pub profile: Option<String>,
    /// The folder its program is in.
    pub folder: Option<PathBuf>,
    /// The argument list it was started with, when it was started with
    /// one in place of its profile's program. Known exactly.
    pub started_with: Option<Vec<OsString>>,
    /// The argument list of the program in the foreground of a pane that
    /// runs its profile's program. The program controls this text.
    pub running: Option<Vec<String>>,
}

/// What an open window shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenKind {
    /// A plain window, or a window of a session of the local service
    /// whose name this is.
    Panes {
        /// The session's name; `None` for a plain window.
        session: Option<String>,
        /// Tabs and splits.
        doc: LayoutDoc,
        /// One entry per pane of `doc`.
        panes: Vec<OpenPane>,
    },
    /// A window a layout file cannot describe (a session on another
    /// machine, a tmux session).
    Other,
}

/// One open window, as it is now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenWindow {
    /// The window's name; a session's window has its session's.
    pub name: String,
    /// What it shows.
    pub kind: OpenKind,
    /// Columns and rows.
    pub cells: (u16, u16),
    /// Normal, maximised or full screen.
    pub state: WindowState,
    /// It has the focus.
    pub focused: bool,
    /// The workspace it is on, when the desktop tells.
    pub workspace: Option<String>,
    /// The monitor it is on, when the desktop tells.
    pub monitor: Option<String>,
}

/// A name of a tab or a profile as a layout file takes it, or `None`.
fn label(text: Option<&str>) -> Option<String> {
    let text = text?;
    let ok = (1..=layout::MAX_NAME_BYTES).contains(&text.len())
        && !text
            .chars()
            .any(|c| c.is_control() || layout::is_never_raw(c));
    ok.then(|| text.to_owned())
}

/// The panes of a tab's tree in the order a file writes them: the pane a
/// tree starts from first, each later pane with the earlier one it was
/// split off and the share it took.
fn tree_panes(root: &Node) -> Option<Vec<(wire::PaneId, Option<LayoutSplit>)>> {
    // (node, index of the pane that stands for the node's place)
    let mut out: Vec<(Option<wire::PaneId>, Option<LayoutSplit>)> = vec![(None, None)];
    let mut stack = vec![(root, 0usize)];
    while let Some((node, anchor)) = stack.pop() {
        match node {
            Node::Leaf(pane) => out.get_mut(anchor)?.0 = Some(*pane),
            Node::Split {
                axis,
                ratio_bits,
                first,
                second,
            } => {
                if out.len() >= layout::MAX_PANES_PER_TAB {
                    return None;
                }
                let first_share = f64::from(Node::ratio(*ratio_bits));
                let share = if first_share.is_finite() {
                    ((1.0 - first_share) * 1000.0).round() / 1000.0
                } else {
                    layout::DEFAULT_RATIO
                };
                out.push((
                    None,
                    Some(LayoutSplit {
                        side: match axis {
                            Axis::Horizontal => SplitSide::Right,
                            Axis::Vertical => SplitSide::Down,
                        },
                        of: anchor,
                        ratio: share.clamp(layout::MIN_RATIO, layout::MAX_RATIO),
                    }),
                ));
                let new = out.len() - 1;
                // The first child is taken from the stack first, so the
                // panes inside it are split off after this split.
                stack.push((second, new));
                stack.push((first, anchor));
            }
        }
    }
    out.into_iter()
        .map(|(pane, split)| Some((pane?, split)))
        .collect()
}

/// Why the open windows could not be written.
const TOO_MUCH: &str = "The open windows have more tabs or panes than a layout file can hold.";

/// One window as a window of a layout file, with the commands that go
/// into comments.
fn saved_window(
    window: &OpenWindow,
    index: usize,
    with_commands: bool,
    comments: &mut Vec<WasRunning>,
) -> Option<LayoutWindow> {
    let OpenKind::Panes {
        session,
        doc,
        panes,
    } = &window.kind
    else {
        return None;
    };
    if doc.tabs.is_empty() || doc.tabs.len() > layout::MAX_TABS {
        return None;
    }
    let several_tabs = doc.tabs.len() > 1;
    let mut tabs = Vec::with_capacity(doc.tabs.len());
    for (t, tab) in doc.tabs.iter().enumerate() {
        let order = tree_panes(&tab.root)?;
        let several = order.len() > 1;
        let mut out = Vec::with_capacity(order.len());
        for (p, (id, split)) in order.into_iter().enumerate() {
            let open = panes.iter().find(|o| o.pane == id.0);
            let folder = open
                .and_then(|o| o.folder.as_ref())
                .filter(|f| {
                    f.is_absolute()
                        && f.to_str().is_some_and(|s| {
                            s.len() <= layout::MAX_FOLDER_BYTES
                                && !s.chars().any(|c| c.is_control() || layout::is_never_raw(c))
                        })
                })
                .cloned();
            let run = open
                .filter(|_| with_commands)
                .and_then(|o| o.started_with.as_ref())
                .and_then(|argv| {
                    let text: Option<Vec<String>> =
                        argv.iter().map(|a| a.to_str().map(str::to_owned)).collect();
                    text.filter(|args| {
                        !args.is_empty()
                            && args.len() <= layout::MAX_ARGS
                            && !args[0].is_empty()
                            && args
                                .iter()
                                .all(|a| a.len() <= layout::MAX_ARG_BYTES && !a.contains('\0'))
                    })
                });
            if with_commands
                && let Some(o) = open
                && o.started_with.is_none()
                && let Some(command) = o.running.as_ref().filter(|c| !c.is_empty())
                // A connection with command marks: its marks word is never
                // written (its profile or its plain program says what it
                // is).
                && !crate::env::holds_marks(command)
            {
                comments.push(WasRunning {
                    window: index,
                    tab: t,
                    pane: p,
                    command: command.clone(),
                });
            }
            out.push(LayoutPane {
                name: None,
                cwd: folder,
                profile: label(open.and_then(|o| o.profile.as_deref())),
                run,
                focus: several && tab.focused == id,
                split,
            });
        }
        tabs.push(LayoutTab {
            name: label(tab.name.as_deref()),
            focus: several_tabs && doc.active_tab == tab.id,
            panes: out,
        });
    }
    let (cols, rows) = window.cells;
    let place = |p: &Option<String>| p.clone().filter(|p| layout::valid_place_name(p));
    Some(LayoutWindow {
        session: session.clone(),
        if_exists: IfExists::default(),
        workspace: place(&window.workspace),
        monitor: place(&window.monitor),
        size: Some((cols.clamp(2, 4096), rows.clamp(1, 4096))),
        state: match window.state {
            WindowState::Normal => None,
            WindowState::Maximized => Some(layout::WindowState::Maximized),
            WindowState::Fullscreen => Some(layout::WindowState::Fullscreen),
        },
        focus: window.focused,
        tabs,
    })
}

/// Writes the open windows as the text of a layout file.
///
/// A program is written for a pane only when `request` asks for the
/// commands and the pane was started with an argument list
/// ([`OpenPane::started_with`]). What a pane of a shell runs in its
/// foreground is written only when `request` asks for the commands too,
/// and then as a comment: that text is the running program's.
///
/// # Errors
///
/// One sentence when the windows cannot be written as a layout file.
pub fn saved(windows: &[OpenWindow], request: &SaveLayout) -> Result<LayoutSaved, String> {
    let chosen: Vec<&OpenWindow> = windows
        .iter()
        .filter(|w| request.window.as_ref().is_none_or(|name| *name == w.name))
        .collect();
    if chosen.is_empty() {
        return Ok(LayoutSaved::NoWindow);
    }
    let mut comments = Vec::new();
    let mut out = Vec::new();
    let mut left_out = 0u32;
    for window in chosen {
        if out.len() >= layout::MAX_WINDOWS || matches!(window.kind, OpenKind::Other) {
            left_out = left_out.saturating_add(1);
            continue;
        }
        let index = out.len();
        let Some(saved) = saved_window(window, index, request.with_commands, &mut comments) else {
            return Err(TOO_MUCH.to_owned());
        };
        out.push(saved);
    }
    if out.is_empty() {
        return Err(
            "None of these windows can be written as a layout: a window of a session on \
             another machine or of a tmux session is left out."
                .to_owned(),
        );
    }
    let focused = out.iter().filter(|w| w.focus).count();
    if out.len() == 1 || focused != 1 {
        for w in &mut out {
            w.focus = false;
        }
    }
    let mut tree = Layout { windows: out };
    if tree.summary().panes > layout::MAX_PANES {
        return Err(TOO_MUCH.to_owned());
    }
    tree.name_split_targets();
    let text = layout::write_layout(&tree, &comments).map_err(|e| {
        format!(
            "The open windows could not be written as a layout: {}.",
            plain_line(&e.to_string())
        )
    })?;
    Ok(LayoutSaved::Text(SavedLayout {
        text,
        windows: u32::try_from(tree.windows.len()).unwrap_or(u32::MAX),
        left_out,
    }))
}

// ---- the answer, as text ----

/// Exit status "refused" of the layout commands: the file is not trusted,
/// a limit, or a session that exists when the layout says to stop then.
pub const EXIT_REFUSED: u8 = 7;

/// The exit status that goes with an answer.
#[must_use]
pub fn exit_status(outcome: LayoutOutcome) -> u8 {
    use crate::launch::exit_code;
    match outcome {
        LayoutOutcome::Done => exit_code::SUCCESS,
        LayoutOutcome::Failed => exit_code::FAILURE,
        LayoutOutcome::Errors => exit_code::USAGE,
        LayoutOutcome::Refused => EXIT_REFUSED,
    }
}

/// `text` as a JSON string. A quote, a backslash, every control and every
/// character that is never shown raw (text direction, invisible, line
/// separators) is written as an escape, so the output is one line of
/// harmless characters and still reads back as exactly `text`.
#[must_use]
pub fn json_string(text: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() || layout::is_never_raw(c) => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// What an answer says about its windows, one line for each window there
/// is something to say about: what of its placement was applied and what
/// was not, and its note. The answer came from another process; nothing
/// of it is shown raw.
#[must_use]
pub fn report_lines(report: &LayoutReport) -> Vec<String> {
    let mut lines = Vec::new();
    for (i, window) in report.windows.iter().take(MAX_LAYOUT_WINDOWS).enumerate() {
        let mut said = Vec::new();
        for (lead, parts) in [
            ("Applied from the layout", &window.placed),
            ("Not applied", &window.not_placed),
        ] {
            if !parts.is_empty() {
                said.push(format!("{lead}: {}.", parts.join(", ")));
            }
        }
        if let Some(note) = &window.note {
            said.push(note.clone());
        }
        if said.is_empty() {
            continue;
        }
        let which = match &window.name {
            Some(name) => format!("Window {}, session {name}", i + 1),
            None => format!("Window {}", i + 1),
        };
        lines.push(plain_line(&format!("{which}: {}", said.join(" "))));
    }
    lines
}

/// The members `"windows"` and `"programs"` of the JSON object of an
/// answer, each with its comma in front.
#[must_use]
pub fn report_json(report: &LayoutReport) -> String {
    use std::fmt::Write as _;
    let list = |parts: &[String]| {
        let parts: Vec<String> = parts.iter().map(|p| json_string(p)).collect();
        format!("[{}]", parts.join(","))
    };
    let mut json = String::from(",\"windows\":[");
    for (i, window) in report.windows.iter().take(MAX_LAYOUT_WINDOWS).enumerate() {
        if i > 0 {
            json.push(',');
        }
        let _ = write!(
            json,
            "{{\"name\":{},\"kind\":\"{}\",\"placed\":{},\"not_placed\":{},\"note\":{}}}",
            window
                .name
                .as_deref()
                .map_or_else(|| "null".to_owned(), json_string),
            if window.session { "session" } else { "plain" },
            list(&window.placed),
            list(&window.not_placed),
            window
                .note
                .as_deref()
                .map_or_else(|| "null".to_owned(), json_string),
        );
    }
    let _ = write!(json, "],\"programs\":{}", report.programs);
    json
}

/// The whole answer as the command line prints it: what goes to standard
/// output and what to standard error. With `json`, standard output gets
/// exactly one object, whatever the outcome; without, an answer that is
/// not "done" goes to standard error.
#[must_use]
pub fn report_output(report: &LayoutReport, json: bool) -> (String, String) {
    let done = report.outcome == LayoutOutcome::Done;
    let mut said = String::new();
    for line in report.details.iter().take(MAX_LAYOUT_LINES) {
        said.push_str(&plain_line(line));
        said.push('\n');
    }
    said.push_str(&plain_line(&report.message));
    said.push('\n');
    for line in report_lines(report) {
        said.push_str(&line);
        said.push('\n');
    }
    if !json {
        return if done {
            (said, String::new())
        } else {
            (String::new(), said)
        };
    }
    let error = if done {
        "null".to_owned()
    } else {
        json_string(report.details.first().unwrap_or(&report.message))
    };
    let object = format!(
        "{{\"ok\":{done},\"error\":{error}{}}}\n",
        report_json(report)
    );
    (object, if done { String::new() } else { said })
}
