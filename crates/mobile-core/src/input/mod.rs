//! Keys, committed text, IME composition, paste, scroll and gestures,
//! selection and handles, links, search, the OSC 52 policy and the
//! visible text (MINPUT; mobile spec 5.5, 14, 16.4).
//!
//! W0 stubs with the final signatures. MINPUT owns `input/**` and reaches
//! the focused pane only through `term::with_focused` (11.5); its
//! per-session state is [`SessionInput`], kept by MTERM in
//! `term::Attached::input`.

use std::sync::Arc;

use crate::api::ctx::{Ctx, Signal};
use crate::api::{
    KeyEvent, LinkInfo, PasteOutcome, Point, SearchState, SelectionHandle, TapOutcome,
};
use crate::term::{Attached, with_focused};

/// The module's state in [`Ctx`] (MINPUT's own type).
#[derive(Debug, Default)]
pub struct State {}

/// Per-session input state (sticky modifiers, composition, selection,
/// search); MINPUT's own type. `Default + Send + Sync`.
#[derive(Debug, Default)]
pub struct SessionInput {}

/// Every [`Signal`] (`SettingsChanged`: the OSC 52 policy, the key row).
pub fn on_signal(ctx: &Arc<Ctx>, s: &Signal) {
    let _ = (ctx, s);
}

/// See `TerminalSession::key`.
pub fn key(s: &Attached, event: KeyEvent) -> bool {
    let _ = (event, &s.input);
    with_focused(s, |_| false).unwrap_or(false)
}

/// See `TerminalSession::text`.
pub fn text(s: &Attached, text: String) {
    let _ = (s, text);
}

/// See `TerminalSession::compose`.
pub fn compose(s: &Attached, preedit: String, cursor: u32) {
    let _ = (s, preedit, cursor);
}

/// See `TerminalSession::delete_backward`.
pub fn delete_backward(s: &Attached, chars: u32) {
    let _ = (s, chars);
}

/// See `TerminalSession::paste`.
pub fn paste(s: &Attached, text: String) -> PasteOutcome {
    let _ = (s, text);
    PasteOutcome::Refused {
        reason: crate::api::CoreError::NotImplemented.to_string(),
    }
}

/// See `TerminalSession::paste_confirmed`.
pub fn paste_confirmed(s: &Attached, text: String) {
    let _ = (s, text);
}

/// See `TerminalSession::scroll`.
pub fn scroll(s: &Attached, pixels: f32) {
    let _ = (s, pixels);
}

/// See `TerminalSession::tap`.
pub fn tap(s: &Attached, at: Point) -> TapOutcome {
    let _ = (s, at);
    TapOutcome::Nothing
}

/// See `TerminalSession::long_press`.
pub fn long_press(s: &Attached, at: Point) {
    let _ = (s, at);
}

/// See `TerminalSession::double_tap`.
pub fn double_tap(s: &Attached, at: Point) {
    let _ = (s, at);
}

/// See `TerminalSession::move_handle`.
pub fn move_handle(s: &Attached, handle: SelectionHandle, to: Point) {
    let _ = (s, handle, to);
}

/// See `TerminalSession::select_all`.
pub fn select_all(s: &Attached) {
    let _ = s;
}

/// See `TerminalSession::clear_selection`.
pub fn clear_selection(s: &Attached) {
    let _ = s;
}

/// See `TerminalSession::selection_text`.
pub fn selection_text(s: &Attached) -> Option<String> {
    let _ = s;
    None
}

/// See `TerminalSession::link_at`.
pub fn link_at(s: &Attached, at: Point) -> Option<LinkInfo> {
    let _ = (s, at);
    None
}

/// See `TerminalSession::search`.
pub fn search(s: &Attached, query: String, backwards: bool) -> SearchState {
    let _ = (s, query, backwards);
    SearchState {
        matches: 0,
        current: 0,
        complete: true,
    }
}

/// See `TerminalSession::search_end`.
pub fn search_end(s: &Attached) {
    let _ = s;
}

/// See `TerminalSession::set_font_size`.
pub fn set_font_size(s: &Attached, points: f32) {
    let _ = (s, points);
}

/// See `TerminalSession::allow_clipboard`.
pub fn allow_clipboard(s: &Attached, allow: bool) {
    let _ = (s, allow);
}

/// See `TerminalSession::visible_text`.
pub fn visible_text(s: &Attached) -> String {
    let _ = s;
    String::new()
}
