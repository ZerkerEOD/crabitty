//! SSH stdio (spec 7.2; ADR 0104 and 0105 as amended for Phase 5): the
//! system `ssh` as a child with pipes, its argv and environment, the alias
//! and remote-command rules, and the stderr classifier.
//!
//! Nothing here goes through a local shell: `ssh` gets an argument vector.
//! `ssh` joins the remote words with spaces for the remote login shell, so
//! every remote word is checked to hold no shell syntax
//! ([`validate_remote_command`]).

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::{
    BadAlias, PeerInfo, PeerKind, ShutdownHandle, SshFailure, SshTarget, Transport, TransportError,
};

/// Longest alias (spec 7.2).
const MAX_ALIAS: usize = 255;
/// Longest remote word (our choice).
const MAX_REMOTE_WORD: usize = 1024;
/// Most stderr bytes kept for the classifier (the last ones).
const MAX_STDERR: usize = 64 << 10;
/// How long a reader that saw end of file waits for `ssh` to exit before
/// it classifies what it has.
const EXIT_WAIT: Duration = Duration::from_secs(5);

/// Options of an `ssh` run beyond the [`SshTarget`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SshOptions {
    /// The `ssh` program. `None`: `ssh` on `PATH` (Unix); on Windows the
    /// inbox client `%SystemRoot%\System32\OpenSSH\ssh.exe`, then
    /// `%ProgramFiles%\OpenSSH\ssh.exe`, then `ssh.exe` on `PATH` (ADR
    /// 0104).
    pub program: Option<PathBuf>,
    /// A configuration file passed with `-F` (absolute), instead of the
    /// user's `~/.ssh/config` (the SSH manager's `ssh_config_file`
    /// setting; tests).
    pub config_file: Option<PathBuf>,
}

/// The alias rule (spec 7.2), a whitelist. An alias reaches `ssh` as one
/// argv word after `--`, but `ssh` may hand it to a local shell through
/// `%h` in a user's `ProxyCommand` or `LocalCommand`; clients older than
/// OpenSSH 9.6 do no checking of their own (CVE-2023-51385 class), so only
/// characters that are inert in a POSIX shell, in `cmd.exe` and in
/// `ssh_config` token expansion are accepted:
///
/// - 1 to 255 bytes; `[user@]host`.
/// - `host` and `user`: ASCII letters, digits, `.`, `_` and `-`, the first
///   character a letter or digit (no option injection through a leading
///   `-`; `.` and `_` are not needed first by real names).
/// - `@` at most once, never first or last: `user@host` is commonly typed
///   as a destination; each part follows the rule above (OpenSSH 9.6
///   added its own user and host name checks in the same spirit).
/// - `:` only inside a bracketed IPv6 literal `[...]` that
///   `std::net::Ipv6Addr` parses exactly (the whole host part); a port
///   suffix (`[::1]:22`) is not a destination `ssh` takes.
/// - No `%`: it is the `ssh_config` token character, and zone ids
///   (`fe80::1%eth0`) are rare enough to go through an `ssh_config` entry.
/// - No `+`, quotes, whitespace, control or non-ASCII characters, shell or
///   glob syntax: nothing a real host name needs.
///
/// The SSH manager's `plugins/ssh-manager/src/alias.rs` applies the same
/// rule.
pub(crate) fn validate_alias(a: &str) -> Result<(), BadAlias> {
    if a.is_empty() || a.len() > MAX_ALIAS {
        return Err(BadAlias::Length);
    }
    if a.starts_with('-') {
        return Err(BadAlias::LeadingDash);
    }
    let (user, host) = match a.split_once('@') {
        Some((u, h)) => (Some(u), h),
        None => (None, a),
    };
    if let Some(u) = user {
        alias_word(u)?;
    }
    if let Some(inner) = host.strip_prefix('[') {
        let ok = inner
            .strip_suffix(']')
            .is_some_and(|v| v.parse::<std::net::Ipv6Addr>().is_ok());
        return if ok { Ok(()) } else { Err(BadAlias::Ipv6) };
    }
    alias_word(host)
}

/// One part of an alias (user or host): `[A-Za-z0-9][A-Za-z0-9._-]*`.
fn alias_word(w: &str) -> Result<(), BadAlias> {
    let mut chars = w.chars();
    match chars.next() {
        None => Err(BadAlias::EmptyPart),
        Some(c) if !c.is_ascii_alphanumeric() => Err(BadAlias::First(c)),
        Some(_) => match chars.find(|&c| !(c.is_ascii_alphanumeric() || "._-".contains(c))) {
            Some(c) => Err(BadAlias::Character(c)),
            None => Ok(()),
        },
    }
}

/// A word the remote shell sees as itself: 1 to 1024 bytes of
/// `[A-Za-z0-9._/~+-]`, not starting with `-` unless `option` allows it.
fn check_word(w: &str, option: bool) -> Result<(), BadAlias> {
    if w.is_empty() || w.len() > MAX_REMOTE_WORD {
        return Err(BadAlias::Length);
    }
    if !option && w.starts_with('-') {
        return Err(BadAlias::LeadingDash);
    }
    match w
        .chars()
        .find(|&c| !(c.is_ascii_alphanumeric() || "._/~+-".contains(c)))
    {
        Some(c) => Err(BadAlias::Character(c)),
        None => Ok(()),
    }
}

