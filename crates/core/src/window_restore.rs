//! Bringing back the windows of an earlier run
//! (`docs/specs/window-restore.md` section 3): whether a start restores,
//! offers or does nothing, which windows of the records open and in which
//! order, what each pane starts with, and the one message at the end.
//!
//! Nothing here opens a window. The shell asks [`at_start`] once, lets
//! [`look`] read the records, and then walks a [`Run`]: one window at a
//! time, the next when the last one is on screen.
//!
//! Which key applies to a record depends on how its process ended: a
//! record with the mark of a quit follows `restore.after_quit`, any other
//! (a crash, a kill, a logout, a restart, a power cut) follows
//! `restore.after_crash` ([`fate`]).
//!
//! A record is read as untrusted input although the store checks the
//! file's owner and mode: every folder, profile, session name, size and
//! count is checked again here or by the code that uses it. A restore
//! starts nothing but a profile's own program; no command comes from a
//! record, because a record holds none.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crabitty_config::layout::quoted;
use crabitty_config::model::{Restore, RestorePlacement, RestoreWhen};
use crabitty_config::remote::Resurrect;
use crabitty_session_proto::layout::LayoutDoc;
use crabitty_session_proto::msg::SessionInfo;

use crate::launch::LaunchOptions;
use crate::session_layout::{IdentityIds, SessionLayout};
use crate::window_registry::{
    Desktop, Document, MAX_PIXELS, MAX_WINDOWS, PaneRecord, Recorder, SessionStamp, WindowKind,
    WindowRecord, WindowState, WorkspaceRecord, name_ok, place_name_ok,
};

/// Panes one restore starts, over all its windows.
pub const MAX_PANES: usize = 256;
/// The next window opens when the last one is on screen, or after this.
pub const NEXT_WINDOW_WAIT: Duration = Duration::from_secs(2);
/// A record whose restore has started this many times without finishing
/// is not restored without a question.
pub const FAILED_ATTEMPTS: u32 = 2;
/// When a scan found no record to bring back but saw records that looked
/// in use, the folder is read once more after this. A record can look in
/// use for a moment: the lock belongs to the open file, and a child
/// process holds a copy of it from its start until it runs its program.
pub const SECOND_LOOK: Duration = Duration::from_secs(3);
/// The widest window a record can ask for, in cells. The shell also keeps
/// the window inside the monitor.
pub const MAX_COLS: u16 = 1000;
/// The tallest window a record can ask for, in cells.
pub const MAX_ROWS: u16 = 500;
/// Sentences about single sessions and hosts in one message; what is
/// beyond is counted in one last sentence.
const MAX_NAMED: usize = 6;
/// Characters of a folder or a reason shown in a line.
const SHOWN_CHARS: usize = 200;

// ------------------------------------------------------------------ texts

/// The offer's second line.
pub const OFFER_BODY: &str = "Tabs, splits and folders come back. Programs are not started again.";
/// Added to the offer when the records were tried before.
pub const OFFER_FAILED: &str = "The last two attempts to restore these windows failed.";
/// The offer's first button.
pub const OFFER_RESTORE: &str = "Restore";
/// The offer's second button.
pub const OFFER_LATER: &str = "Not now";
/// The offer's third button when both keys of the kinds it asks about
/// are "ask": it turns both off.
pub const OFFER_NEVER: &str = "Don't ask again";
/// The offer's third button when `restore.after_crash` is the one key
/// among the kinds it asks about that is "ask": it turns that key off.
pub const OFFER_NEVER_CRASH: &str = "Never after a crash";
/// The offer's third button when `restore.after_quit` is the one key
/// among the kinds it asks about that is "ask": it turns that key off.
pub const OFFER_NEVER_QUIT: &str = "Never after quitting";
/// The offer's third button when no key of the kinds it asks about is
/// "ask" (a restore that failed twice, a start that named its own
/// window): it deletes the windows and changes no setting.
pub const OFFER_DISCARD: &str = "Discard these windows";
/// The palette entry that restores the windows of an earlier run.
pub const ACTION_TITLE: &str = "Restore Windows from Last Time";
/// Why that entry does nothing when no such window is left.
pub const NOTHING_TO_RESTORE: &str = "there is no window from last time";
/// The line in a pane that had been started with a command.
pub const NOTE_COMMAND: &str = "A command ran here before. It was not started again.";

/// The offer's first line for `windows` windows.
#[must_use]
pub fn offer_title(windows: usize) -> String {
    if windows == 1 {
        "Restore one window from last time?".to_owned()
    } else {
        format!("Restore {windows} windows from last time?")
    }
}

/// The offer's first line for `windows` windows of a run that ended
/// without a quit.
#[must_use]
pub fn crash_offer_title(windows: usize) -> String {
    let product = crabitty_brand::PRODUCT_NAME;
    if windows == 1 {
        format!("{product} did not quit normally last time. Restore its window?")
    } else {
        format!("{product} did not quit normally last time. Restore its {windows} windows?")
    }
}

fn clipped(text: &str) -> String {
    let mut out: String = text.chars().take(SHOWN_CHARS).collect();
    if text.chars().nth(SHOWN_CHARS).is_some() {
        out.push('…');
    }
    out
}

// ------------------------------------------------------------- the start

/// The two keys that decide what happens to the records of earlier runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Policy {
    /// `restore.after_crash`: for a record without the mark of a quit.
    pub after_crash: RestoreWhen,
    /// `restore.after_quit`: for a record with it.
    pub after_quit: RestoreWhen,
}

impl Policy {
    /// Both keys off.
    pub const OFF: Self = Self {
        after_crash: RestoreWhen::Off,
        after_quit: RestoreWhen::Off,
    };

