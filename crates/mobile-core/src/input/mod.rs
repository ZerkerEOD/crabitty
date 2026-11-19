//! Keys, committed text, IME composition, paste, scroll and gestures,
//! selection and handles, links, search, the OSC 52 policy and the
//! visible text (MINPUT; mobile spec 5.5, 14, 15.2 P4).
//!
//! MINPUT owns `input/**` and reaches the focused pane only through
//! `term::with_focused` (11.5); its per-session state is
//! [`SessionInput`], kept by MTERM in `term::Attached::input`.
//!
//! Every exported function forwards to an `ops` function over a
//! [`FocusedPane`], so the behaviour is tested with a pane built
//! directly. Callbacks to the shell ([`TerminalEvents`]) are made after
//! `with_focused` returned and with no lock of this module held, so a
//! shell may call back into the session from them.
//!
//! # Contracts with the shells (mobile spec 5.5, 14; decided with the
//! Android and iOS terminal screens)
//! - `compose(preedit, cursor)`: `cursor` counts Unicode scalar values
//!   (Rust `char`s) from the start of `preedit`, clamped to its length.
//!   The preedit is never sent to the program; an empty preedit ends the
//!   composition and sends nothing. Committed text arrives through
//!   `text` and is sent once (a later empty `compose` sends nothing).
//! - OSC 52 writes: `on_clipboard` fires under the policies Ask and Allow
//!   (the shell is the only party that can write the platform clipboard;
//!   it checks the setting to know whether to ask), never under Never.
//!   One request is outstanding at a time; `allow_clipboard` answers it.
//!   Reads are never answered with content ([`refuse_clipboard_read`]).
//! - `on_selection` reports the start point (the left edge of the first
//!   selected cell, at the top of its row: the start handle is drawn
//!   above it) and the end point (the right edge of the last selected
//!   cell, at the bottom of its row: the end handle is drawn below it),
//!   in surface pixels.
//! - `scroll(pixels)`: positive is towards older output.

mod keys;
mod ops;
mod session;

#[cfg(test)]
mod parity;
#[cfg(test)]
mod tests;

use std::sync::{Arc, Mutex};

use crabitty_core::session::{ClientAnswer, SessionLink};

use crate::api::ctx::{Ctx, Signal};
use crate::api::{
    KeyEvent, LinkInfo, Osc52Policy, PasteOutcome, Point, SearchState, SelectionHandle, TapOutcome,
};
use crate::term::{Attached, with_focused};

pub use session::{ClipboardOutcome, SessionInput};

/// The module's state in [`Ctx`]: the OSC 52 policy read from the
/// settings, `None` until first needed and after every
/// `SettingsChanged`.
#[derive(Debug, Default)]
pub struct State {
    osc52: Mutex<Option<Osc52Policy>>,
}

impl State {
    /// The OSC 52 write policy (5.8), read from the settings once and
    /// cached until they change.
    #[allow(dead_code)] // reached through the MTERM seam `clipboard_write`
    pub(crate) fn osc52(ctx: &Arc<Ctx>) -> Osc52Policy {
        if let Some(p) = *session::lock(&ctx.input.osc52) {
            return p;
        }
        // Read outside the lock: the settings call may take its own.
        let p = crate::hosts::settings(ctx).osc52;
        *session::lock(&ctx.input.osc52) = Some(p);
        p
    }
}

/// Every [`Signal`]: `SettingsChanged` (and forgetting everything)
/// drops the cached OSC 52 policy; it is read again on the next write.
pub fn on_signal(ctx: &Arc<Ctx>, s: &Signal) {
    if matches!(s, Signal::SettingsChanged | Signal::EverythingForgotten) {
        *session::lock(&ctx.input.osc52) = None;
    }
}

/// See `TerminalSession::key`: `true` when bytes went to the program.
/// Refused (`false`) on a read-only attachment, while a composition is
/// showing (the IME has the keys, as on the desktop), and for keys the
/// encoder sends nothing for.
pub fn key(s: &Attached, event: KeyEvent) -> bool {
    with_focused(s, |fp| ops::key(&s.input, fp, &event)).unwrap_or(false)
}

/// See `TerminalSession::text`: committed text, sent once.
pub fn text(s: &Attached, text: String) {
    if with_focused(s, |fp| ops::text(&s.input, fp, &text)).is_none() {
        s.input.end_composition();
    }
}

/// See `TerminalSession::compose`. `cursor` is in `char`s (module docs).
pub fn compose(s: &Attached, preedit: String, cursor: u32) {
    let rect = with_focused(s, |fp| ops::cursor_rect(&s.input, fp)).flatten();
    s.input.compose(&preedit, cursor);
    if let Some(r) = rect.filter(|_| !preedit.is_empty()) {
        s.input.emit(vec![session::Emit::Cursor(r)]);
    }
}

