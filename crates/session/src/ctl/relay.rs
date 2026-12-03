//! `ctl relay enroll URL [--token-file F] | status | watch -H HOST |
//! unwatch -H HOST` (spec 15.2). Owner: WP-RELAYD.
//!
//! - `enroll`: the token from `--token-file F` (the first line that is not
//!   blank or a `#` comment) or from standard input; it goes to the local
//!   daemon in `RelayEnroll` and is stored nowhere.
//! - `watch -H HOST`: (a) the local daemon's device key
//!   (`IdentityRequest`), (b) `WatchRequest` to HOST's daemon over SSH,
//!   (c) `WatchInstall` of the grant on the local daemon. The grant's relay
//!   URL comes from the remote daemon and is untrusted: unless it is the
//!   local daemon's own relay, its origin is shown and the user must
//!   confirm it (never without a terminal); a refusal removes the grant on
//!   HOST again.
//! - `unwatch -H HOST`: HOST's daemon removes the watches it granted to
//!   this daemon (`Unwatch` for each handle held here; it answers
//!   `NotFound` for the others), then the local daemon drops the watches
//!   on that host (`UnwatchHost`). When HOST cannot be reached, `-H` also
//!   takes a host id from `relay status` to drop the local watch alone.
//!
//! Every string a daemon sent is sanitised before it is printed (a remote
//! daemon is untrusted, spec 7.2).

use std::ffi::OsString;
use std::io::{BufRead as _, IsTerminal as _, Read, Write as _};
use std::process::ExitCode;

use crabitty_core::launch::exit_code;
use crabitty_session_client::ClientError;
use crabitty_session_proto::features;
use crabitty_session_proto::msg::{
    ControlMsg, ErrorCode, HeartbeatResult, RelayStatusReply, WatchGranted, WatchRequest,
};
use crabitty_session_proto::text::sanitize;

use super::port::{self, Connector, Port};
use super::run::Console;

/// Largest token file read.
const TOKEN_FILE_MAX: u64 = 64 << 10;
/// Largest token read from standard input.
const TOKEN_STDIN_MAX: u64 = 4 << 10;

/// A `relay` subcommand.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Op {
    Enroll {
        url: String,
        token_file: Option<std::path::PathBuf>,
    },
    Status,
    Watch {
        host: String,
    },
    Unwatch {
        host: String,
    },
}

pub(super) fn usage() -> String {
    format!(
        "usage: {0} relay enroll URL [--token-file FILE] | status | watch -H HOST | unwatch -H HOST",
        crabitty_brand::BINARY_NAME
    )
}

/// Parses the words after `relay`.
pub(crate) fn parse(args: &[OsString]) -> Result<Op, String> {
    let words: Vec<String> = args
        .iter()
        .map(|a| {
            a.to_str()
                .map(str::to_owned)
                .ok_or("arguments must be UTF-8")
        })
        .collect::<Result<_, _>>()?;
    let mut w = words.iter().map(String::as_str);
    let op = match w.next() {
        Some("enroll") => {
            let mut url = None;
            let mut token_file = None;
            while let Some(a) = w.next() {
                match a {
                    "--token-file" => {
                        let f = w.next().ok_or("--token-file needs a file")?;
                        token_file = Some(std::path::PathBuf::from(f));
                    }
                    a if a.starts_with('-') => return Err(format!("unknown option {a}")),
                    a if url.is_none() => url = Some(a.to_owned()),
                    a => return Err(format!("unexpected {a}")),
                }
            }
            let url = url.ok_or("relay enroll needs a URL")?;
            if url.is_empty() {
                return Err("relay enroll needs a URL".into());
            }
            if let Some(e) = crabitty_config::remote::relay_url_error(&url) {
                return Err(format!("relay enroll: {e}"));
            }
            Op::Enroll { url, token_file }
        }
        Some("status") => {
            if let Some(a) = w.next() {
                return Err(format!("unexpected {a}"));
            }
            Op::Status
        }
        Some(s @ ("watch" | "unwatch")) => {
            let mut host = None;
            while let Some(a) = w.next() {
                match a {
                    "-H" => {
                        let h = w.next().ok_or("-H needs a host")?;
                        crabitty_session_transport::validate_alias(h)
                            .map_err(|e| format!("-H {h}: {e:?}"))?;
                        host = Some(h.to_owned());
                    }
                    a => return Err(format!("unexpected {a}")),
                }
            }
            let host = host.ok_or_else(|| format!("relay {s} needs -H HOST"))?;
            if s == "watch" {
                Op::Watch { host }
            } else {
                Op::Unwatch { host }
            }
        }
        _ => return Err("the subcommand is enroll, status, watch or unwatch".into()),
    };
    Ok(op)
}

