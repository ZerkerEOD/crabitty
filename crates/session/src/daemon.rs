//! `daemon [--detach | --foreground] [--take-over]` (spec 4.2, 4.4).
//! Owner: WP-DAEMON (UPGRADE adds `--take-over` in wave 4).

use std::ffi::OsString;
use std::process::ExitCode;

pub(crate) fn main(args: &[OsString]) -> ExitCode {
    let _ = args;
    let _ = hermitty_sessiond::run;
    crate::not_implemented("the session daemon")
}
