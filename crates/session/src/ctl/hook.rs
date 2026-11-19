//! `ctl hook PLUGIN-ID [ARGS…]` (remote-sessions spec 16.3). Owner:
//! WP-PHOST.
//!
//! Programs such as coding agents run `<launcher> hook <plugin-id> <hook>
//! [ARGS…]` with the event JSON on standard input; the launcher execs this.
//! It reads at most 1 MiB, connects to the daemon named by `<P>_SESSION`
//! (else the default endpoint) as a `Ctl` client, sends `HookCall` with
//! `<P>_PANE`, waits for the reply (the daemon ends the wait at the hook's
//! declared timeout) and writes the plugin's reply to standard output.
//!
//! Fails open, always (ADR 0121): no daemon (a hook never starts one), an
//! unknown or disabled plugin, a timeout, input over 1 MiB, arguments over
//! their caps, any error: exit 0 with no output, which the calling program
//! treats as "no decision". Nothing but the plugin's reply is ever printed.
//!
//! Standard input is not read when it is a terminal: a program that runs
//! its hook with an argument may leave its own terminal as the hook's
//! standard input (Codex's `notify`), and reading it would block the call
//! and swallow the user's keystrokes. A trailing argument over the argument
//! cap that starts with `{` (Codex's event JSON, which may outgrow 4 KiB)
//! becomes the payload when standard input gave nothing; the payload cap
//! still applies to it.

use std::ffi::OsString;
use std::io::{IsTerminal as _, Read, Write as _};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use crabitty_session_proto::ids::PaneId;
use crabitty_session_proto::msg::{ClientKind, ControlMsg};

/// Largest payload read from standard input and largest reply written.
const MAX_BYTES: usize = 1 << 20;
/// Most arguments after the plugin id (the hook name included).
const MAX_ARGS: usize = 16;
/// Largest argument.
const MAX_ARG: usize = 4 << 10;
/// Longest plugin id.
const MAX_PLUGIN_ID: usize = 255;
/// How long the command waits for the daemon at most: the longest hook
/// timeout (600 s) plus slack; the daemon answers earlier.
const WAIT: Duration = Duration::from_secs(610);

pub(crate) fn main(args: &[OsString]) -> ExitCode {
    if let Some(reply) = run(args) {
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(&reply).and_then(|()| out.flush());
    }
    ExitCode::SUCCESS
}

fn env(name: &str) -> Option<OsString> {
    std::env::var_os(format!("{}_{name}", crabitty_brand::ENV_PREFIX))
}

/// Everything up to the reply; `None` is "no decision".
fn run(args: &[OsString]) -> Option<Vec<u8>> {
    let stdin = std::io::stdin();
    let tty = stdin.is_terminal();
    let request = request(args, &mut stdin.lock(), tty, env("PANE"))?;
    let endpoint = endpoint(env("SESSION"))?;
    let transport = crabitty_session_transport::connect_local(
        &endpoint,
        // A hook never starts a daemon.
        crabitty_session_transport::Autostart::Never,
    )
    .ok()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("hook".into())
        .spawn(move || {
            let r = (|| {
                // The request waits as long as the command does (the
                // client's default request timer is 60 s, shorter than a
                // hook's longest declared timeout).
                let timing = crabitty_session_client::Timing {
                    request: WAIT,
                    ..crabitty_session_client::Timing::default()
                };
                let mut c = crabitty_session_client::Connection::open_with(
                    transport,
                    crabitty_session_client::HelloOptions {
                        client_kind: ClientKind::Ctl,
                        features: 0,
                        // Frames, not messages: a 1 MiB payload is sent in
                        // fragments; the message caps of `HookCall` and
                        // `HookReply` hold a 1 MiB payload or reply.
                        max_frame: crabitty_session_proto::MAX_MAX_FRAME,
                        app_version: env!("CARGO_PKG_VERSION").into(),
                        resume: false,
                    },
                    timing,
                )
                .ok()?;
                c.control(request).ok()
            })();
            let _ = tx.send(r);
        })
        .ok()?;
    reply(rx.recv_timeout(WAIT).ok()??)
}