    /// The keys of `[restore]`.
    #[must_use]
    pub fn of(restore: &Restore) -> Self {
        Self {
            after_crash: restore.after_crash,
            after_quit: restore.after_quit,
        }
    }

    /// The key for a record whose process quit (`quit`) or did not.
    #[must_use]
    pub fn when(&self, quit: bool) -> RestoreWhen {
        if quit {
            self.after_quit
        } else {
            self.after_crash
        }
    }

    /// Whether the open windows are recorded: unless both keys are off.
    #[must_use]
    pub fn records(&self) -> bool {
        *self != Self::OFF
    }

    /// Whether a plain start may bring windows back without a question.
    #[must_use]
    pub fn restores(&self) -> bool {
        self.after_crash == RestoreWhen::Restore || self.after_quit == RestoreWhen::Restore
    }
}

impl Default for Policy {
    fn default() -> Self {
        Self::OFF
    }
}

/// What a starting process does about the records of earlier runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtStart {
    /// Nothing: the records are neither read nor changed.
    Nothing,
    /// Nothing comes back, and the records are deleted after the first
    /// frame (both keys off).
    Forget,
    /// The window that was asked for opens; the records are read after
    /// its first frame and offered, except those whose key is off.
    Offer,
    /// The records are read before the first window is built; those
    /// whose key says so come back ([`fate`]), the others are offered
    /// afterwards or deleted.
    Restore {
        /// The first restored window takes the place of the window a
        /// start opens. `false`: the start described a window of its
        /// own, which opens first and stays.
        in_place: bool,
        /// Asked for on the command line: records that failed before
        /// come back too, and the setting is not looked at.
        explicit: bool,
    },
}

/// Whether the start describes a window of its own: a program, a folder,
/// a profile, a tab, a session, or the windows of a layout file.
#[must_use]
pub fn describes_window(launch: &LaunchOptions) -> bool {
    !launch.command.is_empty()
        || launch.working_directory.is_some()
        || launch.profile.is_some()
        || launch.tab
        || launch.session.is_some()
        || launch.layout.is_some()
}

/// What a start does before it knows the records (spec 3.2 as changed in
/// its second round). Asked once, by a process that shows its own first
/// window; a start that a running process answers never gets here.
///
/// A process given its own configuration file, a setting on the command
/// line, a start-up trace or a time to exit does nothing whatever else
/// was asked: it neither records nor restores. `--no-restore` then wins
/// over the keys and `--restore` over both. A start that names a window
/// of its own never restores without a question.
#[must_use]
pub fn at_start(launch: &LaunchOptions, policy: Policy) -> AtStart {
    if !Recorder::may_record(launch) {
        return AtStart::Nothing;
    }
    let described = describes_window(launch);
    match launch.restore {
        Some(false) => AtStart::Nothing,
        Some(true) => AtStart::Restore {
            in_place: !described,
            explicit: true,
        },
        None if !policy.records() => AtStart::Forget,
        None if policy.restores() && !described => AtStart::Restore {
            in_place: true,
            explicit: false,
        },
        None => AtStart::Offer,
    }
}

/// Whether a process started with `launch` under `policy` keeps a record
/// of its own windows: unless both keys are off.
#[must_use]
pub fn records(launch: &LaunchOptions, policy: Policy) -> bool {
    Recorder::may_record(launch) && policy.records()
}

/// Why the records are read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reading {
    /// A plain start that may restore without a question.
    Start,
    /// To ask: nothing comes back without the person's answer.
    Offer,
    /// The person asked for the windows (the offer's button, the palette,
    /// a plugin): every record whose key is not off comes back.
    Asked,
    /// `--restore`: every record comes back, whatever the keys say.
    Everything,
}

/// What happens to one record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fate {
    /// Its windows come back now.
    Restore,
    /// Its windows are offered.
    Ask,
    /// It is deleted: its key is off.
    Forget,
}

/// The fate of a record whose process quit (`quit`, the record's mark)
/// or did not, whose restore started `attempts` times, read for
/// `reading`. The key is chosen by the mark. A record whose restore
/// started twice without finishing ([`FAILED_ATTEMPTS`]) is asked about
/// instead of restored, unless the person asked.
#[must_use]
pub fn fate(quit: bool, attempts: u32, policy: Policy, reading: Reading) -> Fate {
    if reading == Reading::Everything {
        return Fate::Restore;
    }
    match (policy.when(quit), reading) {
        (RestoreWhen::Off, _) => Fate::Forget,
        (_, Reading::Asked) => Fate::Restore,
        (RestoreWhen::Restore, Reading::Start) if attempts < FAILED_ATTEMPTS => Fate::Restore,
        _ => Fate::Ask,
    }
}

/// The records a reading offers instead of restoring: what the question
/// says, and what its third button turns off.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Question {
    /// Windows offered.
    pub windows: usize,
    /// One of the records failed twice.
    pub failed_before: bool,
    /// One of the records is of a run that did not quit.
    pub crash: bool,
    /// One of the records is of a run that quit.
    pub quit: bool,
}

impl Question {
    /// The question for `docs`, the records to ask about.
    #[must_use]
    pub fn of(docs: &[&Document], max_windows: u32) -> Self {
        let p = plan(docs, max_windows);
        Self {
            windows: p.windows.len(),
            failed_before: p.failed_before,
            crash: docs.iter().any(|d| !d.quit),
            quit: docs.iter().any(|d| d.quit),
        }
    }

    /// Whether there is a window to offer.
    #[must_use]
    pub fn any(&self) -> bool {
        self.windows > 0
    }

