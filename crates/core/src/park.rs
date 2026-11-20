//! Parked panes: the window's tray model, task states, the preview text
//! and the Ctrl+Z rule (`docs/specs/background-tasks.md` sections
//! 2 to 5 and 8).
//!
//! A parked pane keeps its [`PaneId`] and its whole pane state; it is a
//! leaf of no split tree, and the [`Tray`] names it. The tray belongs to
//! the window's layout model (next to its tabs, keyed by pane id), so a
//! later session daemon snapshots it with the tabs; nothing here is widget
//! state. Drawing is in [`crate::tray`].

use std::time::{Duration, Instant};

use crabitty_vt_core::Terminal;
use crabitty_vt_core::grid::RowId;

use crate::layout::{PaneId, TabId};

/// Most parked tasks per window (spec 3; our choice).
pub const MAX_PARKED: usize = 16;
/// Previews are re-read at most this often per pane (4 Hz; spec 4.2).
pub const PREVIEW_INTERVAL: Duration = Duration::from_millis(250);
/// Rows examined for a preview (spec 4.2).
pub const PREVIEW_SCAN_ROWS: u64 = 64;
/// A preview line is cut at this many characters.
pub const PREVIEW_LINE_MAX_CHARS: usize = 256;
/// Smallest and largest `parking.preview_rows`.
pub const PREVIEW_ROWS_RANGE: (u16, u16) = (1, 20);
/// A second Ctrl+Z within this time of one that parked undoes the park and
/// is delivered (spec 8).
pub const CTRL_Z_DOUBLE: Duration = Duration::from_secs(1);
/// Card titles are cut at this many characters before drawing.
pub const TITLE_MAX_CHARS: usize = 128;

/// What a parked task is doing (spec 4.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskState {
    /// A command runs, or the pane has no shell integration and its
    /// program is alive.
    Running,
    /// A command finished (OSC 133 D) while parked or before.
    Done {
        /// Its exit status, when the shell sent one.
        exit: Option<i32>,
    },
    /// Parked at a prompt (nothing ran since).
    Idle,
    /// The pane's program exited.
    Ended {
        /// Exit code.
        code: Option<i32>,
        /// Terminating signal (Unix).
        signal: Option<i32>,
    },
}

impl TaskState {
    /// Whether the task still works (notices fire when it stops).
    pub fn is_running(self) -> bool {
        self == Self::Running
    }

    /// The right-hand status text of a card (`elapsed` for running ones).
    pub fn label(self, elapsed: Duration) -> String {
        match self {
            Self::Running => format!("running {}", elapsed_label(elapsed)),
            Self::Done { exit: Some(0) } => "done · exit 0".into(),
            Self::Done { exit: Some(c) } => format!("failed · exit {c}"),
            Self::Done { exit: None } => "done".into(),
            Self::Idle => "idle".into(),
            Self::Ended {
                signal: Some(s), ..
            } => format!("ended · signal {s}"),
            Self::Ended { code: Some(c), .. } => format!("ended · exit {c}"),
            Self::Ended { .. } => "ended".into(),
        }
    }
}

/// `2:14` under an hour, then `1h 02m` (spec 4.1).
pub fn elapsed_label(d: Duration) -> String {
    let s = d.as_secs();
    if s < 3600 {
        format!("{}:{:02}", s / 60, s % 60)
    } else {
        format!("{}h {:02}m", s / 3600, s % 3600 / 60)
    }
}

/// One parked pane.
#[derive(Clone, Debug, PartialEq)]
pub struct ParkedTask {
    /// The pane (its state stays in the window's pane map).
    pub pane: PaneId,
    /// The tab it was parked from (command records, notices).
    pub from_tab: TabId,
    /// When it was parked.
    pub parked_at: Instant,
    /// When the running command started (OSC 133 C), else `parked_at`.
    pub started: Instant,
    /// State.
    pub state: TaskState,
    /// It rang the bell while parked.
    pub bell: bool,
    /// It printed since the user last looked at the tray.
    pub activity: bool,
    /// It finished or ended and the user has not looked since.
    pub unseen: bool,
    /// The card's title (sanitised).
    pub title: String,
    /// The preview lines, oldest first.
    pub preview: Vec<String>,
    /// When the preview was last read.
    pub preview_at: Option<Instant>,
    /// Output arrived since the preview was read.
    pub preview_stale: bool,
}