/// The `HookCall` for `args` (plugin id, hook name, arguments), standard
/// input (not read when `stdin_tty`) and `<P>_PANE`; `None` when anything
/// is over a cap or not text.
fn request(
    args: &[OsString],
    stdin: &mut dyn Read,
    stdin_tty: bool,
    pane: Option<OsString>,
) -> Option<ControlMsg> {
    let (plugin, rest) = args.split_first()?;
    let plugin = plugin.to_str()?;
    if plugin.is_empty() || plugin.len() > MAX_PLUGIN_ID || plugin.chars().any(char::is_control) {
        return None;
    }
    if rest.is_empty() || rest.len() > MAX_ARGS {
        return None;
    }
    let mut list = Vec::with_capacity(rest.len());
    for a in rest {
        list.push(a.to_str()?.to_owned());
    }
    let mut payload = Vec::new();
    if !stdin_tty {
        stdin
            .take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut payload)
            .ok()?;
    }
    if payload.len() > MAX_BYTES {
        return None;
    }
    // An event JSON passed as the last argument after the hook name that
    // outgrew the argument cap is the payload, when there is no other.
    if payload.is_empty()
        && list.len() >= 2
        && list
            .last()
            .is_some_and(|a| a.len() > MAX_ARG && a.trim_start().starts_with('{'))
    {
        payload = list.pop()?.into_bytes();
        if payload.len() > MAX_BYTES {
            return None;
        }
    }
    if list.iter().any(|a| a.len() > MAX_ARG) {
        return None;
    }
    // A value that does not parse is ignored (the call is unverified).
    let pane = pane
        .and_then(|p| p.to_str()?.trim().parse::<u64>().ok())
        .map(PaneId);
    Some(ControlMsg::HookCall {
        plugin: plugin.to_owned(),
        args: list,
        payload,
        pane,
    })
}

/// The socket path of `<P>_SESSION=<socket path>,<session id>,<epoch>`,
/// parsed from the right (the path may contain commas, spec 5.11).
fn session_socket(v: &str) -> Option<PathBuf> {
    let (rest, epoch) = v.rsplit_once(',')?;
    let (path, session) = rest.rsplit_once(',')?;
    epoch.parse::<u64>().ok()?;
    session.parse::<u64>().ok()?;
    (!path.is_empty()).then(|| PathBuf::from(path))
}

/// The daemon to ask: the one `<P>_SESSION` names (checked like the
/// socket override), else the default endpoint.
fn endpoint(session: Option<OsString>) -> Option<crabitty_session_transport::Endpoint> {
    let dirs = crabitty_config::dirs::AppDirs::from_env()?;
    let named = session.and_then(|s| session_socket(s.to_str()?));
    match named {
        Some(path) => {
            let var = crabitty_session_transport::Endpoint::env_var();
            crabitty_session_transport::Endpoint::from_lookup(&dirs, &|k| {
                (k == var).then(|| path.clone().into_os_string())
            })
            .ok()
        }
        None => crabitty_session_transport::Endpoint::from_env_or(&dirs).ok(),
    }
}

