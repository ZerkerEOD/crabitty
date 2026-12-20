//! The façade the platform shells consume (spec 4: "core/ façade consumed
//! by the shells").
//!
//! Renderer spec sections 4, 8.4, 9, 10, 11.4, 11.5 and 12 (work package
//! K).
//!
//! A shell owns its window, GPU context, event loop, clipboard and IME
//! plumbing. It translates native input into [`InputEvent`]s, implements
//! [`Host`] and [`Waker`], and drives one [`TerminalWindow`] per window.
//! Everything else (the engine, panes and their threads, selection, key
//! bindings, clipboard policy, config apply, the renderer core, the
//! startup cache and trace) is here, once, for every platform.
//!
//! The startup sequence a shell runs (section 12):
//!
//! ```text
//! let startup = Startup::load(&options);                         // cache or TOML
//! let pane = startup.spawn_pane(&options, &injected, waker)?;   // PTY + threads
//! // toolkit init, window, surface ...
//! let mut window = TerminalWindow::create(startup, pane, surface)?;
//! // draw callback: window.render(&mut backend, target, now)
//! // waker / timer: window.on_wake(&mut host, now)
//! ```
//!
//! Phase 3 (`docs/specs/daily-driver.md`, ADR 0126) adds tabs and splits
//! inside `TerminalWindow` ([`layout`], [`chrome`]), the action registry
//! and palette ([`action`], [`palette`]), search ([`search`]), shell
//! integration ([`integration`]), detected profiles ([`profile`]),
//! notifications ([`notify`]), links ([`links`]), the settings model
//! ([`settings`]) and the process-level window registry for single-instance
//! mode ([`instance`]).
//!
//! Phase 4 (`docs/specs/plugins.md`, ADR 0127) adds the plugin seam
//! ([`plugins`]): the [`plugins::PluginBridge`] trait a plugin host
//! implements, and what the core offers it. The runtime itself lives in
//! `crates/plugin-host`, which this crate (and so the launcher) never
//! links.
//!
//! Phase 5 (`docs/specs/remote-sessions.md`, ADR 0130) adds the session
//! seams: [`session_layout`] (the layout model shared by local windows, the
//! daemon and clients), [`session`] (the traits a window uses to reach a
//! daemon and to report local events, implemented outside the core) and
//! [`stream`] (a pane's record ring). The core uses
//! the `session-proto` crate without its `codec` feature: plain data only.

#![forbid(unsafe_code)]
// Phase 7 (mobile spec 19.5): without the `desktop` feature the window is
// gone, and with it the only callers of some crate-private helpers (pane
// taps, the plugin runtime's inbox, parts of the instance). The desktop
// build, which every lint gate runs, keeps the full dead-code check.
#![cfg_attr(not(feature = "desktop"), allow(dead_code, unused_imports))]

pub mod action;
pub mod apply;
pub mod cache;
pub mod calm;
pub mod capture;
pub mod chrome;
#[cfg(feature = "desktop")]
pub mod devices_ui;
// The terminal's echo of typed keys, kept out of what plugins record.
pub mod echo;
pub mod elevation;
pub mod env;
mod error;
// The help window's key sheet and short pages.
pub mod help;
mod host;
mod images;
pub mod input;
pub mod instance;
pub mod integration;
pub mod jobs;
pub mod kept_text;
pub mod keybind;
pub mod launch;
pub mod layout;
pub mod links;
pub mod notify;
pub mod osc52;
#[cfg(feature = "desktop")]
pub mod pairing_ui;
pub mod palette;
mod pane;
pub mod pane_access;
pub mod park;
mod plugin_runtime;
pub mod plugin_ui;
pub mod plugins;
pub mod profile;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod project_layout;
pub mod remote_launch;
// The one command that carries the command marks to a host over ssh.
pub mod remote_marks;
pub mod restore;
pub mod search;
pub mod selection;
#[cfg(feature = "desktop")]
pub mod services_page;
pub mod session;
pub mod session_layout;
pub mod settings;
pub mod shown_time;
pub mod startup;
pub mod status_bar;
pub mod stream;
#[cfg(feature = "desktop")]
pub mod sync_page;
mod tap;
pub mod theme_choice;
pub mod trace;
#[cfg(feature = "desktop")]
pub mod tray;
pub mod views;
#[cfg(feature = "desktop")]
mod window;
pub mod window_registry;
pub mod window_restore;

pub use error::CoreError;
pub use host::{
    ClipboardKind, ClipboardToken, CloseAllPrompt, CloseAnswer, CloseChoice, ClosePrompt,
    ConfirmRequest, FilePurpose, Host, MenuItem, PointerShape, ProgramPointer, PromptId,
    SessionLine, SessionList, TabDrag, Waker, Win32Cursor,
};
pub use input::{
    ImeEvent, InputEvent, KeyInput, MouseInput, MouseInputKind, PhysicalKey, ScrollInput,
};
pub use launch::{ExitAfter, Invocation, LaunchOptions};
pub use pane::gated;
pub use pane::{
    EXIT_DRAIN, MAX_QUEUED_REPLY_BYTES, Pane, PaneEvent, PaneInput, PaneInputHandle, PaneLaunch,
    PaneOptions, PaneSource, READ_CHUNK, TerminalGuard,
};
pub use startup::Startup;

/// Re-exported so shells need not depend on the text and pty crates for
/// the types in core's signatures (`SurfaceSize::scale`, `Host::close`).
pub use crabitty_pty::ExitStatus;
pub use crabitty_pty::WinSize;
pub use crabitty_text::Scale;
/// The overview's model: this process's windows and the daemons'
/// sessions, tabs and panes as rows.
#[cfg(feature = "desktop")]
pub use window::overview_model;
/// The session picker's entries for paired daemons (supporter-services
/// spec 15; WP-GUI6).
#[cfg(feature = "desktop")]
pub use window::session_picker;
#[cfg(feature = "desktop")]
pub use window::{
    CloseState, DesktopPlace, DetachedTab, FellBack, Kept, QuitPlan, RenderReport,
    SESSION_TAB_MOVE_REFUSED, TabDragEnd, TerminalWindow, fell_back_quietly, fell_back_reason,
    fell_back_text, quit_plan,
};

/// The in-process event list of finished commands (daily-driver spec
/// section 20: the audit seam Phase 4 subscribes to).
pub mod events {
    pub use crate::instance::{
        CaptureDrain, CommandEvent, CommandFacts, CommandLog, CommandOutcome, CommandRecord,
        EndState, MAX_COMMAND_EVENTS, MAX_HELD_BYTES, MAX_HELD_EVENTS, MAX_START_HOLD,
        RunningCommand,
    };
}

/// Re-exported so shells depend on one crate for the renderer types they
/// handle (surface size, backend trait).
pub use crabitty_render as render;
