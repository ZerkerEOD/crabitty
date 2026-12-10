//! How a control command reaches a daemon: [`Port`] (one connection after
//! the hello) and [`Connector`] (local socket or SSH), with the live
//! implementation over `session-transport` and `session-client`, and the
//! mapping of failures to the exit statuses of spec 8.4.
//!
//! Tests replace both with scripted fakes (`run.rs`), so the commands are
//! tested without a daemon.

use std::path::{Path, PathBuf};

use crabitty_core::launch::control::Reach;
use crabitty_core::launch::exit_code;
use crabitty_session_client::{ClientError, Connection, HelloOptions};
use crabitty_session_proto::features;
use crabitty_session_proto::msg::{
    ClientKind, ControlMsg, ErrorCode, LogVerdict, RefuseReason, SessionInfo,
};
use crabitty_session_transport::{Autostart, Endpoint, SshTarget, Started, TransportError};

/// One connection to a daemon after the hello exchange.
pub(crate) trait Port {
    /// `ListSessions`.
    fn list(&mut self, dormant: bool) -> Result<Vec<SessionInfo>, ClientError>;
    /// A control-only request and its reply.
    fn control(&mut self, c: ControlMsg) -> Result<ControlMsg, ClientError>;
    /// [`Port::control`], waiting up to `wait` for the reply (a close
    /// with a grace is answered when the grace is over). The default (the
    /// scripted ports of the tests) does not wait.
    fn control_within(
        &mut self,
        c: ControlMsg,
        wait: std::time::Duration,
    ) -> Result<ControlMsg, ClientError> {
        let _ = wait;
        self.control(c)
    }
    /// `EventsSubscribe{filter}` (feature `EVENTS`, spec 12.3). The
    /// default sends it as a request answered with `Done` (the scripted
    /// ports of the tests); the live port sends it without a reply, as the
    /// protocol defines it.
    fn subscribe_events(&mut self, filter: Vec<String>) -> Result<(), ClientError> {
        match self.control(ControlMsg::EventsSubscribe { filter })? {
            ControlMsg::Done => Ok(()),
            _ => Err(ClientError::Protocol(
                crabitty_session_proto::ProtoError::Malformed("reply"),
            )),
        }
    }
    /// The next `EventNotice`'s JSON after an `EventsSubscribe`; `None`
    /// when the daemon closed the connection.
    fn next_event(&mut self) -> Result<Option<String>, ClientError>;
    /// The daemon's epoch from its hello (spec 3.4; `<P>_SESSION`, for
    /// `hook-env`). The default 0 is for ports `hook-env` never uses.
    fn daemon_epoch(&self) -> u64 {
        0
    }
    /// The features both sides agreed on in the hello. The default (the
    /// scripted ports of the tests) is every bit this build offers.
    fn features(&self) -> u64 {
        features::OFFERED
    }
    /// Sends a message without waiting for an answer (`ScreenWatch`,
    /// `ScreenAck`). The default (a scripted port) sends nothing.
    fn send(&mut self, c: ControlMsg) -> Result<(), ClientError> {
        let _ = c;
        Err(ClientError::Unsupported("this port only asks and waits"))
    }
    /// The next control message until `deadline`; `None` when none came.
    /// Keep-alives are answered on the way. The default has none.
    fn next(&mut self, deadline: std::time::Instant) -> Result<Option<ControlMsg>, ClientError> {
        let _ = deadline;
        Err(ClientError::Unsupported("this port only asks and waits"))
    }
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

    /// Starts this account's local daemon when it does not answer
    /// (`sessiond --start`) and says how; a hello then checks that it
    /// answers. The default starts none.
    fn start(&self) -> Result<Started, ClientError> {
        Err(ClientError::Unsupported("no local daemon here"))
    }

    /// The running window instance of this desktop session (`ls`,
    /// `promote`). The default has none.
    fn gui(&self) -> &dyn super::gui::Gui {
        &super::gui::NoGui
    }

    /// A connection for the control calls and token requests, after a
    /// hello that offers `features`: to the daemon of the way this
    /// connector was made for (the local one at `endpoint` when given, else
    /// the user's; a host over SSH; another account's shared socket; a
    /// paired host). Never starts a local daemon. The default has none.
    fn calls(
        &self,
        endpoint: Option<&Path>,
        features: u64,
    ) -> Result<Box<dyn super::control::CallPort>, ClientError> {
        let _ = (endpoint, features);
        Err(ClientError::Unsupported("no control connection here"))
    }

