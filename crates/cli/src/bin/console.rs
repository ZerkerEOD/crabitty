//! Windows: the console build of the launcher. The main executable is a
//! window program, and a console does not wait for a window program or
//! show its output, so typing the command in a console runs this build,
//! which runs the in-terminal client and every command in the console
//! with real exit codes and hands window starts to the main executable.
//!
//! Not built yet: it says so and exits with status 2.

use std::process::ExitCode;

fn main() -> ExitCode {
    // r6: T fills this
    eprintln!(
        "{}: the console build of {} (not built yet)",
        crabitty_brand::CONSOLE_BINARY_NAME,
        crabitty_brand::PRODUCT_NAME
    );
    ExitCode::from(2)
}