    /// The first line.
    #[must_use]
    pub fn title(&self) -> String {
        if self.crash && !self.quit {
            crash_offer_title(self.windows)
        } else {
            offer_title(self.windows)
        }
    }

    /// Which keys the third button turns off under `policy`: of the
    /// kinds asked about, those whose key is "ask". A key that restores
    /// is never turned off by it: a record of that kind is asked about
    /// only because its restore failed twice or the start named its own
    /// window, and the person did not choose to stop restoring.
    fn asks(&self, policy: Policy) -> (bool, bool) {
        (
            self.crash && policy.after_crash == RestoreWhen::Ask,
            self.quit && policy.after_quit == RestoreWhen::Ask,
        )
    }

    /// The third button under `policy`, the keys in force.
    #[must_use]
    pub fn never_label(&self, policy: Policy) -> &'static str {
        match self.asks(policy) {
            (true, true) => OFFER_NEVER,
            (true, false) => OFFER_NEVER_CRASH,
            (false, true) => OFFER_NEVER_QUIT,
            (false, false) => OFFER_DISCARD,
        }
    }

    /// The keys the third button sets to `"off"` under `policy`; none for
    /// [`OFFER_DISCARD`]. Whatever it turns off, the records it asked
    /// about are deleted (`discard`).
    #[must_use]
    pub fn never_keys(&self, policy: Policy) -> &'static [&'static str] {
        match self.asks(policy) {
            (true, true) => &["restore.after_crash", "restore.after_quit"],
            (true, false) => &["restore.after_crash"],
            (false, true) => &["restore.after_quit"],
            (false, false) => &[],
        }
    }

    /// `policy` with the keys of the third button off.
    #[must_use]
    pub fn never(&self, mut policy: Policy) -> Policy {
        let (crash, quit) = self.asks(policy);
        if crash {
            policy.after_crash = RestoreWhen::Off;
        }
        if quit {
            policy.after_quit = RestoreWhen::Off;
        }
        policy
    }
}

// --------------------------------------------------------------- the plan

/// Why a window of the records did not come back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Note {
    /// Its session is not on the local daemon's list.
    SessionGone(String),
    /// Its session is saved but not running, and the daemon brings a
    /// saved session back only on request.
    SessionDormant(String),
    /// Its session could not be reached; the text says why.
    SessionRefused {
        /// The session.
        name: String,
        /// The daemon's or the connector's reason.
        reason: String,
    },
    /// It was attached to a session on another host.
    Remote {
        /// The host as the user names it.
        host: String,
    },
    /// It showed a tmux session.
    Tmux,
    /// It was beyond the number of windows or panes one restore opens.
    OverLimit,
    /// It could not be opened: its record was not usable or the display
    /// refused.
    NotOpened,
}

/// Which windows a restore opens.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Plan {
    /// The windows to open, in opening order: oldest first, the window
    /// that had the focus last.
    pub windows: Vec<WindowRecord>,
    /// All windows the records hold.
    pub found: usize,
    /// One entry per window that is not opened.
    pub notes: Vec<Note>,
    /// A restore of one of the records has started twice or more without
    /// finishing.
    pub failed_before: bool,
}

fn pane_count(w: &WindowRecord) -> usize {
    match &w.kind {
        WindowKind::Plain { panes, .. } | WindowKind::DefaultSession { panes, .. } => panes.len(),
        _ => 0,
    }
}

/// Whether a plain window's record holds together: the saved document is
/// a valid layout with nothing parked, and every pane of its tabs has
/// exactly one record. A window is built only from such a record, so one
/// that fails here is counted as not opened before any window exists.
#[must_use]
pub fn holds_together(layout: &LayoutDoc, panes: &[PaneRecord]) -> bool {
    if panes.is_empty()
        || panes.len() > MAX_PANES
        || layout.panes.len() != panes.len()
        || !layout.tray.is_empty()
    {
        return false;
    }
    let Ok(built) = SessionLayout::from_doc(layout, &mut IdentityIds) else {
        return false;
    };
    let shown: HashSet<u64> = built.pane_ids().iter().map(|p| p.0).collect();
    let recorded: HashSet<u64> = panes.iter().map(|p| p.pane).collect();
    recorded.len() == panes.len() && shown == recorded
}

/// Whether a record's window can be opened at all: its names pass the
/// record's own checks once more, and a plain window's record holds
/// together.
fn usable(w: &WindowRecord) -> bool {
    match &w.kind {
        WindowKind::Plain {
            name,
            layout,
            panes,
        } => name_ok(name) && holds_together(layout, panes),
        WindowKind::DefaultSession {
            session,
            name,
            layout,
            panes,
            ..
        } => name_ok(session) && name_ok(name) && holds_together(layout, panes),
        WindowKind::Session { name, .. } => name_ok(name),
        WindowKind::Remote { .. } | WindowKind::Tmux { .. } => false,
    }
}

