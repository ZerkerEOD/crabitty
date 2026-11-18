//! Sessions, attaching, the link wrapper and its notice sink, layout and
//! state events, prompts, the `FrameSource` implementation, background
//! grace and re-attach, roaming (MTERM; mobile spec 5.4, 5.5, 5.9, 7.5,
//! 12, 13).
//!
//! W0 stubs with the final signatures. MTERM owns `term/**`. Two seams are
//! fixed for other packages (spec 11.5):
//! - [`with_focused`] and [`FocusedPane`], used by the input module
//!   (MINPUT);
//! - [`Attached::input`], the per-session input state MINPUT owns
//!   (`input::SessionInput`): MTERM keeps this field when it fills
//!   [`Attached`].
//!
//! `TerminalSession::open_agents` reaches the agents module through
//! `agents::open_over` (MAGENTS's seam).

pub mod surface;

use std::sync::Arc;

use hermitty_core::Pane;
use hermitty_core::session::SessionLink;
use hermitty_render::GridGeometry;

use crate::api::ctx::{Ctx, Signal};
use crate::api::rt::Completion;
use crate::api::{
    AgentsChannel, AgentsEvents, AttachOptions, ConnState, CoreError, DeviceRole, LayoutSummary,
    RenderSurface, SessionSummary, TerminalEvents, TerminalSession,
};

/// The module's state in [`Ctx`] (MTERM's own type).
#[derive(Debug, Default)]
pub struct State {}

/// One attachment (`TerminalSession`'s inner value). `Send + Sync`.
#[derive(Debug)]
pub struct Attached {
    /// The input module's per-session state (MINPUT's type; MTERM keeps
    /// this field).
    pub input: crate::input::SessionInput,
}

#[allow(dead_code)] // W0 seam: MTERM fills it, MINPUT reads it
/// What the input module may use of the focused pane, under the pane's
/// lock (11.5).
pub struct FocusedPane<'a> {
    /// The pane (engine, selection, search).
    pub pane: &'a Pane,
    /// The surface's grid geometry (points to cells).
    pub geometry: GridGeometry,
    /// The attachment is read-only (input refused locally, 5.5).
    pub read_only: bool,
    /// The session link (input, intents, paste to the daemon).
    pub link: &'a dyn SessionLink,
}

/// Runs `f` with the focused pane; `None` when there is none (detached,
/// ended, no pane yet).
pub fn with_focused<R>(s: &Attached, f: impl FnOnce(&FocusedPane<'_>) -> R) -> Option<R> {
    let _ = (s, f);
    None
}

/// Every [`Signal`] (12.2: grace and detach in the background, 7.5:
/// reconnect on a network change, `HostForgotten`: close its links).
pub fn on_signal(ctx: &Arc<Ctx>, s: &Signal) {
    let _ = (ctx, s);
}

/// See `MobileCore::sessions`.
pub fn sessions(ctx: &Arc<Ctx>, host: String) -> Completion<Vec<SessionSummary>> {
    let _ = (ctx, host);
    Completion::not_implemented()
}

/// See `MobileCore::attach`. Builds the session with
/// `TerminalSession::new(Attached { .. })`.
pub fn attach(
    ctx: &Arc<Ctx>,
    host: String,
    options: AttachOptions,
    events: Arc<dyn TerminalEvents>,
) -> Completion<Arc<TerminalSession>> {
    let _ = (ctx, host, options, events, TerminalSession::new);
    Completion::not_implemented()
}

/// See `TerminalSession::layout`.
pub fn layout(s: &Attached) -> LayoutSummary {
    let _ = s;
    LayoutSummary {
        session_name: String::new(),
        role: DeviceRole::ReadOnly,
        tabs: Vec::new(),
    }
}

/// See `TerminalSession::state`.
pub fn state(s: &Attached) -> ConnState {
    let _ = s;
    ConnState::Ended {
        reason: CoreError::NotImplemented.to_string(),
    }
}

/// See `TerminalSession::attach_surface`.
pub fn attach_surface(s: &Attached, surface: Arc<RenderSurface>) -> Result<(), CoreError> {
    let _ = (s, surface);
    Err(CoreError::NotImplemented)
}

/// See `TerminalSession::detach_surface`.
pub fn detach_surface(s: &Attached) {
    let _ = s;
}

/// See `TerminalSession::focus_pane`.
pub fn focus_pane(s: &Attached, pane: u64) {
    let _ = (s, pane);
}

/// See `TerminalSession::next_pane`.
pub fn next_pane(s: &Attached, forward: bool) {
    let _ = (s, forward);
}

/// See `TerminalSession::select_tab`.
pub fn select_tab(s: &Attached, index: u32) {
    let _ = (s, index);
}

/// See `TerminalSession::set_follow`.
pub fn set_follow(s: &Attached, follow: bool) {
    let _ = (s, follow);
}

/// See `TerminalSession::answer_prompt`.
pub fn answer_prompt(s: &Attached, id: u64, accept: bool) {
    let _ = (s, id, accept);
}

/// See `TerminalSession::open_agents`.
pub fn open_agents(
    s: &Attached,
    events: Arc<dyn AgentsEvents>,
) -> Result<Arc<AgentsChannel>, CoreError> {
    let _ = (s, events);
    Err(CoreError::NotImplemented)
}

/// See `TerminalSession::detach` (idempotent).
pub fn detach(s: &Attached) {
    let _ = s;
}
