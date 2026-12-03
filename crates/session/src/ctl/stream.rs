//! `stream --json -t TARGET [-t TARGET...] [--styled] [--history N]
//! [--interval MS]`: the screens of panes as they change, one JSON line
//! each (`stream-schema.json`), through the service's screen stream
//! (`ScreenWatch`, feature `AUTOMATION`), until every pane is gone or the
//! command is ended. A service without the feature fails it with exit 5
//! before anything is sent (`control::need_automation`).
//!
//! This build parses it and does not have it yet: it fails "not built yet"
//! (exit 1).

use crabitty_core::launch::StreamArgs;

use super::control;
use super::features::not_built;
use super::port::Connector;
use super::run::Console;

/// The JSON Schema of each line.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const SCHEMA: &str = include_str!("stream-schema.json");

/// Runs `stream`; the exit status.
pub(crate) fn run(a: &StreamArgs, c: &dyn Connector, con: &mut Console<'_>) -> u8 {
    let _ = (a, c);
    control::fail(con, true, &not_built("stream"))
}
