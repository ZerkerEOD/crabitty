//! `TerminalSession`, `AgentsChannel` and `RenderSurface` (mobile spec
//! 11.2). Each exported method forwards to the same-named function of its
//! owning module: `term` and `input` (MTERM, MINPUT), `agents` (MAGENTS),
//! `term::surface` (MTERM, over MSURF's `SurfaceRenderer`).

use std::sync::Arc;

use super::error::CoreError;
use super::traits::AgentsEvents;
use super::types::{
    AgentSession, ConnState, KeyEvent, LayoutSummary, LinkInfo, PasteOutcome, PermissionRequest,
    Point, SearchState, SelectionHandle, TapOutcome, TranscriptEntry,
};

/// One attached session.
#[derive(Debug, uniffi::Object)]
pub struct TerminalSession {
    pub(crate) inner: crate::term::Attached,
}

impl TerminalSession {
    /// Wraps the term module's attachment (MTERM calls this from
    /// `term::attach`).
    #[must_use]
    pub(crate) fn new(inner: crate::term::Attached) -> Arc<Self> {
        Arc::new(Self { inner })
    }
}

#[uniffi::export]
impl TerminalSession {
    // ------------------------------------------------------------- term

    /// The layout.
    pub fn layout(&self) -> LayoutSummary {
        crate::term::layout(&self.inner)
    }

    /// The connection state.
    pub fn state(&self) -> ConnState {
        crate::term::state(&self.inner)
    }

    /// Draws the session on `surface`.
    pub fn attach_surface(&self, surface: Arc<RenderSurface>) -> Result<(), CoreError> {
        crate::term::attach_surface(&self.inner, surface)
    }

    /// Stops drawing.
    pub fn detach_surface(&self) {
        crate::term::detach_surface(&self.inner);
    }

    /// Focuses a pane.
    pub fn focus_pane(&self, pane: u64) {
        crate::term::focus_pane(&self.inner, pane);
    }

    /// The next or previous pane (two-finger swipe).
    pub fn next_pane(&self, forward: bool) {
        crate::term::next_pane(&self.inner, forward);
    }

    /// Selects a tab.
    pub fn select_tab(&self, index: u32) {
        crate::term::select_tab(&self.inner, index);
    }

    /// Follows the session's active tab and focus, or not.
    pub fn set_follow(&self, follow: bool) {
        crate::term::set_follow(&self.inner, follow);
    }

    /// Answers a confirm request.
    pub fn answer_prompt(&self, id: u64, accept: bool) {
        crate::term::answer_prompt(&self.inner, id, accept);
    }

    /// Opens the agents channel over this attachment (on its connection,
    /// after the attach; `MobileCore::agents` uses a connection of its
    /// own without an attachment).
    pub fn open_agents(
        &self,
        events: Arc<dyn AgentsEvents>,
    ) -> Result<Arc<AgentsChannel>, CoreError> {
        crate::term::open_agents(&self.inner, events)
    }

    /// Detaches (idempotent).
    pub fn detach(&self) {
        crate::term::detach(&self.inner);
    }

    // ------------------------------------------------------------ input

    /// A key; true when consumed.
    pub fn key(&self, event: KeyEvent) -> bool {
        crate::input::key(&self.inner, event)
    }

    /// Committed IME text.
    pub fn text(&self, text: String) {
        crate::input::text(&self.inner, text);
    }

    /// Marked text; empty ends composition. `cursor` counts Unicode
    /// scalar values (Rust `char`s; not UTF-16 units) into `preedit`. A
    /// shell ending a composition (`finishComposingText`, `unmarkText`)
    /// first commits the text through `text`, then calls this with an
    /// empty `preedit`.
    pub fn compose(&self, preedit: String, cursor: u32) {
        crate::input::compose(&self.inner, preedit, cursor);
    }

    /// Deletes characters before the cursor.
    pub fn delete_backward(&self, chars: u32) {
        crate::input::delete_backward(&self.inner, chars);
    }

    /// Pastes text (5.5).
    pub fn paste(&self, text: String) -> PasteOutcome {
        crate::input::paste(&self.inner, text)
    }

    /// Pastes after "Paste N lines?".
    pub fn paste_confirmed(&self, text: String) {
        crate::input::paste_confirmed(&self.inner, text);
    }

    /// Scrolls by `pixels` (positive: towards older output).
    pub fn scroll(&self, pixels: f32) {
        crate::input::scroll(&self.inner, pixels);
    }

    /// A tap.
    pub fn tap(&self, at: Point) -> TapOutcome {
        crate::input::tap(&self.inner, at)
    }

    /// A long press: starts a selection.
    pub fn long_press(&self, at: Point) {
        crate::input::long_press(&self.inner, at);
    }

    /// A double tap: selects a word.
    pub fn double_tap(&self, at: Point) {
        crate::input::double_tap(&self.inner, at);
    }

    /// Moves a selection handle.
    pub fn move_handle(&self, handle: SelectionHandle, to: Point) {
        crate::input::move_handle(&self.inner, handle, to);
    }

    /// Selects everything.
    pub fn select_all(&self) {
        crate::input::select_all(&self.inner);
    }

    /// Clears the selection.
    pub fn clear_selection(&self) {
        crate::input::clear_selection(&self.inner);
    }

    /// The selected text.
    pub fn selection_text(&self) -> Option<String> {
        crate::input::selection_text(&self.inner)
    }

