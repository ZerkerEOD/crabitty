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
// `agents …`: the kept record of agent runs, asked of the agents plugin.
mod agents;
// `sessiond --at-login on|off|status`.
mod at_login;
mod capture;
mod commands;
// The control API's client: a library part for the commands here and for
// the MCP server of a later package.
pub(crate) mod control;
#[cfg(test)]
mod control_tests;
mod devices;
mod exec;
// `features`: what this command line can do, without connecting.
mod features;
// Crate-visible for the in-terminal client: `attach -t` on an open window
// that is not a session yet (`run::attach_window`).
pub(crate) mod gui;
mod hidden;
// `history …`: the audit log's history search from a command line.
mod history;
mod hook;
mod ls;
// Programs that drive sessions: closing panes and tabs, forgetting, new
// tabs, splits, the answer of a new session.
mod manage;
// Moving tabs and panes between sessions of one daemon: `join`,
// `move-tab`, `move-pane`, `detach-pane`.
mod move_in;
// The MCP server of the control API (session-control 10).
mod mcp;
mod notify_push;
mod pair;
// `port` and `run` are crate-visible for the in-terminal client
// (`client.rs`): `run::attach_nesting` is the nesting check of spec 8.3
// before an attach, on a `port::Port`.
pub(crate) mod port;
// Tests of `ls --panes`, `capture --json` and `send --key` with the
// commands of programs that drive sessions.
#[cfg(test)]
mod read_tests;
mod relay;
pub(crate) mod run;
mod send;
mod service;
// A pane's screen as JSON, shared by `capture --json` and `stream`.
mod screen;
mod start;
// The screen stream of programs that drive sessions.
mod stream;
mod sync;
mod target;
#[cfg(test)]
mod tests;
mod token;
mod wait;
mod watch;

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
        "history" => (history::usage, rest),
        "agents" => (agents::usage, rest),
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
        // Reads logs itself; never a control request to a daemon.
        Some("history") => return history::main(&args[1..]),
        // Asks the agents plugin over its channel; never a control request,
        // and never starts this computer's daemon.
        Some("agents") => return agents::main(&args[1..]),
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
    if let SessionCommand::Control(cc) = &cmd {
        return control_main(cc);
    }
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

/// The caller's keychain for control tokens: the plugin tool's secret
/// helper beside this executable on Unix, which serves the Secret Service
/// on Linux (this executable links no D-Bus client) and the login keychain
/// on macOS (with the Keychain's questions off, in a process of its own
/// with a deadline); Credential Manager on Windows. Without one, every
/// call is unavailable with the reason; no file is ever used instead.
fn caller_keychain() -> Box<dyn crabitty_keychain::Keychain> {
    #[cfg(unix)]
    {
        let tool = std::env::current_exe()
            .ok()
            .and_then(|e| Some(e.parent()?.join(crabitty_brand::PLUGIN_TOOL_BINARY_NAME)))
            .filter(|p| p.is_file());
        match tool {
            Some(t) => Box::new(
                crabitty_keychain::HeadlessChain::empty()
                    .with_tool(crabitty_keychain::tool::ToolStore::new(&t)),
            ),
            None => Box::new(crabitty_keychain::Unavailable(
                "the secret helper is not installed beside this program".into(),
            )),
        }
    }
    #[cfg(not(unix))]
    {
        crabitty_keychain::platform()
    }
}

/// `send`, `capture`, `wait`, `run`, `watch`, `commands`, `token` and
/// `mcp`.
fn control_main(cmd: &crabitty_core::launch::control::ControlCommand) -> ExitCode {
    use std::sync::Arc;
    // The MCP server: standard input and output are its protocol, so no
    // console holds them and Ctrl+C ends it as any signal does (its
    // connections close, which withdraws what still waits).
    if let crabitty_core::launch::control::ControlCommand::Mcp(a) = cmd {
        return mcp::main(a, caller_keychain().as_ref());
    }
    use std::sync::atomic::AtomicBool;
    // Ctrl+C sets the flag (a call that waits is withdrawn); a second one
    // ends the process as usual.
    let interrupt = Arc::new(AtomicBool::new(false));
    #[cfg(unix)]
    {
        use signal_hook::consts::signal::SIGINT;
        let _ = signal_hook::flag::register_conditional_default(SIGINT, Arc::clone(&interrupt));
        let _ = signal_hook::flag::register(SIGINT, Arc::clone(&interrupt));
    }
    // `-H`, `--of` or `-D`: every connection goes that way, and the
    // session and pane variables of this process, which name a pane of this
    // machine's own daemon, name nothing there.
    let reach = cmd.reach().clone();
    let own = reach.is_own();
    let connector = port::Live::reaching(reach);
    let keychain = caller_keychain();
    let mut out = std::io::stdout().lock();
    let mut err = std::io::stderr();
    let mut input = std::io::stdin();
    let mut no = |_: &str| false;
    let inside = std::env::var_os(crabitty_core::env::session_variable())
        .and_then(|v| crabitty_core::env::SessionEnv::parse(&v))
        .filter(|_| own);
    let mut con = run::Console {
        out: &mut out,
        err: &mut err,
        interactive: false,
        ask: &mut no,
        stdin: &mut input,
        now_ms: 0,
        inside,
        cwd: None,
    };
    let env = control::CtlEnv {
        keychain: keychain.as_ref(),
        pane: control::pane_from_env().filter(|_| own),
        interrupt: &interrupt,
    };
    let code = control::run(cmd, &connector, &mut con, &env);
    let _ = con.out.flush();
    ExitCode::from(code)
}