/// The plan for the given records (spec 3.3, 3.5). Windows on another
/// host and tmux windows are never opened. Of the rest the newest
/// `max_windows` are kept (1 to 64, whatever the caller passes), then the
/// oldest are dropped until at most [`MAX_PANES`] panes start. Age is the
/// record's time of writing first, then the window's place in the
/// stacking order.
#[must_use]
pub fn plan(docs: &[&Document], max_windows: u32) -> Plan {
    let max = usize::try_from(max_windows)
        .unwrap_or(MAX_WINDOWS)
        .clamp(1, MAX_WINDOWS);
    let mut out = Plan {
        failed_before: docs.iter().any(|d| d.attempts >= FAILED_ATTEMPTS),
        ..Plan::default()
    };
    // Oldest record first; within a record, lowest in the stack first.
    let mut ordered: Vec<&Document> = docs.to_vec();
    ordered.sort_by_key(|d| d.written_ms);
    let newest = ordered.last().map(|d| d.instance);
    let mut all: Vec<(bool, &WindowRecord)> = Vec::new();
    for d in &ordered {
        let mut ws: Vec<&WindowRecord> = d.windows.iter().collect();
        ws.sort_by_key(|w| w.order);
        for w in ws {
            out.found += 1;
            match &w.kind {
                WindowKind::Remote { host, .. } => {
                    out.notes.push(Note::Remote { host: host.clone() });
                }
                WindowKind::Tmux { .. } => out.notes.push(Note::Tmux),
                _ if !usable(w) => out.notes.push(Note::NotOpened),
                _ => all.push((w.focused && Some(d.instance) == newest, w)),
            }
        }
    }
    let over = all.len().saturating_sub(max);
    let mut dropped = over;
    let mut kept: Vec<(bool, &WindowRecord)> = all.split_off(over);
    let mut panes: usize = kept.iter().map(|(_, w)| pane_count(w)).sum();
    while panes > MAX_PANES && !kept.is_empty() {
        let (_, w) = kept.remove(0);
        panes -= pane_count(w);
        dropped += 1;
    }
    out.notes.resize(out.notes.len() + dropped, Note::OverLimit);
    // The window that had the focus opens last, so it ends on top.
    if let Some(at) = kept.iter().rposition(|(focused, _)| *focused) {
        let w = kept.remove(at);
        kept.push(w);
    }
    out.windows = kept.into_iter().map(|(_, w)| w.clone()).collect();
    out
}

impl Plan {
    /// Whether the plan may run without a question: it opens a window and
    /// no record has failed twice.
    #[must_use]
    pub fn automatic(&self) -> bool {
        !self.windows.is_empty() && !self.failed_before
    }

    /// Takes the first plain window out of the plan, for a start that
    /// builds it in place of the window it would open. `None` when the
    /// plan holds only session windows.
    pub fn take_first_plain(&mut self) -> Option<WindowRecord> {
        let at = self
            .windows
            .iter()
            .position(|w| matches!(w.kind, WindowKind::Plain { .. }))?;
        Some(self.windows.remove(at))
    }
}

// ----------------------------------------------------- a window's shape

/// The size and state a restored window opens with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shape {
    /// Columns and rows; `None`: the configured size.
    pub cells: Option<(u16, u16)>,
    /// Normal, maximised or full screen.
    pub state: WindowState,
}

impl Shape {
    /// The grid the window is sized for before it is shown: the recorded
    /// one for a normal window. A maximised or full screen window opens
    /// at the configured size under its state, so leaving the state gives
    /// a window of a usual size.
    #[must_use]
    pub fn grid(&self) -> Option<(u16, u16)> {
        self.cells.filter(|_| self.state == WindowState::Normal)
    }
}

/// The shape for `record` under `restore.placement`: the size and the
/// state under `full` and `state`, neither under `off`. The size is
/// bounded again ([`MAX_COLS`], [`MAX_ROWS`]).
#[must_use]
pub fn shape(record: &WindowRecord, setting: RestorePlacement) -> Shape {
    match setting {
        RestorePlacement::Off => Shape {
            cells: None,
            state: WindowState::Normal,
        },
        RestorePlacement::Full | RestorePlacement::State => Shape {
            cells: Some((
                record.cols.clamp(1, MAX_COLS),
                record.rows.clamp(1, MAX_ROWS),
            )),
            state: record.state,
        },
    }
}

// ----------------------------------------------------- a window's place

/// The desktop a restore runs on.
#[derive(Clone, Copy, Debug)]
pub struct Here<'a> {
    /// The desktop that can be asked to place a window now; `None` when
    /// none can.
    pub desktop: Option<Desktop>,
    /// The connectors of the monitors that are there.
    pub monitors: &'a [String],
}

/// Where a restored window is put, beyond its size and state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Place {
    /// The connector of the monitor, when the record names one that is
    /// there.
    pub monitor: Option<String>,
    /// The workspace.
    pub workspace: Option<WorkspaceRecord>,
    /// The window floated.
    pub floating: bool,
    /// The position of a floating window, in the desktop's coordinates.
    pub position: Option<(i32, i32)>,
    /// The size of a floating window in pixels.
    pub pixel_size: Option<(u32, u32)>,
    /// The window was maximised, and the desktop (not the toolkit) is
    /// asked to maximise it again ([`state_from_desktop`]).
    pub maximized: bool,
}

impl Place {
    /// Whether the desktop is asked for anything. A window whose place
    /// asks and is not given all of it is counted in the summary.
    #[must_use]
    pub const fn asks(&self) -> bool {
        self.workspace.is_some() || self.floating || self.maximized
    }
}

/// Whether a window's maximised state on `desktop` is the desktop's to
/// tell and to set, not the toolkit's: on Hyprland the toolkit is told
/// that every window is maximised, tiled or floating, and a toolkit's
/// request to maximise or not can toggle the desktop's own state.
#[must_use]
pub fn state_from_desktop(desktop: Option<Desktop>) -> bool {
    desktop == Some(Desktop::Hyprland)
}

