//! The tree of sessions with every pane's process facts (feature
//! `AUTOMATION`; `TreeRequest2`, answered `SessionTree2`): what
//! `TreeRequest` answers, with each pane's process id (never for a peer
//! from another account), how its program ended and whether the pane is
//! held. Answered within the connection's scope, as the overview's tree.
//! The rate is the tree's (`conn.rs`).
//!
//! This build has the kind and not yet its handling: the request is
//! answered `Error{Unsupported}` with [`super::NOT_BUILT_YET`].

use crabitty_session_proto::msg::{ErrorAbout, ErrorCode};

use super::{Actor, NOT_BUILT_YET};
use crate::msg::ConnId;

impl Actor {
    /// `TreeRequest2`.
    pub(super) fn tree_request2(&mut self, conn: ConnId, dormant: bool) {
        let _ = dormant;
        self.error(
            conn,
            ErrorCode::Unsupported,
            NOT_BUILT_YET,
            ErrorAbout::Request,
        );
    }
}