/// What to print for the daemon's answer: the plugin's bytes, or nothing.
fn reply(m: ControlMsg) -> Option<Vec<u8>> {
    match m {
        ControlMsg::HookReply { reply: Some(b) } if b.len() <= MAX_BYTES => Some(b),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    /// The command and its request wait longer than the longest hook
    /// timeout a manifest may declare (600 s), so a long hold is not cut.
    #[test]
    fn the_wait_outlasts_the_longest_hook_timeout() {
        assert!(super::WAIT > std::time::Duration::from_secs(600));
    }

    use super::*;

    fn os(v: &[&str]) -> Vec<OsString> {
        v.iter().map(OsString::from).collect()
    }

    #[test]
    fn requests_carry_the_hook_arguments_payload_and_pane() {
        let mut input: &[u8] = b"{\"hook_event_name\":\"Stop\"}";
        let r = request(
            &os(&["dev.example.agents", "claude", "Stop"]),
            &mut input,
            false,
            Some("12".into()),
        );
        assert_eq!(
            r,
            Some(ControlMsg::HookCall {
                plugin: "dev.example.agents".into(),
                args: vec!["claude".into(), "Stop".into()],
                payload: b"{\"hook_event_name\":\"Stop\"}".to_vec(),
                pane: Some(PaneId(12)),
            })
        );
        // A pane that does not parse: unverified, not refused.
        let mut empty: &[u8] = b"";
        let r = request(&os(&["p", "h"]), &mut empty, false, Some("x".into())).unwrap();
        assert!(matches!(r, ControlMsg::HookCall { pane: None, .. }));
    }

    #[test]
    fn every_cap_fails_open() {
        let big = vec![b'x'; MAX_BYTES + 1];
        let exact = vec![b'x'; MAX_BYTES];
        let none = |args: &[&str], input: &[u8]| {
            let mut i = input;
            request(&os(args), &mut i, false, None).is_none()
        };
        assert!(none(&[], b""));
        assert!(none(&["dev.example.agents"], b""), "no hook name");
        assert!(none(&["dev.example.agents", "claude"], &big));
        assert!(!none(&["dev.example.agents", "claude"], &exact));
        assert!(none(&["", "claude"], b""));
        assert!(none(&[&"p".repeat(256), "claude"], b""));
        assert!(none(&["a\nb", "claude"], b""));
        let many: Vec<&str> = std::iter::once("p").chain(["a"; 17]).collect();
        assert!(none(&many, b""));
        let long = "a".repeat(MAX_ARG + 1);
        assert!(none(&["p", "h", &long], b""));
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt as _;
            let bad = vec![OsString::from("p"), OsString::from_vec(vec![0xff, 0xfe])];
            assert!(request(&bad, &mut &b""[..], false, None).is_none());
        }
    }

    /// A reader that fails the test when read: standard input that is a
    /// terminal must never be touched.
    struct NeverRead;
    impl Read for NeverRead {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            panic!("standard input read although it is a terminal");
        }
    }

    #[test]
    fn a_terminal_on_standard_input_is_not_read() {
        let r = request(&os(&["p", "codex", "{}"]), &mut NeverRead, true, None).unwrap();
        assert_eq!(
            r,
            ControlMsg::HookCall {
                plugin: "p".into(),
                args: vec!["codex".into(), "{}".into()],
                payload: Vec::new(),
                pane: None,
            }
        );
        // Not a terminal: read as before.
        let mut input: &[u8] = b"in";
        let r = request(&os(&["p", "h"]), &mut input, false, None).unwrap();
        assert!(matches!(r, ControlMsg::HookCall { payload, .. } if payload == b"in"));
    }

    /// Codex's event JSON as the last argument, over the argument cap.
    fn big_json(len: usize) -> String {
        let pad = len - "{\"m\":\"\"}".len();
        format!("{{\"m\":\"{}\"}}", "x".repeat(pad))
    }

    #[test]
    fn a_long_trailing_json_argument_becomes_the_payload() {
        let json = big_json(MAX_ARG + 1);
        let moved = |args: &[&str], input: &[u8], tty: bool| {
            let mut i = input;
            request(&os(args), &mut i, tty, None)
        };
        let expect = |payload: &str| {
            Some(ControlMsg::HookCall {
                plugin: "p".into(),
                args: vec!["codex".into()],
                payload: payload.as_bytes().to_vec(),
                pane: None,
            })
        };
        // Empty standard input, or a terminal (never read).
        assert_eq!(moved(&["p", "codex", &json], b"", false), expect(&json));
        assert_eq!(moved(&["p", "codex", &json], b"", true), expect(&json));
        // Leading white space before the brace, as the plugin accepts.
        let spaced = format!("  {json}");
        assert_eq!(moved(&["p", "codex", &spaced], b"", false), expect(&spaced));
        // Large ones too: the payload cap is the limit, not the argument
        // cap (the system's own argument limit is far below it).
        let large = big_json(200 << 10);
        assert_eq!(moved(&["p", "codex", &large], b"", false), expect(&large));
        // At the cap it stays an argument.
        let exact = big_json(MAX_ARG);
        let r = moved(&["p", "codex", &exact], b"", false).unwrap();
        assert!(
            matches!(r, ControlMsg::HookCall { ref args, ref payload, .. }
            if args.len() == 2 && payload.is_empty())
        );
    }

    #[test]
    fn every_other_long_argument_still_fails_open() {
        let json = big_json(MAX_ARG + 1);
        let none = |args: &[&str], input: &[u8]| {
            let mut i = input;
            request(&os(args), &mut i, false, None).is_none()
        };
        // Standard input gave a payload: the long argument is refused.
        assert!(none(&["p", "codex", &json], b"{}"));
        // Not JSON-looking.
        let text = "x".repeat(MAX_ARG + 1);
        assert!(none(&["p", "codex", &text], b""));
        // Not the last argument.
        assert!(none(&["p", "codex", &json, "tail"], b""));
        // The hook name itself is never moved.
        assert!(none(&["p", &json], b""));
        // Another argument over the cap beside the moved one.
        assert!(none(&["p", "codex", &text, &json], b""));
        // Over the payload cap.
        let huge = big_json(MAX_BYTES + 1);
        assert!(none(&["p", "codex", &huge], b""));
    }

    #[test]
    fn only_the_plugins_reply_is_printed() {
        assert_eq!(
            reply(ControlMsg::HookReply {
                reply: Some(b"{}".to_vec())
            }),
            Some(b"{}".to_vec())
        );
        assert_eq!(reply(ControlMsg::HookReply { reply: None }), None);
        assert_eq!(
            reply(ControlMsg::HookReply {
                reply: Some(vec![0; MAX_BYTES + 1])
            }),
            None
        );
        assert_eq!(reply(ControlMsg::Done), None);
    }

    #[test]
    fn the_session_variable_is_parsed_from_the_right() {
        assert_eq!(
            session_socket("/run/user/1/x,y/sessiond,4,99"),
            Some(PathBuf::from("/run/user/1/x,y/sessiond"))
        );
        assert_eq!(session_socket("/s,4"), None);
        assert_eq!(session_socket("/s,a,1"), None);
        assert_eq!(session_socket(",4,1"), None);
        assert_eq!(session_socket(""), None);
    }
}