    /// The link at a point.
    pub fn link_at(&self, at: Point) -> Option<LinkInfo> {
        crate::input::link_at(&self.inner, at)
    }

    /// Searches the pane's history.
    pub fn search(&self, query: String, backwards: bool) -> SearchState {
        crate::input::search(&self.inner, query, backwards)
    }

    /// Ends the search.
    pub fn search_end(&self) {
        crate::input::search_end(&self.inner);
    }

    /// The font size (6 to 32 pt).
    pub fn set_font_size(&self, points: f32) {
        crate::input::set_font_size(&self.inner, points);
    }

    /// The answer to an `on_clipboard` request whose `allowed` was false
    /// (policy Ask); not needed when `allowed` was true.
    pub fn allow_clipboard(&self, allow: bool) {
        crate::input::allow_clipboard(&self.inner, allow);
    }

    /// The visible text, row by row (accessibility, 14.4).
    pub fn visible_text(&self) -> String {
        crate::input::visible_text(&self.inner)
    }
}

/// An agents channel (9).
#[derive(Debug, uniffi::Object)]
pub struct AgentsChannel {
    pub(crate) inner: crate::agents::Channel,
}

impl AgentsChannel {
    /// Wraps the agents module's channel (MAGENTS).
    #[must_use]
    #[allow(dead_code)] // W0 seam: MAGENTS constructs it
    pub(crate) fn new(inner: crate::agents::Channel) -> Arc<Self> {
        Arc::new(Self { inner })
    }
}

#[uniffi::export]
impl AgentsChannel {
    /// The agent sessions.
    pub fn sessions(&self) -> Vec<AgentSession> {
        crate::agents::sessions(&self.inner)
    }

    /// Whether this device may answer permission requests (admin).
    pub fn can_decide(&self) -> bool {
        crate::agents::can_decide(&self.inner)
    }

    /// Follows a session's transcript.
    pub fn subscribe(&self, agent_session: String) {
        crate::agents::subscribe(&self.inner, agent_session);
    }

    /// Stops following.
    pub fn unsubscribe(&self, agent_session: String) {
        crate::agents::unsubscribe(&self.inner, agent_session);
    }

    /// The transcript loaded so far.
    pub fn transcript(&self, agent_session: String) -> Vec<TranscriptEntry> {
        crate::agents::transcript(&self.inner, agent_session)
    }

    /// Loads older entries: `on_transcript` then delivers the older page
    /// first, in a callback of its own.
    pub fn load_more(&self, agent_session: String) {
        crate::agents::load_more(&self.inner, agent_session);
    }

    /// Pending permission requests.
    pub fn pending(&self) -> Vec<PermissionRequest> {
        crate::agents::pending(&self.inner)
    }

    /// Answers a permission request; refused locally unless `can_decide`.
    pub fn decide(&self, id: String, allow: bool) -> Result<(), CoreError> {
        crate::agents::decide(&self.inner, id, allow)
    }

    /// Sends text to an agent.
    pub fn prompt(&self, agent_session: String, text: String) -> Result<(), CoreError> {
        crate::agents::prompt(&self.inner, agent_session, text)
    }

    /// Closes the channel (idempotent). Named `close_channel` because the
    /// generated Kotlin object already has `close()` (`AutoCloseable`,
    /// which frees the native object).
    pub fn close_channel(&self) {
        crate::agents::close(&self.inner);
    }
}

/// A render surface (13).
#[derive(Debug, uniffi::Object)]
pub struct RenderSurface {
    pub(crate) inner: crate::term::surface::Surface,
}

#[uniffi::export]
impl RenderSurface {
    /// `window` is the handle `NativeSurface.acquire(surface)` returned (Android); the surface
    /// takes its own reference and the caller releases its handle afterwards.
    #[uniffi::constructor]
    pub fn android(
        window: u64,
        width_px: u32,
        height_px: u32,
        scale: f32,
    ) -> Result<Arc<Self>, CoreError> {
        crate::term::surface::android(window, width_px, height_px, scale)
            .map(|inner| Arc::new(Self { inner }))
    }

    /// `layer` is an unretained `CAMetalLayer*`; the caller keeps the layer alive until `release`.
    #[uniffi::constructor]
    pub fn ios(
        layer: u64,
        width_px: u32,
        height_px: u32,
        scale: f32,
    ) -> Result<Arc<Self>, CoreError> {
        crate::term::surface::ios(layer, width_px, height_px, scale)
            .map(|inner| Arc::new(Self { inner }))
    }

    /// The view's new size.
    pub fn resize(&self, width_px: u32, height_px: u32, scale: f32) {
        crate::term::surface::resize(&self.inner, width_px, height_px, scale);
    }

    /// A vsync tick.
    pub fn vsync(&self, frame_time_nanos: u64) {
        crate::term::surface::vsync(&self.inner, frame_time_nanos);
    }

    /// Stops or resumes drawing.
    pub fn set_visible(&self, visible: bool) {
        crate::term::surface::set_visible(&self.inner, visible);
    }

    /// `"vulkan"`, `"gles"` or `"metal"`.
    pub fn backend(&self) -> String {
        crate::term::surface::backend(&self.inner)
    }

    /// Releases the GPU surface; idempotent; before the view goes away.
    pub fn release(&self) {
        crate::term::surface::release(&self.inner);
    }
}