impl ParkedTask {
    /// A task for `pane`, parked now from `from_tab`.
    pub fn new(pane: PaneId, from_tab: TabId, now: Instant, state: TaskState) -> Self {
        Self {
            pane,
            from_tab,
            parked_at: now,
            started: now,
            state,
            bell: false,
            activity: false,
            unseen: false,
            title: String::new(),
            preview: Vec::new(),
            preview_at: None,
            preview_stale: true,
        }
    }

    /// The card's right-hand status text at `now`.
    pub fn status(&self, now: Instant) -> String {
        self.state
            .label(now.saturating_duration_since(self.started))
    }
}

/// Which task an action names (spec 5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TaskSelector {
    /// No argument: the only task, else the picker.
    Only,
    /// `N`: the N-th in tray order (1-based, oldest first).
    Position(u16),
    /// `last`: the most recently parked.
    Last,
    /// `id=K`: pane id K.
    Id(u64),
}

impl TaskSelector {
    /// Parses an action argument (`None` → [`TaskSelector::Only`]).
    pub fn parse(arg: Option<&str>) -> Option<Self> {
        let Some(a) = arg else {
            return Some(Self::Only);
        };
        let digits =
            |s: &str| !s.is_empty() && s.len() <= 20 && s.bytes().all(|b| b.is_ascii_digit());
        if a == "last" {
            Some(Self::Last)
        } else if let Some(k) = a.strip_prefix("id=") {
            digits(k).then(|| k.parse().ok().map(Self::Id)).flatten()
        } else if digits(a) && a.len() <= 5 {
            a.parse::<u16>()
                .ok()
                .filter(|n| *n >= 1)
                .map(Self::Position)
        } else {
            None
        }
    }
}

/// Why a tray operation did not happen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayError {
    /// The tray holds [`MAX_PARKED`] tasks.
    Full,
    /// No task matches.
    NoTask,
    /// Several tasks and no argument: the caller opens the picker.
    Ambiguous,
}

impl std::fmt::Display for TrayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Full => write!(
                f,
                "The tray holds at most {MAX_PARKED} parked tasks. Restore or dismiss one first."
            ),
            Self::NoTask => f.write_str("no such parked task"),
            Self::Ambiguous => f.write_str("several parked tasks: choose one"),
        }
    }
}

/// A window's parked tasks, oldest first, and whether the band is
/// expanded.
#[derive(Clone, Debug, PartialEq)]
pub struct Tray {
    tasks: Vec<ParkedTask>,
    /// Expanded (previews) or collapsed (titles only); per window, not
    /// saved.
    pub expanded: bool,
}

impl Default for Tray {
    fn default() -> Self {
        Self {
            tasks: Vec::new(),
            expanded: true,
        }
    }
}

impl Tray {
    /// Tasks in tray order.
    pub fn tasks(&self) -> &[ParkedTask] {
        &self.tasks
    }

    /// Number of tasks.
    pub fn len(&self) -> usize {
        self.tasks.len()
    }

