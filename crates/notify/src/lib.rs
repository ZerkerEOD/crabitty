//! Events, rules and notification delivery (`docs/specs/remote-sessions.md`
//! sections 12 to 14; the owner spec's `notify-core`).
//!
//! Used by the session daemon (every daemon-side event) and by the GUI
//! executable for local panes (loaded after the first frame; never by the
//! core or the Linux launcher, spec 12.3).
//!
//! WP-0 skeleton: the types and signatures are fixed (spec 26.2);
//! [`EventKind`] and [`desktop_helper`] are complete; the rest answers
//! "not implemented" until WP-NOTIFY fills it.

#![forbid(unsafe_code)]

pub mod desktop_helper;
mod event;
#[doc(hidden)]
pub mod fuzz;
mod outbox;
mod rules;
mod triggers;

pub use event::{
    Event, EventError, EventKind, EventLimits, HostRef, Origin, PaneRef, SessionRef, TabRef,
};
pub use outbox::{ChannelSink, Delivery, DeliveryError, Outbox, Template};
pub use rules::{Cooldowns, Diagnostic, Facts, RuleSet};
pub use triggers::{TriggerMatch, TriggerSet};

/// Event schema version (spec 12.1).
pub const EVENT_SCHEMA_VERSION: u32 = 1;
