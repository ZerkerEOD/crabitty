//! One tmux session through control mode, independent of where it runs
//! (spec 11): the daemon's adoption (11.1 placement 2) and the GUI's link
//! over SSH pipes (11.1 placement 1) both drive this engine.
//!
//! The engine is a pure state machine: bytes from tmux go in
//! ([`Engine::feed`]), command lines for tmux come out
//! ([`Engine::take_commands`]) and so do [`Event`]s for the placement
//! (layout documents, pane output, intent results). It never touches a
//! process, a socket or a thread. Every command line is built by
//! `tmux_cc::Commands` from tmux ids and validated values; no text that
//! tmux sent is ever put into a command (threat model B10, checklist 15).
//!
//! Ids: tmux windows become tabs and tmux panes become panes with ids from
//! the core's process-wide allocator (`core::layout::{PaneId, TabId}::
//! next`), so a document built here has wire ids equal to core ids and
//! both placements read it with `IdentityIds` (spec 3.4).
//!
//! Untrusted input (threat model B10): the parser bounds lines and blocks
//! and matches terminators exactly (ADR 0107); a reply that answers no
//! command fails the engine; names are cleaned of control characters by
//! the parser and clipped here; layouts are bounded and validated as
//! documents (`LayoutDoc::validate`) before anything sees them; output
//! for panes this session does not show is dropped.
//!
//! This file is shared by both placements and refers to the control-mode
//! crate only as `super::cc` and to the facts as `super::facts`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crabitty_core::layout::{PaneId as CorePane, TabId as CoreTab};
use crabitty_core::session_layout::{IdentityIds, IntentCtx, SessionLayout};
use crabitty_session_proto::Limits;
use crabitty_session_proto::ids::{Instance, PaneId, SessionId, TabId};
use crabitty_session_proto::intent::{Axis, Dir, Intent, IntentOutcome, SizePolicy};
use crabitty_session_proto::layout::{LayoutDoc, Node, PaneFacts, Progress, TabDoc};
use crabitty_session_proto::text;

use super::cc::commands::{Direction, NamedLayout, PaneOutput, valid_name};
use super::cc::model::Change;
use super::cc::{
    Command, Commands, ControlParser, Notification, ServerModel, TmuxVersion, TreeSpec,
};
use super::facts;

/// History lines captured at most per pane when it is first shown.
pub const MAX_CAPTURE_HISTORY: u32 = 10_000;

/// Most commands in flight before input is dropped (a tmux that stopped
/// answering must not make the engine queue without bound; the parser's
/// own cap is 4096).
pub const MAX_IN_FLIGHT: usize = 3_000;

/// Cells moved by one `ResizePane` intent.
pub const RESIZE_STEP: u16 = 2;

/// The marker line written into a pane's scrollback where output was
/// dropped while tmux paused it (ADR 0107, spec 11.2).
pub const GAP_MARKER: &str = "-- output skipped while tmux paused this pane --";

/// The text shown for a pane in a tmux mode (copy mode, choose-tree, …):
/// tmux draws those screens itself and never sends them (ADR 0107).
pub const MODE_TEXT: &str =
    "tmux mode active: this pane shows a tmux screen that is not visible here";

/// Longest notice text (tmux messages, layout problems).
pub const NOTICE_MAX: usize = 256;

/// Which tmux session to show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// The session `tmux -C attach` (or `new-session`) chose: either the
    /// one named on its command line (`-t NAME`) or tmux's default.
    Attached,
    /// Find this exact session name with `list-sessions` and
    /// `switch-client -t $ID` to it (spec 11.1: names that cannot go on
    /// an ssh command line).
    Switch(String),
}

/// How the engine starts.
#[derive(Clone, Debug)]
pub struct Options {
    /// The session to show.
    pub target: Target,
    /// The id the session's documents carry (the daemon's session id; any
    /// value for the GUI).
    pub session: SessionId,
    /// `pause-after` in seconds (`[tmux] pause_after`, ADR 0107).
    pub pause_after_s: u32,
    /// History lines captured per pane at most.
    pub capture_history: u32,
}

impl Options {
    /// Options for `target` with the defaults (5 s pause-after).
    #[must_use]
    pub fn new(target: Target, session: SessionId) -> Self {
        Self {
            target,
            session,
            pause_after_s: 5,
            capture_history: MAX_CAPTURE_HISTORY,
        }
    }
}

/// What the placement acts on.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// Version known, session listed, the first document emitted.
    Ready {
        /// The server's version.
        version: TmuxVersion,
    },
    /// A new layout document (validated; ids are core ids).
    Layout(LayoutDoc),
    /// A pane is now shown (before the document that places it). Its
    /// screen arrives as [`Event::Seed`]; output before that is dropped.
    PaneAdded {
        /// Our id.
        pane: PaneId,
        /// tmux's id (`%N`).
        tmux: u32,
        /// Grid width.
        cols: u16,
        /// Grid height.
        rows: u16,
    },
    /// tmux changed a pane's grid size (tmux decides sizes, spec 11.2).
    PaneResized {
        /// Our id.
        pane: PaneId,
        /// Width.
        cols: u16,
        /// Height.
        rows: u16,
    },
    /// A pane is no longer shown (after the document without it).
    PaneGone {
        /// Our id.
        pane: PaneId,
    },
    /// The pane's captured screen and history, to parse into a fresh
    /// engine of the pane's size before any [`Event::Output`].
    Seed {
        /// Our id.
        pane: PaneId,
        /// Bytes for the engine.
        bytes: Vec<u8>,
    },
    /// Output tmux dropped while the pane was paused was recaptured: a gap
    /// marker and the screen as it is now.
    Gap {
        /// Our id.
        pane: PaneId,
        /// Bytes for the engine.
        bytes: Vec<u8>,
    },
    /// Live output of a pane.
    Output {
        /// Our id.
        pane: PaneId,
        /// Bytes.
        bytes: Vec<u8>,
    },
    /// The pane entered or left a tmux mode.
    PaneMode {
        /// Our id.
        pane: PaneId,
        /// In a mode now.
        active: bool,
    },
    /// The answer to an intent.
    IntentDone {
        /// The placement's id for it.
        id: u64,
        /// Outcome.
        outcome: IntentOutcome,
    },
    /// Text for the user (a tmux `%message` or `%config-error`, a window
    /// that cannot be shown); cleaned and clipped.
    Notice(String),
    /// tmux sent `%exit` or the engine was detached.
    Ended {
        /// tmux's reason, if any (cleaned).
        reason: Option<String>,
    },
    /// The control stream broke a rule; the placement drops the
    /// connection. Followed by nothing.
    Failed(String),
}