    /// No tasks.
    pub fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }

    /// [`MAX_PARKED`] tasks.
    pub fn is_full(&self) -> bool {
        self.tasks.len() >= MAX_PARKED
    }

    /// Whether `pane` is parked here.
    pub fn contains(&self, pane: PaneId) -> bool {
        self.tasks.iter().any(|t| t.pane == pane)
    }

    /// The parked panes, in tray order.
    pub fn panes(&self) -> Vec<PaneId> {
        self.tasks.iter().map(|t| t.pane).collect()
    }

    /// A task by pane.
    pub fn get(&self, pane: PaneId) -> Option<&ParkedTask> {
        self.tasks.iter().find(|t| t.pane == pane)
    }

    /// A task by pane, mutable.
    pub fn get_mut(&mut self, pane: PaneId) -> Option<&mut ParkedTask> {
        self.tasks.iter_mut().find(|t| t.pane == pane)
    }

    /// Every task, mutable.
    pub fn tasks_mut(&mut self) -> impl Iterator<Item = &mut ParkedTask> {
        self.tasks.iter_mut()
    }

    /// Adds a task at the end; refused when full.
    pub fn push(&mut self, task: ParkedTask) -> Result<(), TrayError> {
        if self.is_full() {
            return Err(TrayError::Full);
        }
        self.tasks.push(task);
        Ok(())
    }

    /// Takes a task out.
    pub fn remove(&mut self, pane: PaneId) -> Option<ParkedTask> {
        let i = self.tasks.iter().position(|t| t.pane == pane)?;
        Some(self.tasks.remove(i))
    }

    /// The pane a selector names.
    pub fn resolve(&self, sel: TaskSelector) -> Result<PaneId, TrayError> {
        match sel {
            TaskSelector::Only => match self.tasks.as_slice() {
                [only] => Ok(only.pane),
                [] => Err(TrayError::NoTask),
                _ => Err(TrayError::Ambiguous),
            },
            TaskSelector::Position(n) => self
                .tasks
                .get(usize::from(n).wrapping_sub(1))
                .map(|t| t.pane)
                .ok_or(TrayError::NoTask),
            TaskSelector::Last => self
                .tasks
                .iter()
                .max_by_key(|t| t.parked_at)
                .map(|t| t.pane)
                .ok_or(TrayError::NoTask),
            TaskSelector::Id(k) => self
                .tasks
                .iter()
                .find(|t| t.pane.0 == k)
                .map(|t| t.pane)
                .ok_or(TrayError::NoTask),
        }
    }

    /// Marks every task seen (the user looked at the tray).
    pub fn mark_seen(&mut self) {
        for t in &mut self.tasks {
            t.unseen = false;
            t.activity = false;
            t.bell = false;
        }
    }
}

/// The last `rows` non-blank lines at or above the cursor (spec 4.2):
/// active area first, then the newest scrollback, at most
/// [`PREVIEW_SCAN_ROWS`] rows examined, oldest first in the result. Rows a
/// soft wrap joined are one line (so a wrapped command line does not show
/// its tail as a line of its own); each line without trailing blanks and
/// control characters, cut at [`PREVIEW_LINE_MAX_CHARS`]. On the alternate
/// screen the same walk stays inside the screen. Call under the pane's
/// lock.
pub fn preview_lines(t: &Terminal, rows: usize) -> Vec<String> {
    let g = t.grid();
    let cursor = g.active_row_id(t.cursor().row).0;
    let oldest = g.oldest_row_id().0;
    let stop = cursor.saturating_sub(PREVIEW_SCAN_ROWS - 1).max(oldest);
    let mut out = Vec::with_capacity(rows);
    // The rows of the logical line being assembled, bottom up.
    let mut tail = String::new();
    let mut r = cursor;
    loop {
        if out.len() >= rows {
            break;
        }
        let text = g
            .row_by_id(RowId(r))
            .map(|row| row.text())
            .unwrap_or_default();
        // The row above wraps into this one: keep collecting.
        let continued = r > stop
            && g.row_by_id(RowId(r - 1))
                .is_some_and(|above| above.wrapped());
        if continued {
            tail.insert_str(0, &text);
        } else {
            let line: String = format!("{text}{tail}")
                .trim_end()
                .chars()
                .filter(|c| !c.is_control())
                .take(PREVIEW_LINE_MAX_CHARS)
                .collect();
            tail.clear();
            if !line.trim().is_empty() {
                out.push(line);
            }
        }
        if r <= stop {
            break;
        }
        r -= 1;
    }
    out.reverse();
    out
}

/// What decides a Ctrl+Z (spec 8).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CtrlZFacts {
    /// `parking.ctrl_z`.
    pub enabled: bool,
    /// The previous Ctrl+Z parked a pane less than [`CTRL_Z_DOUBLE`] ago
    /// and focus is still on its replacement.
    pub double: bool,
    /// Shell integration was injected into the pane.
    pub integrated: bool,
    /// The alternate screen is active.
    pub alternate_screen: bool,
    /// Mouse tracking is on.
    pub mouse_tracking: bool,
    /// A keyboard protocol is on (kitty flags or modifyOtherKeys).
    pub keyboard_protocol: bool,
    /// Application cursor keys (DECCKM).
    pub application_cursor: bool,
    /// Shell integration reports a running command (last mark C).
    pub command_running: bool,
    /// The tray is full.
    pub tray_full: bool,
}

