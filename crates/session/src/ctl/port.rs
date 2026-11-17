//! How a control command reaches a daemon: [`Port`] (one connection after
//! the hello) and [`Connector`] (local socket or SSH), with the live
//! implementation over `session-transport` and `session-client`, and the
//! mapping of failures to the exit statuses of spec 8.4.
//!
//! Tests replace both with scripted fakes (`run.rs`), so the commands are
//! tested without a daemon.

use std::path::{Path, PathBuf};

use hermitty_core::launch::exit_code;
use hermitty_session_client::{ClientError, Connection, HelloOptions};
use hermitty_session_proto::features;
use hermitty_session_proto::msg::{ClientKind, ControlMsg, ErrorCode, SessionInfo};
use hermitty_session_transport::{Autostart, Endpoint, SshTarget, TransportError};

/// One connection to a daemon after the hello exchange.
pub(crate) trait Port {
    /// `ListSessions`.
    fn list(&mut self, dormant: bool) -> Result<Vec<SessionInfo>, ClientError>;
    /// A control-only request and its reply.
    fn control(&mut self, c: ControlMsg) -> Result<ControlMsg, ClientError>;
    /// The next `EventNotice`'s JSON after an `EventsSubscribe`; `None`
    /// when the daemon closed the connection.
    fn next_event(&mut self) -> Result<Option<String>, ClientError>;
}

/// Opens connections.
pub(crate) trait Connector {
    /// Connects to the local daemon (`host: None`; at `endpoint` when
    /// given, else the user's) or to `host`'s over SSH. `autostart`: start
    /// a local daemon that is not running (spec 4.2: never for `ls` and
    /// `kill`).
    fn connect(
        &self,
        host: Option<&str>,
        endpoint: Option<&Path>,
        autostart: bool,
    ) -> Result<Box<dyn Port>, ClientError>;

    /// The local endpoint this connector uses (for messages and the
    /// nesting check), if it can be resolved.
    fn local_endpoint(&self) -> Option<PathBuf>;
}

/// The exit status for a failure (spec 8.4).
pub(crate) fn exit_for(e: &ClientError) -> u8 {
    match e {
        ClientError::Transport(t) => match t {
            TransportError::NotRunning => exit_code::NOT_RUNNING,
            TransportError::Ssh(_) | TransportError::Io(_) => exit_code::TRANSPORT,
            TransportError::BadAlias(_) => exit_code::USAGE,
            TransportError::Unsafe(_)
            | TransportError::Peer(_)
            | TransportError::Unsupported(_) => exit_code::FAILURE,
        },
        // The hello was refused; `session-client` carries the reason as
        // text, and version skew is what a working daemon refuses a hello
        // for (spec 4.4).
        ClientError::Refused(_) => exit_code::VERSION,
        ClientError::Daemon {
            code: ErrorCode::NotFound,
            ..
        } => exit_code::NO_SESSION,
        ClientError::Timeout => exit_code::TRANSPORT,
        ClientError::Daemon { .. } | ClientError::Protocol(_) | ClientError::Unsupported(_) => {
            exit_code::FAILURE
        }
    }
}

/// The message for a failure, for standard error. Daemon text is
/// sanitised (a remote daemon is untrusted, spec 7.2).
pub(crate) fn message_for(e: &ClientError) -> String {
    use hermitty_session_proto::text::{MESSAGE_MAX, sanitize};
    match e {
        ClientError::Transport(TransportError::NotRunning) => {
            "the session daemon is not running".into()
        }
        ClientError::Transport(TransportError::Ssh(f)) => format!("ssh failed: {}", ssh_text(f)),
        ClientError::Daemon { message, .. } => sanitize(message, MESSAGE_MAX),
        ClientError::Refused(m) => format!("the daemon refused: {}", sanitize(m, MESSAGE_MAX)),
        other => sanitize(&other.to_string(), MESSAGE_MAX),
    }
}