/// Where the engine is in the attach sequence (ADR 0107: version, lists,
/// captures, then live output).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// Waiting for the attach's own reply block (fact 1).
    Startup,
    /// `display-message -p '#{version}'` sent.
    Version,
    /// Waiting for `%session-changed` (fact 2), or a `switch-client`.
    AwaitSession,
    /// `list-sessions` sent to find [`Target::Switch`]'s id.
    FindSession,
    /// Windows and panes listed, waiting for the replies.
    Listing,
    /// Attached.
    Live,
    /// `%exit`, a failure or a detach: nothing more happens.
    Over,
}

/// What a sent command was for, in sending order (tmux answers in order).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pending {
    Version,
    Sessions,
    Switch,
    Windows,
    Panes,
    Capture {
        pane: u32,
        gap: bool,
    },
    Intent {
        id: u64,
    },
    /// Input, sizes, flow control, the first half of two-command intents:
    /// a failure is counted, not reported.
    Quiet,
}

/// One pane the session shows.
#[derive(Clone, Debug)]
struct Shown {
    id: PaneId,
    cols: u16,
    rows: u16,
    /// Its screen has been captured: live output applies.
    seeded: bool,
    /// A capture is in flight (or queued behind a pane listing).
    capturing: bool,
    /// A gap recapture is wanted after the next pane listing.
    gap: bool,
    /// Last mode state reported.
    mode: bool,
}

/// The engine of one tmux session.
pub struct Engine {
    opts: Options,
    parser: ControlParser,
    model: ServerModel,
    commands: Commands,
    phase: Phase,
    in_flight: VecDeque<Pending>,
    /// Commands asked for before the startup block was read (fact 1).
    held: Vec<(Command, Pending)>,
    out: Vec<u8>,
    events: Vec<Event>,
    tabs: BTreeMap<u32, TabId>,
    panes: BTreeMap<u32, Shown>,
    /// The pane set of the last document, by our id (reverse map).
    by_id: BTreeMap<u64, u32>,
    doc: Option<LayoutDoc>,
    rev: u64,
    dirty: bool,
    /// A `list-windows` + `list-panes` pair is wanted / in flight.
    relist_wanted: bool,
    relist_in_flight: bool,
    size: Option<(u16, u16)>,
    /// The session id `switch-client` was sent for.
    switch_to: Option<u32>,
    unusable_noted: BTreeSet<u32>,
    dropped_output: u64,
    failed_quiet: u64,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("phase", &self.phase)
            .field("in_flight", &self.in_flight.len())
            .field("panes", &self.panes.len())
            .field("rev", &self.rev)
            .finish_non_exhaustive()
    }
}

/// Why an intent cannot be expressed in a tmux session (spec 11.3), or
/// `None` when the engine maps it to tmux commands. Shown to the user
/// (the GUI disables the action with this reason; the result of a sent
/// intent is `IntentOutcome::Failed` with it).
#[must_use]
pub fn unsupported(i: &Intent) -> Option<&'static str> {
    Some(match i {
        Intent::Park { .. }
        | Intent::RestoreParked { .. }
        | Intent::DismissParked { .. }
        | Intent::UndoPark { .. }
        | Intent::ToggleTraySeen => {
            "tmux sessions have no tray: parking needs break-pane, which this client does not use"
        }
        Intent::Job { .. } => {
            "tmux panes carry no shell-integration token, so their jobs cannot be listed"
        }
        Intent::DuplicateTab { .. } => "tmux has no command to duplicate a window",
        Intent::DragDivider { .. } => {
            "tmux decides pane sizes; resize panes with the keyboard actions instead"
        }
        Intent::RespawnPane { .. } => "respawning panes is not mapped for tmux sessions",
        Intent::RenameSession { .. } => "rename tmux sessions in tmux (rename-session)",
        Intent::SetSizePolicy { .. } => {
            "tmux decides the size of its sessions; the size policy does not apply"
        }
        Intent::SetMonitor { .. } => {
            "activity and silence monitors are not available in tmux sessions"
        }
        Intent::RenameTab { name: None, .. } => "tmux windows always have a name",
        Intent::PaneToTab { .. } | Intent::JoinPane { .. } | Intent::SwapPane { .. } => {
            "panes of a tmux session cannot be moved from here; move them with tmux's own commands in that session"
        }
        _ => return None,
    })
}

/// A session name for documents and `ls`: `tmux:` and the tmux name with
/// every character outside `[A-Za-z0-9._-]` replaced by `_`, at most 64
/// characters after the prefix (spec 8.2, 11.1; `text::is_session_name`).
#[must_use]
pub fn session_name(tmux_name: &str) -> String {
    let mut s: String = tmux_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(text::NAME_MAX)
        .collect();
    if s.is_empty() {
        s.push('_');
    }
    format!("tmux:{s}")
}

fn clip(s: &str, max: usize) -> String {
    text::sanitize(s, max)
}

