//! Layout intents (spec 5.6). Complete (WP-0).
//!
//! A client never edits a session's layout: it sends an [`Intent`] naming
//! the layout `rev` it saw; the daemon validates and applies it with
//! `core::session_layout::SessionLayout::apply` and broadcasts the new
//! document. Each intent maps to the Phase 3/4 action of the same name.
//!
//! Ids in an intent are wire ids on the wire. Inside one process
//! (`core::session::SessionLink::send_intent`) they carry that process's
//! `core::layout` ids, and the link maps them to wire ids before sending
//! (on the daemon the two are the same).

use serde::{Deserialize, Serialize};

use crate::ids::{PaneId, TabId};

/// Split axis; as `core::layout::Axis` (`Horizontal`: side by side).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Axis {
    /// Children side by side (a vertical divider).
    Horizontal,
    /// Children stacked (a horizontal divider).
    Vertical,
}

/// A direction; as `core::layout::Direction`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Dir {
    /// Towards column 0.
    Left,
    /// Towards the last column.
    Right,
    /// Towards row 0.
    Up,
    /// Towards the last row.
    Down,
}

/// Why a pane is parked (background-tasks spec 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ParkReason {
    /// The `park_pane` action.
    User,
    /// Ctrl+Z parking (`park::ctrl_z_decision` on the client).
    CtrlZ,
}

/// Which parked task to restore. The "only one, else a picker" rule is
/// resolved by the client before sending.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TaskSelector {
    /// The most recently parked task.
    Last,
    /// Position in the tray, 1-based from the oldest (as
    /// `core::park::TaskSelector::Position`).
    Position(u16),
    /// The task of this pane.
    Pane(PaneId),
}

/// Where a restored task goes: the three forms of the `restore_parked`
/// action (background-tasks spec 5), with that action's rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RestoreHow {
    /// In place of the focused pane, which is parked in its turn (the two
    /// swap; no pane closes).
    Replace,
    /// Beside the focused pane, along its longer side as seen on screen;
    /// when that does not fit, along the other side, then as a new tab.
    /// An older daemon splits side by side.
    Split,
    /// As a new tab.
    Tab,
}

/// Session sizing policy (spec 5.4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SizePolicy {
    /// Minimum over the attached read-write following clients.
    #[default]
    Smallest,
    /// The read-write client that most recently sent input or gained focus.
    Active,
    /// Maximum over the attached read-write following clients.
    Largest,
    /// Fixed size, for scripted and test sessions.
    Fixed {
        /// Columns.
        cols: u16,
        /// Rows.
        rows: u16,
    },
}

impl SizePolicy {
    /// Parses the command-line and config form: `smallest`, `active`,
    /// `largest`, `fixed:COLSxROWS` (each 1 to 4096).
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "smallest" => Some(Self::Smallest),
            "active" => Some(Self::Active),
            "largest" => Some(Self::Largest),
            _ => {
                let (c, r) = s.strip_prefix("fixed:")?.split_once('x')?;
                let (cols, rows) = (c.parse::<u16>().ok()?, r.parse::<u16>().ok()?);
                ((1..=4096).contains(&cols) && (1..=4096).contains(&rows))
                    .then_some(Self::Fixed { cols, rows })
            }
        }
    }
}

impl std::fmt::Display for SizePolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Smallest => f.write_str("smallest"),
            Self::Active => f.write_str("active"),
            Self::Largest => f.write_str("largest"),
            Self::Fixed { cols, rows } => write!(f, "fixed:{cols}x{rows}"),
        }
    }
}

/// What to run in a new pane. `None` fields take the defaults (the default
/// profile, the inherited or home directory, the profile's command).
/// Strings are capped as in [`crate::text`] (`profile` a name, `cwd` a
/// path, `argv` at most [`crate::text::ARGV_MAX`] elements of
/// [`crate::text::ARG_MAX`] bytes).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Launch {
    /// Profile name.
    pub profile: Option<String>,
    /// Working directory on the daemon's host.
    pub cwd: Option<String>,
    /// Program and arguments, run without a shell.
    pub argv: Option<Vec<String>>,
}