/// See `TerminalSession::delete_backward`: `chars` presses of Backspace
/// (at most 1024).
pub fn delete_backward(s: &Attached, chars: u32) {
    let _ = with_focused(s, |fp| ops::delete_backward(&s.input, fp, chars));
}

/// See `TerminalSession::paste`.
pub fn paste(s: &Attached, text: String) -> PasteOutcome {
    with_focused(s, |fp| ops::paste(&s.input, fp, &text, false)).unwrap_or_else(ops::no_pane)
}

/// See `TerminalSession::paste_confirmed`.
pub fn paste_confirmed(s: &Attached, text: String) {
    let _ = with_focused(s, |fp| ops::paste(&s.input, fp, &text, true));
}

/// See `TerminalSession::scroll` (positive: towards older output).
pub fn scroll(s: &Attached, pixels: f32) {
    let _ = with_focused(s, |fp| ops::scroll(&s.input, fp, pixels));
}

/// See `TerminalSession::tap`.
pub fn tap(s: &Attached, at: Point) -> TapOutcome {
    let r = with_focused(s, |fp| ops::tap(&s.input, fp, at));
    s.input.finish(r).unwrap_or(TapOutcome::Nothing)
}

/// See `TerminalSession::long_press`: selects the word at `at`.
pub fn long_press(s: &Attached, at: Point) {
    let r = with_focused(s, |fp| ops::long_press(&s.input, fp, at));
    s.input.finish(r);
}

/// See `TerminalSession::double_tap`: selects the word at `at`, or its
/// whole line when that word is already selected.
pub fn double_tap(s: &Attached, at: Point) {
    let r = with_focused(s, |fp| ops::double_tap(&s.input, fp, at));
    s.input.finish(r);
}

/// See `TerminalSession::move_handle`: character granularity from now on.
pub fn move_handle(s: &Attached, handle: SelectionHandle, to: Point) {
    let r = with_focused(s, |fp| ops::move_handle(&s.input, fp, handle, to));
    s.input.finish(r);
}

/// See `TerminalSession::select_all`.
pub fn select_all(s: &Attached) {
    let r = with_focused(s, |fp| ops::select_all(&s.input, fp));
    s.input.finish(r);
}

/// See `TerminalSession::clear_selection`.
pub fn clear_selection(s: &Attached) {
    let r = Some(s.input.clear_selection());
    s.input.finish(r);
}

/// See `TerminalSession::selection_text`: plain text, trailing spaces
/// trimmed, soft wraps joined.
pub fn selection_text(s: &Attached) -> Option<String> {
    with_focused(s, |fp| ops::selection_text(&s.input, fp)).flatten()
}

/// See `TerminalSession::link_at`.
pub fn link_at(s: &Attached, at: Point) -> Option<LinkInfo> {
    with_focused(s, |fp| ops::link_at(&s.input, fp, at)).flatten()
}

/// See `TerminalSession::search`.
pub fn search(s: &Attached, query: String, backwards: bool) -> SearchState {
    with_focused(s, |fp| ops::search(&s.input, fp, &query, backwards)).unwrap_or(SearchState {
        matches: 0,
        current: 0,
        complete: true,
    })
}

/// See `TerminalSession::search_end`.
pub fn search_end(s: &Attached) {
    s.input.search_end();
}

/// See `TerminalSession::set_font_size`: clamped to 6 to 32 pt; MTERM
/// applies it ([`SessionInput::take_font_size`]).
pub fn set_font_size(s: &Attached, points: f32) {
    s.input.set_font_size(points);
}

/// See `TerminalSession::allow_clipboard`: the answer to the outstanding
/// `on_clipboard` request (the shell writes the text itself).
pub fn allow_clipboard(s: &Attached, allow: bool) {
    s.input.answer_clipboard(allow);
}

/// See `TerminalSession::visible_text`: the rows shown, top to bottom,
/// trailing spaces trimmed, trailing blank rows left out.
pub fn visible_text(s: &Attached) -> String {
    with_focused(s, |fp| ops::visible_text(&s.input, fp)).unwrap_or_default()
}

// ------------------------------------------------- seams for MTERM (OSC 52)

/// An OSC 52 write from the program (`SessionUpdate::ClipboardWrite`,
/// or a local engine's `Event::ClipboardWrite`): MTERM forwards it here.
#[allow(dead_code)] // seam: MTERM calls it
pub fn clipboard_write(s: &Attached, data: &[u8]) -> ClipboardOutcome {
    s.input.clipboard_write(data)
}

/// An OSC 52 read (`SessionUpdate::ClipboardRead`): never answered with
/// content on a phone (15.2 P4); MTERM forwards it here.
#[allow(dead_code)] // seam: MTERM calls it
pub fn refuse_clipboard_read(link: &dyn SessionLink, id: u64) {
    link.answer(ClientAnswer::Clipboard { id, data: None });
}