/// `(cols, rows)` of a tree as its layout cell.
fn tree_size(t: &TreeSpec) -> (u16, u16) {
    match t {
        TreeSpec::Pane { cols, rows, .. } => (*cols, *rows),
        TreeSpec::Split {
            horizontal,
            first,
            second,
            ..
        } => {
            let (a, b) = (tree_size(first), tree_size(second));
            if *horizontal {
                (a.0.saturating_add(1).saturating_add(b.0), a.1)
            } else {
                (a.0, a.1.saturating_add(1).saturating_add(b.1))
            }
        }
    }
}

fn tree_panes(t: &TreeSpec, out: &mut Vec<(u32, u16, u16)>) {
    match t {
        TreeSpec::Pane { id, cols, rows } => out.push((*id, *cols, *rows)),
        TreeSpec::Split { first, second, .. } => {
            tree_panes(first, out);
            tree_panes(second, out);
        }
    }
}

impl Engine {
    /// A new engine; it sends nothing until tmux's first block arrived.
    #[must_use]
    pub fn new(opts: Options) -> Self {
        Self {
            opts,
            parser: ControlParser::new(),
            model: ServerModel::new(),
            commands: Commands::new(None),
            phase: Phase::Startup,
            in_flight: VecDeque::new(),
            held: Vec::new(),
            out: Vec::new(),
            events: Vec::new(),
            tabs: BTreeMap::new(),
            panes: BTreeMap::new(),
            by_id: BTreeMap::new(),
            doc: None,
            rev: 0,
            dirty: false,
            relist_wanted: false,
            relist_in_flight: false,
            size: None,
            switch_to: None,
            unusable_noted: BTreeSet::new(),
            dropped_output: 0,
            failed_quiet: 0,
        }
    }

