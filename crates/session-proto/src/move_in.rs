//! Bring here (feature `MOVE_IN`): a whole session, one tab or one pane of
//! a daemon joins another session of the same daemon (`MoveIn`, answered
//! `MovedIn`), and a pane leaves its session to become a session of its
//! own (`BreakPane`, answered `MovedIn` too). Nothing is ended on the way:
//! the panes keep their programs, their ids, their instances and their
//! scrollback. A session that a move empties goes away; its clients that
//! negotiated the bit are told where it went (`SessionMerged`) before
//! `Bye` with `SessionEnded`.
//!
//! Who may ask is the daemon's to decide (an attachment that may write;
//! moving a whole session, and a management connection, need the right to
//! manage). A peer from another account is never offered the bit, so none
//! of these kinds can pass on such a connection.
//!
//! Bodies are postcard with frozen structs, as in [`crate::msg`]: the order
//! of the fields and of the variants here is the wire order.

use serde::{Deserialize, Serialize};

use crate::ids::{PaneId, SessionId, TabId};
use crate::intent::Axis;
use crate::msg::ErrorCode;

/// Where a move puts what it moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MoveInto {
    /// The session the asking connection is attached to (a window's or the
    /// terminal client's own session).
    Attached,
    /// A named session, for a connection that is not attached (the
    /// command line's management connection). Needs the right to manage.
    Session(SessionId),
}

/// What a move takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MoveWhat {
    /// Every tab and every parked pane of a session; the session goes away
    /// when it is empty. Needs the right to manage.
    Session(SessionId),
    /// One tab, with every pane of it. Moving the last tab of a session
    /// that has parked panes moves the whole session.
    Tab {
        /// The session the tab belongs to now.
        session: SessionId,
        /// The tab.
        tab: TabId,
    },
    /// One pane, shown or parked, which becomes a split in the target.
    Pane {
        /// The session the pane belongs to now.
        session: SessionId,
        /// The pane.
        pane: PaneId,
        /// The pane of the target it is put beside; `None`: the target's
        /// focused pane.
        beside: Option<PaneId>,
        /// The split's axis; `None`: along the longer side of `beside`.
        axis: Option<Axis>,
    },
    /// One pane, shown or parked, which becomes a tab of its own in the
    /// target (a daemon with feature `PANE_MOVES`).
    PaneAsTab {
        /// The session the pane belongs to now.
        session: SessionId,
        /// The pane.
        pane: PaneId,
    },
    /// One tab, as `Tab`, placed at `index` among the target's tabs
    /// (clamped to the end): a tab dropped on a place in another window's
    /// tab row (a daemon with feature `PANE_MOVES`).
    TabAt {
        /// The session the tab belongs to now.
        session: SessionId,
        /// The tab.
        tab: TabId,
        /// Its 0-based place among the target's tabs.
        index: u16,
    },
}

/// What a move or a break came to (`MovedIn.outcome`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MoveOutcome {
    /// Done. For a break, `session` is the new session, `tabs` its one tab
    /// and `panes` the pane that left.
    Done {
        /// The session that holds what moved.
        session: SessionId,
        /// Its name (at most [`crate::text::NAME_MAX`] bytes).
        name: String,
        /// The tabs that moved or were made, in their new order (at most
        /// the layout's tab limit).
        tabs: Vec<TabId>,
        /// The panes that moved, first to last, parked panes after shown
        /// ones (at most the layout's pane and tray limits together).
        panes: Vec<PaneId>,
        /// The session they came from went away.
        source_ended: bool,
    },
    /// Nothing was moved: the move needs the person's word, for the reason
    /// this sentence gives (at most [`crate::text::MESSAGE_MAX`] bytes).
    /// The same request with `confirmed` set does it.
    NeedsConfirm(String),
    /// Nothing was moved.
    Refused {
        /// Why, as `Error.code` would say it.
        code: ErrorCode,
        /// One sentence a person reads (at most
        /// [`crate::text::MESSAGE_MAX`] bytes).
        text: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Broken, this shows a variant of the bring-here enums moved: an
    /// older peer would read a tab as a session, a tab with its place as
    /// something else, or a refusal as a confirmation question.
    #[test]
    fn variant_indices_are_the_wire_order() {
        let first = |b: Vec<u8>| b[0];
        assert_eq!(first(postcard::to_stdvec(&MoveInto::Attached).unwrap()), 0);
        assert_eq!(
            first(postcard::to_stdvec(&MoveInto::Session(SessionId(1))).unwrap()),
            1
        );
        assert_eq!(
            first(postcard::to_stdvec(&MoveWhat::Session(SessionId(1))).unwrap()),
            0
        );
        let tab = MoveWhat::Tab {
            session: SessionId(1),
            tab: TabId(2),
        };
        assert_eq!(postcard::to_stdvec(&tab).unwrap(), [1, 1, 2]);
        let pane = MoveWhat::Pane {
            session: SessionId(1),
            pane: PaneId(2),
            beside: None,
            axis: Some(Axis::Vertical),
        };
        assert_eq!(postcard::to_stdvec(&pane).unwrap(), [2, 1, 2, 0, 1, 1]);
        let as_tab = MoveWhat::PaneAsTab {
            session: SessionId(1),
            pane: PaneId(2),
        };
        assert_eq!(postcard::to_stdvec(&as_tab).unwrap(), [3, 1, 2]);
        assert_eq!(
            postcard::from_bytes::<MoveWhat>(&[3, 1, 2]).unwrap(),
            as_tab
        );
        // The place is a varint: 300 takes two bytes.
        let at = MoveWhat::TabAt {
            session: SessionId(1),
            tab: TabId(2),
            index: 300,
        };
        assert_eq!(postcard::to_stdvec(&at).unwrap(), [4, 1, 2, 0xAC, 0x02]);
        assert_eq!(
            postcard::from_bytes::<MoveWhat>(&[4, 1, 2, 0xAC, 0x02]).unwrap(),
            at
        );
        assert_eq!(
            postcard::to_stdvec(&MoveOutcome::NeedsConfirm("x".into())).unwrap(),
            [1, 1, b'x']
        );
        assert_eq!(
            postcard::to_stdvec(&MoveOutcome::Refused {
                code: ErrorCode::Forbidden,
                text: String::new(),
            })
            .unwrap(),
            [2, 3, 0]
        );
    }
}