/// Validates `[session.host."<alias>"] remote_command` (spec 7.2, our
/// choice): only `[A-Za-z0-9._/~+-]`, 1 to 1024 bytes, no leading `-`, and
/// an absolute path, a path under the remote home (`~/…`) or a bare name.
/// A relative path with a `/` is refused as [`BadAlias::Character`]`('/')`,
/// a `~` anywhere but the start of `~/` as `Character('~')`.
pub fn validate_remote_command(c: &str) -> Result<(), BadAlias> {
    check_word(c, false)?;
    let home_relative = c.strip_prefix("~/");
    if c.contains('~') && home_relative.is_none_or(|rest| rest.contains('~')) {
        return Err(BadAlias::Character('~'));
    }
    if !c.starts_with('/') && home_relative.is_none() && c.contains('/') {
        return Err(BadAlias::Character('/'));
    }
    Ok(())
}

/// The remote words: `<remote_binary> sessiond --stdio` when
/// [`SshTarget::extra`] is empty (the binary is `remote_command` or the
/// brand's `BINARY_NAME`), else exactly `extra` (`tmux -C attach …`, spec
/// 11.1), each word checked to hold only `[A-Za-z0-9._/~+-]`.
pub fn remote_words(t: &SshTarget) -> Result<Vec<String>, TransportError> {
    if t.extra.is_empty() {
        let bin = match &t.remote_command {
            Some(c) => {
                validate_remote_command(c).map_err(TransportError::BadAlias)?;
                c.clone()
            }
            None => crabitty_brand::BINARY_NAME.to_owned(),
        };
        return Ok(vec![bin, "sessiond".into(), "--stdio".into()]);
    }
    validate_remote_command(&t.extra[0]).map_err(TransportError::BadAlias)?;
    for w in &t.extra[1..] {
        check_word(w, true).map_err(TransportError::BadAlias)?;
    }
    Ok(t.extra.clone())
}

/// Whether this run uses `BatchMode=yes`: always on Windows (no askpass
/// endpoint in Phase 5), and on Unix when no askpass environment was
/// given (`ssh` must then never prompt on the caller's terminal).
fn batch_mode(t: &SshTarget, windows: bool) -> bool {
    windows || t.askpass.is_none()
}

/// The variables taken out of `ssh`'s inherited environment for a quiet
/// run ([`ssh_env_removed`]). `BatchMode=yes` keeps `ssh` from asking for
/// a password, a passphrase or a host key, but `ssh` may still run the
/// askpass program in batch mode to show a security key's touch request
/// when `SSH_ASKPASS` and a display are set, and `SSH_ASKPASS_REQUIRE`
/// (ssh(1)) can make it use one where it otherwise would not. Without these
/// four, `ssh` itself opens no askpass window. Outside its reach: an
/// agent's own confirmation dialogs, and a `ProxyCommand` or `Match exec`
/// in the person's configuration.
pub const QUIET_ENV_REMOVED: [&str; 4] = [
    "SSH_ASKPASS",
    "SSH_ASKPASS_REQUIRE",
    "DISPLAY",
    "WAYLAND_DISPLAY",
];

/// Whether this run is quiet: batch mode and a connect timeout, the shape
/// a caller that must never show a prompt or wait long gives its target.
fn quiet(t: &SshTarget, windows: bool) -> bool {
    batch_mode(t, windows) && t.connect_timeout.is_some()
}

/// The inherited variables [`connect_ssh_with`] removes before it runs
/// `ssh`: [`QUIET_ENV_REMOVED`] for a quiet run (batch mode, which a target
/// without askpass always has, and a connect timeout), on every system;
/// nothing otherwise (an ordinary run keeps the caller's environment, as
/// the agent and a security key's notice need).
#[must_use]
pub fn ssh_env_removed(t: &SshTarget, windows: bool) -> &'static [&'static str] {
    if quiet(t, windows) {
        &QUIET_ENV_REMOVED
    } else {
        &[]
    }
}

/// `ssh`'s arguments after the program name (spec 7.2):
///
/// ```text
/// [-F <config>] -T -a -x -o ClearAllForwardings=yes -o ServerAliveInterval=10
///   -o ServerAliveCountMax=3 -o BatchMode=no [-o ConnectTimeout=<n>]
///   -o RemoteCommand=none -o PermitLocalCommand=no
///   [-o ControlMaster=no -o ControlPath=none] -- <alias> <remote words>
/// ```
///
/// `BatchMode=yes` on Windows and without askpass; `ConnectTimeout` when
/// [`SshTarget::connect_timeout`] is set (0 is passed as 1: `ssh` would
/// read 0 as no limit of ours); the `ControlMaster` and `ControlPath`
/// options on Unix only (Windows OpenSSH has no connection sharing). The
/// alias is validated and always follows `--`.
pub fn ssh_args(
    t: &SshTarget,
    o: &SshOptions,
    windows: bool,
) -> Result<Vec<OsString>, TransportError> {
    validate_alias(&t.alias).map_err(TransportError::BadAlias)?;
    let words = remote_words(t)?;
    let mut a: Vec<OsString> = Vec::new();
    if let Some(cfg) = &o.config_file {
        if !cfg.is_absolute() {
            return Err(invalid(
                "the ssh configuration file must be an absolute path",
            ));
        }
        a.push("-F".into());
        a.push(cfg.clone().into_os_string());
    }
    let batch = if batch_mode(t, windows) {
        "BatchMode=yes"
    } else {
        "BatchMode=no"
    };
    for s in ["-T", "-a", "-x"] {
        a.push(s.into());
    }
    let timeout = t
        .connect_timeout
        .map(|n| format!("ConnectTimeout={}", n.max(1)));
    let mut opts = vec![
        "ClearAllForwardings=yes",
        "ServerAliveInterval=10",
        "ServerAliveCountMax=3",
        batch,
    ];
    if let Some(timeout) = &timeout {
        opts.push(timeout.as_str());
    }
    opts.extend(["RemoteCommand=none", "PermitLocalCommand=no"]);
    if !windows {
        opts.extend(["ControlMaster=no", "ControlPath=none"]);
    }
    for opt in opts {
        a.push("-o".into());
        a.push(opt.into());
    }
    a.push("--".into());
    a.push(t.alias.clone().into());
    a.extend(words.into_iter().map(OsString::from));
    Ok(a)
}

