//! `ctl pair [-H HOST] [--role ro|rw|admin] [--broker] [--join] [--ttl S]` and
//! `ctl pair accept` (the URI from standard input, never an argument)
//! (supporter-services spec 16; `remote add`, the SSH bootstrap of 7.4,
//! is WP-CLI6's to route). Owner: WP-CLI6; a stub in the WP-0 skeleton.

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