/// The outcome of [`ctrl_z_decision`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CtrlZ {
    /// Pass the key to the program unchanged.
    Pass,
    /// Pass it, and say the tray is full.
    PassFull,
    /// Park the pane; the program does not see the key.
    Park,
    /// Undo the park that the previous Ctrl+Z did, then pass the key.
    Undo,
}

/// The table of spec 8, first match wins.
pub fn ctrl_z_decision(f: CtrlZFacts) -> CtrlZ {
    if !f.enabled {
        CtrlZ::Pass
    } else if f.double {
        CtrlZ::Undo
    } else if !f.integrated
        || f.alternate_screen
        || f.mouse_tracking
        || f.keyboard_protocol
        || f.application_cursor
        || !f.command_running
    {
        CtrlZ::Pass
    } else if f.tray_full {
        CtrlZ::PassFull
    } else {
        CtrlZ::Park
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(id: u64, at: Instant) -> ParkedTask {
        ParkedTask::new(PaneId(id), TabId(1), at, TaskState::Running)
    }

    #[test]
    fn tray_order_selectors_and_limit() {
        let t0 = Instant::now();
        let mut tray = Tray::default();
        assert_eq!(tray.resolve(TaskSelector::Only), Err(TrayError::NoTask));
        tray.push(task(10, t0)).unwrap();
        assert_eq!(tray.resolve(TaskSelector::Only), Ok(PaneId(10)));
        tray.push(task(11, t0 + Duration::from_secs(1))).unwrap();
        assert_eq!(tray.resolve(TaskSelector::Only), Err(TrayError::Ambiguous));
        assert_eq!(tray.resolve(TaskSelector::Position(1)), Ok(PaneId(10)));
        assert_eq!(tray.resolve(TaskSelector::Position(2)), Ok(PaneId(11)));
        assert_eq!(
            tray.resolve(TaskSelector::Position(3)),
            Err(TrayError::NoTask)
        );
        assert_eq!(tray.resolve(TaskSelector::Last), Ok(PaneId(11)));
        assert_eq!(tray.resolve(TaskSelector::Id(10)), Ok(PaneId(10)));
        assert_eq!(tray.resolve(TaskSelector::Id(99)), Err(TrayError::NoTask));
        for i in 2..MAX_PARKED as u64 {
            tray.push(task(100 + i, t0)).unwrap();
        }
        assert!(tray.is_full());
        assert_eq!(tray.push(task(999, t0)), Err(TrayError::Full));
        assert_eq!(tray.len(), MAX_PARKED);
        assert!(tray.remove(PaneId(10)).is_some());
        assert!(!tray.contains(PaneId(10)));
        assert_eq!(tray.resolve(TaskSelector::Position(1)), Ok(PaneId(11)));
    }

    #[test]
    fn selector_arguments() {
        assert_eq!(TaskSelector::parse(None), Some(TaskSelector::Only));
        assert_eq!(TaskSelector::parse(Some("last")), Some(TaskSelector::Last));
        assert_eq!(
            TaskSelector::parse(Some("3")),
            Some(TaskSelector::Position(3))
        );
        assert_eq!(
            TaskSelector::parse(Some("id=42")),
            Some(TaskSelector::Id(42))
        );
        for bad in ["0", "-1", "x", "id=", "id=x", "123456", "", "1.5", "last "] {
            assert_eq!(TaskSelector::parse(Some(bad)), None, "{bad:?}");
        }
    }

    #[test]
    fn state_labels() {
        let d = Duration::from_secs(134);
        assert_eq!(TaskState::Running.label(d), "running 2:14");
        assert_eq!(
            TaskState::Running.label(Duration::from_secs(3 * 3600 + 120)),
            "running 3h 02m"
        );
        assert_eq!(TaskState::Done { exit: Some(0) }.label(d), "done · exit 0");
        assert_eq!(
            TaskState::Done { exit: Some(2) }.label(d),
            "failed · exit 2"
        );
        assert_eq!(TaskState::Idle.label(d), "idle");
        assert_eq!(
            TaskState::Ended {
                code: None,
                signal: Some(9)
            }
            .label(d),
            "ended · signal 9"
        );
        assert_eq!(
            TaskState::Ended {
                code: Some(0),
                signal: None
            }
            .label(d),
            "ended · exit 0"
        );
    }

    /// The Ctrl+Z rule table (spec 8): running command vs prompt vs
    /// full-screen program vs double press.
    #[test]
    fn ctrl_z_rule_table() {
        // On by default: a plain Ctrl+Z on a running command parks.
        assert!(crabitty_config::Config::default().parking.ctrl_z);
        let running = CtrlZFacts {
            enabled: crabitty_config::Config::default().parking.ctrl_z,
            integrated: true,
            command_running: true,
            ..CtrlZFacts::default()
        };
        let cases: &[(&str, CtrlZFacts, CtrlZ)] = &[
            ("running command", running, CtrlZ::Park),
            (
                "setting off",
                CtrlZFacts {
                    enabled: false,
                    ..running
                },
                CtrlZ::Pass,
            ),
            (
                "at a prompt",
                CtrlZFacts {
                    command_running: false,
                    ..running
                },
                CtrlZ::Pass,
            ),
            (
                "no shell integration",
                CtrlZFacts {
                    integrated: false,
                    ..running
                },
                CtrlZ::Pass,
            ),
            (
                "full-screen program",
                CtrlZFacts {
                    alternate_screen: true,
                    ..running
                },
                CtrlZ::Pass,
            ),
            (
                "mouse tracking",
                CtrlZFacts {
                    mouse_tracking: true,
                    ..running
                },
                CtrlZ::Pass,
            ),
            (
                "keyboard protocol",
                CtrlZFacts {
                    keyboard_protocol: true,
                    ..running
                },
                CtrlZ::Pass,
            ),
            (
                "application cursor keys",
                CtrlZFacts {
                    application_cursor: true,
                    ..running
                },
                CtrlZ::Pass,
            ),
            (
                "tray full",
                CtrlZFacts {
                    tray_full: true,
                    ..running
                },
                CtrlZ::PassFull,
            ),
            (
                "double press",
                CtrlZFacts {
                    double: true,
                    command_running: false,
                    ..running
                },
                CtrlZ::Undo,
            ),
            (
                "double press with the setting off",
                CtrlZFacts {
                    double: true,
                    enabled: false,
                    ..running
                },
                CtrlZ::Pass,
            ),
        ];
        for (name, facts, want) in cases {
            assert_eq!(ctrl_z_decision(*facts), *want, "{name}");
        }
    }

    #[test]
    fn preview_takes_the_last_non_blank_rows_at_or_above_the_cursor() {
        use crabitty_vt_core::{Config, Size};
        let mut t = Terminal::new(Config {
            size: Size::new(20, 4),
            ..Config::default()
        });
        assert!(preview_lines(&t, 3).is_empty());
        for i in 1..=6 {
            t.advance(format!("line {i}\r\n").as_bytes());
        }
        // Cursor on an empty row below "line 6"; lines 3 and 4 are in the
        // scrollback by now.
        assert_eq!(preview_lines(&t, 3), ["line 4", "line 5", "line 6"]);
        assert_eq!(preview_lines(&t, 1), ["line 6"]);
        t.advance(b"\r\n\r\npartial\x1b[31m red");
        assert_eq!(preview_lines(&t, 2), ["line 6", "partial red"]);
        // A soft-wrapped line is one preview line, not its tail.
        t.advance(b"\r\n0123456789abcdefghijKLMNO\r\n");
        assert_eq!(
            preview_lines(&t, 2),
            ["partial red", "0123456789abcdefghijKLMNO"]
        );
        // Long lines are cut.
        let mut wide = Terminal::new(Config {
            size: Size::new(400, 2),
            ..Config::default()
        });
        wide.advance("x".repeat(300).as_bytes());
        assert_eq!(
            preview_lines(&wide, 1)[0].chars().count(),
            PREVIEW_LINE_MAX_CHARS
        );
    }
}
