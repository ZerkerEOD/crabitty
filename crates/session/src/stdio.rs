//! `stdio`: the SSH bridge (spec 4.2 item 3): connect (autostarting),
//! send the preamble, splice standard input and output with the socket.
//! Owner: WP-DAEMON (calls `session_transport::run_bridge`, WP-TRANSPORT).

use std::ffi::OsString;
use std::process::ExitCode;

pub(crate) fn main(args: &[OsString]) -> ExitCode {
    let _ = args;
    let _ = hermitty_session_transport::run_bridge;
    crate::not_implemented("the SSH bridge")
}
