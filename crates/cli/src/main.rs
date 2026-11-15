//! The executable. Kept tiny: the startup trace starts first, then the
//! command line is parsed, then the platform shell takes over (renderer
//! spec section 12). Phase 3's single-instance launcher and later
//! subcommands (`sessiond`, Phase 5) attach here.

#![forbid(unsafe_code)]

use std::process::ExitCode;

use hermitty_core::{Invocation, launch, trace};

fn main() -> ExitCode {
    let invocation = match launch::parse_args(std::env::args_os().skip(1)) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("{}: {e}\n{}", hermitty_brand::BINARY_NAME, launch::usage());
            return ExitCode::from(2);
        }
    };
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
        trace::mark("main");
    }
    run(options)
}

#[cfg(target_os = "linux")]
fn run(options: hermitty_core::LaunchOptions) -> ExitCode {
    hermitty_shell_gtk::run(options)
}

#[cfg(windows)]
fn run(options: hermitty_core::LaunchOptions) -> ExitCode {
    hermitty_shell_windows::run(options)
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