    /// Bytes for tmux's standard input, in order.
    pub fn take_commands(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.out)
    }

    /// Events since the last call, in order.
    pub fn take_events(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.events)
    }

    /// The last document emitted.
    #[must_use]
    pub fn doc(&self) -> Option<&LayoutDoc> {
        self.doc.as_ref()
    }

    /// The server's version, once known.
    #[must_use]
    pub fn version(&self) -> Option<TmuxVersion> {
        self.commands.version()
    }

    /// The attached session's document name (`tmux:…`), once known.
    #[must_use]
    pub fn session_name(&self) -> Option<String> {
        self.model.attached().map(|s| session_name(&s.name))
    }

    /// The tmux session id attached to, once known.
    #[must_use]
    pub fn tmux_session(&self) -> Option<u32> {
        self.model.attached_id()
    }

    /// tmux's id of a shown pane.
    #[must_use]
    pub fn tmux_pane(&self, pane: PaneId) -> Option<u32> {
        self.by_id.get(&pane.0).copied()
    }

    /// The process id of a shown pane's first process (`pane_pid` from the
    /// last pane listing; `None` until listed or when tmux gave none).
    #[must_use]
    pub fn process_id(&self, pane: PaneId) -> Option<u32> {
        let t = self.by_id.get(&pane.0)?;
        self.model.pane(*t)?.pid
    }

    /// Our id of a shown tmux pane.
    #[must_use]
    pub fn pane_of_tmux(&self, tmux: u32) -> Option<PaneId> {
        self.panes.get(&tmux).map(|s| s.id)
    }

    /// No more events will come.
    #[must_use]
    pub fn is_over(&self) -> bool {
        self.phase == Phase::Over
    }

    /// Whether the attach sequence finished.
    #[must_use]
    pub fn is_live(&self) -> bool {
        self.phase == Phase::Live
    }

    /// Output dropped (for panes not shown, or before their capture).
    #[must_use]
    pub fn dropped_output(&self) -> u64 {
        self.dropped_output
    }

    /// Commands whose failure is not reported (input, sizes) that failed.
    #[must_use]
    pub fn failed_quiet(&self) -> u64 {
        self.failed_quiet
    }

    // ------------------------------------------------------------ sending

    fn send(&mut self, c: Command, p: Pending) {
        if self.phase == Phase::Over {
            return;
        }
        if self.phase == Phase::Startup {
            // Fact 1: nothing is sent before the attach's own block.
            self.held.push((c, p));
            return;
        }
        if let Err(e) = self.parser.expect(c.expect) {
            self.fail(format!("too many tmux commands in flight: {e}"));
            return;
        }
        self.out.extend_from_slice(c.line.as_bytes());
        self.in_flight.push_back(p);
    }

    fn fail(&mut self, why: String) {
        if self.phase == Phase::Over {
            return;
        }
        self.phase = Phase::Over;
        self.out.clear();
        self.events
            .push(Event::Failed(clip(&why, text::MESSAGE_MAX)));
    }

    fn end(&mut self, reason: Option<String>) {
        if self.phase == Phase::Over {
            return;
        }
        self.phase = Phase::Over;
        self.events.push(Event::Ended { reason });
    }

    /// Asks tmux to detach this client; tmux answers with `%exit`.
    pub fn detach(&mut self) {
        if self.phase != Phase::Over {
            let c = self.commands.detach();
            self.send(c, Pending::Quiet);
        }
    }

    /// The size the session should have (the placement's area or the size
    /// policy's result): `refresh-client -C` (fact 7). Pane sizes still
    /// come from tmux's layouts.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        if self.size == Some((cols, rows)) {
            return;
        }
        self.size = Some((cols, rows));
        if matches!(self.phase, Phase::Listing | Phase::Live)
            && let Ok(c) = self.commands.client_size(cols, rows)
        {
            self.send(c, Pending::Quiet);
        }
    }

    /// Client input for a pane: `send-keys -H` (fact 10). `false` when the
    /// pane is not shown or tmux is too far behind (the input is dropped).
    pub fn input(&mut self, pane: PaneId, bytes: &[u8]) -> bool {
        if self.phase != Phase::Live || bytes.is_empty() {
            return false;
        }
        let Some(&tmux) = self.by_id.get(&pane.0) else {
            return false;
        };
        if self.in_flight.len() >= MAX_IN_FLIGHT {
            return false;
        }
        for c in self.commands.send_keys(tmux, bytes) {
            self.send(c, Pending::Quiet);
        }
        true
    }

    // ------------------------------------------------------------ intents

    fn done(&mut self, id: u64, outcome: IntentOutcome) {
        self.events.push(Event::IntentDone { id, outcome });
    }

    fn tmux_window_of_tab(&self, tab: TabId) -> Option<u32> {
        self.tabs.iter().find(|(_, t)| **t == tab).map(|(w, _)| *w)
    }

    fn current_layout(&self) -> Option<SessionLayout> {
        SessionLayout::from_doc(self.doc.as_ref()?, &mut IdentityIds).ok()
    }

    /// The pane the layout focuses after `i` (focus moves are computed on
    /// our own tree, then sent as `select-pane`).
    fn focus_after(&self, i: &Intent) -> Option<u32> {
        let mut l = self.current_layout()?;
        let doc = self.doc.as_ref()?;
        let ctx = IntentCtx {
            cols: doc.cols,
            rows: doc.rows,
            now_ms: 0,
            program_running: &|_| None,
            jobs: &|_| None,
        };
        l.apply(i, &ctx).ok()?;
        let p = l.focused_pane()?;
        self.by_id.get(&p.0).copied()
    }

    fn focused_tmux_pane(&self, tab: Option<TabId>) -> Option<u32> {
        let doc = self.doc.as_ref()?;
        let tab = tab.unwrap_or(doc.active_tab);
        let t = doc.tabs.iter().find(|t| t.id == tab)?;
        self.by_id.get(&t.focused.0).copied()
    }

    /// Maps an intent to tmux commands (spec 11.2); the outcome arrives as
    /// [`Event::IntentDone`] with `id` (at once for refusals).
    pub fn intent(&mut self, id: u64, i: &Intent) {
        if self.phase != Phase::Live {
            self.done(
                id,
                IntentOutcome::Failed("the tmux session is not attached".into()),
            );
            return;
        }
        if let Some(why) = unsupported(i) {
            self.done(id, IntentOutcome::Failed(why.into()));
            return;
        }
        let Some(session) = self.model.attached_id() else {
            self.done(id, IntentOutcome::Stale);
            return;
        };
        let stale = |e: &mut Self| e.done(id, IntentOutcome::Stale);
        let c = self.commands.clone();
        let cmd: Command = match i {
            Intent::NewTab(_) => c.new_window(session),
            Intent::CloseTab { tab, confirmed } => {
                let Some(w) = self.tmux_window_of_tab(*tab) else {
                    return stale(self);
                };
                if !confirmed {
                    return self.done(
                        id,
                        IntentOutcome::NeedsConfirm(
                            "Close this tmux window and every pane in it?".into(),
                        ),
                    );
                }
                c.kill_window(w)
            }
            Intent::GotoTab { tab } => {
                let Some(w) = self.tmux_window_of_tab(*tab) else {
                    return stale(self);
                };
                c.select_window(w)
            }
            Intent::MoveTab { tab, index } => {
                let Some(w) = self.tmux_window_of_tab(*tab) else {
                    return stale(self);
                };
                let windows: Vec<(u32, Option<u32>)> = self
                    .model
                    .windows()
                    .iter()
                    .filter(|x| self.tabs.contains_key(&x.id))
                    .map(|x| (x.id, x.index))
                    .collect();
                let at = usize::from(*index);
                let target = match windows.get(at) {
                    Some((other, _)) if *other == w => {
                        return self.done(id, IntentOutcome::Applied { rev: self.rev });
                    }
                    Some(_) => {
                        return self.done(
                            id,
                            IntentOutcome::Failed(
                                "tmux cannot move a window onto an index in use".into(),
                            ),
                        );
                    }
                    None => windows
                        .iter()
                        .filter_map(|(_, i)| *i)
                        .max()
                        .map_or(0, |m| m.saturating_add(1)),
                };
                c.move_window(w, session, target)
            }
            Intent::RenameTab {
                tab,
                name: Some(name),
            } => {
                let Some(w) = self.tmux_window_of_tab(*tab) else {
                    return stale(self);
                };
                if !valid_name(name) {
                    return self.done(
                        id,
                        IntentOutcome::Failed(
                            "tmux window names here are 1 to 64 printable bytes without quotes, \\, #, ;, $, ~, { or }, not starting with -"
                                .into(),
                        ),
                    );
                }
                match c.rename_window(w, name) {
                    Ok(c) => c,
                    Err(e) => return self.done(id, IntentOutcome::Failed(e.to_string())),
                }
            }
            Intent::Split { pane, axis, .. } => {
                let Some(&p) = self.by_id.get(&pane.0) else {
                    return stale(self);
                };
                c.split_window(p, *axis == Axis::Horizontal)
            }
            Intent::ClosePane { pane, confirmed } => {
                let Some(&p) = self.by_id.get(&pane.0) else {
                    return stale(self);
                };
                if !confirmed {
                    return self.done(
                        id,
                        IntentOutcome::NeedsConfirm(
                            "Close this tmux pane and end the program in it?".into(),
                        ),
                    );
                }
                c.kill_pane(p)
            }
            Intent::FocusPane { pane } => {
                let Some(&p) = self.by_id.get(&pane.0) else {
                    return stale(self);
                };
                // A pane in another window: select that window first.
                if let Some(w) = self.model.pane(p).and_then(|x| x.window)
                    && self.model.current_window() != Some(w)
                {
                    let sw = c.select_window(w);
                    self.send(sw, Pending::Quiet);
                }
                self.commands.select_pane(p)
            }
            Intent::FocusDirection { .. } | Intent::CyclePane { .. } => match self.focus_after(i) {
                Some(p) => c.select_pane(p),
                None => return self.done(id, IntentOutcome::Applied { rev: self.rev }),
            },
            Intent::ResizePane { dir } => {
                let Some(p) = self.focused_tmux_pane(None) else {
                    return stale(self);
                };
                let d = match dir {
                    Dir::Left => Direction::Left,
                    Dir::Right => Direction::Right,
                    Dir::Up => Direction::Up,
                    Dir::Down => Direction::Down,
                };
                match c.resize_pane(p, d, RESIZE_STEP) {
                    Ok(c) => c,
                    Err(e) => return self.done(id, IntentOutcome::Failed(e.to_string())),
                }
            }
            Intent::ToggleZoom { tab } => {
                let Some(p) = self.focused_tmux_pane(Some(*tab)) else {
                    return stale(self);
                };
                c.toggle_zoom(p)
            }
            Intent::Equalize { tab } => {
                let Some(w) = self.tmux_window_of_tab(*tab) else {
                    return stale(self);
                };
                match self.even_layout(w) {
                    Some(l) => c.select_layout(w, l),
                    None => {
                        return self.done(
                            id,
                            IntentOutcome::Failed(
                                "tmux can only even out a window whose panes are all side by side or all stacked"
                                    .into(),
                            ),
                        );
                    }
                }
            }
            // Every other intent is in `unsupported`.
            _ => {
                return self.done(
                    id,
                    IntentOutcome::Failed("not available in tmux sessions".into()),
                );
            }
        };
        self.send(cmd, Pending::Intent { id });
    }

    /// `even-horizontal` / `even-vertical` when every pane of the window is
    /// in one row or one column (spec 11.3).
    fn even_layout(&self, window: u32) -> Option<NamedLayout> {
        let tree = self.model.window(window)?.tree.as_ref()?;
        fn uniform(t: &TreeSpec, h: bool) -> bool {
            match t {
                TreeSpec::Pane { .. } => true,
                TreeSpec::Split {
                    horizontal,
                    first,
                    second,
                    ..
                } => {
                    *horizontal == h
                        && matches!(**first, TreeSpec::Pane { .. })
                        && uniform(second, h)
                }
            }
        }
        match tree {
            TreeSpec::Pane { .. } => Some(NamedLayout::EvenHorizontal),
            TreeSpec::Split { horizontal, .. } => {
                if uniform(tree, *horizontal) {
                    Some(if *horizontal {
                        NamedLayout::EvenHorizontal
                    } else {
                        NamedLayout::EvenVertical
                    })
                } else {
                    None
                }
            }
        }
    }

    // ------------------------------------------------------------ receiving

    /// Bytes from tmux's standard output.
    pub fn feed(&mut self, bytes: &[u8]) {
        if self.phase == Phase::Over {
            return;
        }
        let notes = match self.parser.feed(bytes) {
            Ok(n) => n,
            Err(e) => return self.fail(e.to_string()),
        };
        for n in notes {
            if self.phase == Phase::Over {
                return;
            }
            match n {
                Notification::Reply {
                    error,
                    lines,
                    number: _,
                } => self.reply(error, lines),
                other => self.notification(&other),
            }
        }
        self.after_feed();
    }

    /// Housekeeping after a batch: relists and the document.
    fn after_feed(&mut self) {
        if self.phase == Phase::Over {
            return;
        }
        if self.dirty && self.phase == Phase::Live {
            self.dirty = false;
            self.build_doc();
        }
        // A shown pane without its screen (new, or recaptured after a
        // pause) needs current cursor and history first.
        if self
            .panes
            .values()
            .any(|s| (!s.seeded || s.gap) && !s.capturing)
        {
            self.relist_wanted = true;
        }
        if self.relist_wanted && !self.relist_in_flight && self.phase == Phase::Live {
            self.relist();
        }
    }

    fn relist(&mut self) {
        let Some(s) = self.model.attached_id() else {
            return;
        };
        self.relist_wanted = false;
        self.relist_in_flight = true;
        let w = self.commands.list_windows(s);
        self.send(w, Pending::Windows);
        let p = self.commands.list_panes(s);
        self.send(p, Pending::Panes);
    }

    fn reply(&mut self, error: bool, lines: Vec<Vec<u8>>) {
        let Some(p) = self.in_flight.pop_front() else {
            if self.phase == Phase::Startup {
                // Fact 1: the attach's own block.
                if error {
                    let why = lines
                        .first()
                        .map(|l| clip(&String::from_utf8_lossy(l), NOTICE_MAX))
                        .unwrap_or_default();
                    return self.fail(format!("tmux refused to attach: {why}"));
                }
                self.phase = Phase::Version;
                let v = self.commands.query_version();
                self.send(v, Pending::Version);
                for (c, p) in std::mem::take(&mut self.held) {
                    self.send(c, p);
                }
                return;
            }
            return self.fail("tmux sent a reply to no command".into());
        };
        match p {
            Pending::Version => self.version_reply(error, &lines),
            Pending::Sessions => {
                if error || self.model.load_sessions(&lines).is_err() {
                    return self.fail("tmux's session list could not be read".into());
                }
                let Target::Switch(name) = self.opts.target.clone() else {
                    return;
                };
                let found = self.model.sessions().find(|s| s.name == name).map(|s| s.id);
                match found {
                    Some(id) => {
                        self.phase = Phase::AwaitSession;
                        // Wait for `%session-changed` naming exactly this id.
                        self.switch_to = Some(id);
                        let c = self.commands.switch_client(id);
                        self.send(c, Pending::Switch);
                    }
                    None => self.fail("no tmux session has that name".into()),
                }
            }
            Pending::Switch => {
                if error {
                    self.fail("tmux could not switch to the session".into());
                }
            }
            Pending::Windows => {
                if error {
                    return self.fail("tmux's window list could not be read".into());
                }
                let Some(s) = self.model.attached_id() else {
                    return;
                };
                match self.model.load_windows(s, &lines) {
                    // The listing itself is current: only the document
                    // changes (no further listing for what it added).
                    Ok(_) => self.dirty = true,
                    Err(e) => self.fail(e.to_string()),
                }
            }
            Pending::Panes => {
                self.relist_in_flight = false;
                if error {
                    return self.fail("tmux's pane list could not be read".into());
                }
                if let Err(e) = self.model.load_panes(&lines) {
                    return self.fail(e.to_string());
                }
                if self.phase == Phase::Listing {
                    self.phase = Phase::Live;
                    self.build_doc();
                    if let Some(v) = self.commands.version() {
                        self.events.push(Event::Ready { version: v });
                    }
                } else {
                    self.dirty = true;
                    self.build_doc();
                }
                self.after_listing();
            }
            Pending::Capture { pane, gap } => {
                if error {
                    // The capture failed (fenced: whatever its length), most
                    // likely because the pane closed after the listing:
                    // only this pane is affected. List again so a closed
                    // pane leaves the document (`PaneGone`); one that is
                    // still there shows live output from here on rather
                    // than asking again (a pane that never captures would
                    // loop).
                    if let Some(s) = self.panes.get_mut(&pane) {
                        s.capturing = false;
                        s.seeded = true;
                        self.relist_wanted = true;
                    }
                    return;
                }
                self.captured(pane, gap, &lines);
            }
            Pending::Intent { id } => {
                let outcome = if error {
                    let why = lines
                        .first()
                        .map(|l| clip(&String::from_utf8_lossy(l), NOTICE_MAX))
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "tmux refused the command".into());
                    IntentOutcome::Failed(why)
                } else {
                    IntentOutcome::Applied { rev: self.rev }
                };
                self.done(id, outcome);
            }
            Pending::Quiet => {
                if error {
                    self.failed_quiet += 1;
                }
            }
        }
    }

    fn version_reply(&mut self, error: bool, lines: &[Vec<u8>]) {
        let v = if error {
            None
        } else {
            lines
                .first()
                .and_then(|l| std::str::from_utf8(l).ok())
                .and_then(TmuxVersion::parse)
        };
        let Some(v) = v else {
            return self.fail(facts::broken(
                facts::STREAM_ORDER,
                "display-message -p '#{version}' gave no version",
            ));
        };
        if !v.supported() {
            return self.fail(format!(
                "tmux {}.{} is too old: control mode needs tmux 3.2 or later (use the session daemon on this host instead)",
                v.major, v.minor
            ));
        }
        self.commands = Commands::new(Some(v));
        match self.opts.target.clone() {
            Target::Switch(_) => {
                self.phase = Phase::FindSession;
                let c = self.commands.list_sessions();
                self.send(c, Pending::Sessions);
            }
            Target::Attached => {
                if self.model.attached_id().is_some() {
                    self.start_listing();
                } else {
                    self.phase = Phase::AwaitSession;
                }
            }
        }
    }

    fn start_listing(&mut self) {
        self.phase = Phase::Listing;
        let c = self.commands.pause_after(self.opts.pause_after_s.max(1));
        self.send(c, Pending::Quiet);
        if let Some((cols, rows)) = self.size
            && let Ok(c) = self.commands.client_size(cols, rows)
        {
            self.send(c, Pending::Quiet);
        }
        self.relist();
    }

    fn notification(&mut self, n: &Notification) {
        match n {
            Notification::Output { pane, bytes }
            | Notification::ExtendedOutput { pane, bytes, .. } => self.output(*pane, bytes),
            Notification::Exit { reason } => {
                self.model.apply(n);
                self.end(reason.clone());
            }
            Notification::Message(t) | Notification::ConfigError(t) => {
                self.events.push(Event::Notice(clip(t, NOTICE_MAX)));
            }
            Notification::SessionChanged { session, .. } => {
                let ch = self.model.apply(n);
                match self.phase {
                    Phase::AwaitSession => {
                        if matches!(self.opts.target, Target::Switch(_))
                            && self.switch_to != Some(*session)
                        {
                            return;
                        }
                        // Fact 2: the session is known; list it once the
                        // version is known.
                        if self.commands.version().is_some() {
                            self.start_listing();
                        }
                    }
                    Phase::Live | Phase::Listing => {
                        // Another session now (a switch from elsewhere):
                        // forget the shown panes and list it.
                        self.changes(ch);
                        self.relist_wanted = true;
                        self.dirty = true;
                    }
                    _ => {}
                }
            }
            _ => {
                let ch = self.model.apply(n);
                self.changes(ch);
            }
        }
    }

    fn output(&mut self, pane: u32, bytes: &[u8]) {
        match self.panes.get(&pane) {
            Some(s) if s.seeded => {
                let id = s.id;
                self.events.push(Event::Output {
                    pane: id,
                    bytes: bytes.to_vec(),
                });
            }
            // Fact 12: before its capture's reply, a pane's output is
            // already in the capture.
            _ => self.dropped_output += 1,
        }
    }

    fn changes(&mut self, ch: Vec<Change>) {
        for c in ch {
            match c {
                Change::WindowAdded(_) | Change::PaneAdded(_) | Change::PaneMode(_) => {
                    self.relist_wanted = true;
                    self.dirty = true;
                }
                Change::Paused(p) => {
                    // Fact 11: resume at once; the gap is recaptured on
                    // `%continue`.
                    let c = self.commands.pane_output(p, PaneOutput::Continue);
                    self.send(c, Pending::Quiet);
                }
                Change::Continued(p) => {
                    if let Some(s) = self.panes.get_mut(&p) {
                        s.gap = true;
                        self.relist_wanted = true;
                    }
                }
                Change::Exited => {}
                Change::LimitReached => self.events.push(Event::Notice(
                    "tmux reported more windows or panes than this client keeps".into(),
                )),
                Change::SessionsChanged => {}
                _ => self.dirty = true,
            }
        }
    }

    /// Captures every shown pane that needs one (after a pane listing, so
    /// cursor, history size and mode are current).
    fn after_listing(&mut self) {
        let todo: Vec<(u32, bool)> = self
            .panes
            .iter()
            .filter(|(_, s)| (!s.seeded || s.gap) && !s.capturing)
            .map(|(p, s)| (*p, s.seeded && s.gap))
            .collect();
        for (p, gap) in todo {
            self.capture(p, gap);
        }
        // Mode changes.
        let modes: Vec<(PaneId, bool)> = self
            .panes
            .iter_mut()
            .filter_map(|(p, s)| {
                let now = self.model.pane(*p).is_some_and(|x| x.in_mode);
                (now != s.mode).then(|| {
                    s.mode = now;
                    (s.id, now)
                })
            })
            .collect();
        for (pane, active) in modes {
            self.events.push(Event::PaneMode { pane, active });
        }
    }

    /// `capture-pane` of the history (unless `gap`) and the screen
    /// (fact 8).
    fn capture(&mut self, pane: u32, gap: bool) {
        let Some(info) = self.model.pane(pane) else {
            return;
        };
        let rows = self.panes.get(&pane).map_or(info.rows, |s| s.rows).max(1);
        let history = if gap {
            0
        } else {
            info.history.min(self.opts.capture_history)
        };
        let start = -i32::try_from(history).unwrap_or(0);
        let end = i32::from(rows) - 1;
        let alternate = false;
        // A fresh random fence per capture: no pane can print it, so a
        // capture that fails early (the pane closed) is told from pane
        // text forging its terminator (`Expect::Fenced`).
        let mut fence = [0u8; 16];
        if getrandom::getrandom(&mut fence).is_err() {
            return self.fail("no random source for the capture fence".into());
        }
        match self
            .commands
            .capture_pane_fenced(pane, start, end, alternate, fence)
        {
            Ok((c, f)) => {
                if let Some(s) = self.panes.get_mut(&pane) {
                    s.capturing = true;
                    s.gap = false;
                }
                self.send(c, Pending::Capture { pane, gap });
                self.send(f, Pending::Quiet);
            }
            Err(_) => {
                if let Some(s) = self.panes.get_mut(&pane) {
                    s.seeded = true;
                }
            }
        }
    }

    fn captured(&mut self, pane: u32, gap: bool, lines: &[Vec<u8>]) {
        let Some(s) = self.panes.get_mut(&pane) else {
            return;
        };
        s.capturing = false;
        let id = s.id;
        let rows = usize::from(s.rows.max(1));
        let info = self.model.pane(pane);
        let (cx, cy) = info.map_or((0, 0), |p| p.cursor);
        let alternate = info.is_some_and(|p| p.alternate);
        let history = lines.len().saturating_sub(rows);
        let mut b: Vec<u8> = Vec::new();
        if gap {
            b.extend_from_slice(b"\x1b[0m\r\n\x1b[2m");
            b.extend_from_slice(GAP_MARKER.as_bytes());
            b.extend_from_slice(b"\x1b[0m");
            // Push the stale screen into the scrollback, then redraw.
            for _ in 0..rows {
                b.extend_from_slice(b"\r\n");
            }
            b.extend_from_slice(b"\x1b[H");
        }
        for (i, l) in lines.iter().enumerate() {
            if alternate && !gap && i == history {
                // History belongs to the normal screen; the visible rows
                // are the program's alternate screen.
                b.extend_from_slice(b"\x1b[?1049h\x1b[H");
            } else if i > 0 {
                b.extend_from_slice(b"\x1b[0m\r\n");
            }
            b.extend_from_slice(l);
        }
        b.extend_from_slice(b"\x1b[0m");
        b.extend_from_slice(
            format!("\x1b[{};{}H", u32::from(cy) + 1, u32::from(cx) + 1).as_bytes(),
        );
        s.seeded = true;
        self.events.push(if gap {
            Event::Gap { pane: id, bytes: b }
        } else {
            Event::Seed { pane: id, bytes: b }
        });
    }

    // ------------------------------------------------------------ documents

    /// Grid sizes of a window's panes: the layout's, except a zoomed
    /// window's active pane, which fills the window (fact 4).
    fn pane_sizes(&self, window: u32, tree: &TreeSpec) -> Vec<(u32, u16, u16)> {
        let mut v = Vec::new();
        tree_panes(tree, &mut v);
        let w = self.model.window(window);
        if let Some(w) = w
            && w.zoomed
            && let Some(active) = w.active_pane
        {
            let (cols, rows) = tree_size(tree);
            for p in &mut v {
                if p.0 == active {
                    p.1 = cols;
                    p.2 = rows;
                }
            }
        }
        v
    }

    fn node(&self, t: &TreeSpec) -> Option<Node> {
        Some(match t {
            TreeSpec::Pane { id, .. } => Node::Leaf(self.panes.get(id)?.id),
            TreeSpec::Split {
                horizontal,
                ratio,
                first,
                second,
            } => Node::Split {
                axis: if *horizontal {
                    Axis::Horizontal
                } else {
                    Axis::Vertical
                },
                ratio_bits: ratio.to_bits(),
                first: Box::new(self.node(first)?),
                second: Box::new(self.node(second)?),
            },
        })
    }

    /// Rebuilds the document from the model: panes appear and go, sizes
    /// change, and a new document is emitted when it differs (fact 6).
    fn build_doc(&mut self) {
        let Some(session) = self.model.attached_id() else {
            return;
        };
        let windows: Vec<(u32, Option<TreeSpec>, String, Option<u32>)> = self
            .model
            .windows()
            .iter()
            .filter(|w| w.session.is_none() || w.session == Some(session))
            .map(|w| (w.id, w.tree.clone(), w.name.clone(), w.active_pane))
            .collect();
        // The panes shown now, with sizes.
        let mut shown: BTreeMap<u32, (u16, u16)> = BTreeMap::new();
        let mut usable: Vec<(u32, TreeSpec, String, Option<u32>)> = Vec::new();
        for (w, tree, name, active) in windows {
            match tree {
                Some(t) => {
                    for (p, c, r) in self.pane_sizes(w, &t) {
                        shown.insert(p, (c, r));
                    }
                    usable.push((w, t, name, active));
                }
                None => {
                    if self.unusable_noted.insert(w) {
                        self.events.push(Event::Notice(format!(
                            "tmux window @{w} has a layout this client cannot show; it is left out"
                        )));
                    }
                }
            }
        }
        // Panes that appeared: announced only with a document that passes
        // validation, so a layout tmux sends that cannot be shown (too many
        // panes, tabs or levels) never makes panes (and their grids).
        let mut added: Vec<Event> = Vec::new();
        let mut new_panes: Vec<u32> = Vec::new();
        for (p, (cols, rows)) in &shown {
            if !self.panes.contains_key(p) {
                let id = PaneId(CorePane::next().0);
                self.panes.insert(
                    *p,
                    Shown {
                        id,
                        cols: *cols,
                        rows: *rows,
                        seeded: false,
                        capturing: false,
                        gap: false,
                        mode: false,
                    },
                );
                self.by_id.insert(id.0, *p);
                new_panes.push(*p);
                added.push(Event::PaneAdded {
                    pane: id,
                    tmux: *p,
                    cols: *cols,
                    rows: *rows,
                });
            }
        }
        // Sizes.
        for (p, (cols, rows)) in &shown {
            if let Some(s) = self.panes.get_mut(p)
                && (s.cols, s.rows) != (*cols, *rows)
            {
                s.cols = *cols;
                s.rows = *rows;
                self.events.push(Event::PaneResized {
                    pane: s.id,
                    cols: *cols,
                    rows: *rows,
                });
            }
        }
        let gone: Vec<u32> = self
            .panes
            .keys()
            .filter(|p| !shown.contains_key(p))
            .copied()
            .collect();
        // Tabs.
        for (w, ..) in &usable {
            self.tabs
                .entry(*w)
                .or_insert_with(|| TabId(CoreTab::next().0));
        }
        self.tabs.retain(|w, _| usable.iter().any(|u| u.0 == *w));
        let mut tabs = Vec::new();
        let mut facts = Vec::new();
        let mut size = (80u16, 24u16);
        let current = self.model.current_window();
        let mut active_tab = None;
        for (w, tree, name, active) in &usable {
            let Some(root) = self.node(tree) else {
                continue;
            };
            let panes = root.panes();
            let Some(first) = panes.first().copied() else {
                continue;
            };
            let focused = active
                .and_then(|a| self.panes.get(&a))
                .map(|s| s.id)
                .filter(|p| panes.contains(p))
                .unwrap_or(first);
            let zoomed = self
                .model
                .window(*w)
                .is_some_and(|x| x.zoomed)
                .then_some(focused);
            let tab = self.tabs[w];
            if Some(*w) == current || active_tab.is_none() {
                active_tab = Some(tab);
                size = tree_size(tree);
            }
            let name = clip(name, text::TITLE_MAX);
            tabs.push(TabDoc {
                id: tab,
                name: (!name.is_empty()).then_some(name),
                root,
                focused,
                zoomed,
                history: Vec::new(),
                bell: false,
                activity: false,
                progress: Progress::None,
            });
            for p in panes {
                facts.push(PaneFacts {
                    pane: p,
                    instance: Instance(1),
                    profile: None,
                    program: "tmux".into(),
                    integrated: false,
                    exited: None,
                    command_since_ms: None,
                    program_running: None,
                    monitor_activity: false,
                    monitor_silence_s: 0,
                });
            }
        }
        let name = self
            .session_name()
            .unwrap_or_else(|| session_name(&session.to_string()));
        if let Some(active_tab) = active_tab {
            let cols = size.0.clamp(1, 4096);
            let rows = size.1.clamp(1, 4096);
            let mut doc = LayoutDoc {
                rev: self.rev,
                daemon_now_ms: 0,
                session: self.opts.session,
                name,
                cols,
                rows,
                policy: SizePolicy::Fixed { cols, rows },
                tabs,
                active_tab,
                tray: Vec::new(),
                panes: facts,
            };
            match doc.validate(&Limits::default()) {
                Ok(()) => {
                    self.events.append(&mut added);
                    let changed = self.doc.as_ref().is_none_or(|d| {
                        let mut a = d.clone();
                        a.rev = doc.rev;
                        a != doc
                    });
                    if changed {
                        self.rev += 1;
                        doc.rev = self.rev;
                        self.doc = Some(doc.clone());
                        self.events.push(Event::Layout(doc));
                    }
                }
                Err(e) => {
                    for p in new_panes {
                        if let Some(s) = self.panes.remove(&p) {
                            self.by_id.remove(&s.id.0);
                        }
                    }
                    self.events.push(Event::Notice(clip(
                        &format!("tmux's layout cannot be shown: {e}"),
                        NOTICE_MAX,
                    )));
                    return;
                }
            }
        }
        self.events.append(&mut added);
        for p in gone {
            if let Some(s) = self.panes.remove(&p) {
                self.by_id.remove(&s.id.0);
                self.events.push(Event::PaneGone { pane: s.id });
            }
        }
    }
}