pub(crate) fn main(args: &[OsString]) -> ExitCode {
    let op = match parse(args) {
        Ok(op) => op,
        Err(e) => {
            eprintln!("{}: {e}\n{}", crabitty_brand::BINARY_NAME, usage());
            return ExitCode::from(exit_code::USAGE);
        }
    };
    let connector = port::Live {
        features: features::ZSTD | features::TMUX_SESSIONS | features::RELAY_WATCH,
        endpoint: None,
        reach: crabitty_core::launch::control::Reach::Own,
    };
    let mut out = std::io::stdout().lock();
    let mut err = std::io::stderr();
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
    let mut con = Console {
        out: &mut out,
        err: &mut err,
        interactive,
        ask: &mut ask,
        stdin: &mut input,
        now_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
        inside: None,
        cwd: None,
    };
    let code = run(&op, &connector, &mut con, &local_host_name());
    let _ = con.out.flush();
    ExitCode::from(code)
}

fn fail(con: &mut Console<'_>, code: u8, msg: &str) -> u8 {
    let _ = writeln!(con.err, "{}: {msg}", crabitty_brand::BINARY_NAME);
    code
}

fn client_fail(con: &mut Console<'_>, what: &str, e: &ClientError) -> u8 {
    let m = port::message_for(e);
    fail(con, port::exit_for(e), &format!("{what}: {m}"))
}

/// The token of a token file: its first line that is not blank or a `#`
/// comment (the relay's file format, 15.3.1).
pub(crate) fn token_of(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_owned)
}

fn read_token(
    con: &mut Console<'_>,
    file: Option<&std::path::Path>,
) -> Result<wiped::Secret, String> {
    let mut buf = Vec::new();
    match file {
        Some(f) => {
            std::fs::File::open(f)
                .and_then(|h| h.take(TOKEN_FILE_MAX).read_to_end(&mut buf).map(|_| ()))
                .map_err(|e| format!("{}: {e}", f.display()))?;
        }
        None => {
            if con.interactive {
                let _ = write!(con.err, "Enrolment token (not shown): ");
                let _ = con.err.flush();
                // Typed on a terminal: no echo while it is read (the guard
                // restores the terminal on every way out of this block).
                #[cfg(unix)]
                let stdin = std::io::stdin();
                #[cfg(unix)]
                let _hidden = {
                    use std::os::fd::AsFd as _;
                    super::hidden::NoEcho::on(stdin.as_fd())
                };
                let max = usize::try_from(TOKEN_STDIN_MAX).unwrap_or(usize::MAX);
                let r = super::hidden::read_line(&mut *con.stdin, max);
                let _ = writeln!(con.err);
                buf = r?;
            } else {
                (&mut *con.stdin)
                    .take(TOKEN_STDIN_MAX)
                    .read_to_end(&mut buf)
                    .map_err(|e| e.to_string())?;
            }
        }
    }
    let secret = wiped::Secret(buf);
    let text = std::str::from_utf8(&secret.0).map_err(|_| "the token is not text".to_string())?;
    let token = token_of(text).ok_or_else(|| "no enrolment token given".to_string())?;
    Ok(wiped::Secret(token.into_bytes()))
}

/// A byte buffer cleared on drop (the session executable links no
/// cryptography crate, so no `zeroize`: a volatile-free clear is the best
/// effort here, and the daemon wipes its own copies).
mod wiped {
    pub(crate) struct Secret(pub Vec<u8>);

    impl Drop for Secret {
        fn drop(&mut self) {
            self.0.fill(0);
            std::hint::black_box(&mut self.0);
        }
    }
}

/// Runs a `relay` subcommand; returns the exit status (spec 8.4).
pub(crate) fn run(op: &Op, c: &dyn Connector, con: &mut Console<'_>, me: &str) -> u8 {
    match op {
        Op::Enroll { url, token_file } => enroll(c, con, url, token_file.as_deref()),
        Op::Status => status(c, con),
        Op::Watch { host } => watch(c, con, host, me),
        Op::Unwatch { host } => unwatch(c, con, host),
    }
}

