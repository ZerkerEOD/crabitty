//! Transports of the attach protocol (`docs/specs/remote-sessions.md` 4.1,
//! 4.2, 7; WP-TRANSPORT).
//!
//! A transport is a reliable, ordered, bidirectional byte stream with
//! [`PeerInfo`]. Phase 5 has the per-user local endpoint (Unix socket,
//! Windows named pipe) and SSH stdio (the system `ssh` with pipes, reaching
//! the remote daemon through the byte-splicing bridge). Nothing listens on
//! TCP. Phase 6 adds TLS and broker transports behind the same trait.
//!
//! WP-0 skeleton: the types and signatures are fixed (spec 26.2);
//! [`preamble`] is complete (the bridge writes it, the daemon reads it).
//! Everything else answers [`TransportError::Unsupported`] until
//! WP-TRANSPORT implements it.

#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;

use hermitty_config::dirs::AppDirs;
pub use hermitty_session_proto::msg::Role;

pub mod preamble;

/// Why a transport operation failed.
#[derive(Debug)]
pub enum TransportError {
    /// An I/O error.
    Io(std::io::Error),
    /// A directory or socket failed the ownership and mode checks (the
    /// path is named).
    Unsafe(PathBuf),
    /// The peer is not this user (closed before a byte was read).
    Peer(String),
    /// No daemon is running (and none was started).
    NotRunning,
    /// SSH failed; the classifier's verdict.
    Ssh(SshFailure),
    /// An SSH alias or remote command failed validation.
    BadAlias(BadAlias),
    /// Not implemented by this build (WP-0 skeleton).
    Unsupported(&'static str),
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => e.fmt(f),
            Self::Unsafe(p) => write!(f, "refusing unsafe path {}", p.display()),
            Self::Peer(m) => write!(f, "refused peer: {m}"),
            Self::NotRunning => f.write_str("the session daemon is not running"),
            Self::Ssh(s) => write!(f, "ssh failed: {s:?}"),
            Self::BadAlias(b) => write!(f, "invalid SSH alias: {b:?}"),
            Self::Unsupported(w) => write!(f, "not implemented yet: {w}"),
        }
    }
}

impl std::error::Error for TransportError {}

impl From<std::io::Error> for TransportError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// The per-user daemon endpoint (spec 4.1): the socket path on Unix, the
/// pipe name on Windows, and the lock files beside a socket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    /// Socket path (Unix) or pipe name (Windows).
    pub path: PathBuf,
}

impl Endpoint {
    /// This user's endpoint: `<runtime>/sessiond.sock`, else
    /// `<state>/run-<hash of host name>/sessiond.sock` (Unix); the pipe
    /// named for the user's SID (Windows).
    ///
    /// WP-0 skeleton: refused (WP-TRANSPORT).
    pub fn for_user(dirs: &AppDirs) -> Result<Self, TransportError> {
        let _ = dirs;
        Err(TransportError::Unsupported("endpoint (WP-TRANSPORT)"))
    }

    /// `<P>_SESSIOND_SOCKET` when set (absolute; its directory checked),
    /// else [`Endpoint::for_user`].
    ///
    /// WP-0 skeleton: refused (WP-TRANSPORT).
    pub fn from_env_or(dirs: &AppDirs) -> Result<Self, TransportError> {
        Self::for_user(dirs)
    }

    /// `<ENV_PREFIX>_SESSIOND_SOCKET`, the override variable's name.
    #[must_use]
    pub fn env_var() -> String {
        format!("{}_SESSIOND_SOCKET", hermitty_brand::ENV_PREFIX)
    }
}

/// How the peer reached the daemon (spec 7.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PeerKind {
    /// The local socket or pipe.
    Local,
    /// Through the SSH bridge (the preamble said so).
    Ssh,
    /// Phase 6: TLS with raw public keys.
    Tls,
    /// Phase 6: the hosted broker.
    Broker,
}

/// A paired device (Phase 6; always `None` in Phase 5).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DeviceRef {
    /// The device key's id (32 hex digits).
    pub key_id: String,
}

/// Who is on the other end (spec 7.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerInfo {
    /// Transport kind.
    pub kind: PeerKind,
    /// An admin of this daemon (every Phase 5 transport).
    pub admin: bool,
    /// Peer process id (local endpoint; the bridge's pid over SSH).
    pub pid: Option<u32>,
    /// Peer uid (Unix).
    pub uid: Option<u32>,
    /// The SSH client address from the bridge preamble (informational).
    pub bridge_addr: Option<String>,
    /// Phase 6.
    pub device: Option<DeviceRef>,
    /// The highest role this peer may attach with.
    pub role_ceiling: Role,
}

/// A connected transport.
pub trait Transport: std::io::Read + std::io::Write + Send {
    /// A writer that can be moved to another thread (the scheduler) while
    /// this value keeps reading.
    fn split_writer(&self) -> std::io::Result<Box<dyn std::io::Write + Send>>;
    /// Shuts both directions down; pending reads return. Idempotent.
    fn shutdown(&self);
    /// The peer.
    fn peer(&self) -> &PeerInfo;
}

/// Stops a blocked [`Listener::accept`] from another thread.
#[derive(Clone, Debug, Default)]
pub struct ListenerStopper {
    _skeleton: (),
}

impl ListenerStopper {
    /// Makes the listener's `accept` return. WP-0 skeleton: does nothing.
    pub fn stop(&self) {}
}

/// The daemon's endpoint listener: binds under the single-instance lock,
/// checks every peer before reading a byte.
#[derive(Debug)]
pub struct Listener {
    _skeleton: (),
}

