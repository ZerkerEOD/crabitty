//! Save, restore and digest. Owned by WP-snapshot.

use super::TermState;
use crate::parser::{Parser, ParserTail};
use crate::snapshot::{RestoreError, SAVED_STATE_VERSION, SaveOptions, SavedState};

/// Exports every field of the ADR 0115 checklist.
///
/// Stub: fills the header and the parser tail only.
pub(super) fn save(state: &TermState, parser: &Parser, options: &SaveOptions) -> SavedState {
    let _ = options;
    let tail = parser.tail();
    SavedState {
        version: SAVED_STATE_VERSION,
        conformance_rev: crate::CONFORMANCE_REV,
        size: state.config.size,
        active_screen: state.active,
        title: state.title.clone(),
        icon_title: state.icon_title.clone(),
        ambiguous_wide: state.config.ambiguous_wide,
        parser_mode: parser.mode(),
        parser_tail: tail.bytes.to_vec(),
        parser_discarding: tail.discarding,
        ..SavedState::default()
    }
}

/// Validates `saved` against the local configuration and loads it.
///
/// Stub: checks the header and reloads the parser mode and tail only.
pub(super) fn restore(
    state: &mut TermState,
    parser: &mut Parser,
    saved: &SavedState,
) -> Result<(), RestoreError> {
    if saved.version != SAVED_STATE_VERSION {
        return Err(RestoreError::Version(saved.version));
    }
    if saved.conformance_rev != crate::CONFORMANCE_REV {
        return Err(RestoreError::ConformanceRev(saved.conformance_rev));
    }
    // The tail comes from a snapshot and is untrusted; the parser accepts any
    // bytes and no dispatch can complete while it is replayed.
    parser.set_mode(saved.parser_mode);
    parser.restore_tail(
        state,
        ParserTail {
            bytes: &saved.parser_tail,
            discarding: saved.parser_discarding,
        },
    );
    Ok(())
}

/// FNV-1a 64 over the visible state (fixed algorithm, so daemon and clients
/// on different builds agree).
///
/// Stub: returns the FNV offset basis.
pub(super) fn digest(state: &TermState) -> u64 {
    let _ = state;
    0xcbf2_9ce4_8422_2325
}