/// One layout intent (spec 5.6).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Intent {
    /// `new_tab`.
    NewTab(Launch),
    /// `close_tab`; `confirmed = false` may be answered `NeedsConfirm`.
    CloseTab {
        /// Tab.
        tab: TabId,
        /// The user confirmed.
        confirmed: bool,
    },
    /// `goto_tab`.
    GotoTab {
        /// Tab.
        tab: TabId,
    },
    /// `move_tab`.
    MoveTab {
        /// Tab.
        tab: TabId,
        /// New 0-based position (clamped).
        index: u16,
    },
    /// `rename_tab`; `None` removes the override.
    RenameTab {
        /// Tab.
        tab: TabId,
        /// Name override (a title, at most 1 KiB).
        name: Option<String>,
    },
    /// `duplicate_tab`.
    DuplicateTab {
        /// Tab.
        tab: TabId,
    },
    /// `split_right` / `split_down`.
    Split {
        /// Pane to split.
        pane: PaneId,
        /// Axis.
        axis: Axis,
        /// What runs in the new pane (defaults inherit from `pane`).
        launch: Launch,
    },
    /// `close_pane`; `confirmed = false` may be answered `NeedsConfirm`.
    ClosePane {
        /// Pane.
        pane: PaneId,
        /// The user confirmed.
        confirmed: bool,
    },
    /// Focus a pane (mouse press, pickers).
    FocusPane {
        /// Pane.
        pane: PaneId,
    },
    /// `focus_pane:<dir>`, on the daemon's cell layout.
    FocusDirection {
        /// Direction.
        dir: Dir,
    },
    /// `next_pane` / `previous_pane`.
    CyclePane {
        /// Forward.
        forward: bool,
    },
    /// `resize_pane:<dir>`: the divider moves by one cell.
    ResizePane {
        /// Direction.
        dir: Dir,
    },
    /// A divider dragged to cell `pos` along the split's axis (session
    /// cells, spec 5.3).
    DragDivider {
        /// Tab.
        tab: TabId,
        /// Path from the root (`false` first, `true` second child) to the
        /// split whose divider moves; as `core::layout::SplitPath`.
        path: Vec<bool>,
        /// The divider's leading edge in session cells.
        pos: u16,
    },
    /// `equalize_splits`.
    Equalize {
        /// Tab.
        tab: TabId,
    },
    /// `toggle_zoom`.
    ToggleZoom {
        /// Tab.
        tab: TabId,
    },
    /// `park_pane` or Ctrl+Z parking.
    Park {
        /// Pane.
        pane: PaneId,
        /// Why.
        reason: ParkReason,
    },
    /// `restore_parked`.
    RestoreParked {
        /// Which task.
        selector: TaskSelector,
        /// Where it goes.
        how: RestoreHow,
    },
    /// `dismiss_parked`.
    DismissParked {
        /// Pane of the task.
        pane: PaneId,
    },
    /// The Ctrl+Z double press: undo the park just made.
    UndoPark {
        /// Pane of the task.
        pane: PaneId,
    },
    /// Mark every tray card seen (the band was looked at).
    ToggleTraySeen,
    /// `job_foreground` / `job_background` (background-tasks 7: typed only
    /// when the shell reported an empty prompt).
    Job {
        /// Pane.
        pane: PaneId,
        /// Job number (`%N`).
        number: u16,
        /// `bg` (else `fg`).
        background: bool,
    },
    /// Respawn a held, ended pane's program.
    RespawnPane {
        /// Pane.
        pane: PaneId,
    },
    /// Rename the session (spec 8.2's name rule).
    RenameSession {
        /// New name.
        name: String,
    },
    /// Change the session's size policy.
    SetSizePolicy {
        /// Policy.
        policy: SizePolicy,
    },
    /// `monitor_activity` / `monitor_silence:<s>` (spec 12.2);
    /// `silence_s = 0` turns silence monitoring off.
    SetMonitor {
        /// Pane.
        pane: PaneId,
        /// Raise `activity`.
        activity: bool,
        /// Raise `silence` after this many quiet seconds.
        silence_s: u32,
    },
    /// `pane_to_tab` (feature `PANE_MOVES`): the pane leaves its split and
    /// becomes a tab of its own, where new tabs go. Refused when it is the
    /// only pane of its tab. The program keeps running; the id stays.
    PaneToTab {
        /// Pane.
        pane: PaneId,
    },
    /// `move_pane_to_tab` (feature `PANE_MOVES`): the pane leaves its tab
    /// and becomes a split in another tab of the same session.
    JoinPane {
        /// Pane.
        pane: PaneId,
        /// The tab it joins.
        tab: TabId,
        /// The pane of `tab` it is put beside; `None`: that tab's focused
        /// pane.
        beside: Option<PaneId>,
        /// The split's axis; `None`: along the longer side of `beside`.
        axis: Option<Axis>,
    },
    /// `swap_pane:<dir>` (feature `PANE_MOVES`): the pane changes places
    /// with its neighbour in that direction; sizes stay.
    SwapPane {
        /// Pane.
        pane: PaneId,
        /// Direction of the neighbour.
        dir: Dir,
    },
}

