//! The askpass helper mode (ADR 0105; plugins spec 8.3). The broker runs
//! `ssh`, `ssh-keygen` and `ssh-add` for service plugins with
//! `SSH_ASKPASS=<this tool>`, `SSH_ASKPASS_REQUIRE=force` and the one-time
//! endpoint of that run in `<ENV_PREFIX>_ASKPASS_SOCKET` and `..._TOKEN`.
//! The program runs this tool with the prompt as the only argument; the
//! tool hands the prompt to the GUI over the endpoint, which shows a
//! host-drawn prompt attributed to the plugin, and prints the answer on
//! standard output for the program. Exit status 1 is "cancelled". The
//! plugin never sees the answer.

use std::process::ExitCode;

use crabitty_plugin_host::service_askpass::{self, AskKind};

/// Whether this process was started as the askpass helper.
pub fn requested() -> bool {
    let (socket, _) = service_askpass::env_names();
    std::env::var_os(socket).is_some()
}

/// Runs the helper: `args` are the program's (the prompt first).
pub fn main(args: &[String]) -> ExitCode {
    let (socket, token) = service_askpass::env_names();
    let socket = std::env::var_os(socket).unwrap_or_default();
    let Some(token) = std::env::var(token)
        .ok()
        .and_then(|t| service_askpass::unhex(&t))
    else {
        return ExitCode::from(1);
    };
    let prompt = args.first().map_or("", String::as_str);
    let kind = AskKind::from_env(std::env::var("SSH_ASKPASS_PROMPT").ok().as_deref());
    ask(std::path::Path::new(&socket), &token, kind, prompt)
}

#[cfg(unix)]
fn ask(socket: &std::path::Path, token: &[u8; 32], kind: AskKind, prompt: &str) -> ExitCode {
    use std::io::Write as _;
    match service_askpass::ask_over(socket, token, kind, prompt) {
        Ok(Some(answer)) => {
            let mut out = std::io::stdout().lock();
            if out
                .write_all(answer.as_bytes())
                .and_then(|()| out.write_all(b"\n"))
                .and_then(|()| out.flush())
                .is_err()
            {
                return ExitCode::from(1);
            }
            ExitCode::SUCCESS
        }
        _ => ExitCode::from(1),
    }
}

#[cfg(not(unix))]
fn ask(_: &std::path::Path, _: &[u8; 32], _: AskKind, _: &str) -> ExitCode {
    ExitCode::from(1)
}
