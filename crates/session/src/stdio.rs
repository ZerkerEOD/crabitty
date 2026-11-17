//! `stdio`: the SSH bridge (spec 4.2 item 3): connect (autostarting),
//! send the preamble, splice standard input and output with the socket.
//! Owner: WP-DAEMON (calls `session_transport::run_bridge`, WP-TRANSPORT).
//!
//! The endpoint is this user's (`<P>_SESSIOND_SOCKET` when set); the
//! bridge parses nothing but writes the 64-byte preamble, so client and
//! daemon negotiate versions end to end.

use std::ffi::OsString;
use std::process::ExitCode;

pub(crate) fn main(args: &[OsString]) -> ExitCode {
    let name = hermitty_brand::SESSION_BINARY_NAME;
    if let Some(a) = args.first() {
        eprintln!("{name}: stdio: unknown argument {a:?}");
        return ExitCode::from(crate::EXIT_USAGE);
    }
    let Some(dirs) = hermitty_config::dirs::AppDirs::from_env() else {
        eprintln!("{name}: no home or application data directory");
        return ExitCode::FAILURE;
    };
    match hermitty_session_transport::Endpoint::from_env_or(&dirs) {
        Ok(e) => hermitty_session_transport::run_bridge(&e),
        Err(e) => {
            eprintln!("{name}: {e}");
            ExitCode::FAILURE
        }
    }
}