fn enroll(
    c: &dyn Connector,
    con: &mut Console<'_>,
    url: &str,
    file: Option<&std::path::Path>,
) -> u8 {
    let token = match read_token(con, file) {
        Ok(t) => t,
        Err(m) => return fail(con, exit_code::USAGE, &m),
    };
    let token_text = String::from_utf8_lossy(&token.0).into_owned();
    let mut local = match c.connect(None, None, true) {
        Ok(p) => p,
        Err(e) => return client_fail(con, "this computer's background session service", &e),
    };
    let r = local.control(ControlMsg::RelayEnroll {
        url: url.to_owned(),
        token: token_text,
    });
    drop(token);
    match r {
        Ok(ControlMsg::Done) => {
            let _ = writeln!(con.out, "enrolled with {}", sanitize(url, 2048));
            exit_code::SUCCESS
        }
        Ok(_) => fail(con, exit_code::FAILURE, "unexpected reply"),
        Err(e) => client_fail(con, "enrolment", &e),
    }
}

fn ago(now: u64, at: u64) -> String {
    let s = now.saturating_sub(at) / 1000;
    match s {
        0..=119 => format!("{s} s ago"),
        120..=7199 => format!("{} min ago", s / 60),
        _ => format!("{} h ago", s / 3600),
    }
}

fn local_status(local: &mut dyn Port) -> Result<RelayStatusReply, ClientError> {
    match local.control(ControlMsg::RelayStatus)? {
        ControlMsg::RelayStatusReply(s) => Ok(s),
        _ => Err(ClientError::Protocol(
            crabitty_session_proto::ProtoError::Malformed("reply"),
        )),
    }
}

fn status(c: &dyn Connector, con: &mut Console<'_>) -> u8 {
    let mut local = match c.connect(None, None, false) {
        Ok(p) => p,
        Err(e) => return client_fail(con, "this computer's background session service", &e),
    };
    let s = match local_status(&mut *local) {
        Ok(s) => s,
        Err(e) => return client_fail(con, "relay status", &e),
    };
    let now = con.now_ms;
    let out = &mut *con.out;
    match &s.enrollment {
        None => {
            let _ = writeln!(out, "enrolled: no");
        }
        Some(e) => {
            let _ = writeln!(
                out,
                "enrolled: {} (key {}), heartbeat every {} s, deadline {} s",
                sanitize(&e.url, 2048),
                sanitize(&e.key_id, 64),
                e.interval_s,
                e.deadline_s
            );
            let last = match &e.last {
                HeartbeatResult::Never => "none yet".to_string(),
                HeartbeatResult::Ok { at_ms } => format!("ok, {}", ago(now, *at_ms)),
                HeartbeatResult::Failed { at_ms, message } => {
                    format!("failed {}: {}", ago(now, *at_ms), sanitize(message, 1024))
                }
            };
            let _ = writeln!(out, "last heartbeat: {last}");
            let _ = writeln!(out, "watchers of this host: {}", e.watchers);
        }
    }
    if s.watching.is_empty() {
        let _ = writeln!(out, "watching: none");
    } else {
        let _ = writeln!(out, "watching:");
        for w in &s.watching {
            let state = if w.unreachable { "UNREACHABLE" } else { "ok" };
            let mut line = format!(
                "  {} ({}) through {}: {state}",
                sanitize(&w.host_label, 255),
                sanitize(&w.host_id, 32),
                sanitize(&w.relay_origin, 2048)
            );
            match w.last_poll_ms {
                Some(t) => line.push_str(&format!(", last poll {}", ago(now, t))),
                None => line.push_str(", not polled yet"),
            }
            if let Some(t) = w.relay_down_since_ms {
                line.push_str(&format!(", relay not reachable since {}", ago(now, t)));
            }
            let _ = writeln!(out, "{line}");
        }
    }
    exit_code::SUCCESS
}

