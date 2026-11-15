//! Operating system commands. Owned by WP-osc.
//!
//! Phase 1 set: 0, 1, 2 (titles), 4 and 104 (palette), 7 (cwd), 8
//! (hyperlinks), 9 and 777 (notifications), 10, 11, 12 and 110, 111, 112
//! (dynamic colours), 52 (clipboard), 133 (semantic prompts). Every other
//! command is ignored. All text is capped by `Limits`; nothing here may
//! allocate beyond the payload size the parser already bounded.

use super::TermState;
use crate::parser::Osc;

impl TermState {
    /// Handles one complete OSC.
    pub(super) fn osc(&mut self, osc: &Osc<'_>) {
        let _ = osc;
    }
}
