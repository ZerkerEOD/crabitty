//! Entry points for remote sessions (`docs/specs/remote-sessions.md` 6.5,
//! 6.6, 26.2): restore modes, down-converted saves, history pages and
//! deferred image pixels.
//!
//! Phase 5 WP-0 skeleton: the signatures are fixed; WP-VT implements the
//! bodies. Until then every stub answers "not supported" (an error, `None`
//! or zero) and never panics. [`Terminal::engine_params`] is complete.

use super::Terminal;
use crate::config::{Config, EngineParams};
use crate::snapshot::{
    RestoreError, RestoreMode, SAVED_STATE_VERSION, SaveOptions, SavedHistoryPage, SavedState,
};

impl Terminal {
    /// [`Terminal::restore_state`] with a [`RestoreMode`]: `Exact` is the
    /// existing restore; `Display` accepts another conformance revision
    /// and refuses further parsing (screen mode, remote-sessions 6.5).
    ///
    /// WP-0 skeleton: `Display` returns [`RestoreError::Unsupported`]
    /// (WP-VT implements it).
    pub fn restore_state_mode(
        state: &SavedState,
        config: Config,
        mode: RestoreMode,
    ) -> Result<Self, RestoreError> {
        match mode {
            RestoreMode::Exact => Self::restore_state(state, config),
            RestoreMode::Display => Err(RestoreError::Unsupported),
        }
    }

    /// Saves in layout `version` (6, 5 or 4) for an older client; `None`
    /// for any other version (remote-sessions 4.4, 6.5).
    ///
    /// WP-0 skeleton: only the current [`SAVED_STATE_VERSION`] is produced
    /// (WP-VT adds the down-conversions).
    #[must_use]
    pub fn save_state_version(&self, options: &SaveOptions, version: u32) -> Option<SavedState> {
        (version == SAVED_STATE_VERSION).then(|| self.save_state(options))
    }

    /// Up to `max_rows` primary-screen history rows older than row id
    /// `before_row`, in the current geometry epoch (remote-sessions 6.6).
    ///
    /// WP-0 skeleton: an empty page of the current epoch (WP-VT implements
    /// it).
    #[must_use]
    pub fn save_history_page(&self, before_row: u64, max_rows: usize) -> SavedHistoryPage {
        let _ = (before_row, max_rows);
        SavedHistoryPage {
            geometry_epoch: self.primary_grid().geometry_epoch(),
            first_row: before_row,
            ..SavedHistoryPage::default()
        }
    }

    /// Prepends a page of rows older than the oldest this terminal holds
    /// (same geometry epoch; validated like a restore). Returns the rows
    /// added.
    ///
    /// WP-0 skeleton: refused with [`RestoreError::Unsupported`].
    pub fn prepend_history(&mut self, page: &SavedHistoryPage) -> Result<usize, RestoreError> {
        let _ = page;
        Err(RestoreError::Unsupported)
    }

    /// Fills every deferred image with `tag` from `bytes` (an encoded
    /// payload becomes a decode job; RGBA of the wrong length marks the
    /// image failed). Returns the number of images filled.
    ///
    /// WP-0 skeleton: fills nothing (restore refuses deferred images).
    pub fn provide_image_pixels(&mut self, tag: u64, bytes: Vec<u8>) -> usize {
        let _ = (tag, bytes);
        0
    }

    /// The state-affecting parameters of this engine (snapshot section
    /// 0x06): what a mirror must adopt to stay equal.
    #[must_use]
    pub fn engine_params(&self) -> EngineParams {
        self.config().engine_params()
    }
}
