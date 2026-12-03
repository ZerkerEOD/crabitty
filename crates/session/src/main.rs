//! The session executable (`docs/specs/remote-sessions.md` 3.1, 8):
//! `daemon`, `stdio` (the SSH bridge), `client` (the in-terminal client)
//! and `ctl` (control commands). The launcher maps the user-facing commands
//! onto it by `exec` and links none of it. It is also the askpass helper
//! of the in-terminal client's `ssh` (`askpass.rs`): `ssh` runs it with the
//! prompt as the only argument and the askpass endpoint in the
//! environment.
//!
//! Owner: WP-DAEMON (this file, `daemon.rs`, `stdio.rs`); WP-TUIC
//! (`client.rs`); WP-CLI (`ctl/` except `ctl/relay.rs`, WP-RELAYD, and
//! `ctl/hook.rs`, WP-PHOST). `daemon` and `stdio` are implemented
//! (WP-DAEMON); the others report what is not implemented yet.
//!
//! `unsafe` is denied; the two exceptions are `daemon.rs`'s descriptor
//! close and its removal of toolkit variables from the environment, each
//! allowed on its function alone with its safety argument.

#![deny(unsafe_code)]

use std::process::ExitCode;

mod askpass;
mod client;
mod ctl;
mod daemon;
mod guest;
mod stdio;

/// Usage error (spec 8.4).
const EXIT_USAGE: u8 = 2;

fn main() -> ExitCode {
    // The uid rule: one account, before anything else.
    if let Err(m) = crabitty_privilege::uid::check() {
        eprintln!("{}: {m}", crabitty_brand::SESSION_BINARY_NAME);
        return ExitCode::FAILURE;
    }
    let all: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if askpass::requested(&all) {
        return askpass::helper_main(&all);
    }
    let mut args = all.into_iter();
    let sub = args.next();
    let rest: Vec<std::ffi::OsString> = args.collect();
    match sub.as_ref().and_then(|s| s.to_str()) {
        Some("daemon") => daemon::main(&rest),
        Some("stdio") => stdio::main(&rest),
        Some("client") => client::main(&rest),
        Some("ctl") => ctl::main(&rest),
        Some("--version") => {
            println!(
                "{} {}",
                crabitty_brand::SESSION_BINARY_NAME,
                env!("CARGO_PKG_VERSION")
            );
            ExitCode::SUCCESS
        }
        Some("--help" | "-h") => {
            println!("{}", usage());
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("{}", usage());
            ExitCode::from(EXIT_USAGE)
        }
    }
}

/// This executable's own usage (its commands are run by the launcher).
fn usage() -> String {
    format!(
        "usage: {} daemon|stdio|client|ctl …\n(normally run by {}; see `{} --help`)",
        crabitty_brand::SESSION_BINARY_NAME,
        crabitty_brand::BINARY_NAME,
        crabitty_brand::BINARY_NAME
    )
}
