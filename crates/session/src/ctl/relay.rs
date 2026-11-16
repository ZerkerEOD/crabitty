//! `ctl relay enroll URL | status | watch -H HOST | unwatch -H HOST`
//! (spec 15.2). Owner: WP-RELAYD.

use std::ffi::OsString;
use std::process::ExitCode;

pub(crate) fn main(args: &[OsString]) -> ExitCode {
    let _ = args;
    crate::not_implemented("relay commands")
}
