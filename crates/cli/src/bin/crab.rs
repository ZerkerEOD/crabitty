//! The helper program a person runs inside a pane, for the small commands
//! that act on the pane they are in.
//!
//! Not built yet: it says so and exits with status 2.

use std::process::ExitCode;

fn main() -> ExitCode {
    // r6: C fills this
    eprintln!(
        "{}: helper commands for {} (not built yet)",
        crabitty_brand::HELPER_BINARY_NAME,
        crabitty_brand::PRODUCT_NAME
    );
    ExitCode::from(2)
}
