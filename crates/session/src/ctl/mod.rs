//! `ctl …`: the control commands (spec 8.1): `ls`, `kill`, `kill-server`,
//! `rename`, `new -d`, `detach`, `resurrect`, `resize-policy`, `events`,
//! `notify`, `tmux adopt`, `relay` (WP-RELAYD's `relay.rs`) and `hook`
//! (WP-PHOST's `hook.rs`). Owner: WP-CLI.

use std::ffi::OsString;
use std::process::ExitCode;

mod hook;
mod relay;

pub(crate) fn main(args: &[OsString]) -> ExitCode {
    match args.first().and_then(|a| a.to_str()) {
        Some("hook") => hook::main(&args[1..]),
        Some("relay") => relay::main(&args[1..]),
        _ => crate::not_implemented("control commands"),
    }
}
