//! Windows: the pane host. One runs per pane: it starts the pane's
//! program on a pseudoconsole and keeps the pseudoconsole alive, so that
//! the process that shows the pane (a window, the session daemon) can
//! change without ending the program. Its control pipe carries the frames
//! of `crabitty_pty::hostwire`.
//!
//! Not built yet: on every system it says so and exits with status 2.

use std::process::ExitCode;

fn main() -> ExitCode {
    // r6: P-win fills this
    let _ = crabitty_pty::hostwire::VERSION;
    eprintln!(
        "{}: keeps a pane of {} running on Windows (not built yet)",
        crabitty_brand::PANE_HOST_BINARY_NAME,
        crabitty_brand::PRODUCT_NAME
    );
    ExitCode::from(2)
}