    /// `sessiond --verify-log` when the local daemon is not running: the
    /// verdict on this account's access log, read from its files without
    /// starting anything. `None` when this connector has no local log it
    /// may read (the default).
    fn verify_log_offline(&self) -> Option<LogVerdict> {
        None
    }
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
        // Spec 8.4: 5 is a version mismatch (protocol or saved state);
        // limits, shutdown and transport refusals are failures.
        ClientError::Refused {
            reason: RefuseReason::Version | RefuseReason::SavedState,
            ..
        } => exit_code::VERSION,
        ClientError::Refused { .. } => exit_code::FAILURE,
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
    use crabitty_session_proto::text::{MESSAGE_MAX, sanitize};
    match e {
        ClientError::Transport(TransportError::NotRunning) => {
            "the session daemon is not running".into()
        }
        ClientError::Transport(TransportError::Ssh(f)) => format!("ssh failed: {f}"),
        ClientError::Daemon { message, .. } => sanitize(message, MESSAGE_MAX),
        ClientError::Refused { message, .. } => {
            format!(
                "the session daemon refused: {}",
                sanitize(message, MESSAGE_MAX)
            )
        }
        other => sanitize(&other.to_string(), MESSAGE_MAX),
    }
}

/// The live connector: `session-transport` and `session-client`.
pub(crate) struct Live {
    /// The features offered in the hello.
    pub features: u64,
    /// The local endpoint instead of the user's (tests).
    pub endpoint: Option<PathBuf>,
    /// The daemon the control calls reach (`-H`, `--of`, `-D` of a
    /// control command; this machine's own otherwise).
    pub reach: Reach,
}

impl Live {
    /// Control commands; `events` also offers `EVENTS`, and `COMMANDS` so
    /// that a tail that names the prompt and command events of a shell
    /// hears them. The which-pane bit (and on Linux the window hand-over
    /// bit, which allows the same question) is offered for `WhereAmI`
    /// (`detach` without `-s` in a shell that has no session variable),
    /// and the bit of programs that drive sessions for their requests, with
    /// the overview's for the tree `stream` resolves its targets in, and
    /// the bit of moves between sessions.
    pub(crate) fn new(events: bool) -> Self {
        // The overview's tree names the panes and tabs a pane or tab
        // target of a command that changes a layout resolves against.
        // `MOVE_IN` for `join`, `move-tab`, `move-pane` and `detach-pane`
        // (a daemon without it refuses them before anything is sent).
        let mut f = features::ZSTD
            | features::TMUX_SESSIONS
            | features::HANDOVER
            | features::WHERE_AM_I_OFFERED
            | features::AUTOMATION
            | features::OVERVIEW
            | features::MOVE_IN;
        if events {
            f |= features::EVENTS | features::COMMANDS;
        }
        Self {
            features: f,
            endpoint: None,
            reach: Reach::Own,
        }
    }

    /// The live connector of a control command whose calls go `reach`.
    pub(crate) fn reaching(reach: Reach) -> Self {
        Self {
            reach,
            ..Self::new(false)
        }
    }