/// The shape and the place for `record` under `restore.placement`.
///
/// Only `full` asks for a place. A monitor that is gone takes the
/// position with it, and a full screen window is then maximised. What a
/// desktop told is asked of that desktop only: under another one the
/// workspace, the floating state, the position and the pixel size are
/// ignored. Position and size are for a floating window that is neither
/// maximised nor full screen. Every name and number is checked again.
#[must_use]
pub fn placed(record: &WindowRecord, setting: RestorePlacement, here: Here<'_>) -> (Shape, Place) {
    let mut shape = shape(record, setting);
    let mut place = Place::default();
    // Never maximised through the toolkit where the desktop owns that
    // state: the adapter is asked below, when it is asked anything.
    let maximized = shape.state == WindowState::Maximized;
    if state_from_desktop(here.desktop) && maximized {
        shape.state = WindowState::Normal;
    }
    if setting != RestorePlacement::Full {
        return (shape, place);
    }
    let there = record
        .monitor
        .as_ref()
        .map(|m| m.connector.as_str())
        .filter(|c| place_name_ok(c) && here.monitors.iter().any(|m| m == c));
    let gone = record.monitor.is_some() && there.is_none();
    if gone && shape.state == WindowState::Fullscreen {
        shape.state = if state_from_desktop(here.desktop) {
            WindowState::Normal
        } else {
            WindowState::Maximized
        };
    }
    let maximized = maximized || (gone && record.state == WindowState::Fullscreen);
    place.monitor = there.map(str::to_owned);
    if record.desktop.is_none() || record.desktop != here.desktop {
        return (shape, place);
    }
    place.workspace = record
        .workspace
        .clone()
        .filter(|w| place_name_ok(&w.name) && w.number.is_none_or(|n| n >= 1));
    place.maximized = maximized && state_from_desktop(here.desktop);
    if !maximized && shape.state == WindowState::Normal && record.floating == Some(true) {
        place.floating = true;
        place.position = record.position.filter(|_| !gone);
        let pixels = 1..=MAX_PIXELS;
        place.pixel_size = record
            .pixel_size
            .filter(|(w, h)| pixels.contains(w) && pixels.contains(h));
    }
    (shape, place)
}

// ------------------------------------------------------------- one pane

/// What a restored pane starts with.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PaneStart {
    /// The profile; `None`: the default one.
    pub profile: Option<String>,
    /// The folder; `None`: the profile's own, else the home folder.
    pub folder: Option<PathBuf>,
    /// Lines shown above the prompt, in this order.
    pub notes: Vec<String>,
}

/// Resolves one pane of a record (spec 3.4). `profile_exists` and
/// `folder_usable` are asked now, at use: the record only says what was
/// there at the time of writing. A folder that is gone gives `home`.
#[must_use]
pub fn pane_start(
    rec: &PaneRecord,
    profile_exists: &dyn Fn(&str) -> bool,
    folder_usable: &dyn Fn(&Path) -> bool,
    home: Option<&Path>,
) -> PaneStart {
    let mut out = PaneStart::default();
    if rec.custom_program {
        out.notes.push(NOTE_COMMAND.to_owned());
    }
    match rec.folder.as_deref() {
        Some(f) if crate::window_registry::folder_ok(f) && folder_usable(Path::new(f)) => {
            out.folder = Some(PathBuf::from(f));
        }
        Some(f) => {
            out.folder = home.map(Path::to_path_buf);
            out.notes.push(format!(
                "The folder {} no longer exists or cannot be reached. This pane started in your home folder.",
                quoted(&clipped(f))
            ));
        }
        None => {}
    }
    match rec.profile.as_deref() {
        Some(p) if profile_exists(p) => out.profile = Some(p.to_owned()),
        Some(p) => out.notes.push(format!(
            "The profile {} no longer exists. This pane uses the default profile.",
            quoted(&clipped(p))
        )),
        None => {}
    }
    out
}

/// The bytes that show `notes` in a new pane before its program writes:
/// one dim line each. Control characters are dropped.
#[must_use]
pub fn notes_prelude(notes: &[String]) -> Vec<u8> {
    let mut out = Vec::new();
    for n in notes {
        let line: String = n.chars().filter(|c| !c.is_control()).collect();
        if line.is_empty() {
            continue;
        }
        out.extend_from_slice(b"\x1b[2m");
        out.extend_from_slice(line.as_bytes());
        out.extend_from_slice(b"\x1b[0m\r\n");
    }
    out
}

// ------------------------------------------------------------- sessions

/// What to do with a recorded session window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionFate {
    /// Attach by name with the recorded role and view.
    Attach,
    /// The session is not on the list: skip the window.
    Gone,
    /// The session is saved but not running and the daemon does not
    /// bring it back on an attach: skip the window and say how to.
    Dormant,
}

/// The fate of the session window `name`, from the local daemon's list
/// (spec 3.4). The name matches exactly: a restore never picks a session
/// by a prefix.
#[must_use]
pub fn session_fate(name: &str, sessions: &[SessionInfo], resurrect: Resurrect) -> SessionFate {
    match sessions.iter().find(|s| s.name == name && !s.tmux) {
        None => SessionFate::Gone,
        Some(s) if s.dormant && resurrect != Resurrect::Shells => SessionFate::Dormant,
        Some(_) => SessionFate::Attach,
    }
}

/// The id of the session a window that was a session only because new
/// windows were kept running had as its own (its record's `session` and
/// `stamp`), when the local daemon's list holds it under that name with
/// that id and that time of making, living, or saved and brought back on
/// an attach (`resurrect`, as [`session_fate`] says). `None` for every
/// other case, a record without its stamp among them: the window is then
/// built again from its record, never attached to a session that may be
/// someone else's.
#[must_use]
pub fn own_session(
    name: &str,
    stamp: Option<&SessionStamp>,
    sessions: &[SessionInfo],
    resurrect: Resurrect,
) -> Option<u64> {
    let stamp = stamp?;
    let s = sessions
        .iter()
        .find(|s| s.name == name && !s.tmux && stamp.names(s))?;
    let fate = session_fate(name, std::slice::from_ref(s), resurrect);
    (fate == SessionFate::Attach).then_some(stamp.id)
}

