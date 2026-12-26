//! The agents plugin, daemon side (remote-sessions spec 17; ADR 0121,
//! 0167).
//!
//! - [`sanitize`]: agent-produced text made safe to show (plain text,
//!   capped).
//! - [`transcript`], [`claude`], [`codex`], [`time`]: transcript lines to
//!   normalised entries, one parser per format.
//! - [`copilot`], [`antigravity`]: what is read of the files of Copilot
//!   CLI and Antigravity (which session, which folder; no transcript).
//! - [`hook`]: hook payloads in, permission decisions out.
//! - [`broker`]: the permission broker's rules.
//! - [`schema`]: the `agents` channel (shared with `plugins/agents-ui`).
//! - [`json`], [`install`]: the reviewed hook installation.
//! - [`registry`], [`demo`]: the agent sessions known, scripted ones.
//! - [`live`]: which agent programs run, where, and which transcript is
//!   whose.
//! - [`cmdline`], [`events`]: the program a command line starts, and the
//!   events that say when.
//! - [`runs`], [`runs_schema`]: the kept record of runs and the `runs`
//!   channel (shared with the command line).
//! - [`host`], [`service`]: the service RPC and the behaviour.
//!
//! The facts about the agents' formats that could not be checked are
//! listed in `README.md` ("Unverified").

#![deny(unsafe_code)]

pub mod antigravity;
pub mod broker;
pub mod claude;
pub mod cmdline;
pub mod codex;
pub mod copilot;
pub mod demo;
pub mod events;
#[doc(hidden)]
pub mod fake;
#[doc(hidden)]
pub mod fuzz;
pub mod hook;
pub mod host;
pub mod install;
pub mod json;
pub mod live;
pub mod registry;
pub mod runs;
pub mod runs_schema;
pub mod sanitize;
pub mod schema;
pub mod service;
pub mod time;
pub mod transcript;

/// This plugin's version (the RPC handshake's SDK string).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The plugin's id (the manifest's; the hook command names it).
pub const PLUGIN_ID: &str = "io.zerkersec.agents";
