//! The screen stream (feature `AUTOMATION`): a connection names panes with
//! `ScreenWatch` and is sent a `ScreenFrame` of each when its screen
//! changed, at most one per interval, until `ScreenGone` (the pane ended or
//! may no longer be read) or `ScreenUnwatch`. `ScreenAck` acknowledges a
//! frame; at most two frames of a pane wait for one, then the newest
//! replaces the one behind them. Sent where `PanePeek` may be; the rate of
//! watches is the previews' (`conn.rs`).
//!
//! This build has the kinds and not yet their handling: a watch is
//! answered `Error{Unsupported}` with [`super::NOT_BUILT_YET`]; an
//! acknowledgement and an unwatch change nothing.

use crabitty_session_proto::automation::WatchTarget;
use crabitty_session_proto::ids::PaneId;
use crabitty_session_proto::msg::{ErrorAbout, ErrorCode};

use super::{Actor, NOT_BUILT_YET};
use crate::msg::ConnId;

impl Actor {
    /// `ScreenWatch`.
    pub(super) fn screen_watch(
        &mut self,
        conn: ConnId,
        watch: u32,
        panes: Vec<WatchTarget>,
        styled: bool,
        history: u16,
        interval_ms: u32,
    ) {
        let _ = (watch, panes, styled, history, interval_ms);
        self.error(
            conn,
            ErrorCode::Unsupported,
            NOT_BUILT_YET,
            ErrorAbout::Request,
        );
    }

    /// `ScreenAck`.
    pub(super) fn screen_ack(&mut self, conn: ConnId, watch: u32, pane: PaneId, seq: u64) {
        let _ = (conn, watch, pane, seq);
    }

    /// `ScreenUnwatch`.
    pub(super) fn screen_unwatch(&mut self, conn: ConnId, watch: u32, panes: Vec<PaneId>) {
        let _ = (conn, watch, panes);
    }
}
