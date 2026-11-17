//! Entry points for remote sessions (`docs/specs/remote-sessions.md` 6.5,
//! 6.6, 26.2): restore modes, down-converted saves, history pages and
//! deferred image pixels.

use super::Terminal;
use crate::config::{Config, EngineParams};
use crate::snapshot::{
    RestoreError, RestoreMode, SAVED_STATE_VERSION, SAVED_STATE_VERSION_NO_CHARGES,
    SAVED_STATE_VERSION_NO_IMAGES, SaveOptions, SavedHistoryPage, SavedImages, SavedState,
};

impl Terminal {
    /// [`Terminal::restore_state`] with a [`RestoreMode`].
    ///
    /// `Exact` is [`Terminal::restore_state`]: the saving engine's
    /// conformance revision must be one this build accepts for the state's
    /// version, and the terminal then parses further bytes exactly as the
    /// saving engine would.
    ///
    /// `Display` is the screen-mode restore (remote-sessions 6.5): any
    /// conformance revision is accepted and every other check is the same.
    /// The terminal shows the state, resizes, saves, takes image pixels and
    /// pages history, but never parses further bytes: [`Terminal::advance`]
    /// on it is a debug assertion and, in release builds, does nothing and
    /// counts the call in [`Stats::display_advance_refused`]
    /// (`crate::term::Stats`). The parser tail is replayed as in an exact
    /// restore (it is canonical bytes), so the restored parser is the
    /// saving engine's.
    ///
    /// [`Stats::display_advance_refused`]: super::Stats::display_advance_refused
    pub fn restore_state_mode(
        state: &SavedState,
        config: Config,
        mode: RestoreMode,
    ) -> Result<Self, RestoreError> {
        let display = mode == RestoreMode::Display;
        let mut t = Self::new(config);
        super::save::restore(&mut t.state, &mut t.parser, state, display)?;
        t.display_only = display;
        Ok(t)
    }

    /// Whether this terminal was restored in [`RestoreMode::Display`] and
    /// refuses to parse bytes.
    #[must_use]
    pub fn is_display_only(&self) -> bool {
        self.display_only
    }

    /// Ends display mode: from now on [`Terminal::advance`] parses bytes
    /// with this build's rules (remote-sessions 4.4, live upgrade across
    /// conformance revisions: the restored screen and parser tail are the
    /// old engine's, later output is parsed by the new one). Does nothing
    /// on a terminal that is not display-only. A screen-mode mirror never
    /// calls it.
    pub fn resume_parsing(&mut self) {
        self.display_only = false;
    }

    /// Saves in layout `version` for an older client (remote-sessions 4.4,
    /// 6.5); `None` for a version this build cannot write.
    ///
    /// - 6 ([`SAVED_STATE_VERSION`]): [`Terminal::save_state`].
    /// - 5: without image charges, and with every image whose data has not
    ///   arrived yet ([`SavedImageData::Deferred`]) saved as failed; images
    ///   whose data arrived are saved with their pixels or payload inline,
    ///   as always.
    /// - 4: without images.
    ///
    /// The conformance revision is this engine's in every version.
    ///
    /// [`SavedImageData::Deferred`]: crate::snapshot::SavedImageData::Deferred
    #[must_use]
    pub fn save_state_version(&self, options: &SaveOptions, version: u32) -> Option<SavedState> {
        let mut s = match version {
            SAVED_STATE_VERSION
            | SAVED_STATE_VERSION_NO_CHARGES
            | SAVED_STATE_VERSION_NO_IMAGES => self.save_state(options),
            _ => return None,
        };
        s.version = version;
        match version {
            SAVED_STATE_VERSION_NO_CHARGES => super::graphics_save::down_convert_v5(&mut s.images),
            SAVED_STATE_VERSION_NO_IMAGES => s.images = SavedImages::default(),
            _ => {}
        }
        Some(s)
    }

    /// Up to `max_rows` primary-screen history rows older than row id
    /// `before_row` (the newest such rows), in the current geometry epoch,
    /// with the page's own style and link numbering (remote-sessions 6.6).
    /// `before_row` beyond the scrollback means "the newest rows". An empty
    /// page means nothing older is stored; its `first_row` is `before_row`
    /// (at most the scrollback's end), so it prepends as zero rows. Ids are
    /// those of
    /// [`Grid::oldest_row_id`](crate::grid::Grid::oldest_row_id).
    #[must_use]
    pub fn save_history_page(&self, before_row: u64, max_rows: usize) -> SavedHistoryPage {
        super::save::save_page(&self.state, before_row, max_rows)
    }

    /// Puts a page from [`Terminal::save_history_page`] of the engine this
    /// terminal mirrors in front of the primary screen's scrollback: the
    /// page must be of this terminal's geometry epoch and end right before
    /// its oldest stored row, and is validated like a restore (the rules
    /// are on `term/save.rs`'s `prepend_page`). Rows beyond the local
    /// scrollback caps are left out, oldest first. A link without `id=`
    /// used by the page's newest row that equals a link of the oldest row
    /// held here is taken to be that link (a link continuing across the
    /// page boundary), since a page's own link table cannot say so.
    /// Returns the rows added.
    /// Nothing changes when it is refused.
    pub fn prepend_history(&mut self, page: &SavedHistoryPage) -> Result<usize, RestoreError> {
        super::save::prepend_page(&mut self.state, page)
    }

    /// Fills every image restored as [`SavedImageData::Deferred`] with
    /// `tag` from `bytes` (remote-sessions 6.5): an encoded payload becomes
    /// a decode job ([`Terminal::take_image_decodes`]), RGBA becomes the
    /// pixels. Data whose length differs from the saved length, or a
    /// payload the engine would not have stored for that image (a PNG of
    /// another size, raw data of the wrong length), marks the image failed.
    /// An image's memory charge never changes. Returns the number of images
    /// filled (failed ones included); unknown tags fill nothing.
    ///
    /// [`SavedImageData::Deferred`]: crate::snapshot::SavedImageData::Deferred
    pub fn provide_image_pixels(&mut self, tag: u64, bytes: Vec<u8>) -> usize {
        self.state.provide_image_pixels(tag, bytes)
    }

    /// The state-affecting parameters of this engine (snapshot section
    /// 0x06, remote-sessions 6.5): what a mirror must adopt, through
    /// [`Config::with_engine_params`], to stay equal.
    #[must_use]
    pub fn engine_params(&self) -> EngineParams {
        self.config().engine_params()
    }
}