// ---------------------------------------------------------- the summary

/// What a restore did, for the one message at its end.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    /// Windows in the records.
    pub found: usize,
    /// Windows that were opened.
    pub restored: usize,
    /// Why the others were not.
    pub notes: Vec<Note>,
    /// Windows that were opened but not put back on their workspace, or
    /// not at their position and size.
    pub unplaced: usize,
}

/// One of two sentences by count; `many` gets the count.
fn counted(n: usize, one: &str, many: impl FnOnce(usize) -> String) -> String {
    if n == 1 { one.to_owned() } else { many(n) }
}

impl Summary {
    /// The message, or `None` when every window came back where it was
    /// asked to be. `binary` is
    /// the program's name on the command line. Names are shown in quotes
    /// with everything that is not plain text escaped.
    #[must_use]
    pub fn text(&self, binary: &str) -> Option<String> {
        if self.restored >= self.found && self.notes.is_empty() && self.unplaced == 0 {
            return None;
        }
        let mut parts: Vec<String> = Vec::new();
        if self.restored == 0 {
            parts.push("No window was restored.".to_owned());
        } else if self.restored < self.found {
            parts.push(format!(
                "Restored {} of {} windows.",
                self.restored, self.found
            ));
        }
        let mut named = 0usize;
        let mut unnamed = 0usize;
        let mut hosts: Vec<(&str, usize)> = Vec::new();
        let (mut tmux, mut over, mut failed) = (0usize, 0usize, 0usize);
        for n in &self.notes {
            let sentence = match n {
                Note::SessionGone(name) => {
                    format!("Session {} no longer exists.", quoted(name))
                }
                Note::SessionDormant(name) if name_ok(name) => format!(
                    "Session {} is not running. To start it again, run \"{binary} resurrect -t {name}\".",
                    quoted(name)
                ),
                Note::SessionDormant(name) => {
                    format!("Session {} is not running.", quoted(name))
                }
                Note::SessionRefused { name, reason } => {
                    let reason = crate::notify::sanitize(reason, SHOWN_CHARS);
                    let reason = reason.trim_end_matches('.');
                    if reason.is_empty() {
                        format!("Session {} could not be attached.", quoted(name))
                    } else {
                        format!("Session {} could not be attached: {reason}.", quoted(name))
                    }
                }
                Note::Remote { host } => {
                    match hosts.iter_mut().find(|(h, _)| *h == host.as_str()) {
                        Some((_, count)) => *count += 1,
                        None => hosts.push((host, 1)),
                    }
                    continue;
                }
                Note::Tmux => {
                    tmux += 1;
                    continue;
                }
                Note::OverLimit => {
                    over += 1;
                    continue;
                }
                Note::NotOpened => {
                    failed += 1;
                    continue;
                }
            };
            if named < MAX_NAMED {
                named += 1;
                parts.push(sentence);
            } else {
                unnamed += 1;
            }
        }
        for (host, n) in hosts {
            if named < MAX_NAMED {
                named += 1;
                let host = quoted(&clipped(host));
                parts.push(counted(
                    n,
                    &format!("One window was attached to host {host} and was not restored."),
                    |n| format!("{n} windows were attached to host {host} and were not restored."),
                ));
            } else {
                unnamed += n;
            }
        }
        if tmux > 0 {
            parts.push(counted(
                tmux,
                "One window showed a tmux session and was not restored.",
                |n| format!("{n} windows showed tmux sessions and were not restored."),
            ));
        }
        if over > 0 {
            parts.push(counted(
                over,
                "One window was beyond the number set in restore.max_windows and was not restored.",
                |n| format!("{n} windows were beyond the number set in restore.max_windows and were not restored."),
            ));
        }
        if failed > 0 {
            parts.push(counted(failed, "One window could not be opened.", |n| {
                format!("{n} windows could not be opened.")
            }));
        }
        if unnamed > 0 {
            parts.push(counted(unnamed, "One more window was not restored.", |n| {
                format!("{n} more windows were not restored.")
            }));
        }
        if self.unplaced > 0 {
            parts.push(counted(
                self.unplaced,
                "One window could not be put back where it was.",
                |n| format!("{n} windows could not be put back where they were."),
            ));
        }
        Some(parts.join(" "))
    }
}

// --------------------------------------------------------------- the run

/// The next thing a restore does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// Open this plain window, then report [`Run::opened`] or
    /// [`Run::failed`].
    Plain(Box<WindowRecord>),
    /// Attach a window to this session of the local daemon, then report.
    Session {
        /// The session: its name, or `$ID` for a window's own session
        /// ([`Step::own_session`]), which is reached by its id alone.
        name: String,
        /// Without the right to type.
        read_only: bool,
        /// With its own active tab and focus.
        independent: bool,
        /// Size and state.
        record: Box<WindowRecord>,
    },
    /// The local daemon's list of sessions is needed first: fetch it
    /// (starting the daemon when it does not run, as an attach does),
    /// hand it to [`Run::sessions_listed`] and ask again.
    ListSessions,
    /// Every window was handled.
    Done,
}

