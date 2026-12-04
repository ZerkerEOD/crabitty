//! `sessiond --start [--json]`: starts this account's background session
//! service when it does not answer, and says how.
//!
//! The start is the one every command that may start the service uses
//! (`crabitty_session_transport::start_local`): on Linux the installed
//! systemd user unit, else a transient user unit, on macOS the installed
//! launchd agent, else a launchd job of its own; else a detached process
//! of its own. A hello then checks that the service answers.
//!
//! `--json`: see `start-schema.json`; a failure prints the object of
//! `error-schema.json` with the same exit status.

use crabitty_core::launch::exit_code;
use crabitty_session_transport::Started;

use super::control::{self, CtlError};
use super::port::Connector;
use super::run::Console;

/// The JSON Schema of the `--json` answer.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const SCHEMA: &str = include_str!("start-schema.json");

/// Runs `sessiond --start`; the exit status.
pub(crate) fn run(c: &dyn Connector, con: &mut Console<'_>, json: bool) -> u8 {
    match c.start() {
        Ok(how) => {
            if json {
                // Written by hand so that `v` comes first; the word is one
                // of six fixed ones.
                let _ = writeln!(con.out, "{{\"v\":1,\"started\":\"{}\"}}", how.word());
            } else {
                let _ = writeln!(con.out, "{}", sentence(how));
            }
            let _ = con.out.flush();
            exit_code::SUCCESS
        }
        Err(e) => control::fail(con, json, &CtlError::Client(e)),
    }
}

/// What a person reads.
pub(crate) fn sentence(how: Started) -> &'static str {
    match how {
        Started::AlreadyRunning => "The background session service is already running.",
        Started::Unit => "Started the background session service through its systemd user unit.",
        Started::TransientUnit => {
            "Started the background session service as a temporary systemd user unit, as none is installed."
        }
        Started::Agent => "Started the background session service through its launchd agent.",
        Started::TransientAgent => {
            "Started the background session service through launchd, as a job of its own for this socket."
        }
        Started::Detached if cfg!(target_os = "macos") => {
            "Started the background session service as a separate process, without launchd."
        }
        Started::Detached => {
            "Started the background session service as a separate process, without a systemd user manager."
        }
    }
}
