//! `ctl sync status|now|enable|invite|join|rotate|recovery` (`join`
//! reads the URI from standard input) (supporter-services spec 16). Owner: WP-CLI6; a stub in the
//! WP-0 skeleton.

use std::ffi::OsString;
use std::process::ExitCode;

use hermitty_core::launch::exit_code;

pub(crate) fn main(args: &[OsString]) -> ExitCode {
    let _ = args;
    eprintln!(
        "{}: this command is not built yet",
        hermitty_brand::BINARY_NAME
    );
    ExitCode::from(exit_code::FAILURE)
}