impl Step {
    /// The session of this step is the window's own: the window was a
    /// session only because new windows were kept running
    /// ([`WindowKind::DefaultSession`]), and that session lives under the
    /// record's name, id and time of making ([`own_session`]). Its window
    /// is opened with [`Birth::RestoreOwn`](crate::instance::Birth::RestoreOwn)
    /// and `TerminalWindow::open_restored_session`, so that it stays the
    /// window's own and falls back to the plain window of its record when
    /// the attach fails. `false` for every other step.
    #[must_use]
    pub fn own_session(&self) -> bool {
        matches!(
            self,
            Self::Session { record, .. } if matches!(record.kind, WindowKind::DefaultSession { .. })
        )
    }
}

/// One restore, window by window. The shell opens what [`step`](Self::step)
/// says and waits for the window to be on screen (or
/// [`NEXT_WINDOW_WAIT`]) before it asks again.
#[derive(Clone, Debug)]
pub struct Run {
    queue: VecDeque<WindowRecord>,
    summary: Summary,
    sessions: Option<Result<Vec<SessionInfo>, String>>,
    resurrect: Resurrect,
    /// A step was handed out and not yet reported.
    open: bool,
}

impl Run {
    /// A run over `plan`. `resurrect` is `sessiond.resurrect`.
    #[must_use]
    pub fn new(plan: Plan, resurrect: Resurrect) -> Self {
        Self {
            queue: plan.windows.into(),
            summary: Summary {
                found: plan.found,
                restored: 0,
                notes: plan.notes,
                unplaced: 0,
            },
            sessions: None,
            resurrect,
            open: false,
        }
    }

    /// Windows still to open.
    #[must_use]
    pub fn left(&self) -> usize {
        self.queue.len()
    }

    /// The answer to [`Step::ListSessions`]: the list, or why there is
    /// none.
    pub fn sessions_listed(&mut self, list: Result<Vec<SessionInfo>, String>) {
        self.sessions = Some(list);
    }

    /// The next step. A session window whose session is gone or dormant
    /// is noted and passed over here.
    pub fn step(&mut self) -> Step {
        loop {
            let Some(w) = self.queue.front() else {
                return Step::Done;
            };
            // A window that was a session only because new windows are
            // kept running: its session again while it lives, else the
            // window built again from its record, as a plain window's is.
            // Attached by its id, and only when name, id and time of
            // making all match: closing a window of its own idle ends the
            // session, so a session that only took the name (after a
            // restart of the service, or another window's) is never one.
            if let WindowKind::DefaultSession { session, stamp, .. } = &w.kind {
                let own = match &self.sessions {
                    None => return Step::ListSessions,
                    Some(Ok(list)) => own_session(session, stamp.as_ref(), list, self.resurrect),
                    Some(Err(_)) => None,
                };
                self.open = true;
                return match self.queue.pop_front() {
                    Some(record) => match own {
                        Some(id) => Step::Session {
                            name: format!("${id}"),
                            read_only: false,
                            independent: false,
                            record: Box::new(record),
                        },
                        None => Step::Plain(Box::new(record)),
                    },
                    None => Step::Done,
                };
            }
            let WindowKind::Session {
                name,
                read_only,
                independent,
            } = &w.kind
            else {
                self.open = true;
                return match self.queue.pop_front() {
                    Some(w) => Step::Plain(Box::new(w)),
                    None => Step::Done,
                };
            };
            let fate = match &self.sessions {
                None => return Step::ListSessions,
                Some(Err(reason)) => Err(Note::SessionRefused {
                    name: name.clone(),
                    reason: reason.clone(),
                }),
                Some(Ok(list)) => match session_fate(name, list, self.resurrect) {
                    SessionFate::Attach => Ok((name.clone(), *read_only, *independent)),
                    SessionFate::Gone => Err(Note::SessionGone(name.clone())),
                    SessionFate::Dormant => Err(Note::SessionDormant(name.clone())),
                },
            };
            let record = self.queue.pop_front();
            match (fate, record) {
                (Ok((name, read_only, independent)), Some(record)) => {
                    self.open = true;
                    return Step::Session {
                        name,
                        read_only,
                        independent,
                        record: Box::new(record),
                    };
                }
                (Err(note), _) => self.summary.notes.push(note),
                (Ok(_), None) => return Step::Done,
            }
        }
    }

    /// The window of the last step is open.
    pub fn opened(&mut self) {
        if std::mem::take(&mut self.open) {
            self.summary.restored += 1;
        }
    }

    /// The window of the last step could not be opened.
    pub fn failed(&mut self, note: Note) {
        if std::mem::take(&mut self.open) {
            self.summary.notes.push(note);
        }
    }

    /// A window was opened outside the steps (the one built in place of
    /// the start's own window).
    pub fn opened_in_place(&mut self) {
        self.summary.restored += 1;
    }

    /// A window outside the steps could not be opened.
    pub fn failed_in_place(&mut self, note: Note) {
        self.summary.notes.push(note);
    }

    /// A window that was opened is not on its workspace, or not at its
    /// position and size: the desktop was asked and did not do it, or
    /// could not be asked.
    pub fn unplaced(&mut self) {
        self.summary.unplaced += 1;
    }

    /// What was done so far.
    #[must_use]
    pub fn summary(&self) -> &Summary {
        &self.summary
    }
}