impl Listener {
    /// Binds the endpoint. WP-0 skeleton: refused (WP-TRANSPORT).
    pub fn bind(e: &Endpoint) -> Result<Self, TransportError> {
        let _ = e;
        Err(TransportError::Unsupported("listener (WP-TRANSPORT)"))
    }

    /// The next checked connection. WP-0 skeleton: refused.
    pub fn accept(&mut self) -> Result<Box<dyn Transport>, TransportError> {
        Err(TransportError::Unsupported("listener (WP-TRANSPORT)"))
    }

    /// A handle that stops `accept`.
    #[must_use]
    pub fn stopper(&self) -> ListenerStopper {
        ListenerStopper::default()
    }
}

/// Whether [`connect_local`] may start the daemon (spec 4.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Autostart {
    /// Never (`ls`, `kill`, hooks).
    Never,
    /// Spawn `<session_binary> daemon --detach` (or start the user unit).
    Spawn {
        /// Absolute path of the session executable.
        session_binary: PathBuf,
    },
}

/// The askpass environment for one `ssh` run (ADR 0105 as amended): the
/// GUI and the in-terminal client wrap the plugin host's per-run askpass
/// server and hand it in, so this crate links no plugin host.
pub trait AskpassEnv: Send + Sync {
    /// Variables to set for `ssh` (`SSH_ASKPASS`, `SSH_ASKPASS_REQUIRE`,
    /// the per-run socket variable).
    fn env(&self) -> Vec<(OsString, OsString)>;
}

/// An SSH destination (spec 7.2).
#[derive(Clone)]
pub struct SshTarget {
    /// The alias (validated with [`validate_alias`]; passed after `--`).
    pub alias: String,
    /// `[session.host."<alias>"] remote_command`, validated; `None`: the
    /// brand's `BINARY_NAME` on the remote `PATH`.
    pub remote_command: Option<String>,
    /// Askpass (Unix); `None` on Windows (batch mode).
    pub askpass: Option<Arc<dyn AskpassEnv>>,
    /// The plugin tool's absolute path (`SSH_ASKPASS`).
    pub tool: PathBuf,
    /// Remote words after the command (`tmux -C attach` for spec 11.1);
    /// empty for `sessiond --stdio`.
    pub extra: Vec<String>,
}

impl std::fmt::Debug for SshTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshTarget")
            .field("alias", &self.alias)
            .field("remote_command", &self.remote_command)
            .field("askpass", &self.askpass.is_some())
            .field("tool", &self.tool)
            .field("extra", &self.extra)
            .finish()
    }
}

/// Connects to this user's daemon, starting it when allowed.
///
/// WP-0 skeleton: refused (WP-TRANSPORT).
pub fn connect_local(e: &Endpoint, start: Autostart) -> Result<Box<dyn Transport>, TransportError> {
    let _ = (e, start);
    Err(TransportError::Unsupported("local connect (WP-TRANSPORT)"))
}

/// Runs `ssh` with pipes (spec 7.2's argv) and returns its stdio as a
/// transport.
///
/// WP-0 skeleton: refused (WP-TRANSPORT).
pub fn connect_ssh(t: &SshTarget) -> Result<Box<dyn Transport>, TransportError> {
    let _ = t;
    Err(TransportError::Unsupported("ssh transport (WP-TRANSPORT)"))
}

/// The session executable's `stdio` subcommand: connect (autostarting), send the preamble,
/// splice standard input and output with the socket until either closes.
///
/// WP-0 skeleton: exits with status 1 and a message (WP-TRANSPORT).
pub fn run_bridge(e: &Endpoint) -> std::process::ExitCode {
    let _ = e;
    eprintln!("the session bridge is not implemented yet");
    std::process::ExitCode::FAILURE
}

/// The classifier's verdict on a failed `ssh` (spec 7.2's rows).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SshFailure {
    /// The host key is not known (never auto-accepted).
    HostKeyUnknown,
    /// The host key changed.
    HostKeyChanged,
    /// Authentication failed.
    PermissionDenied,
    /// Connection refused.
    Refused,
    /// Timed out.
    TimedOut,
    /// The host name did not resolve.
    NameNotResolved,
    /// The remote command was not found (exit 127): install guidance.
    CommandNotFound,
    /// Anything else: the last stderr line (sanitised) and the exit code.
    Other {
        /// Last line.
        message: String,
        /// Exit status.
        exit: Option<i32>,
    },
}

/// Classifies `ssh`'s standard error and exit status.
///
/// WP-0 skeleton: everything is `Other` (WP-TRANSPORT adds the rows).
#[must_use]
pub fn classify_ssh_stderr(stderr: &str, exit: Option<i32>) -> SshFailure {
    SshFailure::Other {
        message: stderr
            .lines()
            .last()
            .unwrap_or_default()
            .chars()
            .take(256)
            .collect(),
        exit,
    }
}

/// Why an alias was refused (spec 7.2's rule).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BadAlias {
    /// Empty or over 255 bytes.
    Length,
    /// Starts with `-`.
    LeadingDash,
    /// Whitespace, a control character, a quote, `#`, `=`, `\` or a
    /// pattern character (`*`, `?`, `!`, `,`).
    Character(char),
    /// Not checked by this build (WP-0 skeleton).
    Unchecked,
}

/// Validates an SSH alias (spec 7.2).
///
/// WP-0 skeleton: refuses every alias (WP-TRANSPORT).
pub fn validate_alias(a: &str) -> Result<(), BadAlias> {
    let _ = a;
    Err(BadAlias::Unchecked)
}
