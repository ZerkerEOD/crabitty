//! `ctl …`: the control commands (spec 8.1): `ls`, `kill`, `kill-server`,
//! `rename`, `promote`, `new -d`, `detach`, `resurrect`, `resize-policy`,
//! `sessiond --status|--stop|--verify-log|--upgrade`, `tmux adopt`,
//! `events tail`, `notify test|secret`, `hook-env`, `relay` (WP-RELAYD's
//! `relay.rs`), `hook` (WP-PHOST's `hook.rs`) and `access` (who else on
//! this machine may attach, `access.rs`). Owner: WP-CLI.
//!
//! The launcher `exec`s `<session executable> ctl <command> <words…>`
//! (`crabitty_core::launch::session_argv`); the words are parsed again here
//! with the launcher's own parser, so both agree. Exit statuses are spec
//! 8.4's (`crabitty_core::launch::exit_code`).

use std::ffi::OsString;
use std::io::{BufRead as _, IsTerminal as _, Write as _};
use std::process::ExitCode;

use crabitty_core::launch::{SessionCommand, exit_code, parse_session_command};

mod access;
mod devices;
// Crate-visible for the in-terminal client: `attach -t` on an open window
// that is not a session yet (`run::attach_window`).
pub(crate) mod gui;
mod hidden;
mod hook;
mod ls;
mod notify_push;
mod pair;
// `port` and `run` are crate-visible for the in-terminal client
// (`client.rs`): `run::attach_nesting` is the nesting check of spec 8.3
// before an attach, on a `port::Port`.
pub(crate) mod port;
mod relay;
pub(crate) mod run;
mod service;
mod sync;
#[cfg(test)]
mod tests;

/// The usage of the command `args` names when its words ask for it with
/// `--help` or `-h` (`launch::asks_for_help`): the Phase 6 commands' own
/// usage, else the session command's lines of the launcher's usage.
pub(crate) fn help(args: &[OsString]) -> Option<String> {
    let rest = args.get(1..).unwrap_or_default();
    let (usage, words): (fn() -> String, &[OsString]) = match args.first()?.to_str()? {
        "pair" => (pair::usage, rest),
        "remote" => (pair::remote_usage, rest),
        "devices" => (devices::usage, rest),
        "access" => (access::usage, rest),
        "service" => (service::usage, rest),
        "sync" => (sync::usage, rest),
        "notify" if args.get(1).and_then(|a| a.to_str()) == Some("push") => {
            (notify_push::usage, args.get(2..).unwrap_or_default())
        }
        "relay" => (relay::usage, rest),
        _ => return crabitty_core::launch::session_command_help(args),
    };
    crabitty_core::launch::asks_for_help(words).then(|| format!("{}\n", usage()))
}

pub(crate) fn main(args: &[OsString]) -> ExitCode {
    // `<command> --help`: its usage on standard output, before anything
    // reads standard input or connects.
    if let Some(u) = help(args) {
        print!("{u}");
        return ExitCode::SUCCESS;
    }
    match args.first().and_then(|a| a.to_str()) {
        // Before any parsing: a hook fails open on anything (spec 16.3).
        Some("hook") => return hook::main(&args[1..]),
        Some("relay") => return relay::main(&args[1..]),
        // Phase 6 (supporter-services spec 16; WP-CLI6).
        Some("pair") => return pair::main(&args[1..]),
        Some("remote") => return pair::remote_main(&args[1..]),
        Some("devices") => return devices::main(&args[1..]),
        // Session sharing: edits the config file; no request to a daemon
        // that it does not have.
        Some("access") => return access::main(&args[1..]),
        Some("service") => return service::main(&args[1..]),
        Some("sync") => return sync::main(&args[1..]),
        Some("notify") if args.get(1).and_then(|a| a.to_str()) == Some("push") => {
            return notify_push::main(&args[2..]);
        }
        _ => {}
    }
    let cmd = match parse_session_command(args) {
        Some(Ok(c)) => c,
        Some(Err(e)) => {
            eprintln!(
                "{}: {e}\n{}",
                crabitty_brand::BINARY_NAME,
                crabitty_core::launch::session_usage()
            );
            return ExitCode::from(exit_code::USAGE);
        }
        None => {
            eprintln!(
                "{}: not a control command\n{}",
                crabitty_brand::BINARY_NAME,
                crabitty_core::launch::session_usage()
            );
            return ExitCode::from(exit_code::USAGE);
        }
    };
    let connector = port::Live::new(matches!(cmd, SessionCommand::EventsTail { .. }));
    let mut out = std::io::stdout().lock();
    let mut err = std::io::stderr();
    // Not locked here: `ask` reads lines from it too.
    let mut input = std::io::stdin();
    let interactive = input.is_terminal();
    let mut ask = |q: &str| -> bool {
        let mut e = std::io::stderr();
        let _ = write!(e, "{q}");
        let _ = e.flush();
        let mut line = String::new();
        if std::io::stdin().lock().read_line(&mut line).is_err() {
            return false;
        }
        matches!(line.trim(), "y" | "Y" | "yes" | "Yes" | "YES")
    };
    let inside = std::env::var_os(crabitty_core::env::session_variable())
        .and_then(|v| crabitty_core::env::SessionEnv::parse(&v));
    let mut con = run::Console {
        out: &mut out,
        err: &mut err,
        interactive,
        ask: &mut ask,
        stdin: &mut input,
        now_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
        inside,
        cwd: std::env::current_dir().ok(),
    };
    let code = run::run(&cmd, &connector, &mut con);
    let _ = con.out.flush();
    ExitCode::from(code)
}
