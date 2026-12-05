//! Windows: the pane host. One runs per pane: it starts the pane's
//! program on a pseudoconsole and keeps the pseudoconsole alive, so that
//! the process that shows the pane (a window, the session daemon) can
//! change without ending the program. A pseudoconsole lives only as long
//! as the process that made it and cannot be given to another process,
//! which is why this process exists. Its control pipe carries the frames
//! of `crabitty_pty::hostwire`; the system calls are the pty crate's
//! (`crabitty_pty::hosted`), the decisions are in `state.rs`.
//!
//! It is started only by the terminal, from the terminal's own folder,
//! with `--pipe <control pipe> --owner <process id>`. Elsewhere than on
//! Windows it says that it runs on Windows only and exits with status 2.

#[cfg(windows)]
mod host;
// The decisions are compiled and tested on every system; only Windows
// runs them.
#[cfg_attr(not(windows), allow(dead_code))]
mod state;

use std::process::ExitCode;

fn main() -> ExitCode {
    #[cfg(windows)]
    {
        let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
        host::main(&args)
    }
    #[cfg(not(windows))]
    {
        eprintln!(
            "{}: keeps a pane of {} running; it runs on Windows only",
            crabitty_brand::PANE_HOST_BINARY_NAME,
            crabitty_brand::PRODUCT_NAME
        );
        ExitCode::from(2)
    }
}