    /// The live connector for the daemon at `endpoint` (tests).
    #[cfg(test)]
    pub(crate) fn at(endpoint: &Path) -> Self {
        Self {
            features: features::ZSTD,
            endpoint: Some(endpoint.to_path_buf()),
            reach: Reach::Own,
        }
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
    let sources = crabitty_config::Sources::platform_default(None);
    let loaded = crabitty_config::load(&sources).ok()?;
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
                    connect_timeout: None,
                };
                crabitty_session_transport::connect_ssh(&t)
            }
            None => {
                let e = match endpoint.or(self.endpoint.as_deref()) {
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
                crabitty_session_transport::connect_local(&e, start)
            }
        }
        .map_err(ClientError::Transport)?;
        Ok(Box::new(LivePort(Connection::open(
            transport,
            self.hello(),
        )?)))
    }

    fn local_endpoint(&self) -> Option<PathBuf> {
        match &self.endpoint {
            Some(p) => Some(p.clone()),
            None => local_endpoint().ok().map(|e| e.path),
        }
    }

    fn verify_log_offline(&self) -> Option<LogVerdict> {
        // A test's endpoint has a state folder of its own, not known here.
        if self.endpoint.is_some() {
            return None;
        }
        let dirs = crabitty_config::dirs::AppDirs::from_env()?;
        Some(crabitty_sessiond::access_log::verify_log_offline(
            &dirs.state,
        ))
    }

    fn start(&self) -> Result<Started, ClientError> {
        let e = match self.endpoint.as_deref() {
            Some(p) => Endpoint {
                path: p.to_path_buf(),
            },
            None => local_endpoint().map_err(ClientError::Transport)?,
        };
        let exe =
            std::env::current_exe().map_err(|e| ClientError::Transport(TransportError::Io(e)))?;
        let (transport, how) =
            crabitty_session_transport::start_local(&e, &exe).map_err(ClientError::Transport)?;
        drop(Connection::open(transport, self.hello())?);
        Ok(how)
    }

    fn gui(&self) -> &dyn super::gui::Gui {
        &super::gui::Live
    }

    fn calls(
        &self,
        endpoint: Option<&Path>,
        features: u64,
    ) -> Result<Box<dyn super::control::CallPort>, ClientError> {
        let hello = HelloOptions {
            client_kind: ClientKind::Ctl,
            features,
            max_frame: crabitty_session_proto::MAX_MAX_FRAME,
            app_version: env!("CARGO_PKG_VERSION").into(),
            resume: false,
        };
        let conn = match &self.reach {
            Reach::Own => {
                let e = match endpoint.or(self.endpoint.as_deref()) {
                    Some(p) => Endpoint {
                        path: p.to_path_buf(),
                    },
                    None => local_endpoint().map_err(ClientError::Transport)?,
                };
                let t = crabitty_session_transport::connect_local(&e, Autostart::Never)
                    .map_err(ClientError::Transport)?;
                Connection::open(t, hello)?
            }
            // As `connect` for a host: batch mode, no askpass, the alias's
            // remote command from the configuration. The far end is the
            // session executable's bridge, which starts the far daemon when
            // it does not run, as for `attach -H`.
            Reach::Host(alias) => {
                let t = SshTarget {
                    alias: alias.clone(),
                    remote_command: remote_command(alias),
                    askpass: None,
                    tool: PathBuf::new(),
                    extra: Vec::new(),
                    connect_timeout: None,
                };
                let t =
                    crabitty_session_transport::connect_ssh(&t).map_err(ClientError::Transport)?;
                Connection::open(t, hello)?
            }
            // As `attach --of`: the owner's shared socket, never a daemon
            // started; every failure before a hello is one sentence.
            Reach::Of(owner) => crate::guest::connect(
                owner,
                &crabitty_session_transport::share::base(),
                &crabitty_config::sharing::Lookup::system(),
                hello,
            )
            .map_err(|(_, message)| failed(message))?,
            // As `attach -D`: through the local daemon's `Dial`, never
            // starting it.
            Reach::Paired { name, via } => {
                let dirs = crabitty_config::dirs::AppDirs::from_env().ok_or_else(|| {
                    failed("no home directory to find the session daemon in".into())
                })?;
                let target = crate::client::paired_target(&dirs.state.join("device"), name, *via)
                    .map_err(failed)?;
                let local = Endpoint::from_env_or(&dirs).map_err(ClientError::Transport)?;
                let dialer = crabitty_session_client::DialDialer { local, target };
                Connection::dial(
                    std::sync::Arc::new(dialer),
                    hello,
                    crabitty_session_client::Timing::default(),
                )?
            }
        };
        Ok(Box::new(super::control::LiveCalls::new(conn)))
    }
}

/// A failure in a sentence of this command's own (exit status 1).
fn failed(message: String) -> ClientError {
    ClientError::Daemon {
        code: ErrorCode::Failed,
        message,
    }
}

/// `<P>_SESSIOND_SOCKET`, else the user's endpoint (spec 4.1).
fn local_endpoint() -> Result<Endpoint, TransportError> {
    let dirs = crabitty_config::dirs::AppDirs::from_env().ok_or_else(|| {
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

    fn control_within(
        &mut self,
        c: ControlMsg,
        wait: std::time::Duration,
    ) -> Result<ControlMsg, ClientError> {
        self.0.control_within(c, wait)
    }

    fn subscribe_events(&mut self, filter: Vec<String>) -> Result<(), ClientError> {
        self.0.subscribe_events(filter)
    }

    fn daemon_epoch(&self) -> u64 {
        self.0.server().daemon_epoch
    }

    fn features(&self) -> u64 {
        self.0.server().features
    }

    fn send(&mut self, c: ControlMsg) -> Result<(), ClientError> {
        self.0.send_call(c)
    }

    fn next(&mut self, deadline: std::time::Instant) -> Result<Option<ControlMsg>, ClientError> {
        self.0.next_control(deadline)
    }

    fn next_event(&mut self) -> Result<Option<String>, ClientError> {
        // Waits as long as it takes (keepalives answer the daemon's pings
        // inside `Connection`); `None` only when the daemon closed.
        loop {
            match self.0.next_event(std::time::Duration::from_secs(3600)) {
                Ok(Some(json)) => return Ok(Some(json)),
                Ok(None) => {}
                Err(ClientError::Transport(_)) => return Ok(None),
                Err(e) => return Err(e),
            }
        }
    }
}
