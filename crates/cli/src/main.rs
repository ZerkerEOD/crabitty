//! The executable. Kept tiny: the start instant is taken first, then the
//! command line is parsed, the startup trace started (with `main` at that
//! first instant), and the platform shell takes over (renderer spec
//! section 12). The trace is written at exit if the shell did not write it
//! earlier. Phase 3's single-instance launcher and later subcommands
//! (`sessiond`, Phase 5) attach here.

#![forbid(unsafe_code)]

use std::process::ExitCode;
use std::time::Instant;

use hermitty_core::{Invocation, launch, trace};

fn main() -> ExitCode {
    let start = Instant::now();
    let invocation = match launch::parse_args(std::env::args_os().skip(1)) {
        Ok(i) => i,
        Err(e) => {
            #[cfg(windows)]
            attach_console();
            eprintln!("{}: {e}\n{}", hermitty_brand::BINARY_NAME, launch::usage());
            return ExitCode::from(2);
        }
    };
    #[cfg(windows)]
    if matches!(invocation, Invocation::Version | Invocation::Help) {
        attach_console();
    }
    let options = match invocation {
        Invocation::Version => {
            println!(
                "{} {}",
                hermitty_brand::PRODUCT_NAME,
                env!("CARGO_PKG_VERSION")
            );
            return ExitCode::SUCCESS;
        }
        Invocation::Help => {
            print!("{}", launch::usage());
            return ExitCode::SUCCESS;
        }
        Invocation::Run(options) => options,
    };
    if let Some(sink) = options.startup_trace.clone() {
        trace::init(sink);
        trace::mark_instant("main", start, &[]);
    }
    let code = run(options);
    trace::finish();
    code
}

#[cfg(target_os = "linux")]
fn run(options: hermitty_core::LaunchOptions) -> ExitCode {
    hermitty_shell_gtk::run(options)
}

#[cfg(windows)]
fn run(options: hermitty_core::LaunchOptions) -> ExitCode {
    hermitty_shell_windows::run(options)
}

/// A Windows release build uses the GUI subsystem and starts without a
/// console (`build.rs`): connect standard output and error to the console
/// of the shell that started us (handles already redirected to a file or
/// pipe are kept) before printing `--version` or `--help`. Without a
/// parent console the text goes nowhere, which is what a GUI program
/// started from Explorer does.
#[cfg(windows)]
fn attach_console() {
    let _ = hermitty_shell_windows::attach_parent_console();
}

#[cfg(not(any(target_os = "linux", windows)))]
fn run(options: hermitty_core::LaunchOptions) -> ExitCode {
    let _ = options;
    eprintln!(
        "{}: no shell for this platform yet",
        hermitty_brand::BINARY_NAME
    );
    ExitCode::FAILURE
}
