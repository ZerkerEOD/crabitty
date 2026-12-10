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
//! - [`redact_stream`]: redaction of command output as it arrives.
//! - [`frames`]: stored output frames and their bounded reader.
//! - [`outstore`]: output files, the spool, output retention.
//! - [`okey`]: the output key (keychain) and per-frame sealing.
//! - [`pieces`]: pieces of recognised values, hidden nearby.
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
//! - [`records`]: the record list over the `audit` channel (the server's
//!   pages, the window's merge).
//! - [`remote`]: reading this log, the session service's and hosts'.
//! - [`outread`]: stored output read for the questions.
//! - [`history`]: the history tab (the view's questions, the query words).
//! - [`directory`]: the SSH Manager's published host list (hostile input).
//! - [`scope`]: which computers a history search reads.
//! - [`drive`]: a history search driven to a deadline without a plugin
//!   host.
//! - [`winrec`]: "Record This Pane" for a pane of a session window (the
//!   `record` channel).

#![forbid(unsafe_code)]

pub mod cast;
pub mod chain;
pub mod clock;
pub mod describe;
pub mod directory;
pub mod drive;
pub mod export;
pub mod folder;
pub mod frames;
#[doc(hidden)]
pub mod fuzz;
pub mod history;
pub mod index;
pub mod keys;
pub mod log;
pub mod okey;
pub mod outread;
pub mod outstore;
pub mod pager;
pub mod pieces;
pub mod proto;
pub mod query;
pub mod reader;
pub mod record;
pub mod recorder;
pub mod records;
pub mod redact;
pub mod redact_stream;
pub mod remote;
pub mod runinfo;
pub mod scope;
pub mod service;
pub mod settings;
pub mod store;
pub mod verify;
pub mod winrec;
pub mod wit;

/// This plugin's version, written into `session` records.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
