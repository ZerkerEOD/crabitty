//! SSH askpass for the in-terminal client (remote-sessions spec 7.2; ADR
//! 0105 as amended).
//!
//! - The endpoint ([`start`]): one `session_transport::askpass::
//!   AskpassServer` per attachment, under the runtime directory, whose
//!   prompts go to the client's prompt broker
//!   (`crabitty_tui::app::prompt`): before the alternate screen on the
//!   plain terminal, during it in the status line. It lives as long as the
//!   attachment's [`SshDialer`], so every reconnect can ask again, and
//!   while a prompt is open (and for [`AFTER_ANSWER`] after it closed) the
//!   dialer holds the hello timer (spec 6.3) of the connect or reconnect.
//! - The helper ([`requested`], [`helper_main`]): `ssh` runs
//!   `SSH_ASKPASS=<this executable>` with the prompt as the only argument;
//!   the endpoint's variables in the environment select this mode. The
//!   helper connects to the endpoint, hands over the prompt, prints the
//!   answer on standard output and exits 0; a refusal, a cancel or any
//!   error exits 1 with nothing on standard output. It starts no daemon
//!   and loads no plugin.
//!
//! The answer goes from the user's keys through the endpoint and the
//! helper to `ssh` only: it is not echoed (a secret prompt hides what is
//! typed), not logged, and never written to the daemon's connection.
//! Host-key questions are shown as asked and answered only by what the
//! user types.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_session_transport::askpass::{self as ap, AskKind, AskRequest, AskpassServer};
use crabitty_session_transport::{
    AskpassEnv, SshOptions, SshTarget, Transport, TransportError, connect_ssh_with,
};
use crabitty_tui::app::prompt::{self, PromptBroker};

/// Most prompts one attachment's endpoint serves (each reconnect may ask
/// again; each prompt is shown to the user).
pub const MAX_PROMPTS: usize = 4096;

/// The subcommands of the session executable, never read as a prompt.
const SUBCOMMANDS: &[&str] = &["daemon", "stdio", "client", "ctl", "--version"];

/// How long after a prompt closed the hello timer is still held: `ssh`
/// finishes authenticating and the remote bridge starts (spec 6.3's hello
/// timeout).
pub const AFTER_ANSWER: Duration = Duration::from_secs(5);

/// Whether one of an endpoint's prompts is open, and when the last closed.
#[derive(Debug, Default)]
pub struct Prompts {
    open: AtomicUsize,
    closed: Mutex<Option<Instant>>,
}

impl Prompts {
    /// A prompt is open, or one closed less than [`AFTER_ANSWER`] ago.
    pub fn awaiting(&self) -> bool {
        self.open.load(Ordering::SeqCst) > 0
            || self
                .closed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some_and(|t| t.elapsed() < AFTER_ANSWER)
    }
}

/// Shows `ssh`'s prompts through the client's broker.
struct BrokerUi {
    broker: PromptBroker,
    prompts: Arc<Prompts>,
}

impl ap::AskpassUi for BrokerUi {
    fn ask(&self, r: &AskRequest) -> Option<String> {
        self.prompts.open.fetch_add(1, Ordering::SeqCst);
        let answer = self.broker.ask(prompt::AskRequest {
            text: r.text.clone(),
            kind: match r.kind {
                AskKind::Text => prompt::AskKind::Text,
                AskKind::Confirm => prompt::AskKind::Confirm,
                AskKind::Notice => prompt::AskKind::Notice,
            },
        });
        *self
            .prompts
            .closed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Instant::now());
        self.prompts.open.fetch_sub(1, Ordering::SeqCst);
        answer
    }
}

/// An attachment's askpass: the endpoint (as `ssh`'s environment), the
/// helper `ssh` runs, and the endpoint's prompt state.
pub struct SshAskpass {
    /// [`SshTarget::askpass`].
    pub env: Arc<dyn AskpassEnv>,
    /// [`SshTarget::tool`]: the helper's absolute path.
    pub tool: PathBuf,
    /// Whether a prompt is open.
    pub prompts: Arc<Prompts>,
}