/// This machine's name as the watcher label (at most 64 bytes).
fn local_host_name() -> String {
    #[cfg(target_os = "macos")]
    {
        let name = rustix::system::uname();
        let s = name.nodename().to_string_lossy();
        let s = s.trim();
        if !s.is_empty() {
            return sanitize(s, 64);
        }
    }
    #[cfg(target_os = "linux")]
    if let Ok(s) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
        let s = s.trim();
        if !s.is_empty() {
            return sanitize(s, 64);
        }
    }
    for v in ["HOSTNAME", "COMPUTERNAME"] {
        if let Some(s) = std::env::var_os(v).and_then(|s| s.into_string().ok())
            && !s.is_empty()
        {
            return sanitize(&s, 64);
        }
    }
    String::new()
}

fn watch(c: &dyn Connector, con: &mut Console<'_>, host: &str, me: &str) -> u8 {
    let mut local = match c.connect(None, None, true) {
        Ok(p) => p,
        Err(e) => return client_fail(con, "this computer's background session service", &e),
    };
    let public = match local.control(ControlMsg::IdentityRequest) {
        Ok(ControlMsg::IdentityKey { public, .. }) => public,
        Ok(_) => return fail(con, exit_code::FAILURE, "unexpected reply"),
        Err(e) => {
            return client_fail(
                con,
                "the key of the background session service on this computer",
                &e,
            );
        }
    };
    let own = match local_status(&mut *local) {
        Ok(s) => s.enrollment.map(|e| e.url),
        Err(e) => return client_fail(con, "relay status", &e),
    };
    let mut remote = match c.connect(Some(host), None, false) {
        Ok(p) => p,
        Err(e) => return client_fail(con, host, &e),
    };
    let g: WatchGranted = match remote.control(ControlMsg::WatchRequest(WatchRequest {
        device_key: public,
        watcher_label: me.to_owned(),
    })) {
        Ok(ControlMsg::WatchGranted(g)) => g,
        Ok(_) => return fail(con, exit_code::FAILURE, "unexpected reply"),
        Err(e) => return client_fail(con, host, &e),
    };
    let origin = sanitize(&g.relay_url, 2048);
    let label = sanitize(&g.host_label, 255);
    if own.as_deref() != Some(g.relay_url.as_str()) {
        let ok = con.interactive
            && (con.ask)(&format!(
                "{host} ({label}) reports its relay as {origin}.\n\
                 This computer will poll that address for {host}'s alerts. Use it? [y/N] "
            ));
        if !ok {
            let _ = remote.control(ControlMsg::Unwatch { handle: g.handle });
            let why = if con.interactive {
                "not confirmed: nothing was installed"
            } else {
                "the relay of the host must be confirmed on a terminal: nothing was installed"
            };
            return fail(con, exit_code::FAILURE, why);
        }
    }
    let host_id = sanitize(&g.host_id, 32);
    let handle = g.handle;
    match local.control(ControlMsg::WatchInstall { granted: g }) {
        Ok(ControlMsg::Done) => {
            let _ = writeln!(
                con.out,
                "watching {host} ({label}, host id {host_id}) through {origin}"
            );
            exit_code::SUCCESS
        }
        Ok(_) => fail(con, exit_code::FAILURE, "unexpected reply"),
        Err(e) => {
            let _ = remote.control(ControlMsg::Unwatch { handle });
            client_fail(con, "installing the watch", &e)
        }
    }
}

