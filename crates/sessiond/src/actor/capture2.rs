//! The calls of a control attachment that read a pane with its colours and
//! modes (`PaneCapture2`, answered `PaneCaptured2`) and type text, pastes
//! and named keys into it (`PaneInput`, answered `PaneInputDone`; feature
//! `AUTOMATION`). They follow the rules of `PaneCapture` and `PaneSend`:
//! the rights of the attachment, its session's panes only, the same rates
//! and the same write budget.
//!
//! This build has the kinds and not yet their handling: each call is
//! answered `Error{Unsupported}` with [`super::NOT_BUILT_YET`].

use crabitty_session_proto::automation::{CaptureWhat2, InputItem};
use crabitty_session_proto::ids::PaneId;
use crabitty_session_proto::msg::{ErrorAbout, ErrorCode};

use super::{Actor, NOT_BUILT_YET};
use crate::msg::ConnId;

impl Actor {
    /// `PaneCapture2`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn pane_capture2(
        &mut self,
        conn: ConnId,
        call: u32,
        pane: PaneId,
        what: CaptureWhat2,
        max_rows: u16,
        max_bytes: u32,
        styled: bool,
    ) {
        let _ = (call, what, max_rows, max_bytes, styled);
        self.error(
            conn,
            ErrorCode::Unsupported,
            NOT_BUILT_YET,
            ErrorAbout::Pane(pane),
        );
    }

    /// `PaneInput`.
    pub(super) fn pane_input(
        &mut self,
        conn: ConnId,
        call: u32,
        pane: PaneId,
        items: Vec<InputItem>,
    ) {
        let _ = (call, items);
        self.error(
            conn,
            ErrorCode::Unsupported,
            NOT_BUILT_YET,
            ErrorAbout::Pane(pane),
        );
    }
}
