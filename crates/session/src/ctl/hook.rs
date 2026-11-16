//! `ctl hook PLUGIN-ID [ARGS…]` (spec 16.3). Owner: WP-PHOST.
//!
//! Fails open, always: no daemon, an unknown plugin, a timeout or any
//! error exits 0 with no output. The WP-0 skeleton does exactly that.

use std::ffi::OsString;
use std::process::ExitCode;

pub(crate) fn main(args: &[OsString]) -> ExitCode {
    let _ = args;
    ExitCode::SUCCESS
}