/// Starts an attachment's askpass endpoint under `runtime_dir`, asking
/// through `broker`; `helper` (absolute) is what `ssh` runs.
///
/// # Errors
/// The endpoint cannot be opened (always on Windows), or `helper` is not
/// absolute.
pub fn start(
    broker: &PromptBroker,
    runtime_dir: &Path,
    helper: PathBuf,
) -> std::io::Result<SshAskpass> {
    if !helper.is_absolute() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    let prompts = Arc::new(Prompts::default());
    let server = AskpassServer::start_with_limit(
        runtime_dir,
        "ssh",
        Arc::new(BrokerUi {
            broker: broker.clone(),
            prompts: prompts.clone(),
        }),
        MAX_PROMPTS,
    )?;
    Ok(SshAskpass {
        env: Arc::new(server),
        tool: helper,
        prompts,
    })
}

/// Opens `ssh` transports to one host, for the first connect and for
/// every reconnect (spec 6.11); it keeps the askpass endpoint alive and
/// holds the hello timer while one of its prompts is open.
pub struct SshDialer {
    target: SshTarget,
    options: SshOptions,
    prompts: Option<Arc<Prompts>>,
}

impl SshDialer {
    /// A dialer for `alias`; without `askpass`, `ssh` runs in batch mode.
    pub fn new(
        alias: String,
        remote_command: Option<String>,
        askpass: Option<SshAskpass>,
        options: SshOptions,
    ) -> Self {
        let (env, tool, prompts) = match askpass {
            Some(a) => (Some(a.env), a.tool, Some(a.prompts)),
            None => (None, PathBuf::new(), None),
        };
        Self {
            target: SshTarget {
                alias,
                remote_command,
                askpass: env,
                tool,
                extra: Vec::new(),
                connect_timeout: None,
            },
            options,
            prompts,
        }
    }
}

impl crabitty_session_client::Dialer for SshDialer {
    fn dial(&self) -> Result<Box<dyn Transport>, TransportError> {
        connect_ssh_with(&self.target, &self.options)
    }

    fn alias(&self) -> Option<String> {
        Some(self.target.alias.clone())
    }

    fn awaiting_user(&self) -> bool {
        self.prompts.as_ref().is_some_and(|p| p.awaiting())
    }
}

/// Whether this process was started as `ssh`'s askpass helper: the
/// endpoint's socket variable is set and the only argument is not one of
/// this executable's subcommands.
pub fn requested(args: &[OsString]) -> bool {
    let (socket, _) = ap::env_names();
    std::env::var_os(socket).is_some()
        && args.len() == 1
        && !SUBCOMMANDS.iter().any(|s| args[0] == **s)
}

/// The helper: asks the endpoint named in the environment for the answer
/// to `args[0]`. Exit 0 with the answer and a line end on standard
/// output; exit 1 (nothing on standard output) when the user cancelled
/// or anything is wrong (no endpoint, a bad token, a refused peer).
pub fn helper_main(args: &[OsString]) -> ExitCode {
    let (socket, token) = ap::env_names();
    let Some(socket) = std::env::var_os(socket).filter(|s| !s.is_empty()) else {
        return ExitCode::from(1);
    };
    let Some(token) = std::env::var(token).ok().and_then(|t| ap::unhex(&t)) else {
        return ExitCode::from(1);
    };
    let prompt = args.first().map(|a| a.to_string_lossy().into_owned());
    let kind = AskKind::from_env(std::env::var("SSH_ASKPASS_PROMPT").ok().as_deref());
    ask(
        Path::new(&socket),
        &token,
        kind,
        prompt.as_deref().unwrap_or(""),
    )
}

#[cfg(unix)]
fn ask(socket: &Path, token: &[u8; 32], kind: AskKind, prompt: &str) -> ExitCode {
    use std::io::Write as _;
    match ap::ask_over(socket, token, kind, prompt) {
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
fn ask(_: &Path, _: &[u8; 32], _: AskKind, _: &str) -> ExitCode {
    ExitCode::from(1)
}