// -------------------------------------------------------------- the files

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub use files::{Found, discard, finish, forget, look};

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod files {
    use std::io;
    use std::path::Path;

    use super::{Fate, Plan, Policy, Question, Reading, fate, plan};
    use crate::window_registry::store::{FOLDER, Orphan, Store};
    use crate::window_registry::{Document, InstanceId, Recorder, now_ms};

    /// The records a scan found and what a restore of them would open.
    /// The records to restore are held while this value lives: no other
    /// process can take them. The records to ask about are not held.
    #[derive(Debug)]
    pub struct Found {
        orphans: Vec<Orphan>,
        /// The windows to open.
        pub plan: Plan,
        /// The records to ask about.
        pub question: Question,
        /// The records the question is about, for [`discard`]: the third
        /// button deletes these and no other.
        pub asked: Vec<InstanceId>,
        /// Records that looked in use. Not final: see
        /// [`SECOND_LOOK`](super::SECOND_LOOK).
        pub running: usize,
        /// The folder held no more entries than one scan reads. When
        /// `false` a record that names another as already restored may
        /// not have been seen, so nothing is restored without a question.
        pub complete: bool,
    }

    /// Reads the records under `state_dir` for `reading` under `policy`
    /// and sorts them by their [`fate`]. `None` when the registry's folder
    /// does not exist: nothing is created by looking. A record whose key
    /// is off, and one that holds no window a restore can open, is deleted
    /// here; such a record has nothing to offer at any later start either.
    pub fn look(
        state_dir: &Path,
        max_windows: u32,
        policy: Policy,
        reading: Reading,
    ) -> io::Result<Option<Found>> {
        if !state_dir.join(FOLDER).is_dir() {
            return Ok(None);
        }
        let scan = Store::open(state_dir)?.scan(now_ms())?;
        let mut orphans = Vec::new();
        let mut asked = Vec::new();
        for o in scan.orphans {
            let doc = o.document();
            let fate = fate(doc.quit, doc.attempts, policy, reading);
            if fate == Fate::Forget || plan(&[doc], max_windows).windows.is_empty() {
                let _ = o.delete();
            } else if fate == Fate::Restore {
                orphans.push(o);
            } else {
                asked.push(o);
            }
        }
        let docs: Vec<&Document> = orphans.iter().map(Orphan::document).collect();
        let plan = plan(&docs, max_windows);
        let docs: Vec<&Document> = asked.iter().map(Orphan::document).collect();
        let question = Question::of(&docs, max_windows);
        // Not held while the question shows.
        let asked = asked.into_iter().map(|o| o.id()).collect();
        Ok(Some(Found {
            orphans,
            plan,
            question,
            asked,
            running: scan.running,
            complete: scan.complete,
        }))
    }

    impl Found {
        /// Whether there is a window to bring back.
        #[must_use]
        pub fn any(&self) -> bool {
            !self.plan.windows.is_empty()
        }

        /// Whether the restore may run without a question (spec 3.6 and
        /// the scan's limit).
        #[must_use]
        pub fn automatic(&self) -> bool {
            self.complete && self.plan.automatic()
        }

        /// Counts one more started restore in every record, before the
        /// first window opens: a restore that ends the process is then
        /// known at the next start.
        pub fn begin(&mut self) -> io::Result<()> {
            for o in &mut self.orphans {
                o.bump_attempts()?;
            }
            Ok(())
        }

        /// The held records, for [`finish`].
        #[must_use]
        pub fn into_orphans(self) -> Vec<Orphan> {
            self.orphans
        }

        /// The plan, for a [`Run`](super::Run), and the held records, for
        /// [`finish`].
        #[must_use]
        pub fn into_parts(self) -> (Plan, Vec<Orphan>) {
            (self.plan, self.orphans)
        }
    }

    /// Ends a restore whose windows are open: each record is first named
    /// in this process's own record as restored, then deleted. Call it
    /// after recording was turned on and every open window reported, so
    /// that the windows are in this process's record before the old one
    /// goes. With recording off the records are just deleted.
    pub fn finish(orphans: Vec<Orphan>, recorder: &Recorder) {
        for o in orphans {
            let id = o.id();
            if recorder.is_on() {
                if recorder.adopt(id).is_err() {
                    // The old record stays; its count of started
                    // restores keeps it from coming back unasked twice.
                    continue;
                }
                let _ = o.delete();
                recorder.adoption_done(id);
            } else {
                let _ = o.delete();
            }
        }
    }

    /// The offer's third button: deletes the records `asked`, the ones the
    /// offer was built from ([`Found::asked`]), whatever key the button
    /// turned off, or none. A record that appeared after the offer was
    /// built is not touched, even when no process holds it: it was never
    /// asked about. A record some process holds now (in use, or held by a
    /// restore under way) is not touched either, and nothing else in the
    /// folder is. Nothing is created when the folder does not exist. The
    /// first record that cannot be deleted is the error; the others are
    /// still tried.
    pub fn discard(state_dir: &Path, asked: &[InstanceId]) -> io::Result<()> {
        if asked.is_empty() || !state_dir.join(FOLDER).is_dir() {
            return Ok(());
        }
        let scan = Store::open(state_dir)?.scan(now_ms())?;
        let mut first = Ok(());
        for o in scan.orphans {
            if !asked.contains(&o.id()) {
                continue;
            }
            if let Err(e) = o.delete()
                && first.is_ok()
            {
                first = Err(e);
            }
        }
        first
    }

    /// Deletes every record no process holds (both keys off, by the
    /// settings or by the offer's third button). Returns how many records
    /// were left because they looked in use; the caller looks once more
    /// later when that is not zero. Nothing is created when the folder
    /// does not exist.
    pub fn forget(state_dir: &Path) -> io::Result<usize> {
        if !state_dir.join(FOLDER).is_dir() {
            return Ok(0);
        }
        let store = Store::open(state_dir)?;
        store.delete_orphans()?;
        let scan = store.scan(now_ms())?;
        let left = scan.running;
        for o in scan.orphans {
            let _ = o.delete();
        }
        Ok(left)
    }
}

#[cfg(test)]
mod tests;
