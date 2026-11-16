//! `client`: the in-terminal client (spec 9). Owner: WP-TUIC.

use std::ffi::OsString;
use std::process::ExitCode;

pub(crate) fn main(args: &[OsString]) -> ExitCode {
    let _ = args;
    match hermitty_tui::app::run() {
        hermitty_tui::app::Exit::Detached => ExitCode::SUCCESS,
        hermitty_tui::app::Exit::SessionEnded(code) => {
            ExitCode::from(code.map_or(0, |c| (c & 0xff) as u8))
        }
        hermitty_tui::app::Exit::Failed(m) => {
            eprintln!("{}: {m}", hermitty_brand::SESSION_BINARY_NAME);
            ExitCode::FAILURE
        }
    }
}
