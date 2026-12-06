//! Events, rules and notification delivery (`docs/specs/remote-sessions.md`
//! sections 12 to 14; the owner spec's `notify-core`).
//!
//! Used by the session daemon (every daemon-side event) and by the GUI
//! executable for local panes (loaded after the first frame; never by the
//! core or the Linux launcher, spec 12.3). The GUI links this crate, so it
//! holds no TLS and no cryptography (`just session-guards`).
//!
//! - [`Event`]: the envelope (12.1) with its stable JSON form, ULID ids
//!   and the sanitising of program-controlled fields.
//! - [`RuleSet`]: `[notify]`'s rules, channels and triggers parsed from a
//!   raw `toml::Table` (13.1, 13.2, 13.3, 14.1, 21), evaluated against
//!   [`Facts`] with [`Cooldowns`]; the built-in default rules reproduce the
//!   Phase 3 notifications.
//! - [`TriggerSet`]: output triggers (13.3).
//! - [`Outbox`]: the delivery journal with per-channel deduplication,
//!   retries with backoff, rate limits and caps (14.3).
//!
//! Every time-dependent call takes the time from its caller, so tests
//! drive the clock (including jumps).

#![forbid(unsafe_code)]

pub mod desktop_helper;
pub mod endpoint;
mod event;
#[doc(hidden)]
pub mod fuzz;
mod glob;
mod outbox;
mod rules;
// Civil time lives in a crate of its own, which the core uses too.
use crabitty_civil_time as time;
mod triggers;

pub use event::{
    Event, EventError, EventKind, EventLimits, HostRef, Origin, PaneRef, SessionRef, TabRef,
    is_plugin_id, is_ulid, kind_is_valid, new_ulid, sanitize,
};
pub use glob::Glob;
pub use outbox::{
    ChannelSink, Delivery, DeliveryError, DropReason, Enqueued, Lease, Outbox, OutboxLimits,
    OutboxStats, Settlement, Template,
};
pub use rules::{
    BUILTIN_CHANNELS, BUILTIN_PREFIX, ChannelSpec, Cooldowns, Diagnostic, Facts, MAX_CHANNELS,
    MAX_CONDITIONS, MAX_PATTERNS, MAX_RULES, REMOVED_EMAIL, REMOVED_EMAIL_KIND, RateLimit, Rule,
    RuleSet, parse_duration,
};
pub use time::{Zone, format_rfc3339, parse_rfc3339};
pub use triggers::{MAX_TRIGGERS, TriggerMatch, TriggerSet};

/// Event schema version (spec 12.1).
pub const EVENT_SCHEMA_VERSION: u32 = 1;