/// The environment added for `ssh` (ADR 0105 as amended): on Unix with
/// askpass, `SSH_ASKPASS=<tool>` (absolute, else refused),
/// `SSH_ASKPASS_REQUIRE=force`, then the variables of
/// [`AskpassEnv::env`](crate::AskpassEnv::env) (the per-run endpoint)
/// except `SSH_ASKPASS` and `SSH_ASKPASS_REQUIRE` themselves, which stay
/// ours, and except names that are empty or hold `=` or NUL. On Windows,
/// and without askpass, nothing (batch mode); a quiet run also loses the
/// inherited variables of [`ssh_env_removed`].
pub fn ssh_env(t: &SshTarget, windows: bool) -> Result<Vec<(OsString, OsString)>, TransportError> {
    if batch_mode(t, windows) {
        return Ok(Vec::new());
    }
    let Some(askpass) = &t.askpass else {
        return Ok(Vec::new());
    };
    if !t.tool.is_absolute() {
        return Err(invalid("the askpass tool must be an absolute path"));
    }
    let mut env: Vec<(OsString, OsString)> = vec![
        ("SSH_ASKPASS".into(), t.tool.clone().into_os_string()),
        ("SSH_ASKPASS_REQUIRE".into(), "force".into()),
    ];
    for (k, v) in askpass.env() {
        let bytes = k.as_encoded_bytes();
        let ours = k == "SSH_ASKPASS" || k == "SSH_ASKPASS_REQUIRE";
        let bad = bytes.is_empty()
            || bytes.contains(&b'=')
            || bytes.contains(&0)
            || v.as_encoded_bytes().contains(&0);
        if !ours && !bad {
            env.push((k, v));
        }
    }
    Ok(env)
}

fn invalid(m: &str) -> TransportError {
    TransportError::Io(io::Error::new(io::ErrorKind::InvalidInput, m.to_owned()))
}

/// The `ssh` program (ADR 0104 on Windows).
fn program(o: &SshOptions) -> PathBuf {
    if let Some(p) = &o.program {
        return p.clone();
    }
    if cfg!(windows) {
        let candidates = [
            std::env::var_os("SystemRoot").map(|r| {
                Path::new(&r)
                    .join("System32")
                    .join("OpenSSH")
                    .join("ssh.exe")
            }),
            std::env::var_os("ProgramFiles").map(|r| Path::new(&r).join("OpenSSH").join("ssh.exe")),
        ];
        candidates
            .into_iter()
            .flatten()
            .find(|p| p.is_absolute() && p.is_file())
            .unwrap_or_else(|| PathBuf::from("ssh.exe"))
    } else {
        PathBuf::from("ssh")
    }
}

/// Runs `ssh` with pipes and returns its stdio as a transport (spec 7.2).
///
/// Standard error is collected (the last 64 KiB) for
/// [`classify_ssh_stderr`](crate::classify_ssh_stderr). When `ssh` ends
/// with a failure status, the read that sees end of file (or a write that
/// hits the closed pipe) fails with an [`io::Error`] carrying
/// [`TransportError::Ssh`]; [`ssh_failure`] extracts it. A clean exit is
/// plain end of file. Dropping the transport or
/// [`Transport::shutdown`] kills `ssh`.
pub fn connect_ssh_with(
    t: &SshTarget,
    o: &SshOptions,
) -> Result<Box<dyn Transport>, TransportError> {
    let windows = cfg!(windows);
    let args = ssh_args(t, o, windows)?;
    let env = ssh_env(t, windows)?;
    let mut cmd = Command::new(program(o));
    for k in ssh_env_removed(t, windows) {
        cmd.env_remove(k);
    }
    cmd.args(&args)
        .envs(env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        cmd.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn()?;
    let (Some(stdin), Some(stdout), Some(mut stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(TransportError::Io(io::Error::other("ssh without pipes")));
    };
    let pid = child.id();
    let collected = Arc::new(Mutex::new(Vec::new()));
    let done = Arc::new(AtomicBool::new(false));
    let (c, d) = (Arc::clone(&collected), Arc::clone(&done));
    std::thread::Builder::new()
        .name("ssh-stderr".into())
        .spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n @ 1..) = stderr.read(&mut buf) {
                if let Ok(mut v) = c.lock() {
                    v.extend_from_slice(&buf[..n]);
                    let over = v.len().saturating_sub(MAX_STDERR);
                    v.drain(..over);
                }
            }
            d.store(true, Ordering::SeqCst);
        })?;
    let state = Arc::new(SshChild {
        child: Mutex::new(child),
        stderr: collected,
        stderr_done: done,
        killed: AtomicBool::new(false),
        verdict: Mutex::new(None),
    });
    Ok(Box::new(SshTransport {
        stdout,
        writer: SshWriter {
            stdin: Arc::new(Mutex::new(Some(stdin))),
            state: Arc::clone(&state),
        },
        state,
        peer: PeerInfo::admin(PeerKind::Ssh, Some(pid), None),
    }))
}

/// The [`SshFailure`] an SSH transport's read or write error carries.
#[must_use]
pub fn ssh_failure(e: &io::Error) -> Option<&SshFailure> {
    match e.get_ref()?.downcast_ref::<TransportError>()? {
        TransportError::Ssh(f) => Some(f),
        _ => None,
    }
}

struct SshChild {
    child: Mutex<Child>,
    stderr: Arc<Mutex<Vec<u8>>>,
    stderr_done: Arc<AtomicBool>,
    killed: AtomicBool,
    /// `Some(None)`: exited cleanly (or killed by us); `Some(Some(f))`: failed.
    verdict: Mutex<Option<Option<SshFailure>>>,
}

