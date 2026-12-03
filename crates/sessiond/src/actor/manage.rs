//! Managing a session's layout from a program that drives sessions
//! (feature `AUTOMATION`): close a pane, a tab or the session, add a tab or
//! a split (`ManageLayout`, answered `ManageDone`), start a session and say
//! its first tab and pane (`NewSession2`, answered `Created2`), and forget a
//! dormant session (`ForgetDormant`, answered `ForgetDone`).
//!
//! Only a management connection gets here: the reader refuses these kinds
//! for a peer from another account and for a control connection
//! (`conn::guest_may_send_control`, `conn::control_may_send_control`). The
//! right itself (an admin peer that may write, `may_manage`) is checked
//! here.
//!
//! This build has the kinds and not yet their handling: each request is
//! answered `Error{Unsupported}` with [`super::NOT_BUILT_YET`].

use crabitty_session_proto::automation::{ManageOp, PaneOnExit};
use crabitty_session_proto::ids::SessionId;
use crabitty_session_proto::intent::Launch;
use crabitty_session_proto::msg::{Area, ErrorAbout, ErrorCode, SessionTarget};

use super::{Actor, NOT_BUILT_YET};
use crate::msg::ConnId;

impl Actor {
    /// `ManageLayout`.
    pub(super) fn manage_layout(&mut self, conn: ConnId, session: SessionId, op: ManageOp) {
        let _ = (session, op);
        self.error(
            conn,
            ErrorCode::Unsupported,
            NOT_BUILT_YET,
            ErrorAbout::Request,
        );
    }

    /// `NewSession2`.
    pub(super) fn new_session2(
        &mut self,
        conn: ConnId,
        name: Option<String>,
        launch: Launch,
        size: Option<Area>,
        on_exit: Option<PaneOnExit>,
    ) {
        let _ = (name, launch, size, on_exit);
        self.error(
            conn,
            ErrorCode::Unsupported,
            NOT_BUILT_YET,
            ErrorAbout::Request,
        );
    }

    /// `ForgetDormant`.
    pub(super) fn forget_dormant(&mut self, conn: ConnId, target: &SessionTarget) {
        let _ = target;
        self.error(
            conn,
            ErrorCode::Unsupported,
            NOT_BUILT_YET,
            ErrorAbout::Request,
        );
    }
}
