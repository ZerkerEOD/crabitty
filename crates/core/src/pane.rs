//! Panes: one engine fed by one source (ADR 0112 `PaneSource`).
//!
//! Threads per local pane (renderer spec section 4.1):
//! - **IO thread**: blocking `read` of up to 64 KiB, then under the
//!   terminal lock `Terminal::advance`, `take_replies`, `drain_events`;
//!   unlock; queue replies to the writer, push events to the pane channel,
//!   set the dirty flag and wake the UI thread if it was clear.
//! - **Writer thread**: drains a channel of byte buffers into the PTY.
//!   Keyboard input, pastes and engine replies all go through it, so the
//!   UI thread never blocks on a full PTY.
//! - **Waiter thread**: `Child::wait`, then posts [`PaneEvent::Exited`].

use std::sync::{Arc, Mutex};

use hermitty_pty::{Command, ExitStatus, WinSize};
use hermitty_vt_core::Terminal;
use hermitty_vt_core::config::EngineRole;

use crate::{CoreError, Waker};

/// Where a pane's bytes come from. Phase 2 implements the direct PTY;
/// Phase 5 adds the `sessiond` attach client. The renderer and the engine
/// never branch on which one they have (ADR 0112).
pub trait PaneSource: Send + Sync {
    /// Queues input bytes for the program. Never blocks.
    fn write(&self, bytes: Vec<u8>);
    /// Applies a new size.
    fn resize(&self, size: WinSize);
    /// Ends the program or detaches. Idempotent.
    fn terminate(&self);
    /// Whether this side answers device queries: `Primary` for a direct
    /// PTY, `Mirror` for an attached session whose daemon answers (ADR
    /// 0112: only the engine that owns the PTY answers).
    fn engine_role(&self) -> EngineRole;
}

/// Something that happened to a pane, delivered to the UI thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaneEvent {
    /// An engine event (title, bell, OSC 52, notifications, size, mode
    /// changes), in order.
    Engine(hermitty_vt_core::Event),
    /// The program exited; no more output will arrive.
    Exited(Option<ExitStatus>),
    /// The source failed (read error, daemon gone).
    Failed(String),
}

/// How to start a local pane.
#[derive(Clone, Debug)]
pub struct PaneOptions {
    /// The program and its environment (see [`crate::env`]).
    pub command: Command,
    /// Initial size.
    pub size: WinSize,
    /// Engine configuration (limits, policies, identity from the brand
    /// crate, theme colours).
    pub engine: hermitty_vt_core::Config,
}

/// One terminal and its source.
pub struct Pane {
    terminal: Arc<Mutex<Terminal>>,
    source: Box<dyn PaneSource>,
}

impl std::fmt::Debug for Pane {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pane").finish_non_exhaustive()
    }
}

impl Pane {
    /// Spawns the program on a direct PTY and starts the pane's threads.
    /// Called as early as possible during startup, in parallel with
    /// toolkit initialisation (renderer spec section 12).
    pub fn spawn_local(options: PaneOptions, waker: Arc<dyn Waker>) -> Result<Self, CoreError> {
        let _ = (options, waker);
        Err(CoreError::Unimplemented("Pane::spawn_local"))
    }

    /// The engine. Lock it briefly: the IO thread holds it while parsing at
    /// most 64 KiB, the renderer while capturing damaged rows.
    pub fn terminal(&self) -> &Arc<Mutex<Terminal>> {
        &self.terminal
    }

    /// Queues input bytes.
    pub fn write(&self, bytes: Vec<u8>) {
        self.source.write(bytes);
    }

    /// Resizes the source. The caller resizes the engine first, under the
    /// lock, so output produced after `SIGWINCH` is parsed at the new size.
    pub fn resize(&self, size: WinSize) {
        self.source.resize(size);
    }

    /// The next event, if any. Never blocks.
    pub fn try_event(&self) -> Option<PaneEvent> {
        None
    }

    /// Ends the pane.
    pub fn terminate(&self) {
        self.source.terminate();
    }
}