/// The daemon's answer to an intent (spec 5.6).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum IntentOutcome {
    /// Applied; the new layout document has this `rev`.
    Applied {
        /// New revision.
        rev: u64,
    },
    /// A program or parked task is running: ask the user (this text, at
    /// most 4 KiB) and resend with `confirmed = true`.
    NeedsConfirm(String),
    /// An id in the intent no longer exists: re-read the layout.
    Stale,
    /// Refused for this client's role or rights: a read-only client, or
    /// an intent that takes an admin (renaming the session, its size
    /// policy) from a client that is not one.
    Forbidden,
    /// Over the 50 intents per second rate.
    Limited,
    /// Refused for another reason (at most 4 KiB, shown to the user):
    /// a limit of spec 4.5, an invalid name, a tmux session's unsupported
    /// feature.
    Failed(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_policy_text_round_trips() {
        for p in [
            SizePolicy::Smallest,
            SizePolicy::Active,
            SizePolicy::Largest,
            SizePolicy::Fixed { cols: 80, rows: 24 },
        ] {
            assert_eq!(SizePolicy::parse(&p.to_string()), Some(p));
        }
        for bad in [
            "",
            "fixed:",
            "fixed:0x24",
            "fixed:80x",
            "fixed:5000x10",
            "tiny",
        ] {
            assert_eq!(SizePolicy::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn intents_round_trip_through_postcard() {
        let all = [
            Intent::NewTab(Launch {
                profile: Some("p".into()),
                cwd: Some("/srv".into()),
                argv: Some(vec!["top".into()]),
            }),
            Intent::CloseTab {
                tab: TabId(1),
                confirmed: true,
            },
            Intent::GotoTab { tab: TabId(2) },
            Intent::MoveTab {
                tab: TabId(2),
                index: 0,
            },
            Intent::RenameTab {
                tab: TabId(2),
                name: None,
            },
            Intent::DuplicateTab { tab: TabId(2) },
            Intent::Split {
                pane: PaneId(3),
                axis: Axis::Vertical,
                launch: Launch::default(),
            },
            Intent::ClosePane {
                pane: PaneId(3),
                confirmed: false,
            },
            Intent::FocusPane { pane: PaneId(3) },
            Intent::FocusDirection { dir: Dir::Left },
            Intent::CyclePane { forward: true },
            Intent::ResizePane { dir: Dir::Down },
            Intent::DragDivider {
                tab: TabId(1),
                path: vec![true, false],
                pos: 40,
            },
            Intent::Equalize { tab: TabId(1) },
            Intent::ToggleZoom { tab: TabId(1) },
            Intent::Park {
                pane: PaneId(3),
                reason: ParkReason::CtrlZ,
            },
            Intent::RestoreParked {
                selector: TaskSelector::Position(2),
                how: RestoreHow::Split,
            },
            Intent::DismissParked { pane: PaneId(4) },
            Intent::UndoPark { pane: PaneId(4) },
            Intent::ToggleTraySeen,
            Intent::Job {
                pane: PaneId(3),
                number: 2,
                background: true,
            },
            Intent::RespawnPane { pane: PaneId(3) },
            Intent::RenameSession { name: "w".into() },
            Intent::SetSizePolicy {
                policy: SizePolicy::Fixed { cols: 1, rows: 2 },
            },
            Intent::SetMonitor {
                pane: PaneId(3),
                activity: true,
                silence_s: 30,
            },
            Intent::PaneToTab { pane: PaneId(3) },
            Intent::JoinPane {
                pane: PaneId(3),
                tab: TabId(2),
                beside: None,
                axis: None,
            },
            Intent::JoinPane {
                pane: PaneId(3),
                tab: TabId(2),
                beside: Some(PaneId(4)),
                axis: Some(Axis::Horizontal),
            },
            Intent::SwapPane {
                pane: PaneId(3),
                dir: Dir::Up,
            },
        ];
        // Broken, this shows a pane move read back as another request:
        // the three are the last variants, in the wire's order.
        assert_eq!(
            postcard::to_stdvec(&Intent::PaneToTab { pane: PaneId(3) }).unwrap(),
            [25, 3]
        );
        assert_eq!(
            postcard::to_stdvec(&Intent::SwapPane {
                pane: PaneId(3),
                dir: Dir::Up,
            })
            .unwrap(),
            [27, 3, 2]
        );
        for i in all {
            let b = postcard::to_stdvec(&i).unwrap();
            assert_eq!(postcard::from_bytes::<Intent>(&b).unwrap(), i);
        }
        for o in [
            IntentOutcome::Applied { rev: 9 },
            IntentOutcome::NeedsConfirm("x".into()),
            IntentOutcome::Stale,
            IntentOutcome::Forbidden,
            IntentOutcome::Limited,
            IntentOutcome::Failed("y".into()),
        ] {
            let b = postcard::to_stdvec(&o).unwrap();
            assert_eq!(postcard::from_bytes::<IntentOutcome>(&b).unwrap(), o);
        }
    }
}