/// The classifier's verdict in words, the SSH exit status kept (spec 8.4).
fn ssh_text(f: &hermitty_session_transport::SshFailure) -> String {
    use hermitty_session_transport::SshFailure as F;
    match f {
        F::HostKeyUnknown => {
            "the host key is not known (connect once with ssh to check and accept it)".into()
        }
        F::HostKeyChanged => "the host key changed (possible attack; check known_hosts)".into(),
        F::PermissionDenied => {
            "permission denied (no usable key in the agent; passwords cannot be asked here)".into()
        }
        F::Refused => "connection refused".into(),
        F::TimedOut => "connection timed out".into(),
        F::NameNotResolved => "host name not resolved".into(),
        F::CommandNotFound => format!(
            "{} is not installed on the host (or not on its PATH; see session.host.<alias>.remote_command)",
            hermitty_brand::BINARY_NAME
        ),
        F::Other { message, exit } => match exit {
            Some(c) => format!("{message} (ssh exit status {c})"),
            None => message.clone(),
        },
    }
}

/// The live connector: `session-transport` and `session-client`.
pub(crate) struct Live {
    /// The features offered in the hello.
    pub features: u64,
}

impl Live {
    /// Control commands; `events` also offers `EVENTS`.
    pub(crate) fn new(events: bool) -> Self {
        let mut f = features::ZSTD | features::TMUX_SESSIONS;
        if events {
            f |= features::EVENTS;
        }
        Self { features: f }
    }

    fn hello(&self) -> HelloOptions {
        HelloOptions {
            client_kind: ClientKind::Ctl,
            features: self.features,
            max_frame: 256 * 1024,
            app_version: env!("CARGO_PKG_VERSION").into(),
            resume: false,
        }
    }
}

/// `[session.host."<alias>"] remote_command` from the user's configuration
/// (a configuration that does not load is ignored: the default applies).
fn remote_command(alias: &str) -> Option<String> {
    let sources = hermitty_config::Sources::platform_default(None);
    let loaded = hermitty_config::load(&sources).ok()?;
    loaded
        .config
        .session
        .host
        .get(alias)?
        .remote_command
        .clone()
}

impl Connector for Live {
    fn connect(
        &self,
        host: Option<&str>,
        endpoint: Option<&Path>,
        autostart: bool,
    ) -> Result<Box<dyn Port>, ClientError> {
        let transport = match host {
            Some(alias) => {
                // Control commands cannot prompt: no askpass, so `ssh`
                // runs in batch mode (spec 7.2) and the tool is unused.
                let t = SshTarget {
                    alias: alias.to_owned(),
                    remote_command: remote_command(alias),
                    askpass: None,
                    tool: PathBuf::new(),
                    extra: Vec::new(),
                };
                hermitty_session_transport::connect_ssh(&t)
            }
            None => {
                let e = match endpoint {
                    Some(p) => Endpoint {
                        path: p.to_path_buf(),
                    },
                    None => local_endpoint().map_err(ClientError::Transport)?,
                };
                let start = if autostart {
                    let exe = std::env::current_exe()
                        .map_err(|e| ClientError::Transport(TransportError::Io(e)))?;
                    Autostart::Spawn {
                        session_binary: exe,
                    }
                } else {
                    Autostart::Never
                };
                hermitty_session_transport::connect_local(&e, start)
            }
        }
        .map_err(ClientError::Transport)?;
        Ok(Box::new(LivePort(Connection::open(
            transport,
            self.hello(),
        )?)))
    }

    fn local_endpoint(&self) -> Option<PathBuf> {
        local_endpoint().ok().map(|e| e.path)
    }
}

/// `<P>_SESSIOND_SOCKET`, else the user's endpoint (spec 4.1).
fn local_endpoint() -> Result<Endpoint, TransportError> {
    let dirs = hermitty_config::dirs::AppDirs::from_env().ok_or_else(|| {
        TransportError::Io(std::io::Error::other(
            "no home directory: cannot find the session daemon's endpoint",
        ))
    })?;
    Endpoint::from_env_or(&dirs)
}

/// A live connection.
struct LivePort(Connection);

impl Port for LivePort {
    fn list(&mut self, dormant: bool) -> Result<Vec<SessionInfo>, ClientError> {
        self.0.list(dormant)
    }

    fn control(&mut self, c: ControlMsg) -> Result<ControlMsg, ClientError> {
        self.0.control(c)
    }

    fn next_event(&mut self) -> Result<Option<String>, ClientError> {
        // TEMPORARY SHIM (WP-CLI): the 26.2 `Connection` interface has no
        // way to receive notices after a control request. `events tail`
        // needs one (for example `Connection::next_notice`, requested from
        // WP-CLIENT in the WP-CLI report).
        Err(ClientError::Unsupported(
            "receiving events (needs a session-client notice API)",
        ))
    }
}