impl SshChild {
    fn kill(&self) {
        self.killed.store(true, Ordering::SeqCst);
        if let Ok(mut c) = self.child.lock() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    /// Waits (bounded) for `ssh` to exit and for its standard error, then
    /// classifies once.
    fn verdict(&self) -> Option<SshFailure> {
        let mut cached = self.verdict.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(v) = &*cached {
            return v.clone();
        }
        // After our own kill there is nothing to classify and nothing to
        // wait for (a `ProxyCommand` child may keep standard error open).
        let killed = || self.killed.load(Ordering::SeqCst);
        let deadline = Instant::now() + EXIT_WAIT;
        let status = loop {
            let st = match self.child.lock() {
                Ok(mut c) => c.try_wait().ok().flatten(),
                Err(_) => None,
            };
            if st.is_some() || killed() || Instant::now() >= deadline {
                break st;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        while !self.stderr_done.load(Ordering::SeqCst) && !killed() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let v = match status {
            _ if self.killed.load(Ordering::SeqCst) => None,
            Some(s) if s.success() => None,
            st => {
                let text = self
                    .stderr
                    .lock()
                    .map(|b| String::from_utf8_lossy(&b).into_owned())
                    .unwrap_or_default();
                Some(classify(&text, st.and_then(|s| s.code())))
            }
        };
        *cached = Some(v.clone());
        v
    }

    fn error(&self) -> Option<io::Error> {
        self.verdict()
            .map(|f| io::Error::other(TransportError::Ssh(f)))
    }
}

struct SshTransport {
    stdout: ChildStdout,
    writer: SshWriter,
    state: Arc<SshChild>,
    peer: PeerInfo,
}

#[derive(Clone)]
struct SshWriter {
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    state: Arc<SshChild>,
}

impl Read for SshTransport {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.stdout.read(buf) {
            Ok(0) if !buf.is_empty() => match self.state.error() {
                Some(e) => Err(e),
                None => Ok(0),
            },
            other => other,
        }
    }
}

impl Write for SshTransport {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.writer.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

impl Write for SshWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut g = self
            .stdin
            .lock()
            .map_err(|_| io::Error::other("ssh writer poisoned"))?;
        let Some(stdin) = g.as_mut() else {
            return Err(io::ErrorKind::BrokenPipe.into());
        };
        match stdin.write(buf) {
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {
                drop(g);
                Err(self.state.error().unwrap_or(e))
            }
            other => other,
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut g = self
            .stdin
            .lock()
            .map_err(|_| io::Error::other("ssh writer poisoned"))?;
        match g.as_mut() {
            Some(s) => s.flush(),
            None => Ok(()),
        }
    }
}

impl SshWriter {
    /// Closes `ssh`'s standard input, then kills and reaps `ssh`: its
    /// standard output closes, so a reader blocked on it sees end of file
    /// (never an [`SshFailure`]: we ended it). A writer blocked in a full
    /// pipe holds the lock, so the kill comes first there: `try_lock`.
    fn shutdown(&self) {
        if let Ok(mut g) = self.stdin.try_lock() {
            g.take();
        }
        self.state.kill();
        if let Ok(mut g) = self.stdin.lock() {
            g.take();
        }
    }
}

impl Transport for SshTransport {
    fn split_writer(&self) -> io::Result<Box<dyn Write + Send>> {
        Ok(Box::new(self.writer.clone()))
    }

    fn shutdown(&self) {
        self.writer.shutdown();
    }

    fn shutdown_handle(&self) -> ShutdownHandle {
        let w = self.writer.clone();
        ShutdownHandle::new(move || w.shutdown())
    }

    fn peer(&self) -> &PeerInfo {
        &self.peer
    }
}

impl Drop for SshTransport {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Removes control and bidirectional-formatting characters.
fn sanitise(s: &str) -> String {
    s.chars()
        .filter(|&c| {
            !(c.is_control()
                || ('\u{202a}'..='\u{202e}').contains(&c)
                || ('\u{2066}'..='\u{2069}').contains(&c)
                || matches!(c, '\u{200e}' | '\u{200f}' | '\u{061c}' | '\u{feff}'))
        })
        .collect()
}

/// The rows, in match order (needles from the SSH manager's table).
const ROWS: &[(&[&str], Option<SshFailure>)] = &[
    (
        &["REMOTE HOST IDENTIFICATION HAS CHANGED"],
        Some(SshFailure::HostKeyChanged),
    ),
    // Revoked: never reported as "unknown" (it also ends with "Host key
    // verification failed"); the line itself becomes the message.
    (&["REVOKED HOST KEY DETECTED"], None),
    (
        &["host key is known for", "Host key verification failed"],
        Some(SshFailure::HostKeyUnknown),
    ),
    (&["Permission denied ("], Some(SshFailure::PermissionDenied)),
    (&["Connection refused"], Some(SshFailure::Refused)),
    (
        &[
            "Connection timed out",
            "Operation timed out",
            "timed out during banner exchange",
        ],
        Some(SshFailure::TimedOut),
    ),
    (
        &["Could not resolve hostname", "No such host is known"],
        Some(SshFailure::NameNotResolved),
    ),
];

fn clip(line: &str, exit: Option<i32>) -> SshFailure {
    SshFailure::Other {
        message: sanitise(line).trim().chars().take(256).collect(),
        exit,
    }
}

pub(crate) fn classify(stderr: &str, exit: Option<i32>) -> SshFailure {
    if exit == Some(127) {
        return SshFailure::CommandNotFound;
    }
    let tail = &stderr[stderr.floor_char_boundary(stderr.len().saturating_sub(MAX_STDERR))..];
    let lines: Vec<&str> = tail.lines().map(|l| l.trim_end_matches('\r')).collect();
    if matches!(exit, None | Some(255)) {
        for (needles, verdict) in ROWS {
            if let Some(line) = lines.iter().find(|l| needles.iter().any(|n| l.contains(n))) {
                return verdict.clone().unwrap_or_else(|| clip(line, exit));
            }
        }
    }
    let last = lines
        .iter()
        .rev()
        .find(|l| !sanitise(l).trim().is_empty())
        .copied()
        .unwrap_or_default();
    clip(last, exit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AskpassEnv;

    struct FakeAskpass(Vec<(&'static str, &'static str)>);

    impl AskpassEnv for FakeAskpass {
        fn env(&self) -> Vec<(OsString, OsString)> {
            self.0
                .iter()
                .map(|(k, v)| (OsString::from(k), OsString::from(v)))
                .collect()
        }
    }

    fn target(alias: &str) -> SshTarget {
        SshTarget {
            alias: alias.into(),
            remote_command: None,
            askpass: Some(Arc::new(FakeAskpass(vec![(
                "APP_ASKPASS_SOCKET",
                "/run/user/1000/app/askpass-1/sock",
            )]))),
            tool: PathBuf::from("/usr/lib/app/app-plugin"),
            extra: Vec::new(),
            connect_timeout: None,
        }
    }

    /// A quiet target: no askpass and a connect timeout of 4 seconds.
    fn quiet_target(alias: &str) -> SshTarget {
        let mut t = target(alias);
        t.askpass = None;
        t.connect_timeout = Some(4);
        t
    }

    /// Broken, this shows the connect timeout missing from the argv when
    /// it is set (a dead host then holds a search for the system's TCP
    /// timeout, minutes), present when it is not (every ordinary
    /// connection would get a limit nobody chose), out of its place before
    /// `--`, or a zero passed through as "no limit".
    #[test]
    fn connect_timeout_is_passed_only_when_set() {
        for windows in [false, true] {
            let plain = strings(ssh_args(&target("h"), &SshOptions::default(), windows).unwrap());
            assert!(
                !plain.iter().any(|w| w.contains("ConnectTimeout")),
                "{plain:?}"
            );
            let a = strings(ssh_args(&quiet_target("h"), &SshOptions::default(), windows).unwrap());
            let at = a
                .iter()
                .position(|w| w == "ConnectTimeout=4")
                .unwrap_or_else(|| panic!("no ConnectTimeout=4 in {a:?}"));
            assert_eq!(a[at - 1], "-o", "{a:?}");
            assert_eq!(a[at - 2], "BatchMode=yes", "{a:?}");
            let dd = a.iter().position(|w| w == "--").unwrap();
            assert!(at < dd, "{a:?}");
            assert_eq!(
                a.iter().filter(|w| w.contains("ConnectTimeout")).count(),
                1,
                "{a:?}"
            );
            // The rest of the argv is the ordinary one with batch mode.
            let mut without = a;
            without.remove(at);
            without.remove(at - 1);
            let mut batch = target("h");
            batch.askpass = None;
            assert_eq!(
                without,
                strings(ssh_args(&batch, &SshOptions::default(), windows).unwrap())
            );
            let mut t = quiet_target("h");
            t.connect_timeout = Some(0);
            let a = strings(ssh_args(&t, &SshOptions::default(), windows).unwrap());
            assert!(a.contains(&"ConnectTimeout=1".to_owned()), "{a:?}");
            t.connect_timeout = Some(u16::MAX);
            let a = strings(ssh_args(&t, &SshOptions::default(), windows).unwrap());
            assert!(a.contains(&"ConnectTimeout=65535".to_owned()), "{a:?}");
        }
    }

    /// Broken, this shows a target without askpass that could still make
    /// `ssh` or a helper ask on Linux, macOS or Windows: batch mode off,
    /// an askpass variable set, or the inherited `SSH_ASKPASS`,
    /// `SSH_ASKPASS_REQUIRE`, `DISPLAY` or `WAYLAND_DISPLAY` left for a
    /// quiet run; or an ordinary run that lost the caller's environment.
    #[test]
    fn a_target_without_askpass_never_asks_on_any_system() {
        // `false` is the Linux and macOS branch, `true` the Windows one.
        for windows in [false, true] {
            let mut batch = target("h");
            batch.askpass = None;
            for t in [&batch, &quiet_target("h")] {
                let a = strings(ssh_args(t, &SshOptions::default(), windows).unwrap());
                assert!(a.contains(&"BatchMode=yes".to_owned()), "{a:?}");
                assert!(!a.contains(&"BatchMode=no".to_owned()), "{a:?}");
                assert!(ssh_env(t, windows).unwrap().is_empty());
            }
            let removed = ssh_env_removed(&quiet_target("h"), windows);
            for k in [
                "SSH_ASKPASS",
                "SSH_ASKPASS_REQUIRE",
                "DISPLAY",
                "WAYLAND_DISPLAY",
            ] {
                assert!(removed.contains(&k), "{k} kept ({windows})");
            }
            // Batch mode without a timeout is an ordinary run: it keeps
            // the caller's environment.
            assert!(ssh_env_removed(&batch, windows).is_empty());
            assert!(ssh_env_removed(&target("h"), windows).is_empty());
        }
        // Windows is always in batch mode, so a timeout alone makes a
        // quiet run there even with an askpass handed in.
        let mut t = target("h");
        t.connect_timeout = Some(4);
        assert_eq!(ssh_env_removed(&t, true), QUIET_ENV_REMOVED.as_slice());
        let a = strings(ssh_args(&t, &SshOptions::default(), true).unwrap());
        assert!(a.contains(&"BatchMode=yes".to_owned()), "{a:?}");
        // On Unix the same target asks through its askpass: not quiet.
        assert!(ssh_env_removed(&t, false).is_empty());
        let a = strings(ssh_args(&t, &SshOptions::default(), false).unwrap());
        assert!(a.contains(&"BatchMode=no".to_owned()), "{a:?}");
    }

    /// Broken, this shows the fake host's "needs a password" text or a
    /// missing remote program read as some other verdict, so a quiet
    /// search would call a host offline that only wants a sign-in, or
    /// the other way round.
    #[test]
    fn needs_password_and_missing_program_verdicts() {
        assert_eq!(
            classify("Permission denied (publickey,password).\n", Some(255)),
            SshFailure::PermissionDenied
        );
        assert_eq!(
            classify("Permission denied (publickey,password).\r\n", None),
            SshFailure::PermissionDenied
        );
        assert_eq!(classify("", Some(127)), SshFailure::CommandNotFound);
        assert_eq!(
            classify("zsh:1: command not found: app\n", Some(127)),
            SshFailure::CommandNotFound
        );
        // The same text from a remote program with its own status is not
        // a sign-in verdict.
        assert!(matches!(
            classify("Permission denied (publickey,password).\n", Some(1)),
            SshFailure::Other { .. }
        ));
    }

    fn strings(v: Vec<OsString>) -> Vec<String> {
        v.into_iter()
            .map(|s| s.into_string().unwrap())
            .collect::<Vec<_>>()
    }

    /// Spec 7.2's argv, option for option, with `--` before the alias.
    #[test]
    fn argv_golden_unix() {
        let a = strings(ssh_args(&target("prod-db"), &SshOptions::default(), false).unwrap());
        assert_eq!(
            a,
            [
                "-T",
                "-a",
                "-x",
                "-o",
                "ClearAllForwardings=yes",
                "-o",
                "ServerAliveInterval=10",
                "-o",
                "ServerAliveCountMax=3",
                "-o",
                "BatchMode=no",
                "-o",
                "RemoteCommand=none",
                "-o",
                "PermitLocalCommand=no",
                "-o",
                "ControlMaster=no",
                "-o",
                "ControlPath=none",
                "--",
                "prod-db",
                crabitty_brand::BINARY_NAME,
                "sessiond",
                "--stdio",
            ]
        );
    }

    /// Windows: batch mode instead of askpass, no connection sharing.
    #[test]
    fn argv_golden_windows_batch_mode() {
        let mut t = target("win-host");
        t.askpass = None;
        t.remote_command = Some("~/.local/bin/app".into());
        let a = strings(ssh_args(&t, &SshOptions::default(), true).unwrap());
        assert_eq!(
            a,
            [
                "-T",
                "-a",
                "-x",
                "-o",
                "ClearAllForwardings=yes",
                "-o",
                "ServerAliveInterval=10",
                "-o",
                "ServerAliveCountMax=3",
                "-o",
                "BatchMode=yes",
                "-o",
                "RemoteCommand=none",
                "-o",
                "PermitLocalCommand=no",
                "--",
                "win-host",
                "~/.local/bin/app",
                "sessiond",
                "--stdio",
            ]
        );
        // Even with an askpass handed in, Windows stays in batch mode.
        let t = target("w");
        let a = strings(ssh_args(&t, &SshOptions::default(), true).unwrap());
        assert!(a.contains(&"BatchMode=yes".to_owned()));
        assert!(ssh_env(&t, true).unwrap().is_empty());
    }

    #[test]
    fn argv_config_file_extra_words_and_unix_without_askpass() {
        let mut t = target("h");
        t.extra = vec![
            "tmux".into(),
            "-C".into(),
            "attach".into(),
            "-t".into(),
            "work_1".into(),
        ];
        t.askpass = None;
        // An absolute path on this platform (Windows needs a drive).
        let config = if cfg!(windows) {
            r"C:\fixture\ssh_config"
        } else {
            "/fixture/ssh_config"
        };
        let o = SshOptions {
            program: None,
            config_file: Some(PathBuf::from(config)),
        };
        let a = strings(ssh_args(&t, &o, false).unwrap());
        assert_eq!(&a[..2], ["-F", config]);
        assert!(a.contains(&"BatchMode=yes".to_owned()), "{a:?}");
        let dd = a.iter().position(|s| s == "--").unwrap();
        assert_eq!(&a[dd + 1..], ["h", "tmux", "-C", "attach", "-t", "work_1"]);
        let o = SshOptions {
            program: None,
            config_file: Some(PathBuf::from("relative")),
        };
        assert!(ssh_args(&t, &o, false).is_err());
    }

    // Unix only: askpass for the session transport is not available on
    // Windows (remote-sessions spec 20), and the paths here are Unix ones.
    #[cfg(unix)]
    #[test]
    fn askpass_environment_from_askpass_env() {
        let mut t = target("h");
        t.askpass = Some(Arc::new(FakeAskpass(vec![
            ("APP_ASKPASS_SOCKET", "/run/x/sock"),
            ("APP_ASKPASS_TOKEN", "abc"),
            // Ours win; malformed names are dropped.
            ("SSH_ASKPASS", "/tmp/evil"),
            ("SSH_ASKPASS_REQUIRE", "never"),
            ("", "x"),
            ("A=B", "x"),
        ])));
        let env: Vec<(String, String)> = ssh_env(&t, false)
            .unwrap()
            .into_iter()
            .map(|(k, v)| (k.into_string().unwrap(), v.into_string().unwrap()))
            .collect();
        assert_eq!(
            env,
            [
                ("SSH_ASKPASS", "/usr/lib/app/app-plugin"),
                ("SSH_ASKPASS_REQUIRE", "force"),
                ("APP_ASKPASS_SOCKET", "/run/x/sock"),
                ("APP_ASKPASS_TOKEN", "abc"),
            ]
            .map(|(a, b)| (a.to_owned(), b.to_owned()))
        );
        t.tool = PathBuf::from("app-plugin");
        assert!(ssh_env(&t, false).is_err(), "a relative tool is refused");
        t.askpass = None;
        assert!(ssh_env(&t, false).unwrap().is_empty());
    }

    /// The alias cases, `(alias, accepted)`. Keep this table identical to
    /// the copies in `plugins/ssh-manager/src/alias.rs` and
    /// `crates/config/src/remote.rs` (same rule).
    const ALIAS_CASES: &[(&str, bool)] = &[
        ("host", true),
        ("my-host.example.org", true),
        ("host_1", true),
        ("1host", true),
        ("a", true),
        ("10.0.0.1", true),
        ("user@host", true),
        ("[::1]", true),
        ("[fe80::1]", true),
        ("user@[2001:db8::1]", true),
        ("", false),
        ("a;id", false),
        ("a|b", false),
        ("a&b", false),
        ("$(id)", false),
        ("a`id`", false),
        ("`id`", false),
        ("a b", false),
        ("a\tb", false),
        ("a\nb", false),
        ("-oProxyCommand=x", false),
        ("-F/dev/null", false),
        ("a'b", false),
        ("a\"b", false),
        ("a\\b", false),
        ("a/b", false),
        ("*", false),
        ("a*", false),
        ("?", false),
        ("a?", false),
        ("~", false),
        ("~a", false),
        ("%h", false),
        ("a%", false),
        ("a%h", false),
        ("fe80::1%eth0", false),
        ("[fe80::1%eth0]", false),
        ("a+b", false),
        ("a#b", false),
        ("a=b", false),
        ("a,b", false),
        ("!a", false),
        ("a<b", false),
        ("a>b", false),
        ("a(b)", false),
        ("a{b}", false),
        ("h\u{e4}", false),
        ("\u{e4}", false),
        ("a\u{ff1b}id", false),
        ("a\u{a0}b", false),
        ("a\0b", false),
        ("a\u{1b}b", false),
        ("a\u{7f}", false),
        ("a\rb", false),
        ("::1", false),
        ("a:b", false),
        ("[::1", false),
        ("[zz::1]", false),
        ("[::1]x", false),
        ("[::1]:22", false),
        ("[]", false),
        ("[host]", false),
        ("[1.2.3.4]", false),
        ("@host", false),
        ("user@", false),
        ("@", false),
        ("a@b@c", false),
        ("-user@host", false),
        ("user@-host", false),
        (".host", false),
        ("_host", false),
        ("-host", false),
        ("user@.host", false),
        ("_user@host", false),
    ];

    /// The alias rule (spec 7.2), a whitelist; the same table as the SSH
    /// manager's.
    #[test]
    fn alias_rule() {
        for &(alias, ok) in ALIAS_CASES {
            assert_eq!(validate_alias(alias).is_ok(), ok, "{alias:?}");
        }
        assert_eq!(validate_alias(&"a".repeat(255)), Ok(()));
        assert_eq!(validate_alias(&"a".repeat(256)), Err(BadAlias::Length));
        assert_eq!(validate_alias(""), Err(BadAlias::Length));
        assert_eq!(
            validate_alias("-oProxyCommand=touch /tmp/x"),
            Err(BadAlias::LeadingDash)
        );
        for (bad, why) in [
            ("a;id", BadAlias::Character(';')),
            ("a b", BadAlias::Character(' ')),
            ("a%", BadAlias::Character('%')),
            ("a\u{ff1b}id", BadAlias::Character('\u{ff1b}')),
            ("a@b@c", BadAlias::Character('@')),
            ("$(id)", BadAlias::First('$')),
            (".host", BadAlias::First('.')),
            ("user@-host", BadAlias::First('-')),
            ("@host", BadAlias::EmptyPart),
            ("user@", BadAlias::EmptyPart),
            ("[::1", BadAlias::Ipv6),
            ("[zz::1]", BadAlias::Ipv6),
            ("[::1]x", BadAlias::Ipv6),
        ] {
            assert_eq!(validate_alias(bad), Err(why), "{bad:?}");
        }
    }

    /// Hostile strings never reach `ssh` as options or shell syntax.
    #[test]
    fn hostile_aliases_and_remote_commands() {
        for alias in [
            "-oProxyCommand=sh -c id",
            "-F/dev/null",
            "host -oProxyCommand=x",
            "h\n-oX=y",
        ] {
            assert!(matches!(
                ssh_args(&target(alias), &SshOptions::default(), false),
                Err(TransportError::BadAlias(_))
            ));
        }
        // Refused although `ssh` gets it as one argv word after `--`:
        // `%h` in a user's ProxyCommand may hand it to a local shell.
        assert!(matches!(
            ssh_args(&target("a;b$(id)`x`"), &SshOptions::default(), false),
            Err(TransportError::BadAlias(_))
        ));
        let a = strings(
            ssh_args(&target("user@[2001:db8::1]"), &SshOptions::default(), false).unwrap(),
        );
        let dd = a.iter().position(|s| s == "--").unwrap();
        assert_eq!(a[dd + 1], "user@[2001:db8::1]");
        for cmd in [
            "x;id",
            "x && id",
            "$(id)",
            "`id`",
            "x|y",
            "x>y",
            "-x",
            "bin/x",
            "a~b",
            "~user/bin",
            "",
            "x\ny",
            "'x'",
        ] {
            let mut t = target("h");
            t.remote_command = Some(cmd.into());
            assert!(
                matches!(
                    ssh_args(&t, &SshOptions::default(), false),
                    Err(TransportError::BadAlias(_))
                ),
                "{cmd:?}"
            );
        }
        for cmd in ["app", "/opt/h/bin/app", "~/.local/bin/app", "h+1.0"] {
            assert_eq!(validate_remote_command(cmd), Ok(()), "{cmd}");
        }
        let mut t = target("h");
        t.extra = vec![
            "tmux".into(),
            "-C".into(),
            "attach".into(),
            "-t".into(),
            "a;b".into(),
        ];
        assert!(ssh_args(&t, &SshOptions::default(), false).is_err());
        t.extra = vec!["-tmux".into()];
        assert!(ssh_args(&t, &SshOptions::default(), false).is_err());
    }

    /// The rows with the SSH manager's golden texts (OpenSSH 10.6p1 on
    /// Linux, the Windows resolver wording).
    /// Every verdict reads as words, never as the variant's name, and the
    /// transport error says them after "ssh failed: ".
    #[test]
    fn every_verdict_has_words() {
        let all = [
            SshFailure::HostKeyUnknown,
            SshFailure::HostKeyChanged,
            SshFailure::PermissionDenied,
            SshFailure::Refused,
            SshFailure::TimedOut,
            SshFailure::NameNotResolved,
            SshFailure::CommandNotFound,
            SshFailure::Other {
                message: "kex_exchange_identification: read: Connection reset".into(),
                exit: Some(255),
            },
        ];
        for f in &all {
            let words = f.to_string();
            let name = format!("{f:?}");
            let name = name.split([' ', '{']).next().unwrap();
            assert!(words.contains(' '), "{words:?}");
            assert!(!words.contains(name), "{words:?} names {name}");
            assert!(!words.ends_with('.'), "{words:?}");
            assert_eq!(
                TransportError::Ssh(f.clone()).to_string(),
                format!("ssh failed: {words}")
            );
        }
        assert_eq!(
            SshFailure::PermissionDenied.to_string(),
            "permission denied (no usable key in the agent; passwords cannot be asked here)"
        );
        assert_eq!(
            all[7].to_string(),
            "kex_exchange_identification: read: Connection reset (ssh exit status 255)"
        );
        assert_eq!(
            SshFailure::Other {
                message: "no route".into(),
                exit: None
            }
            .to_string(),
            "no route"
        );
    }

    #[test]
    fn classifier_rows() {
        let changed = "@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@\n\
@    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @\n\
@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@\n\
IT IS POSSIBLE THAT SOMEONE IS DOING SOMETHING NASTY!\n\
Offending ED25519 key in /home/u/.ssh/known_hosts:3\n\
Host key for [127.0.0.1]:2222 has changed and you have requested strict checking.\n\
Host key verification failed.\n";
        let cases: &[(&str, Option<i32>, SshFailure)] = &[
            (changed, Some(255), SshFailure::HostKeyChanged),
            (
                "No ED25519 host key is known for [127.0.0.1]:2222 and you have requested strict checking.\nHost key verification failed.\n",
                Some(255),
                SshFailure::HostKeyUnknown,
            ),
            (
                "Host key verification failed.\n",
                Some(255),
                SshFailure::HostKeyUnknown,
            ),
            (
                "u@h: Permission denied (publickey,password).\n",
                Some(255),
                SshFailure::PermissionDenied,
            ),
            (
                "ssh: connect to host 127.0.0.1 port 1: Connection refused\n",
                Some(255),
                SshFailure::Refused,
            ),
            (
                "ssh: connect to host 10.0.0.1 port 22: Connection timed out\n",
                Some(255),
                SshFailure::TimedOut,
            ),
            (
                "Connection timed out during banner exchange\n",
                Some(255),
                SshFailure::TimedOut,
            ),
            (
                "ssh: Could not resolve hostname nowhere.invalid: Name or service not known\n",
                Some(255),
                SshFailure::NameNotResolved,
            ),
            (
                "ssh: Could not resolve hostname x: Temporary failure in name resolution\n",
                Some(255),
                SshFailure::NameNotResolved,
            ),
            (
                "ssh: Could not resolve hostname x: No such host is known. \n",
                Some(255),
                SshFailure::NameNotResolved,
            ),
            (
                "bash: line 1: app: command not found\n",
                Some(127),
                SshFailure::CommandNotFound,
            ),
            (
                "sh: 1: app: not found\n",
                Some(127),
                SshFailure::CommandNotFound,
            ),
            ("Connection refused\n", None, SshFailure::Refused),
        ];
        for (stderr, exit, want) in cases {
            assert_eq!(&classify(stderr, *exit), want, "{stderr}");
        }
    }

    #[test]
    fn classifier_other_and_hostile_text() {
        // A remote program's own text with its own exit status is never a
        // row.
        assert_eq!(
            classify("bridge: Connection refused by the daemon\n", Some(1)),
            SshFailure::Other {
                message: "bridge: Connection refused by the daemon".into(),
                exit: Some(1),
            }
        );
        // Revoked is not "unknown".
        let revoked = "@       WARNING: REVOKED HOST KEY DETECTED!               @\nHost key verification failed.\n";
        assert!(matches!(
            classify(revoked, Some(255)),
            SshFailure::Other { message, .. } if message.contains("REVOKED")
        ));
        let SshFailure::Other { message, exit } = classify(
            "first\nbanner \x1b]52;c;AAAA\x07 \u{202e}text\n\n  \n",
            Some(255),
        ) else {
            panic!()
        };
        assert_eq!(exit, Some(255));
        assert!(!message.contains('\x1b') && !message.contains('\u{202e}'));
        assert!(message.ends_with("text"), "{message}");
        let SshFailure::Other { message, .. } = classify(&"é".repeat(100_000), Some(255)) else {
            panic!()
        };
        assert_eq!(message.chars().count(), 256);
        assert_eq!(
            classify("", None),
            SshFailure::Other {
                message: String::new(),
                exit: None
            }
        );
    }
}