fn is_host_id(s: &str) -> bool {
    s.len() == 16
        && s.bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

fn unwatch(c: &dyn Connector, con: &mut Console<'_>, host: &str) -> u8 {
    let mut local = match c.connect(None, None, false) {
        Ok(p) => p,
        Err(e) => return client_fail(con, "this computer's background session service", &e),
    };
    let held = match local_status(&mut *local) {
        Ok(s) => s.watching,
        Err(e) => return client_fail(con, "relay status", &e),
    };
    if held.is_empty() {
        return fail(con, exit_code::NO_SESSION, "no watch is held");
    }
    let mut host_ids: Vec<String> = Vec::new();
    match c.connect(Some(host), None, false) {
        Ok(mut remote) => {
            for w in &held {
                match remote.control(ControlMsg::Unwatch { handle: w.handle }) {
                    Ok(ControlMsg::Done) => {
                        if !host_ids.contains(&w.host_id) {
                            host_ids.push(w.host_id.clone());
                        }
                    }
                    Err(ClientError::Daemon {
                        code: ErrorCode::NotFound,
                        ..
                    }) => {}
                    Ok(_) => return fail(con, exit_code::FAILURE, "unexpected reply"),
                    Err(e) => return client_fail(con, host, &e),
                }
            }
        }
        Err(e) if is_host_id(host) && held.iter().any(|w| w.host_id == host) => {
            let _ = writeln!(
                con.err,
                "{}: {host} not reached ({}): the watch is removed here only; the relay keeps it until that host removes it",
                crabitty_brand::BINARY_NAME,
                port::message_for(&e)
            );
            host_ids.push(host.to_owned());
        }
        Err(e) => {
            let ids: Vec<String> = held
                .iter()
                .map(|w| {
                    format!(
                        "{} ({})",
                        sanitize(&w.host_id, 32),
                        sanitize(&w.host_label, 255)
                    )
                })
                .collect();
            let _ = writeln!(
                con.err,
                "{}: to remove a watch here without the host, use -H with its host id: {}",
                crabitty_brand::BINARY_NAME,
                ids.join(", ")
            );
            return client_fail(con, host, &e);
        }
    }
    if host_ids.is_empty() {
        return fail(
            con,
            exit_code::NO_SESSION,
            &format!("{host} granted none of the watches held here"),
        );
    }
    for id in &host_ids {
        match local.control(ControlMsg::UnwatchHost {
            host_id: id.clone(),
        }) {
            Ok(_) => {
                let _ = writeln!(
                    con.out,
                    "no longer watching {host} (host id {})",
                    sanitize(id, 32)
                );
            }
            Err(e) => return client_fail(con, "removing the watch", &e),
        }
    }
    exit_code::SUCCESS
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::collections::{HashMap, VecDeque};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    use crabitty_session_client::ClientError;
    use crabitty_session_proto::msg::{
        ControlMsg, ErrorAbout, ErrorCode, RelayEnrollment, RelayStatusReply, SessionInfo,
        WatchGranted, WatchInfo,
    };
    use crabitty_session_transport::TransportError;

    use super::super::port::{Connector, Port};
    use super::super::run::Console;
    use super::*;

    /// Scripted daemons: `None` is the local one, `Some(alias)` a remote.
    #[derive(Default)]
    struct Script {
        replies: HashMap<Option<String>, VecDeque<Result<ControlMsg, ErrorCode>>>,
        unreachable: Vec<String>,
        sent: Vec<(Option<String>, ControlMsg)>,
    }

    #[derive(Clone, Default)]
    struct Fake(Arc<Mutex<Script>>);

    impl Fake {
        fn reply(&self, host: Option<&str>, r: Result<ControlMsg, ErrorCode>) -> &Self {
            self.0
                .lock()
                .unwrap()
                .replies
                .entry(host.map(str::to_owned))
                .or_default()
                .push_back(r);
            self
        }
        fn sent(&self) -> Vec<(Option<String>, ControlMsg)> {
            self.0.lock().unwrap().sent.clone()
        }
    }

    struct FakePort(Arc<Mutex<Script>>, Option<String>);

    impl Port for FakePort {
        fn list(&mut self, _: bool) -> Result<Vec<SessionInfo>, ClientError> {
            Ok(vec![])
        }
        fn control(&mut self, c: ControlMsg) -> Result<ControlMsg, ClientError> {
            let mut s = self.0.lock().unwrap();
            s.sent.push((self.1.clone(), c));
            match s
                .replies
                .get_mut(&self.1)
                .and_then(VecDeque::pop_front)
                .unwrap_or(Ok(ControlMsg::Done))
            {
                Ok(m) => Ok(m),
                Err(code) => Err(ClientError::Daemon {
                    code,
                    message: "scripted".into(),
                }),
            }
        }
        fn next_event(&mut self) -> Result<Option<String>, ClientError> {
            Ok(None)
        }
    }

    impl Connector for Fake {
        fn connect(
            &self,
            host: Option<&str>,
            _: Option<&Path>,
            _: bool,
        ) -> Result<Box<dyn Port>, ClientError> {
            if host.is_some_and(|h| self.0.lock().unwrap().unreachable.iter().any(|u| u == h)) {
                return Err(ClientError::Transport(TransportError::Io(
                    std::io::Error::other("unreachable"),
                )));
            }
            Ok(Box::new(FakePort(
                Arc::clone(&self.0),
                host.map(str::to_owned),
            )))
        }
        fn local_endpoint(&self) -> Option<PathBuf> {
            None
        }
    }

    struct Ran {
        code: u8,
        out: String,
        err: String,
        asked: Vec<String>,
    }

    fn run_op(op: &Op, fake: &Fake, interactive: bool, yes: bool, stdin: &[u8]) -> Ran {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut asked = Vec::new();
        let mut ask = |q: &str| {
            asked.push(q.to_owned());
            yes
        };
        let mut input = stdin;
        let code = {
            let mut con = Console {
                out: &mut out,
                err: &mut err,
                interactive,
                ask: &mut ask,
                stdin: &mut input,
                now_ms: 1_800_000_000_000,
                inside: None,
                cwd: None,
            };
            run(op, fake, &mut con, "desk")
        };
        Ran {
            code,
            out: String::from_utf8(out).unwrap(),
            err: String::from_utf8(err).unwrap(),
            asked,
        }
    }

    const OWN: &str = "https://relay.example";

    fn status(own: Option<&str>, watching: Vec<WatchInfo>) -> ControlMsg {
        ControlMsg::RelayStatusReply(RelayStatusReply {
            enrollment: own.map(|u| RelayEnrollment {
                url: u.into(),
                key_id: "ab".repeat(16),
                interval_s: 60,
                deadline_s: 180,
                last: HeartbeatResult::Ok {
                    at_ms: 1_800_000_000_000 - 30_000,
                },
                watchers: 2,
            }),
            watching,
        })
    }

    fn grant(relay: &str) -> WatchGranted {
        WatchGranted {
            handle: [7; 16],
            k_notify: [9; 32],
            relay_url: relay.into(),
            host_id: "0123456789abcdef".into(),
            host_label: "prod1\u{1b}]0;x\u{7}".into(),
            deadline_s: 180,
        }
    }

    fn identity() -> ControlMsg {
        ControlMsg::IdentityKey {
            key_id: [1; 16],
            public: vec![4; 65],
        }
    }

    fn info(handle: u8, host_id: &str) -> WatchInfo {
        WatchInfo {
            handle: [handle; 16],
            host_id: host_id.into(),
            host_label: "prod1".into(),
            relay_origin: OWN.into(),
            unreachable: handle == 2,
            last_poll_ms: Some(1_800_000_000_000 - 5_000),
            relay_down_since_ms: None,
        }
    }

    #[test]
    fn parsing() {
        let p = |s: &[&str]| parse(&s.iter().map(OsString::from).collect::<Vec<_>>());
        assert_eq!(
            p(&["enroll", OWN, "--token-file", "/t"]).unwrap(),
            Op::Enroll {
                url: OWN.into(),
                token_file: Some("/t".into())
            }
        );
        assert_eq!(p(&["status"]).unwrap(), Op::Status);
        assert_eq!(
            p(&["watch", "-H", "prod1"]).unwrap(),
            Op::Watch {
                host: "prod1".into()
            }
        );
        for bad in [
            &["enroll"][..],
            &["enroll", "ftp://x"],
            &["enroll", OWN, "--token-file"],
            &["watch"],
            &["watch", "-H", "-oProxyCommand=x"],
            &["unwatch", "-H", "a;b"],
            &["status", "x"],
            &["frob"],
        ] {
            assert!(p(bad).is_err(), "{bad:?}");
        }
        assert_eq!(
            token_of("# comment\n\n  tok-123  \nsecond\n").as_deref(),
            Some("tok-123")
        );
        assert_eq!(token_of("# only\n\n"), None);
    }

    #[test]
    fn enroll_reads_the_token_from_a_file_or_standard_input() {
        let dir = std::env::temp_dir().join(format!("ctl-relay-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("tokens.txt");
        std::fs::write(&f, "# relay token\nfile-token\n").unwrap();
        let fake = Fake::default();
        let r = run_op(
            &Op::Enroll {
                url: OWN.into(),
                token_file: Some(f),
            },
            &fake,
            false,
            false,
            b"",
        );
        assert_eq!(r.code, exit_code::SUCCESS, "{}", r.err);
        assert_eq!(
            fake.sent(),
            vec![(
                None,
                ControlMsg::RelayEnroll {
                    url: OWN.into(),
                    token: "file-token".into()
                }
            )]
        );
        let fake = Fake::default();
        let r = run_op(
            &Op::Enroll {
                url: OWN.into(),
                token_file: None,
            },
            &fake,
            false,
            false,
            b"stdin-token\n",
        );
        assert_eq!(r.code, exit_code::SUCCESS);
        assert!(
            matches!(&fake.sent()[0].1, ControlMsg::RelayEnroll { token, .. } if token == "stdin-token")
        );
        // No token: a usage error, nothing sent.
        let fake = Fake::default();
        let r = run_op(
            &Op::Enroll {
                url: OWN.into(),
                token_file: None,
            },
            &fake,
            false,
            false,
            b"\n",
        );
        assert_eq!(r.code, exit_code::USAGE);
        assert!(fake.sent().is_empty());
        // The daemon's refusal.
        let fake = Fake::default();
        fake.reply(None, Err(ErrorCode::Failed));
        let r = run_op(
            &Op::Enroll {
                url: OWN.into(),
                token_file: None,
            },
            &fake,
            false,
            false,
            b"t",
        );
        assert_eq!(r.code, exit_code::FAILURE);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn watch_on_the_own_relay_needs_no_question() {
        let fake = Fake::default();
        fake.reply(None, Ok(identity()))
            .reply(None, Ok(status(Some(OWN), vec![])))
            .reply(Some("prod1"), Ok(ControlMsg::WatchGranted(grant(OWN))))
            .reply(None, Ok(ControlMsg::Done));
        let r = run_op(
            &Op::Watch {
                host: "prod1".into(),
            },
            &fake,
            false,
            false,
            b"",
        );
        assert_eq!(r.code, exit_code::SUCCESS, "{}", r.err);
        assert!(r.asked.is_empty());
        let sent = fake.sent();
        assert_eq!(sent[0], (None, ControlMsg::IdentityRequest));
        assert_eq!(sent[1], (None, ControlMsg::RelayStatus));
        assert_eq!(
            sent[2],
            (
                Some("prod1".into()),
                ControlMsg::WatchRequest(WatchRequest {
                    device_key: vec![4; 65],
                    watcher_label: "desk".into()
                })
            )
        );
        assert_eq!(
            sent[3],
            (
                None,
                ControlMsg::WatchInstall {
                    granted: grant(OWN)
                }
            )
        );
        // The remote's label is printed without its escape sequence.
        assert!(
            r.out.contains("prod1") && !r.out.contains('\u{1b}'),
            "{}",
            r.out
        );
    }

    #[test]
    fn another_relay_is_shown_and_must_be_confirmed() {
        let evil = "http://127.0.0.1:631";
        let script = |fake: &Fake| {
            fake.reply(None, Ok(identity()))
                .reply(None, Ok(status(Some(OWN), vec![])))
                .reply(Some("prod1"), Ok(ControlMsg::WatchGranted(grant(evil))));
        };
        // Confirmed: installed.
        let fake = Fake::default();
        script(&fake);
        let r = run_op(
            &Op::Watch {
                host: "prod1".into(),
            },
            &fake,
            true,
            true,
            b"",
        );
        assert_eq!(r.code, exit_code::SUCCESS, "{}", r.err);
        assert_eq!(r.asked.len(), 1);
        assert!(r.asked[0].contains(evil), "{}", r.asked[0]);
        assert!(matches!(
            fake.sent().last(),
            Some((None, ControlMsg::WatchInstall { .. }))
        ));
        // Declined: the grant is removed on the host, nothing installed.
        let fake = Fake::default();
        script(&fake);
        let r = run_op(
            &Op::Watch {
                host: "prod1".into(),
            },
            &fake,
            true,
            false,
            b"",
        );
        assert_eq!(r.code, exit_code::FAILURE);
        let sent = fake.sent();
        assert_eq!(
            sent.last(),
            Some(&(
                Some("prod1".into()),
                ControlMsg::Unwatch { handle: [7; 16] }
            ))
        );
        assert!(
            !sent
                .iter()
                .any(|(_, m)| matches!(m, ControlMsg::WatchInstall { .. }))
        );
        // No terminal: never installed, nothing asked.
        let fake = Fake::default();
        script(&fake);
        let r = run_op(
            &Op::Watch {
                host: "prod1".into(),
            },
            &fake,
            false,
            true,
            b"",
        );
        assert_eq!(r.code, exit_code::FAILURE);
        assert!(r.asked.is_empty());
        assert!(
            !fake
                .sent()
                .iter()
                .any(|(_, m)| matches!(m, ControlMsg::WatchInstall { .. }))
        );
        // A daemon with no relay of its own asks too.
        let fake = Fake::default();
        fake.reply(None, Ok(identity()))
            .reply(None, Ok(status(None, vec![])))
            .reply(Some("prod1"), Ok(ControlMsg::WatchGranted(grant(OWN))));
        let r = run_op(
            &Op::Watch {
                host: "prod1".into(),
            },
            &fake,
            true,
            true,
            b"",
        );
        assert_eq!((r.code, r.asked.len()), (exit_code::SUCCESS, 1));
    }

    #[test]
    fn unwatch_removes_the_hosts_grants_then_the_local_watch() {
        let fake = Fake::default();
        fake.reply(
            None,
            Ok(status(
                Some(OWN),
                vec![info(1, "0123456789abcdef"), info(2, "fedcba9876543210")],
            )),
        )
        .reply(Some("prod1"), Ok(ControlMsg::Done))
        .reply(Some("prod1"), Err(ErrorCode::NotFound));
        let r = run_op(
            &Op::Unwatch {
                host: "prod1".into(),
            },
            &fake,
            false,
            false,
            b"",
        );
        assert_eq!(r.code, exit_code::SUCCESS, "{}", r.err);
        let sent = fake.sent();
        assert_eq!(
            sent[1..],
            [
                (
                    Some("prod1".into()),
                    ControlMsg::Unwatch { handle: [1; 16] }
                ),
                (
                    Some("prod1".into()),
                    ControlMsg::Unwatch { handle: [2; 16] }
                ),
                (
                    None,
                    ControlMsg::UnwatchHost {
                        host_id: "0123456789abcdef".into()
                    }
                ),
            ]
        );
        // The host cannot be reached: by host id, locally only.
        let fake = Fake::default();
        fake.0
            .lock()
            .unwrap()
            .unreachable
            .push("fedcba9876543210".into());
        fake.reply(
            None,
            Ok(status(Some(OWN), vec![info(2, "fedcba9876543210")])),
        );
        let r = run_op(
            &Op::Unwatch {
                host: "fedcba9876543210".into(),
            },
            &fake,
            false,
            false,
            b"",
        );
        assert_eq!(r.code, exit_code::SUCCESS, "{}", r.err);
        assert!(r.err.contains("removed here only"));
        assert_eq!(
            fake.sent().last(),
            Some(&(
                None,
                ControlMsg::UnwatchHost {
                    host_id: "fedcba9876543210".into()
                }
            ))
        );
        // By alias, unreachable: the host ids are offered, nothing removed.
        let fake = Fake::default();
        fake.0.lock().unwrap().unreachable.push("prod1".into());
        fake.reply(
            None,
            Ok(status(Some(OWN), vec![info(2, "fedcba9876543210")])),
        );
        let r = run_op(
            &Op::Unwatch {
                host: "prod1".into(),
            },
            &fake,
            false,
            false,
            b"",
        );
        assert_eq!(r.code, exit_code::TRANSPORT);
        assert!(r.err.contains("fedcba9876543210"));
        assert!(
            !fake
                .sent()
                .iter()
                .any(|(_, m)| matches!(m, ControlMsg::UnwatchHost { .. }))
        );
    }

    #[test]
    fn status_is_printed_sanitised() {
        let fake = Fake::default();
        let mut w = info(2, "fedcba9876543210");
        w.host_label = "evil\u{1b}[2J".into();
        w.relay_down_since_ms = Some(1_800_000_000_000 - 700_000);
        fake.reply(None, Ok(status(Some(OWN), vec![w])));
        let r = run_op(&Op::Status, &fake, false, false, b"");
        assert_eq!(r.code, exit_code::SUCCESS);
        assert!(r.out.contains(OWN), "{}", r.out);
        assert!(r.out.contains("last heartbeat: ok, 30 s ago"), "{}", r.out);
        assert!(r.out.contains("UNREACHABLE"), "{}", r.out);
        assert!(
            r.out.contains("relay not reachable since 11 min ago"),
            "{}",
            r.out
        );
        assert!(!r.out.contains('\u{1b}'));
        let fake = Fake::default();
        fake.reply(None, Err(ErrorCode::Unsupported));
        let r = run_op(&Op::Status, &fake, false, false, b"");
        assert_eq!(r.code, exit_code::FAILURE);
        let _ = ErrorAbout::Request;
    }
}
