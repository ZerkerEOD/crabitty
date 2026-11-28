//! The audit log (owner spec 5.7 "Audit and logging"; plugins spec 12.2).
//! `FORMAT.md` next to this crate's manifest is the record format; this
//! library is its reference implementation.
//!
//! - [`record`]: records as lines (writing, strict parsing).
//! - [`chain`]: the hash chain and checkpoint signatures.
//! - [`store`]: file access inside the plugin's data directory.
//! - [`folder`]: the data folder: private files, the lock, the chains.
//! - [`runinfo`]: the run id and who wrote a run.
//! - [`log`]: the append-only writer (rotation, checkpoints, retention,
//!   gaps, crash recovery, fsync policy).
//! - [`verify`]: the offline verifier.
//! - [`redact`]: redaction before anything is written.
//! - [`cast`]: asciicast v2 session recordings.
//! - [`keys`]: the signing key behind a small trait (keychain or memory).
//! - [`wit`]: the WIT types this plugin exchanges over the service RPC.
//! - [`recorder`]: events in, records out (no RPC; the flood and torn-write
//!   tests drive it directly).
//! - [`describe`]: every record kind and gap reason in plain words.
//! - [`pager`]: the record list a page at a time, one row per app run.
//! - [`service`]: the RPC side and the UI.
//! - [`index`]: the rebuildable index beside each chain.
//! - [`query`]: search, timelines, details with proof, output pages.
//! - [`reader`]: the thread that answers questions off the main loop.
//! - [`proto`]: the `audit` protocol and serving it.
//! - [`remote`]: reading this log, the session service's and hosts'.

#![forbid(unsafe_code)]

pub mod cast;
pub mod chain;
pub mod clock;
pub mod describe;
pub mod folder;
#[doc(hidden)]
pub mod fuzz;
pub mod index;
pub mod keys;
pub mod log;
pub mod pager;
pub mod proto;
pub mod query;
pub mod reader;
pub mod record;
pub mod recorder;
pub mod redact;
pub mod remote;
pub mod runinfo;
pub mod service;
pub mod settings;
pub mod store;
pub mod verify;
pub mod wit;

/// This plugin's version, written into `session` records.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
