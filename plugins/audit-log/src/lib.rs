//! The audit log's model (owner spec 5.7 "Audit and logging"; plugins spec
//! 12.2).
//!
//! - Per-command records from OSC 133 (the core's `CommandLog` seam,
//!   delivered as `command-finished` events), session start and end, and
//!   explicit **gap** records whenever records were lost (plugin disabled,
//!   queue full): silent gaps are impossible.
//! - Records are JSON Lines, one file per session, each record carrying
//!   the SHA-256 of the previous record's line ([`chain`]); the session's
//!   last hash is signed with a per-install Ed25519 key kept in the OS
//!   keychain (`secrets`) when the session ends (signing is added by the
//!   audit work package).
//! - Session recordings (asciicast v2) for panes the user switched
//!   recording on for, from `recorded` events (raw output only, never
//!   input).
//! - Redaction ([`redact`]) runs before anything is written.

#![forbid(unsafe_code)]

pub mod chain;
pub mod redact;
